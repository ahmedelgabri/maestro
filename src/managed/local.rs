use std::{
    env, fs, io,
    io::BufReader,
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use nix::{
    sys::socket::{getsockopt, sockopt},
    unistd::Uid,
};

use super::{Action, Delegation, Model, Permission, Status, TIMEOUT, receive, send};
use crate::{Agent, Session, Snapshot, is_conversation_id, project, storage};

pub(super) fn socket(agent: Agent, id: &str) -> Result<PathBuf> {
    ensure!(is_conversation_id(id), "Invalid worker ID");
    let dir = storage::state_dir()?;
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == Uid::effective().as_raw() && meta.mode() & 0o077 == 0,
        "Maestro state directory must be private (0700)"
    );
    Ok(dir.join(format!("{}-{id}.sock", agent.id())))
}

pub(super) fn peer_pid(stream: &UnixStream) -> Result<u32> {
    #[cfg(target_os = "macos")]
    let (uid, pid) = (
        getsockopt(stream, sockopt::LocalPeerCred)?.uid(),
        getsockopt(stream, sockopt::LocalPeerPid)?,
    );
    #[cfg(target_os = "linux")]
    let (uid, pid) = {
        let cred = getsockopt(stream, sockopt::PeerCredentials)?;
        (cred.uid(), cred.pid())
    };
    ensure!(
        uid == Uid::effective().as_raw() && pid > 0,
        "Unverified worker"
    );
    Ok(pid as u32)
}

fn connect(agent: Agent, id: &str) -> Result<(Session, BufReader<UnixStream>)> {
    channel(agent, id, socket(agent, id)?, TIMEOUT)
}

pub(super) fn report(
    agent: Agent,
    id: &str,
    path: PathBuf,
    timeout: Duration,
) -> Result<(Status, BufReader<UnixStream>)> {
    let stream = UnixStream::connect(path)?;
    let pid = peer_pid(&stream)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut stream = BufReader::new(stream);
    let status: Status = receive(&mut stream)?;
    ensure!(
        status.pid == pid
            && status.worker == id
            && status.agent == agent.id()
            && is_conversation_id(&status.id)
            && status.profile == super::profile(agent),
        "Worker or profile changed"
    );
    let path = Path::new(&status.cwd);
    ensure!(
        path.is_absolute() && !status.cwd.chars().any(char::is_control),
        "Invalid project"
    );
    Ok((status, stream))
}

fn channel(
    agent: Agent,
    id: &str,
    path: PathBuf,
    timeout: Duration,
) -> Result<(Session, BufReader<UnixStream>)> {
    let (status, stream) = report(agent, id, path, timeout)?;
    Ok((session(agent, status), stream))
}

pub(super) fn session(agent: Agent, status: Status) -> Session {
    let id = &status.worker;
    let path = Path::new(&status.cwd);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("root");
    Session {
        location: format!("worker:{id}"),
        managed_pid: Some(status.pid),
        model: status.model,
        permissions: status.permissions,
        agent,
        group: format!("{name} · {}", &id[..8]),
        cwd: status.cwd,
        state: status.state,
        host_id: Some("local".into()),
        conversation_id: Some(status.id),
    }
}

pub(super) fn verified_channel(target: &Session) -> Result<BufReader<UnixStream>> {
    Ok(verified(target)?.1)
}

pub(super) fn verified(target: &Session) -> Result<(Session, BufReader<UnixStream>)> {
    ensure!(target.managed_pid.is_some(), "Read-only session");
    let id = target
        .location
        .strip_prefix("worker:")
        .context("Unverified worker")?;
    let (current, stream) = connect(target.agent, id)?;
    ensure!(current.same_target(target), "Agent target changed");
    Ok((current, stream))
}

fn stop_channel(agent: Agent, id: &str) -> Result<(Session, BufReader<UnixStream>)> {
    channel(
        agent,
        id,
        socket(agent, id)?.with_extension("stop"),
        TIMEOUT,
    )
}

