use std::{env, fs, path::PathBuf};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

use super::{Entry, message_text};
use crate::Message;

pub(super) fn locate(id: &str) -> Result<PathBuf> {
    let home = env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".codex")))
        .context("Cannot locate the Codex home directory")?;
    let mut dirs = vec![home.join("sessions")];
    for width in [4, 2, 2] {
        let mut next = Vec::new();
        for dir in dirs {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let bytes = name.as_encoded_bytes();
                if bytes.len() == width
                    && bytes.iter().all(u8::is_ascii_digit)
                    && entry.file_type()?.is_dir()
                {
                    next.push(entry.path());
                }
            }
        }
        dirs = next;
    }
    super::unique_file(dirs, &format!("-{id}.jsonl"))
}

pub(super) fn validate(header: &Value, id: &str, cwd: &str) -> Result<()> {
    let meta = &header["payload"];
    ensure!(
        header["type"] == "session_meta" && meta["id"] == id && meta["cwd"] == cwd,
        "Codex session ID or directory does not match"
    );
    ensure!(
        meta["history_mode"] == "paginated",
        "Only paginated Codex rollouts are supported"
    );
    Ok(())
}

pub(super) fn entry(raw: &Value, previous: Option<&str>) -> Result<Option<Entry>> {
    // Response items duplicate completed turns and include injected instructions.
    if raw["type"] != "event_msg" {
        return Ok(None);
    }
    let payload = &raw["payload"];
    let message = match payload["type"].as_str() {
        Some("item_completed") => completed_item(&payload["item"]),
        Some("task_complete") if !payload["error"].is_null() => {
            let text = if payload["error"]["codex_error_info"] == "unauthorized" {
                "Codex authentication failed. Run `codex login` in a separate terminal with the same Codex profile."
            } else {
                "Codex could not complete this turn. Check the provider and model in Codex."
            };
            Some(Message {
                author: "Codex error",
                text: text.into(),
            })
        }
        _ => None,
    };
    let Some(message) = message else {
        return Ok(None);
    };
    let ordinal = raw["ordinal"]
        .as_u64()
        .context("Missing Codex rollout ordinal")?;
    Ok(Some(Entry {
        id: ordinal.to_string(),
        edit: false,
        parent: previous.map(str::to_owned),
        message: Some(message),
    }))
}

fn completed_item(item: &Value) -> Option<Message> {
    match item["type"].as_str() {
        Some("UserMessage") => message_text("You", &item["content"], "text"),
        Some("AgentMessage") => message_text("Codex", &item["content"], "Text"),
        Some("FileChange") => {
            let status = match item["status"].as_str() {
                Some("completed") => "ok",
                Some("failed") => "error",
                Some("declined") => "declined",
                _ => "unknown",
            };
            Some(Message {
                author: "Tool",
                text: format!("edit · {status}"),
            })
        }
        Some("CommandExecution") => {
            let status = match item["status"].as_str() {
                Some("completed") => "completed",
                Some("failed") => "failed",
                _ => "unknown",
            };
            Some(Message {
                author: "Tool",
                text: format!("command · {status}"),
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::{Agent, history::History};
    use anyhow::Result;

    #[test]
    fn failed_turns_show_safe_guidance_without_error_payloads() -> Result<()> {
        let data = br#"{"type":"session_meta","ordinal":0,"payload":{"id":"one","cwd":"/repo","history_mode":"paginated"}}
{"type":"event_msg","ordinal":1,"payload":{"type":"task_complete","error":{"codex_error_info":"unauthorized","message":"secret refresh token"}}}
{"type":"event_msg","ordinal":2,"payload":{"type":"task_complete","error":{"message":"secret provider payload"}}}
{"type":"event_msg","ordinal":3,"payload":{"type":"task_complete","error":null}}
"#;
        let mut history = History::sample(Agent::Codex, data, "one", "/repo")?;
        assert_eq!(history.len, 2);
        let auth = history.message(0)?;
        let other = history.message(1)?;
        assert_eq!(auth.author, "Codex error");
        assert!(auth.text.contains("codex login"));
        assert!(!other.text.contains("codex login"));
        assert!(!auth.text.contains("secret") && !other.text.contains("secret"));
        Ok(())
    }

    #[test]
    fn only_completed_items_are_shown_once_and_in_order() -> Result<()> {
        let data = br#"{"type":"session_meta","ordinal":0,"payload":{"id":"one","cwd":"/repo","history_mode":"paginated"}}
{"type":"response_item","ordinal":1,"payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"context"}]}}
{"type":"event_msg","ordinal":2,"payload":{"type":"item_completed","item":{"type":"UserMessage","content":[{"type":"local_image","path":"private"},{"type":"text","text":"question"}]}}}
{"type":"event_msg","ordinal":3,"payload":{"type":"item_completed","item":{"type":"Reasoning","raw_content":"hidden"}}}
{"type":"event_msg","ordinal":4,"payload":{"type":"item_completed","item":{"type":"CommandExecution","status":"completed","command":"hidden","aggregated_output":"hidden"}}}
{"type":"event_msg","ordinal":5,"payload":{"type":"item_completed","item":{"type":"AgentMessage","content":[{"type":"Text","text":"answer"}]}}}
{"type":"response_item","ordinal":6,"payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}
"#;
        let open = |id, cwd| History::sample(Agent::Codex, data, id, cwd);
        let mut history = open("one", "/repo")?;
        assert_eq!(history.len, 3);
        assert_eq!(history.message(0)?.text, "question");
        assert_eq!(history.message(1)?.text, "command · completed");
        assert_eq!(history.message(2)?.text, "answer");
        assert!(open("other", "/repo").is_err());
        assert!(open("one", "/other").is_err());
        Ok(())
    }
}
