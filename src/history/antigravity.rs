use std::{env, path::PathBuf};

use anyhow::{Context, Result, ensure};
use percent_encoding::percent_decode_str;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use super::{Entry, worker::Record};

fn project_matches(workspaces: &str, cwd: &str) -> Result<bool> {
    let uris: Vec<String> = serde_json::from_str(workspaces)?;
    let [uri] = uris.as_slice() else {
        return Ok(false);
    };
    let Some(path) = uri.strip_prefix("file://") else {
        return Ok(false);
    };
    Ok(path.starts_with('/')
        && !path.contains(['?', '#'])
        && percent_decode_str(path).decode_utf8()? == cwd)
}

pub(super) fn locate(id: &str, cwd: &str) -> Result<PathBuf> {
    ensure!(
        crate::is_conversation_id(id),
        "Invalid Antigravity conversation ID"
    );
    let root = env::home_dir()
        .context("Missing home directory")?
        .join(".gemini/antigravity-cli")
        .canonicalize()?;
    // The JSONL records have no header. Check the native workspace binding before opening them.
    let db = Connection::open_with_flags(
        root.join("conversation_summaries.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("Cannot open Antigravity conversation summaries")?;
    let workspaces: String = db
        .query_row(
            "SELECT workspace_uris FROM conversation_summaries
         WHERE conversation_id=? AND parent_conversation_id='' AND nesting_depth=0",
            [id],
            |row| row.get(0),
        )
        .context("No matching top-level Antigravity conversation")?;
    ensure!(
        project_matches(&workspaces, cwd)?,
        "Antigravity conversation does not match this project"
    );
    let path = root
        .join("brain")
        .join(id)
        .join(".system_generated/logs/transcript.jsonl");
    ensure!(
        path.canonicalize()
            .context("No saved Antigravity transcript")?
            == path
            && path.is_file(),
        "Unverified Antigravity transcript path"
    );
    Ok(path)
}

fn user(content: &str) -> Option<String> {
    // Only the request is user-authored. The rest can contain file data and project instructions.
    let (text, metadata) = content
        .strip_prefix("<USER_REQUEST>\n")?
        .split_once("\n</USER_REQUEST>")?;
    if let Some(command) = text.strip_prefix('/')
        && let Some(name) = command.split_whitespace().next()
        && metadata.contains(&format!("\n/{name} is a [Slash Command]:\n<SKILL>"))
    {
        return Some(format!("${command}"));
    }
    Some(text.into())
}

pub(super) fn entry(raw: &Value, previous: Option<&str>) -> Result<Option<Entry>> {
    if raw["status"] != "DONE" {
        return Ok(None);
    }
    let record = match (raw["source"].as_str(), raw["type"].as_str()) {
        (Some("USER_EXPLICIT"), Some("USER_INPUT")) => {
            let Some(text) = raw["content"].as_str().and_then(user) else {
                return Ok(None);
            };
            Record::User(text)
        }
        (Some("MODEL"), Some("PLANNER_RESPONSE")) => {
            let Some(text) = raw["content"].as_str().filter(|s| !s.trim().is_empty()) else {
                return Ok(None);
            };
            Record::Reply(text.into())
        }
        (Some("MODEL"), Some("GENERIC")) if raw["exit_code"].is_i64() => Record::Tool {
            name: "command".into(),
            success: raw["exit_code"] == 0,
            changes: vec![],
        },
        (Some("SYSTEM"), Some("ERROR_MESSAGE")) => Record::Error,
        _ => return Ok(None),
    };
    Ok(Some(Entry {
        id: raw["step_index"]
            .as_u64()
            .context("Missing Antigravity step index")?
            .to_string(),
        parent: previous.map(str::to_owned),
        message: Some(record.message()),
        edit: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Agent, history::History};

    #[test]
    fn only_a_single_local_project_is_accepted() -> Result<()> {
        let cwd = "/repo é";
        assert!(project_matches(r#"["file:///repo%20%C3%A9"]"#, cwd)?);
        for other in [
            r#"["file:///repo%20%C3%A9/other"]"#,
            r#"["file://host/repo%20%C3%A9"]"#,
            r#"["file:///repo%20%C3%A9","file:///other"]"#,
        ] {
            assert!(!project_matches(other, cwd)?);
        }
        Ok(())
    }

    #[test]
    fn saved_history_excludes_native_context_private_steps_and_tool_payloads() -> Result<()> {
        let lines=br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\n/shine check @file\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n/shine is a [Slash Command]:\n<SKILL>secret</SKILL>"}
{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"public","tool_calls":[{"args":"secret"}],"thinking":"secret"}
{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","content":"secret","exit_code":0}
{"step_index":3,"source":"MODEL","type":"THOUGHT","status":"DONE","content":"secret"}
{"step_index":4,"source":"SYSTEM","type":"ERROR_MESSAGE","status":"DONE","error":"secret"}
{"step_index":5,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"secret"}
{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"RUNNING","content":"secret"}
"#;
        let mut history = History::sample(Agent::Antigravity, lines, "one", "/work")?;
        assert_eq!(history.len, 4);
        assert_eq!(history.message(0)?.text, "$shine check @file");
        assert_eq!(history.message(1)?.text, "public");
        assert_eq!(history.message(2)?.text, "command · ok");
        assert_eq!(history.message(3)?.author, "Antigravity error");
        assert!(!history.message(3)?.text.contains("secret"));
        Ok(())
    }
}