pub fn stop_target(location: &str) -> Result<Session> {
    let id = location
        .strip_prefix("worker:")
        .filter(|id| is_conversation_id(id))
        .context("Use the full worker:<uuid> from ma ls")?;
    let mut found = None;
    for agent in Agent::LOCAL {
        if socket(agent, id)?.with_extension("stop").try_exists()? {
            ensure!(found.is_none(), "Ambiguous worker ID");
            found = Some(
                stop_channel(agent, id)
                    .context("Cannot verify worker or profile")?
                    .0,
            );
        }
    }
    found.context("Worker not found. Check ma ls")
}

pub fn stop(target: &Session) -> Result<()> {
    let id = target
        .location
        .strip_prefix("worker:")
        .context("Not a local worker")?;
    let (current, mut channel) =
        stop_channel(target.agent, id).context("Cannot verify worker. Check ma ls")?;
    ensure!(current.same_target(target), "Worker changed. Select again.");
    send(channel.get_mut(), &"stop")?;
    let stopped: bool = receive(&mut channel).context("Shutdown unconfirmed. Check ma ls")?;
    ensure!(stopped, "Worker could not stop its agent");
    Ok(())
}

// The supervisor calls its own normal RPC listener so every agent uses its native interrupt.
pub(super) fn close_agent(agent: Agent, worker: &str, conversation: &str) -> Result<()> {
    let (session, mut stream) = connect(agent, worker)?;
    ensure!(
        session.managed_pid == Some(std::process::id())
            && session.conversation_id.as_deref() == Some(conversation),
        "Worker changed"
    );
    if matches!(session.state.as_str(), "working" | "blocked") {
        send(stream.get_mut(), &Action::Abort)?;
        let _: bool = receive(&mut stream)?;
        drop(stream);
        stream = verified_channel(&session)?;
    }
    send(stream.get_mut(), &Action::End(Vec::new()))?;
    Ok(())
}

pub fn discover() -> io::Result<Snapshot> {
    let mut snapshot = Snapshot::default();
    for entry in fs::read_dir(storage::state_dir().map_err(io::Error::other)?)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((kind, id)) = name
            .to_str()
            .and_then(|s| s.strip_suffix(".sock"))
            .and_then(|s| s.split_once('-'))
            .filter(|(_, id)| is_conversation_id(id))
        else {
            continue;
        };
        if !entry.file_type()?.is_socket() {
            continue;
        }
        let Some(agent) = Agent::LOCAL.into_iter().find(|a| a.id() == kind) else {
            continue;
        };
        // Keep a stalled agent selectable for K, but never use this status to authorize RPC writes.
        let result = channel(
            agent,
            id,
            socket(agent, id).map_err(io::Error::other)?,
            Duration::from_secs(1),
        )
        .or_else(|_| {
            stop_channel(agent, id).map(|(mut session, reader)| {
                session.state = "unresponsive".into();
                (session, reader)
            })
        });
        match result {
            Ok((session, _)) => snapshot.sessions.push(session),
            Err(_) => snapshot.skipped += 1,
        }
    }
    if !snapshot.sessions.is_empty() && super::task::label_orphans(&mut snapshot.sessions).is_err()
    {
        snapshot.skipped += 1;
    }
    snapshot.sessions.sort_by(|a, b| a.group.cmp(&b.group));
    Ok(snapshot)
}

pub fn launch(host: Option<&str>, cwd: &str) -> Result<Session> {
    ensure!(host.is_none(), "Pi launch is local only");
    start(
        Agent::Pi,
        cwd,
        None,
        None,
        Permission::Native,
        Delegation::for_project(cwd).as_ref(),
    )
}

pub fn start(
    agent: Agent,
    cwd: &str,
    model: Option<&Model>,
    approval: Option<&super::ClaudeWorkspace>,
    permission: Permission,
    delegation: Option<&Delegation>,
) -> Result<Session> {
    let id = uuid::Uuid::new_v4().to_string();
    let launch = Launch {
        id: &id,
        agent,
        cwd,
        model,
        approval,
        permission,
        task_review: None,
    };
    let worker = launch.spawn(&env::current_exe()?, delegation)?;
    launch.ready(&worker)
}

pub(super) struct Launch<'a> {
    pub id: &'a str,
    pub agent: Agent,
    pub cwd: &'a str,
    pub model: Option<&'a Model>,
    pub approval: Option<&'a super::ClaudeWorkspace>,
    pub permission: Permission,
    pub task_review: Option<bool>,
}

