use std::{env, os::unix::net::UnixStream};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Access, identity, tools::Scope};
use crate::{
    Session,
    managed::{Action, Status, live::Broadcast, local, receive, send},
    storage,
};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Assignment {
    pub request_id: String,
    pub agent: String,
    pub access: Access,
    pub files: Vec<String>,
    pub task: String,
}

// A helper can request a launch, but only the local Maestro client can supply
// manual consent. Never accept an origin or consent flag in MCP arguments.
pub(in crate::managed) fn client(stream: &UnixStream) -> Result<()> {
    let pid = local::peer_pid(stream)?;
    #[cfg(target_os = "linux")]
    let path = std::fs::read_link(format!("/proc/{pid}/exe"))?;
    #[cfg(target_os = "macos")]
    let path = {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, path::PathBuf};
        let mut bytes = [0u8; 4096];
        // SAFETY: proc_pidpath writes at most the supplied buffer size.
        let len = unsafe {
            nix::libc::proc_pidpath(pid as i32, bytes.as_mut_ptr().cast(), bytes.len() as u32)
        };
        ensure!(len > 0, "Unknown client");
        PathBuf::from(OsStr::from_bytes(&bytes[..len as usize]))
    };
    ensure!(path == env::current_exe()?, "Not a Maestro client");
    Ok(())
}

pub(in crate::managed) fn options(
    stream: &mut UnixStream,
    status: &Status,
    live: &Broadcast,
    retry: Option<String>,
) -> Result<()> {
    client(stream)?;
    let Some(scope) = Scope::load() else {
        return send(stream, &Value::Null);
    };
    let previous = if let Some(worker) = retry {
        let eligible: bool = storage::state()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE parent = ? AND child_worker = ?
             AND phase = 'delivered' AND outcome IN ('failed','cancelled','incomplete'))",
            [identity(status)?, worker.clone()],
            |r| r.get(0),
        )?;
        ensure!(eligible, "Task not eligible for retry");
        Some(live.assignment(&worker).context("No task details")?)
    } else {
        None
    };
    send(stream, &(scope, previous))
}

pub(crate) fn task_options(
    parent: &Session,
    retry: Option<String>,
) -> Result<(Scope, Option<Assignment>)> {
    let mut stream = local::verified_channel(parent)?;
    send(stream.get_mut(), &Action::TaskOptions(retry))?;
    receive::<Option<_>>(&mut stream)?.context("Enable /delegation in a new chat first.")
}

pub(crate) fn spawn(parent: &Session, mut assignment: Assignment) -> Result<String> {
    let (fresh, mut stream) = local::verified(parent)?;
    ensure!(
        fresh.model == parent.model && fresh.permissions == parent.permissions,
        "Parent settings changed. Nothing sent."
    );
    assignment.request_id = Uuid::new_v4().to_string();
    stream
        .get_mut()
        .set_read_timeout(Some(crate::managed::parent::TASK_TIMEOUT))?;
    send(stream.get_mut(), &Action::Spawn(assignment))?;
    let reply: Value = receive(&mut stream)?;
    Ok(match reply["status"].as_str() {
        Some("submitted") => " Task submitted. Ask the parent to collect it when ready.",
        Some("declined") => " Trust declined. No prompt sent.",
        Some("rejected" | "cancelled") => " Task not accepted. Check Workers.",
        _ => " Launch unconfirmed. Check Workers before starting another task.",
    }
    .into())
}

// Manual tasks have no preceding delegate call in the parent's transcript.
// Discover request IDs without reading findings or claiming delivery.
pub(in crate::managed) fn outstanding(status: &Status) -> Result<Vec<Value>> {
    let db = storage::state()?;
    if !db.table_exists(None, "attempts")? {
        return Ok(Vec::new());
    }
    let mut query = db.prepare(
        "SELECT task, phase, child FROM attempts WHERE parent = ?
         AND phase IN ('running','pending') ORDER BY rowid",
    )?;
    let mut rows = query.query([identity(status)?])?;
    let mut tasks = Vec::new();
    while let Some(row) = rows.next()? {
        let child = row.get::<_, Option<String>>(2)?;
        let child: Option<Status> = child.as_deref().map(serde_json::from_str).transpose()?;
        tasks.push(
            json!({"request_id":row.get::<_,String>(0)?,"status":row.get::<_,String>(1)?,
            "agent":child.map(|s| s.agent)}),
        );
    }
    Ok(tasks)
}
