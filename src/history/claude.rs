use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{Entry, message_text};
use crate::{Message, plain};

pub(super) fn locate(id: &str, cwd: &str) -> Result<PathBuf> {
    let root = env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".claude")))
        .context("Cannot locate the Claude Code configuration directory")?;
    let project: String = cwd
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let path = root
        .join("projects")
        .join(project)
        .join(format!("{id}.jsonl"));
    ensure!(
        fs::symlink_metadata(&path)?.is_file(),
        "No Claude Code file matches the reported ID and project"
    );
    Ok(path)
}

pub(super) fn entry(raw: &Value, id: &str) -> Result<Option<Entry>> {
    // Snapshots, titles and API logs are not conversation nodes. Attachments can link two messages.
    if raw.get("parentUuid").is_none() || raw["isSidechain"] == true {
        return Ok(None);
    }
    ensure!(
        raw["sessionId"] == id,
        "Claude Code session ID does not match"
    );
    let uuid = raw["uuid"]
        .as_str()
        .context("Missing Claude Code entry UUID")?;
    let parent = if raw["subtype"] == "compact_boundary" {
        raw["logicalParentUuid"]
            .as_str()
            .or_else(|| raw["parentUuid"].as_str())
    } else {
        raw["parentUuid"].as_str()
    };
    Ok(Some(Entry {
        id: uuid.into(),
        edit: false,
        parent: parent.map(str::to_owned),
        message: render(raw),
    }))
}

