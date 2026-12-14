use std::{env, path::PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Entry, message_text};
use crate::{Message, plain};

pub(super) fn locate(id: &str, cwd: &str) -> Result<PathBuf> {
    let dir = if let Some(dir) = env::var_os("PI_CODING_AGENT_SESSION_DIR") {
        PathBuf::from(dir)
    } else {
        let root = env::var_os("PI_CODING_AGENT_DIR")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|p| p.join(".pi/agent")))
            .context("Cannot locate Pi's agent directory")?;
        let project = cwd.trim_start_matches('/').replace('/', "-");
        root.join("sessions").join(format!("--{project}--"))
    };

    super::unique_file([dir], &format!("_{id}.jsonl"))
}

pub(super) fn entry(raw: &Value) -> Result<Entry> {
    let id = raw["id"].as_str().context("Missing Pi entry ID")?;
    Ok(Entry {
        id: id.to_owned(),
        edit: false,
        parent: raw["parentId"].as_str().map(str::to_owned),
        message: if raw["type"] == "message" {
            render(&raw["message"])
        } else {
            None
        },
    })
}

fn render(message: &Value) -> Option<Message> {
    let author = match message["role"].as_str()? {
        "user" => "You",
        "assistant" => "Pi",
        "toolResult" => {
            let name = plain(message["toolName"].as_str().unwrap_or("tool"));
            let status = if message["isError"] == true {
                "error"
            } else {
                "ok"
            };
            let mut text = format!("{name} · {status}");
            if let Some(ms) = message["durationMs"].as_u64() {
                text.push_str(&format!(" · {ms} ms"));
            }
            return Some(Message {
                author: "Tool",
                text,
            });
        }
        _ => return None,
    };
    let mut reply = message_text(author, &message["content"], "text");
    // Pi stores the expanded skill instructions inside the user message.
    if author == "You"
        && let Some(prompt) = &mut reply
        && let Some(expanded) = prompt.text.strip_prefix("<skill name=\"")
        && let Some((name, body)) = expanded.split_once("\" location=\"")
        && let Some((_, request)) = body.split_once("\n</skill>")
    {
        prompt.text = format!("${name} {}", request.trim_start())
            .trim_end()
            .to_owned();
    }
    if message["role"] != "assistant" || message["stopReason"] != "error" {
        return reply;
    }

    // Provider errors can contain credentials and request bodies. Only display fixed guidance.
    let error = message["errorMessage"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let reason = if message["provider"] == "anthropic" && error.contains("refresh token expired") {
        "Anthropic login expired. Run `pi auth login anthropic` in a separate terminal, then retry."
    } else if error.contains("oauth refresh failed") || error.contains("invalid_grant") {
        "Pi could not refresh its credentials. Sign in to the provider again before retrying."
    } else {
        "Pi could not complete this turn. Check the provider and model in Pi."
    };
    Some(Message {
        author: "Pi error",
        text: match reply {
            Some(partial) => format!("{}\n\n{reason}", partial.text),
            None => reason.to_owned(),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{Agent, history::History};
    use rusqlite::Connection;
    use std::{
        fs,
        io::{Seek, Write},
    };

    fn parse(data: &[u8], id: &str, cwd: &str) -> Result<Vec<Message>> {
        let mut history = History::sample(Agent::Pi, data, id, cwd)?;
        (0..history.len).map(|pos| history.message(pos)).collect()
    }

    #[test]
    fn reopens_at_the_last_complete_record_and_reindexes_a_replaced_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = dir.path().join("pi.jsonl");
        let index = dir.path().join("cache.sqlite3");
        let open = || {
            History::open(
                Connection::open(&index)?,
                fs::File::open(&source)?,
                Agent::Pi,
                "one",
                "/repo",
            )
        };
        let header = r#"{"type":"session","id":"one","cwd":"/repo"}"#;
        let first = r#"{"type":"message","id":"a","parentId":null,"message":{"role":"user","content":"first"}}"#;
        let second = r#"{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":"second"}}"#;
        fs::write(&source, format!("{header}\n{first}\n{}", &second[..15]))?;
        assert_eq!(open()?.len, 1);
        let db = Connection::open(&index)?;
        db.execute_batch("CREATE TRIGGER forbid_rebuild BEFORE DELETE ON entries BEGIN SELECT RAISE(ABORT, 'unexpected rebuild'); END;")?;
        let mut file = fs::OpenOptions::new().append(true).open(&source)?;
        write!(file, "{}", &second[15..])?;
        let mut original = open()?;
        assert_eq!(original.message(1)?.text, "second");
        writeln!(file)?;
        writeln!(
            file,
            r#"{{"type":"message","id":"c","parentId":"a","message":{{"role":"assistant","content":"new branch"}}}}"#
        )?;
        let mut history = open()?;
        assert_eq!(history.len, 2);
        assert_eq!(history.position("b")?, None);
        assert_eq!(history.entry_id(1)?, "c");
        assert_eq!(history.message(1)?.text, "new branch");
        assert_eq!(original.message(1)?.text, "second");
        db.execute_batch("DROP TRIGGER forbid_rebuild")?;
        let replacement = dir.path().join("replacement");
        fs::write(&replacement, format!("{header}\n{first}\n"))?;
        fs::rename(replacement, &source)?;
        assert_eq!(open()?.len, 1);
        Ok(())
    }

    #[test]
    fn large_history_with_hidden_payloads_keeps_the_first_and_last_messages() {
        let mut file = tempfile::tempfile().unwrap();
        writeln!(file, r#"{{"type":"session","id":"one","cwd":"/repo"}}"#).unwrap();
        writeln!(file, r#"{{"type":"message","id":"0","parentId":null,"message":{{"role":"user","content":"first"}}}}"#).unwrap();
        let payload = "x".repeat(128 * 1024);
        for i in 1..=257 {
            writeln!(
                file,
                r#"{{"type":"custom","id":"{i}","parentId":"{}","data":"{payload}"}}"#,
                i - 1
            )
            .unwrap();
        }
        writeln!(file, r#"{{"type":"message","id":"258","parentId":"257","message":{{"role":"assistant","content":"last"}}}}"#).unwrap();
        file.rewind().unwrap();
        let mut history = History::open(
            Connection::open_in_memory().unwrap(),
            file,
            Agent::Pi,
            "one",
            "/repo",
        )
        .unwrap();
        assert_eq!(history.len, 2);
        assert_eq!(history.message(1).unwrap().text, "last");
        assert_eq!(history.message(0).unwrap().text, "first");
    }

    #[test]
    fn only_last_saved_branch_is_shown_and_partial_record_waits() {
        let data = br#"{"type":"session","id":"one","cwd":"/repo"}
{"type":"message","id":"a","parentId":null,"message":{"role":"user","content":[{"type":"text","text":"hello\u001b[2J"}]}}
{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","content":[{"type":"text","text":"abandoned"}]}}
{"type":"model_change","id":"c","parentId":"a"}
{"type":"message","id":"d","parentId":"c","message":{"role":"assistant","content":[{"type":"thinking","thinking":"private"},{"type":"text","text":"answer"}]}}
{"type":"message","id":"e","parentId":"d","message":{"role":"toolResult","toolName":"read","content":[{"type":"text","text":"secret"}]}}
{"type":"message","id":"f""#;
        let messages = parse(data, "one", "/repo").unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].text, "hello [2J");
        assert_eq!(messages[1].text, "answer");
        assert_eq!(messages[2].text, "read · ok");
    }

    #[test]
    fn expanded_skill_body_is_not_a_user_message() {
        let user = serde_json::json!({"role":"user","content":[{"type":"text",
            "text":"<skill name=\"check\" location=\"/private/SKILL.md\">\nprivate instructions\n</skill>\n\ninspect @src/main.rs"
        }]});
        assert_eq!(render(&user).unwrap().text, "$check inspect @src/main.rs");
    }

    #[test]
    fn tool_summaries_expose_counts_and_time_but_no_patch_or_output() {
        let mut result = serde_json::json!({
            "role": "toolResult", "toolName": "edit", "isError": false, "durationMs": 4,
            "content": [{"type":"text","text":"private output"}],
            "details": {
                "patch": "--- private\n+++ private\n@@ -1,2 +1,2 @@\n context\n--- old\n+++ new\n@@ -9 +9,2 @@\n-old\n+new\n+extra\n"
            }
        });
        let summary = |m: &Value| {
            let raw = serde_json::json!({"type":"message","id":"a","message":m});
            let source = super::super::Source {
                agent: Agent::Pi,
                id: "one".into(),
                cwd: "/repo".into(),
            };
            source
                .entry(&raw, None)
                .unwrap()
                .unwrap()
                .message
                .unwrap()
                .text
        };
        assert_eq!(summary(&result), "edit · ok · +3 -2 · 4 ms");
        result["isError"] = true.into();
        assert_eq!(summary(&result), "edit · error · 4 ms");
        result["isError"] = false.into();
        result["toolName"] = "read".into();
        assert_eq!(summary(&result), "read · ok · 4 ms");
        result["toolName"] = "edit".into();
        result["details"]["patch"] = "+not a patch".into();
        assert_eq!(summary(&result), "edit · ok · 4 ms");
    }

    #[test]
    fn failed_turns_show_a_safe_diagnosis_without_provider_payloads() -> Result<()> {
        let data = br#"{"type":"session","id":"one","cwd":"/repo"}
{"type":"message","id":"a","message":{"role":"assistant","provider":"anthropic","stopReason":"error","content":[],"errorMessage":"OAuth refresh failed for anthropic: invalid_grant Refresh token expired. secret-token"}}
{"type":"message","id":"b","parentId":"a","message":{"role":"assistant","stopReason":"error","content":[{"type":"text","text":"Partial answer"}],"errorMessage":"unexpected secret-token"}}
"#;
        let messages = parse(data, "one", "/repo")?;
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].author, "Pi error");
        assert!(messages[0].text.contains("pi auth login anthropic"));
        assert!(messages[1].text.contains("Partial answer"));
        assert!(messages.iter().all(|m| !m.text.contains("secret-token")));
        Ok(())
    }

    #[test]
    fn rejects_wrong_session_or_project_and_incomplete_parent_chains() {
        let data = b"{\"type\":\"session\",\"id\":\"one\",\"cwd\":\"/repo\"}\n";
        assert!(parse(data, "two", "/repo").is_err());
        assert!(parse(data, "one", "/other").is_err());
        let broken = [
            data.as_slice(),
            b"{\"type\":\"message\",\"id\":\"b\",\"parentId\":\"a\"}\n",
        ]
        .concat();
        assert!(parse(&broken, "one", "/repo").is_err());
    }
}
