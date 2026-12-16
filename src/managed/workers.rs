use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use super::Status;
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
    Incomplete,
    Cancelled,
    Complete,
}

pub struct Worker {
    pub agent: Agent,
    pub id: String,
    pub editing: bool,
    pub activity: Activity,
}

pub fn load(parent: &Session, sessions: &[Session]) -> Result<Vec<Worker>> {
    if parent.managed_pid.is_none() {
        return Ok(Vec::new());
    }
    for_chat(&storage::state()?, parent, sessions)
}

pub fn target(parent: &Session, worker: &str) -> Result<Session> {
    let (owner, child): (String, String) = storage::state()?.query_row(
        "SELECT parent, child FROM attempts WHERE child_worker = ?",
        [worker],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let owner: Status = serde_json::from_str(&owner)?;
    let child: Status = serde_json::from_str(&child)?;
    ensure!(
        owner.same_target(parent) && child.worker == worker && is_conversation_id(worker),
        "Task changed"
    );
    let agent = Agent::LOCAL
        .into_iter()
        .find(|a| a.id() == child.agent)
        .context("Unknown child")?;
    ensure!(
        child.profile == super::profile(agent) && is_conversation_id(&child.id),
        "Child profile changed"
    );
    Ok(super::local::session(agent, child))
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
        if !saved.same_target(parent) {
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
                .find(|s| child.same_target(s))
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
            "unconfirmed" | "orphaned" => Disconnected,
            "delivered" => match row.get_ref(5)?.as_str()? {
                "completed" => Complete,
                "incomplete" => Incomplete,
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
