use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use super::{Status, profile};
use crate::{Agent, Session, is_conversation_id, storage};

// The first state takes priority when the strip only has room for one line.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Activity {
    Blocked,
    Unconfirmed,
    Disconnected,
    Pending,
    Working,
    Waiting,
    Failed,
    Cancelled,
    Complete,
}

pub struct Worker {
    pub agent: Agent,
    pub id: String,
    pub editing: bool,
    pub activity: Activity,
}

// Model and permission changes must not detach the panel from the conversation.
// This display match must never authorize delivery or a write.
fn matches(saved: &Status, live: &Session) -> bool {
    live.host_id.as_deref() == Some("local")
        && live.location.strip_prefix("worker:") == Some(&saved.worker)
        && live.agent.id() == saved.agent
        && live.managed_pid == Some(saved.pid)
        && live.conversation_id.as_ref() == Some(&saved.id)
        && live.cwd == saved.cwd
        && profile(live.agent) == saved.profile
}

pub fn load(parent: &Session, sessions: &[Session]) -> Result<Vec<Worker>> {
    if parent.managed_pid.is_none() {
        return Ok(Vec::new());
    }
    for_chat(&storage::state()?, parent, sessions)
}

pub(super) fn for_chat(
    db: &Connection,
    parent: &Session,
    sessions: &[Session],
) -> Result<Vec<Worker>> {
    use Activity::*;

    let mut workers = Vec::new();
    if !db.table_exists(None, "attempts")? {
        return Ok(workers);
    }
    let id = parent
        .location
        .strip_prefix("worker:")
        .context("Not a local worker")?;
    // Do not fetch findings or patches for a status refresh.
    let mut query = db.prepare(
        "SELECT parent, child, child_worker, editing, phase, outcome FROM attempts
         WHERE parent_worker = ? AND child IS NOT NULL ORDER BY rowid",
    )?;
    let mut rows = query.query([id])?;
    while let Some(row) = rows.next()? {
        let saved: Status = serde_json::from_str(row.get_ref(0)?.as_str()?)?;
        if !matches(&saved, parent) {
            continue;
        }
        let child: Status = serde_json::from_str(row.get_ref(1)?.as_str()?)?;
        ensure!(
            child.worker == row.get_ref(2)?.as_str()?
                && is_conversation_id(&child.worker)
                && is_conversation_id(&child.id),
            "Invalid child identity"
        );
        let agent = Agent::LOCAL
            .into_iter()
            .find(|a| a.id() == child.agent)
            .context("Unknown child")?;
        let activity = match row.get_ref(4)?.as_str()? {
            "running" => match sessions
                .iter()
                .find(|s| matches(&child, s))
                .map(|s| s.state.as_str())
            {
                Some("blocked") => Blocked,
                Some("working") => Working,
                Some("idle") => Waiting,
                Some("error") => Failed,
                _ => Disconnected,
            },
            "pending" => Pending,
            "sending" => Unconfirmed,
            "delivered" => match row.get_ref(5)?.as_str()? {
                "completed" => Complete,
                "failed" => Failed,
                "cancelled" => Cancelled,
                _ => anyhow::bail!("Unknown child outcome"),
            },
            _ => anyhow::bail!("Unknown child state"),
        };
        workers.push(Worker {
            agent,
            id: child.worker,
            editing: row.get(3)?,
            activity,
        });
    }
    workers.sort_by_key(|w| w.activity);
    Ok(workers)
}