pub(super) struct Worker {
    pub pid: u32,
    pub reaper: thread::JoinHandle<io::Result<std::process::ExitStatus>>,
    startup: Result<()>,
}

impl Launch<'_> {
    // Once spawn succeeds, keep the process handle even if setup or the handshake fails.
    pub fn spawn(&self, binary: &Path, delegation: Option<&Delegation>) -> Result<Worker> {
        let Self {
            agent,
            cwd,
            model,
            approval,
            id,
            ..
        } = *self;
        ensure!(
            project::resolve(Path::new(cwd))? == cwd,
            "Project path changed. Select it again."
        );
        let workspace = (agent == Agent::Claude)
            .then(|| super::ClaudeWorkspace::authorize(cwd, approval))
            .transpose()?;

        if self.task_review.is_none() {
            project::remember(&storage::state()?, cwd)?;
        }
        let path = socket(agent, id)?;
        ensure!(
            !path.try_exists()? && !path.with_extension("stop").try_exists()?,
            "Worker already exists"
        );
        let mut command = Command::new(binary);
        match agent {
            Agent::Pi => command.args(["pi-worker", id]),
            Agent::Codex | Agent::Claude | Agent::Antigravity => {
                let model = model.context("Choose an agent model first")?;
                command.args(["model-worker", agent.id(), id, &model.provider, &model.id])
            }
        };
        command
            .env_remove("MAESTRO_TASK_WORKER")
            .env_remove("MAESTRO_TASK_OWNER")
            .env_remove("MAESTRO_TASK_REVIEW")
            .env_remove("MAESTRO_DELEGATION");
        if let Some(review) = self.task_review {
            command
                .env_remove("MAESTRO_AGENT_TOOLS")
                .env("MAESTRO_TASK_OWNER", std::process::id().to_string())
                .env("MAESTRO_TASK_WORKER", id);
            if review {
                command.env("MAESTRO_TASK_REVIEW", id);
            }
        } else if let Some(scope) = delegation {
            ensure!(scope.project == cwd, "Delegation project changed");
            command
                .env("MAESTRO_AGENT_TOOLS", "1")
                .env("MAESTRO_DELEGATION", serde_json::to_string(scope)?);
        }
        let mut worker = command
            .current_dir(cwd)
            .env_remove("REX_BLOCK")
            .env_remove("REX_SESSION")
            .env_remove("REX_CLIENT")
            .env_remove("REX_SERVER")
            .env_remove("OSC7577_TOKEN")
            .stdin(if agent != Agent::Pi {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // Send trust only over this worker's private pipe.
        let startup = match worker.stdin.take() {
            Some(mut input) => send(&mut input, &self.permission).and_then(|_| {
                if let Some(workspace) = workspace {
                    send(&mut input, &workspace)?;
                }
                Ok(())
            }),
            None if agent == Agent::Pi => Ok(()),
            None => Err(anyhow::anyhow!("Missing worker input")),
        };
        let pid = worker.id();
        let reaper = thread::spawn(move || worker.wait());
        Ok(Worker {
            pid,
            reaper,
            startup,
        })
    }

    pub fn ready(&self, worker: &Worker) -> Result<Session> {
        let Self { agent, id, cwd, .. } = *self;
        ensure!(worker.startup.is_ok(), "Worker initialization unconfirmed");
        let path = socket(agent, id)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            ensure!(
                !worker.reaper.is_finished(),
                "{} worker exited. Check permissions, installation, project and model.",
                agent.label()
            );
            if path.exists() {
                let (session, _) = connect(agent, id)
                    .context("Cannot verify worker. Check /agents before starting again.")?;
                ensure!(
                    session.managed_pid == Some(worker.pid) && session.cwd == cwd,
                    "Agent target changed"
                );
                ensure!(
                    agent == Agent::Pi
                        || session
                            .permissions
                            .as_ref()
                            .is_some_and(|p| self.permission.accepts(p.current)),
                    "Permissions unconfirmed. No prompt sent. Check /agents."
                );
                return Ok(session);
            }
            ensure!(
                Instant::now() < deadline,
                "Worker startup timed out. Check /agents before starting again."
            );
            thread::sleep(Duration::from_millis(40));
        }
    }
}