fn render(raw: &Value) -> Option<Message> {
    if raw["isMeta"] == true
        || raw["isCompactSummary"] == true
        || raw["interruptedByCancel"] == true
    {
        return None;
    }
    if raw["type"] == "assistant" && (raw["isApiErrorMessage"] == true || !raw["error"].is_null()) {
        return Some(Message {
            author: "Claude Code error",
            text: "Claude Code could not complete this turn. Check its login and model.".into(),
        });
    }
    let message = &raw["message"];
    let author = match (raw["type"].as_str()?, message["role"].as_str()?) {
        ("user", "user") => "You",
        ("assistant", "assistant") => "Claude Code",
        _ => return None,
    };
    let content = &message["content"];
    // Claude records set_model and its local output as user nodes between turns.
    // Keep their branch links, but never offer them as prompts in recall.
    if author == "You"
        && raw["rowSource"] == "local"
        && raw["promptSource"].is_null()
        && let Some(local) = content.as_str()
        && ((raw["noCommandRan"] == true
            && local.starts_with("<command-name>/model</command-name>"))
            || local.starts_with("<local-command-stdout>")
            || local.starts_with("<local-command-stderr>"))
    {
        return None;
    }
    if let Some(mut text) = message_text(author, content, "text") {
        if author == "You"
            && text.text.starts_with("<command-message>")
            && let Some((_, command)) = text.text.split_once("<command-name>/")
            && let Some((name, rest)) = command.split_once("</command-name>")
        {
            let name = name
                .strip_prefix("ma-project:")
                .or_else(|| name.strip_prefix("ma-user:"))
                .unwrap_or(name);
            let args = rest
                .trim()
                .strip_prefix("<command-args>")
                .and_then(|s| s.strip_suffix("</command-args>"))
                .unwrap_or("");
            text.text = format!("${name} {args}").trim_end().to_owned();
        }
        return Some(text);
    }
    let summaries: Vec<_> = content
        .as_array()?
        .iter()
        .filter_map(|block| match block["type"].as_str()? {
            "tool_use" => Some(format!("{} · requested", plain(block["name"].as_str()?))),
            "tool_result" => Some(
                if block["is_error"] == true {
                    "result · error"
                } else {
                    "result · ok"
                }
                .to_owned(),
            ),
            _ => None,
        })
        .collect();
    (!summaries.is_empty()).then(|| Message {
        author: "Tool",
        text: summaries.join(", "),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, history::History};

    #[test]
    fn turn_failures_hide_provider_details_and_cancel_markers_are_not_prompts() {
        let error = serde_json::json!({"type":"assistant", "isApiErrorMessage":true,
            "message":{"role":"assistant","content":"sensitive provider payload"}});
        let message = render(&error).unwrap();
        assert_eq!(message.author, "Claude Code error");
        assert!(!message.text.contains("sensitive"));
        assert!(
            render(
                &serde_json::json!({"type":"user","interruptedByCancel":true,
            "message":{"role":"user","content":"Request interrupted"}})
            )
            .is_none()
        );
    }

    #[test]
    fn model_switch_records_link_turns_but_are_not_prompts() -> Result<()> {
        let data = br#"{"type":"user","uuid":"a","parentUuid":null,"cwd":"/repo","sessionId":"one","message":{"role":"user","content":"first"}}
{"type":"user","uuid":"b","parentUuid":"a","cwd":"/repo","sessionId":"one","rowSource":"local","noCommandRan":true,"message":{"role":"user","content":"<command-name>/model</command-name>\n<command-message>model</command-message>\n<command-args>sonnet</command-args>"}}
{"type":"user","uuid":"c","parentUuid":"b","cwd":"/repo","sessionId":"one","rowSource":"local","message":{"role":"user","content":"<local-command-stdout>Set model to sonnet</local-command-stdout>"}}
{"type":"user","uuid":"d","parentUuid":"c","cwd":"/repo","sessionId":"one","rowSource":"local","promptSource":"sdk","message":{"role":"user","content":"<local-command-stdout>literal</local-command-stdout>"}}
{"type":"assistant","uuid":"e","parentUuid":"d","cwd":"/repo","sessionId":"one","message":{"role":"assistant","content":"second reply"}}
"#;
        let mut history = History::sample(Agent::Claude, data, "one", "/repo")?;
        assert_eq!(history.len, 3);
        assert_eq!(history.message(0)?.text, "first");
        assert_eq!(
            history.message(1)?.text,
            "<local-command-stdout>literal</local-command-stdout>"
        );
        assert_eq!(history.message(2)?.text, "second reply");
        Ok(())
    }

    #[test]
    fn metadata_before_the_first_message_is_not_a_project_mismatch() {
        let data = br#"{"type":"queue-operation","sessionId":"one"}
"#;
        let Err(error) = History::sample(Agent::Claude, data, "one", "/repo") else {
            panic!("No verified branch yet");
        };
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn follows_main_branch_across_relocation_and_compaction() -> Result<()> {
        let data = br#"{"type":"mode","sessionId":"one"}
{"type":"user","uuid":"a","parentUuid":null,"cwd":"/old","sessionId":"one","message":{"role":"user","content":"first"}}
{"type":"assistant","uuid":"b","parentUuid":"a","cwd":"/old","sessionId":"one","message":{"role":"assistant","content":[{"type":"text","text":"abandoned"}]}}
{"type":"system","subtype":"compact_boundary","uuid":"c","parentUuid":null,"logicalParentUuid":"a","cwd":"/repo","sessionId":"one"}
{"type":"attachment","uuid":"d","parentUuid":"c","cwd":"/repo","sessionId":"one"}
{"type":"assistant","uuid":"e","parentUuid":"d","cwd":"/repo","sessionId":"one","message":{"role":"assistant","content":[{"type":"thinking","thinking":"secret"},{"type":"tool_use","name":"Read","input":{"secret":true}}]}}
{"type":"user","uuid":"f","parentUuid":"e","cwd":"/repo","sessionId":"one","message":{"role":"user","content":[{"type":"tool_result","is_error":true,"content":"secret"}]}}
{"type":"assistant","uuid":"g","parentUuid":"f","cwd":"/repo","sessionId":"one","message":{"role":"assistant","content":[{"type":"text","text":"answer"}]}}
{"type":"user","uuid":"h","parentUuid":"g","cwd":"/repo","sessionId":"one","isMeta":true,"message":{"role":"user","content":"private"}}
{"type":"user","uuid":"i","parentUuid":"b","cwd":"/old","sessionId":"one","isSidechain":true,"message":{"role":"user","content":"different chat"}}
{"type":"last-prompt","sessionId":"one"}
"#;
        let open = |id, cwd| History::sample(Agent::Claude, data, id, cwd);
        let mut history = open("one", "/repo")?;
        assert_eq!(history.len, 4);
        assert_eq!(history.message(0)?.text, "first");
        assert_eq!(history.message(1)?.text, "Read · requested");
        assert_eq!(history.message(2)?.text, "result · error");
        assert_eq!(history.message(3)?.text, "answer");
        assert!(open("two", "/repo").is_err());
        assert!(open("one", "/old").is_err());
        Ok(())
    }
}
