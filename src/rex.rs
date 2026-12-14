use std::{collections::BTreeMap, io, process::Command};

use serde::Deserialize;

use crate::{Agent, Session, Snapshot, plain};

fn query(host: Option<&str>, args: &[&str]) -> io::Result<String> {
    let mut command = Command::new("rex");
    command
        .env_remove("REX_SESSION")
        .env_remove("REX_BLOCK")
        .args(["--autostart=false", "--timeout", "8s", "--color", "never"]);
    if let Some(host) = host {
        command.args(["-S", host]);
    }
    let output = command
        .args(args)
        .output()
        .map_err(|e| io::Error::other(format!("cannot run rex: {e}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "rex: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout).map_err(io::Error::other)
}

pub fn hosts() -> io::Result<()> {
    #[derive(Deserialize)]
    struct Hosts {
        hosts: Vec<Entry>,
        warnings: Vec<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct Entry {
        host: Host,
    }
    #[derive(Deserialize)]
    struct Host {
        label: String,
    }

    let result: Hosts = serde_json::from_str(&query(None, &["hosts", "--json"])?)?;
    for entry in result.hosts {
        println!("{}", plain(&entry.host.label));
    }
    if !result.warnings.is_empty() {
        eprintln!("Rex reported host warnings. Run rex hosts for details.");
    }
    Ok(())
}

pub fn discover(host: Option<&str>) -> io::Result<Snapshot> {
    let report = query(host, &["do", "--json", "-e", include_str!("discover.lua")])?;
    parse_snapshot(&report)
}

#[derive(Deserialize)]
struct Report {
    blocks: BTreeMap<String, Block>,
    skipped: usize,
}

#[derive(Deserialize)]
struct Block {
    session: String,
    name: String,
    cwd: Option<String>,
    app: Option<String>,
    program: Option<String>,
    state: Option<String>,
    host_id: Option<String>,
    conversation_id: Option<String>,
}

fn agent(name: &str) -> Option<Agent> {
    match name {
        "pi" => Some(Agent::Pi),
        "claude" | "claude-code" | ".claude-wrapped" => Some(Agent::Claude),
        "codex" => Some(Agent::Codex),
        "agy" | "antigravity" => Some(Agent::Antigravity),
        _ => None,
    }
}

fn parse_snapshot(json: &str) -> io::Result<Snapshot> {
    let Report {
        blocks,
        mut skipped,
    } = serde_json::from_str(json)?;
    let mut sessions = Vec::new();
    for (block, b) in blocks {
        let mut candidates = [
            Some(b.name.as_str()),
            b.app.as_deref(),
            b.program.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter_map(agent);
        let Some(agent) = candidates.next() else {
            continue;
        };
        if candidates.any(|other| other != agent) {
            skipped += 1;
            continue;
        }
        sessions.push(Session {
            agent,
            managed_pid: None,
            model: None,
            permissions: None,
            location: plain(&block),
            group: plain(&b.session),
            state: plain(b.state.as_deref().unwrap_or("unknown")),
            cwd: plain(b.cwd.as_deref().unwrap_or("-")),
            host_id: b.host_id,
            conversation_id: b.conversation_id.filter(|id| {
                b.program.as_deref().and_then(self::agent) == Some(agent)
                    && crate::is_conversation_id(id)
            }),
        });
    }
    Ok(Snapshot { sessions, skipped })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn discovery_keeps_distinct_blocks_and_ignores_shell_titles() {
        let data = json!({
            "blocks": {
                "block:1": {"session":"dev", "cwd":"/repo", "name":"pi", "state":"working"},
                "block:2": {"session":"dev", "cwd":"/repo", "name":"node", "app":"claude-code", "state":"blocked"},
                "block:3": {"session":"pi", "cwd":"/repo", "name":"zsh"},
                "block:4": {"session":"dev", "cwd":"/repo", "name":"agy"},
                "block:5": {"session":"dev", "cwd":"/repo", "name":"codex"}
            },
            "skipped": 0
        });
        let result = parse_snapshot(&data.to_string()).unwrap();
        let agents: Vec<_> = result.sessions.iter().map(|s| s.agent).collect();
        assert_eq!(
            agents,
            [Agent::Pi, Agent::Claude, Agent::Antigravity, Agent::Codex]
        );
        assert_eq!(result.sessions[1].state, "blocked");
        assert_eq!(result.sessions[1].location, "block:2");
    }

    #[test]
    fn annotations_follow_verified_conversations_not_reused_blocks() {
        let session = |host: &str, block: &str, program: Option<&str>, id: &str| {
            let data = json!({
                "blocks": {(block): {"session":"dev", "name":"node", "app":"claude-code",
                    "host_id":host, "program":program, "conversation_id":id}},
                "skipped":0
            });
            parse_snapshot(&data.to_string())
                .unwrap()
                .sessions
                .remove(0)
                .key()
        };
        let id = "11111111-2222-3333-4444-555555555555";
        let other = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let original = session("host-a", "one", Some("claude"), id);
        assert!(original.is_some());
        assert_eq!(original, session("host-a", "two", Some("claude"), id));
        assert_ne!(original, session("host-b", "one", Some("claude"), id));
        assert_ne!(original, session("host-a", "one", Some("claude"), other));
        assert_eq!(session("host-a", "one", None, id), None);
        assert_eq!(session("host-a", "one", Some("claude"), "latest"), None);
    }

    #[test]
    fn conflicting_agent_metadata_is_not_a_conversation_link() {
        let data = json!({
            "blocks": {
                "block:x": {"session":"dev", "name":"codex", "program":"pi", "conversation_id":"11111111-2222-3333-4444-555555555555"}
            },
            "skipped": 0
        });
        let result = parse_snapshot(&data.to_string()).unwrap();
        assert!(result.sessions.is_empty());
        assert_eq!(result.skipped, 1);
    }
}
