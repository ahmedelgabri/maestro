mod antigravity;
pub use antigravity::serve as serve_antigravity;
mod approval;
pub use approval::Review;
mod claude;
mod codex;
mod completion;
pub use claude::{ClaudeWorkspace, serve as serve_claude};
mod live;
pub use codex::serve as serve_codex;
mod local;
mod model;
mod parent;
mod permission;
pub use model::Model;
pub use parent::serve as serve_tools;
pub use permission::{Permission, Permissions};
mod skills;
pub mod workers;
pub use skills::{invocation, skills};

mod task;
pub(crate) use task::{
    Access, end_results,
    manual::{Assignment, spawn, task_options},
    tools::Scope as Delegation,
};
mod workspace;

pub use live::{Preview, Watch};

use local::verified_channel;
pub use local::{discover, launch, start, stop, stop_target};

use std::{
    env, fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::PathBuf,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{Agent, Session};

const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Serialize, Deserialize)]
pub enum Action {
    Prompt {
        text: String,
        model: Model,
        skill: Option<String>,
    },
    Abort,
    ParentContext,
    ParentTool(Value),
    TaskOptions(Option<String>),
    Spawn(Assignment),
    CancelTask,
    TaskResult,
    Watch,
    Review(String),
    Transcript(usize),
    Decide {
        ticket: String,
        choice: usize,
    },
    End(Vec<String>),
    Models,
    Skills,
    SetModel(Model),
    SetPermission(Permission),
}

impl Action {
    fn checks_permissions(&self) -> bool {
        matches!(self, Self::Prompt { .. } | Self::SetPermission(_))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Status {
    agent: String,
    worker: String,
    id: String,
    state: String,
    model: Option<Model>,
    permissions: Option<Permissions>,
    pid: u32,
    cwd: String,
    profile: [Option<std::ffi::OsString>; 3],
}

impl Status {
    // Match the conversation across model switches. Writes must separately
    // verify the effective model and permissions on a fresh connection.
    fn same_target(&self, live: &Session) -> bool {
        live.host_id.as_deref() == Some("local")
            && live.location.strip_prefix("worker:") == Some(&self.worker)
            && live.agent.id() == self.agent
            && live.managed_pid == Some(self.pid)
            && live.conversation_id.as_ref() == Some(&self.id)
            && live.cwd == self.cwd
            && profile(live.agent) == self.profile
    }
}

// Only the supervisor owns the grant. A command run by the agent must not
// enable delegation for another Maestro process.
fn agent_command(agent: Agent) -> Command {
    let mut command = Command::new(agent.id());
    command
        .env_remove("MAESTRO_TASK_OWNER")
        .env_remove("MAESTRO_AGENT_TOOLS")
        .env_remove("MAESTRO_DELEGATION");
    command
}

pub fn profile(agent: Agent) -> [Option<std::ffi::OsString>; 3] {
    if agent == Agent::Antigravity {
        return ["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME"].map(env::var_os);
    }
    if agent == Agent::Claude {
        return [env::var_os("HOME"), env::var_os("CLAUDE_CONFIG_DIR"), None];
    }
    if agent == Agent::Codex {
        return [env::var_os("HOME"), env::var_os("CODEX_HOME"), None];
    }
    ["HOME", "PI_CODING_AGENT_DIR", "PI_CODING_AGENT_SESSION_DIR"].map(env::var_os)
}

fn send(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    Ok(())
}

fn receive<T: serde::de::DeserializeOwned>(input: &mut impl BufRead) -> Result<T> {
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    ensure!(line.ends_with(b"\n"), "Incomplete worker response");
    Ok(serde_json::from_slice(&line)?)
}

pub enum Outcome {
    Accepted,
    Selected(Model),
    Rejected,
    Unknown,
}

fn catalog(response: &Value) -> Result<Vec<Model>> {
    ensure!(response["success"] == true, "Pi could not list models");
    let models = response["data"]["models"]
        .as_array()
        .context("Missing Pi model list")?;
    models
        .iter()
        .map(|m| {
            Ok(Model {
                provider: m["provider"].as_str().context("Missing provider")?.into(),
                id: m["id"].as_str().context("Missing model ID")?.into(),
                effort: None,
            })
        })
        .collect()
}

pub fn models(
    agent: Agent,
    target: Option<&Session>,
    cwd: &str,
    approval: Option<&ClaudeWorkspace>,
) -> Result<Vec<Model>> {
    if let Some(target) = target {
        let mut stream = verified_channel(target)?;
        send(stream.get_mut(), &Action::Models)?;
        return receive(&mut stream);
    }
    match agent {
        Agent::Pi => catalog(&pi_lookup(cwd, "get_available_models")?),
        Agent::Codex => codex::models(cwd),
        Agent::Claude => claude::models(cwd, approval),
        Agent::Antigravity => antigravity::models(cwd),
    }
}

fn pi_lookup(cwd: &str, method: &str) -> Result<Value> {
    Ok(pi_query(cwd, method, None)?.0)
}

fn pi_query(cwd: &str, method: &str, model: Option<&Model>) -> Result<(Value, Option<String>)> {
    let mut command = agent_command(Agent::Pi);
    if let Some(model) = model {
        command.args(["--provider", &model.provider, "--model", &model.id]);
    }
    let mut child = command
        .current_dir(cwd)
        .args([
            "--mode",
            "rpc",
            "--no-session",
            "--offline",
            "--no-mcp",
            "--no-extensions",
        ])
        .env_remove("OSC7577_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("Cannot start Pi for lookup")?;
    let mut stdin = child.stdin.take().unwrap();
    if model.is_some() {
        send(&mut stdin, &json!({"id":"identity","type":"get_state"}))?;
    }
    send(&mut stdin, &json!({"id":"catalog","type":method}))?;
    drop(stdin);
    let output = child.wait_with_output()?;
    ensure!(output.status.success(), "Pi lookup failed");
    let mut identity = Value::Null;
    let mut catalog = None;
    for line in output
        .stdout
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
    {
        let response: Value = serde_json::from_slice(line)?;
        if response["type"] != "response" {
            continue;
        }
        match response["id"].as_str() {
            Some("identity") => identity = response,
            Some("catalog") => catalog = Some(response),
            _ => {}
        }
    }
    if let Some(model) = model {
        ensure!(
            identity["success"] == true
                && identity["data"]["model"]["id"] == model.id
                && identity["data"]["model"]["provider"] == model.provider,
            "Pi model unavailable"
        );
    }
    Ok((
        catalog.context("Pi did not return a catalog")?,
        identity["data"]["thinkingLevel"]
            .as_str()
            .map(str::to_owned),
    ))
}

fn pi_efforts(cwd: &str, model: &Model) -> Result<(Vec<String>, Option<String>)> {
    let (response, default) = pi_query(cwd, "get_available_thinking_levels", Some(model))?;
    Ok((pi_levels(&response)?, default))
}

fn pi_levels(response: &Value) -> Result<Vec<String>> {
    ensure!(response["success"] == true, "Pi effort lookup failed");
    Ok(serde_json::from_value(response["data"]["levels"].clone())?)
}

pub fn efforts(
    agent: Agent,
    target: Option<&Session>,
    cwd: &str,
    approval: Option<&ClaudeWorkspace>,
    current: &Model,
) -> Result<Vec<Model>> {
    let mut options = if agent == Agent::Pi && target.is_none() {
        let (levels, _) = pi_efforts(cwd, current)?;
        current.clone().variants(levels.iter().map(String::as_str))
    } else {
        models(agent, target, cwd, approval)?
    };
    options.retain(|m| m.same_model(current) && m.effort.is_some());
    options.sort_by_key(|m| {
        [
            "off",
            "none",
            "minimal",
            "low",
            "medium",
            "high",
            "xhigh",
            "max",
            "ultra",
            "persistent",
        ]
        .iter()
        .position(|&s| Some(s) == m.effort.as_deref())
        .unwrap_or(usize::MAX)
    });
    options.dedup();
    ensure!(options.len() > 1, "No adjustable effort for this model.");
    Ok(options)
}

pub fn transcript(target: &Session, from: usize) -> Result<Vec<crate::history::worker::Record>> {
    let mut stream = verified_channel(target)?;
    send(stream.get_mut(), &Action::Transcript(from))?;
    receive(&mut stream)
}

pub fn review(target: &Session, ticket: String) -> Result<Review> {
    let mut stream = verified_channel(target)?;
    send(stream.get_mut(), &Action::Review(ticket))?;
    receive::<Option<Review>>(&mut stream)?.context("Request expired or already answered")
}

pub fn submit(target: &Session, action: Action) -> Result<Outcome> {
    let (current, mut stream) = local::verified(target)?;
    if action.checks_permissions() {
        ensure!(
            current.permissions == target.permissions,
            "Permissions changed. Check /permissions."
        );
    }
    if matches!(action, Action::SetModel(_)) {
        ensure!(
            current.model == target.model,
            "Model or effort changed. Select again."
        );
    }
    if send(stream.get_mut(), &action).is_err() {
        return Ok(Outcome::Unknown);
    }
    loop {
        match receive(&mut stream) {
            Ok(true) => {
                if let Action::SetPermission(requested) = &action {
                    let verified = local::verified(target)
                        .is_ok_and(|(s, _)| s.permissions.is_some_and(|p| p.current == *requested));
                    return Ok(if verified {
                        Outcome::Accepted
                    } else {
                        Outcome::Unknown
                    });
                }
                let Action::SetModel(requested) = &action else {
                    return Ok(Outcome::Accepted);
                };
                let actual = local::verified(target).ok().and_then(|(s, _)| s.model);
                return Ok(match actual {
                    Some(model) if requested.accepts(&model) => Outcome::Selected(model),
                    _ => Outcome::Unknown,
                });
            }
            Ok(false) => return Ok(Outcome::Rejected),
            // A Pi extension can outlive the normal RPC deadline. Only keep reading the
            // original connection while the same worker is awaiting a decision.
            Err(e)
                if target.agent == Agent::Pi
                    && matches!(action, Action::Prompt { .. })
                    && e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        )
                    })
                    && local::verified(target).is_ok_and(|(s, _)| s.state == "blocked") =>
            {
                continue;
            }
            Err(_) => return Ok(Outcome::Unknown),
        }
    }
}

pub fn can_prompt(state: &str) -> bool {
    matches!(state, "idle" | "error")
}

fn verified_state(response: &Value, id: &str, failed: bool) -> Result<&'static str> {
    let data = &response["data"];
    ensure!(
        response["success"] == true && data["sessionId"] == id,
        "Pi session changed"
    );
    let streaming = data["isStreaming"]
        .as_bool()
        .context("Unknown Pi streaming state")?;
    let compacting = data["isCompacting"]
        .as_bool()
        .context("Unknown Pi compaction state")?;
    Ok(if streaming || compacting {
        "working"
    } else if data["model"].is_null() {
        "no model"
    } else if failed {
        "error"
    } else {
        "idle"
    })
}

fn can_end(response: &Value, id: &str, failed: bool) -> Result<bool> {
    Ok(verified_state(response, id, failed)? != "working"
        && response["data"]["pendingMessageCount"] == 0)
}

// An extension may wait for a dialog before acknowledging a Pi prompt.
// Keep the listener free for review, reconnection and decisions during that wait.
type PiPrompt = Arc<Mutex<Option<(String, UnixStream)>>>;

struct Rpc {
    permissions: Option<Permissions>,
    agent_pid: u32,
    stdin: Arc<Mutex<ChildStdin>>,
    responses: mpsc::Receiver<(Value, bool)>,
    sequence: u64,
    live: live::Broadcast,
}

impl Rpc {
    fn request(&mut self, mut command: Value) -> Result<(Value, bool)> {
        self.sequence += 1;
        command["id"] = json!(self.sequence.to_string());
        self.exchange(&command, |response| {
            let matches = match command.get("type") {
                Some(kind) => response["command"] == *kind,
                None => response.get("result").is_some() || response.get("error").is_some(),
            };
            response["id"] == command["id"] && matches
        })
    }

    fn exchange(
        &mut self,
        command: &Value,
        accepts: impl Fn(&Value) -> bool,
    ) -> Result<(Value, bool)> {
        send(&mut *self.stdin.lock().unwrap(), command)?;
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let (response, failed) = self
                .responses
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            // A timed-out operation may still reply during a later request.
            if accepts(&response) {
                return Ok((response, failed));
            }
        }
    }

    fn state(&mut self, id: &str) -> Result<(&'static str, Option<Model>)> {
        let (mut response, failed) = self.request(json!({"type":"get_state"}))?;
        let state = verified_state(&response, id, failed)?;
        let mut model: Option<Model> = serde_json::from_value(response["data"]["model"].take())?;
        if let Some(model) = &mut model {
            model.effort = response["data"]["thinkingLevel"]
                .as_str()
                .map(str::to_owned);
        }
        Ok((state, model))
    }

    fn handshake(
        &self,
        stream: UnixStream,
        agent: Agent,
        worker: &str,
        id: &str,
        state: &str,
        model: Option<Model>,
    ) -> Result<Option<(BufReader<UnixStream>, Action)>> {
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        let mut stream = BufReader::new(stream);
        let state = if self.live.blocked() {
            "blocked"
        } else {
            state
        };
        let mut status = status(agent, worker, id, state, model)?;
        status.permissions.clone_from(&self.permissions);
        send(stream.get_mut(), &status)?;
        if stream.fill_buf()?.is_empty() {
            return Ok(None);
        }
        let action: Action = receive(&mut stream)?;
        // A task remains visible for inspection and one-time approvals. A second
        // client must not reconfigure it or submit another prompt via /agents.
        let child = env::var("MAESTRO_TASK_WORKER").as_deref() == Ok(worker);
        let owner_only = matches!(action, Action::TaskResult | Action::CancelTask)
            || child
                && matches!(
                    action,
                    Action::Prompt { .. } | Action::SetModel(_) | Action::SetPermission(_)
                );
        if owner_only && (!child || task::owner() != Some(local::peer_pid(stream.get_ref())?)) {
            send(stream.get_mut(), &false)?;
            return Ok(None);
        }
        match action {
            Action::CancelTask => return Ok(Some((stream, Action::Abort))),
            Action::TaskResult => send(stream.get_mut(), &self.live.completion())?,
            Action::TaskOptions(retry) if !child => {
                task::manual::options(stream.get_mut(), &status, &self.live, retry)?;
            }
            Action::Spawn(assignment) if !child && can_prompt(state) && status.model.is_some() => {
                task::manual::client(stream.get_ref())?;
                ensure!(task::tools::Scope::load().is_some(), "No delegation scope");
                task::tools::serve(
                    agent,
                    status,
                    self.live.clone(),
                    task::tools::Source::Manual(assignment),
                    stream.into_inner(),
                );
            }
            Action::TaskOptions(_) | Action::Spawn(_) => send(stream.get_mut(), &false)?,
            Action::ParentContext | Action::ParentTool(_) => {
                let allowed = !child
                    && parent::enabled()
                    && status.state != "disconnected"
                    && status.model.is_some()
                    && parent::authorize(stream.get_ref(), self.agent_pid).is_ok();
                if !allowed {
                    send(stream.get_mut(), &false)?;
                } else if let Action::ParentTool(params) = action {
                    if status.state != "working"
                        || !parent::valid(&params, true)
                        || task::tools::Scope::load().is_none()
                    {
                        send(stream.get_mut(), &false)?;
                    } else {
                        task::tools::serve(
                            agent,
                            status,
                            self.live.clone(),
                            task::tools::Source::Parent(params),
                            stream.into_inner(),
                        );
                    }
                } else {
                    let scope = task::tools::Scope::load()
                        .map(|s| json!(s))
                        .unwrap_or(json!("unavailable"));
                    let mut context =
                        json!({"agent":status.agent, "model":status.model, "delegation":scope});
                    if scope.is_object() {
                        context["tasks"] = json!(task::manual::outstanding(&status)?);
                    }
                    send(stream.get_mut(), &context)?;
                }
            }
            Action::Watch => self.live.subscribe(stream.into_inner()),
            Action::Review(ticket) => send(stream.get_mut(), &self.live.review(&ticket))?,
            Action::Decide { ticket, choice } => {
                let mut stdin = self.stdin.lock().unwrap();
                let reply = self.live.answer(&ticket, choice);
                if let Some(value) = &reply
                    && !value.is_null()
                {
                    send(&mut *stdin, value)?;
                }
                drop(stdin);
                send(stream.get_mut(), &reply.is_some())?;
            }
            Action::SetPermission(next)
                if self.live.blocked()
                    || !can_prompt(state)
                    || !self
                        .permissions
                        .as_ref()
                        .is_some_and(|p| p.choices.contains(&next)) =>
            {
                send(stream.get_mut(), &false)?;
            }
            // Codex does not emit a settings notification for a no-op.
            Action::SetPermission(next)
                if self.permissions.as_ref().is_some_and(|p| p.current == next) =>
            {
                send(stream.get_mut(), &true)?;
            }
            Action::Prompt { .. }
                if agent != Agent::Pi
                    && self
                        .permissions
                        .as_ref()
                        .is_none_or(|p| p.current == Permission::Unconfirmed) =>
            {
                send(stream.get_mut(), &false)?;
            }
            Action::End(ref confirmed)
                if parent::enabled()
                    && (end_results(worker)?.as_ref() != Some(confirmed)
                        || (!confirmed.is_empty()
                            && task::manual::client(stream.get_ref()).is_err())) =>
            {
                send(stream.get_mut(), &false)?;
            }
            Action::End(_) | Action::SetModel(_) | Action::Prompt { .. } if self.live.blocked() => {
                send(stream.get_mut(), &false)?;
            }
            Action::Prompt { .. } if child && !self.live.arm_task() => {
                send(stream.get_mut(), &false)?
            }
            _ => return Ok(Some((stream, action))),
        }
        Ok(None)
    }

    fn handle(
        &mut self,
        stream: UnixStream,
        id: &str,
        prompt: &PiPrompt,
    ) -> Result<Option<UnixStream>> {
        let (mut state, model) = self.state(id)?;
        if prompt.lock().unwrap().is_some() {
            state = "working";
        }
        let Some((mut stream, action)) = self.handshake(stream, Agent::Pi, id, id, state, model)?
        else {
            return Ok(None);
        };
        if prompt.lock().unwrap().is_some() && !matches!(action, Action::Abort) {
            send(stream.get_mut(), &false)?;
            return Ok(None);
        }
        if matches!(action, Action::End(_)) {
            let (response, failed) = self.request(json!({"type":"get_state"}))?;
            if can_end(&response, id, failed)? {
                return Ok(Some(stream.into_inner()));
            }
            send(stream.get_mut(), &false)?;
            return Ok(None);
        }
        let (state, current) = self.state(id)?;
        let command = match action {
            Action::Skills => {
                let (response, _) = self.request(json!({"type":"get_commands"}))?;
                send(stream.get_mut(), &skills::pi(&response)?)?;
                return Ok(None);
            }
            Action::Models => {
                let (response, _) = self.request(json!({"type":"get_available_models"}))?;
                let mut choices = catalog(&response)?;
                if let Some(current) = &current {
                    let levels = pi_levels(
                        &self
                            .request(json!({"type":"get_available_thinking_levels"}))?
                            .0,
                    )?;
                    choices.retain(|m| !m.same_model(current));
                    choices.extend(current.clone().variants(levels.iter().map(String::as_str)));
                }
                send(stream.get_mut(), &choices)?;
                return Ok(None);
            }
            Action::SetModel(model) if state != "working" => {
                let switching = !current.as_ref().is_some_and(|m| model.same_model(m));
                let mut desired = model.clone();
                if switching {
                    // Pi carries the previous model’s level across set_model. Check the
                    // saved choice before touching the conversation, or use Pi's startup level.
                    let cwd = env::current_dir()?;
                    match pi_efforts(cwd.to_str().context("Invalid project")?, &model) {
                        Ok((levels, default)) => {
                            if let Some(level) = &model.effort
                                && !levels.contains(level)
                            {
                                send(stream.get_mut(), &false)?;
                                return Ok(None);
                            }
                            desired.effort = desired.effort.or(default);
                        }
                        Err(error) => {
                            // Extension models can exist only in the live catalog. Let Pi
                            // choose its native level, then verify any explicit override below.
                            let (response, _) =
                                self.request(json!({"type":"get_available_models"}))?;
                            if !catalog(&response)?.iter().any(|m| model.same_model(m)) {
                                return Err(error);
                            }
                        }
                    }
                    let (response, _) = self.request(
                        json!({"type":"set_model", "provider":model.provider,"modelId":model.id}),
                    )?;
                    ensure!(response["success"] == true, "Pi rejected model");
                }
                let actual = self.state(id)?.1.context("Pi has no model")?;
                ensure!(model.same_model(&actual), "Unconfirmed Pi model");
                if let Some(level) = &desired.effort
                    && desired.effort != actual.effort
                {
                    let supported = pi_levels(
                        &self
                            .request(json!({"type":"get_available_thinking_levels"}))?
                            .0,
                    )?;
                    ensure!(supported.contains(level), "Unsupported Pi effort");
                    let (response, _) =
                        self.request(json!({"type":"set_thinking_level","level":level}))?;
                    ensure!(
                        response["success"] == true && self.state(id)?.1.as_ref() == Some(&desired),
                        "Unconfirmed Pi effort"
                    );
                }
                send(stream.get_mut(), &true)?;
                return Ok(None);
            }
            Action::Prompt { text, model, skill }
                if can_prompt(state)
                    && current.as_ref() == Some(&model)
                    && !text.trim().is_empty() =>
            {
                let message = if let Some(path) = skill {
                    let available = self
                        .request(json!({"type":"get_commands"}))
                        .and_then(|(r, _)| skills::pi(&r));
                    if skills::resolve(available, &text, &path).is_none() {
                        send(stream.get_mut(), &false)?;
                        return Ok(None);
                    }
                    format!("/skill:{}", &text[1..])
                } else {
                    text
                };
                let request = uuid::Uuid::new_v4().to_string();
                let mut pending = prompt.lock().unwrap();
                send(
                    &mut *self.stdin.lock().unwrap(),
                    &json!({"type":"prompt","id":request,"message":message}),
                )?;
                *pending = Some((request, stream.into_inner()));
                return Ok(None);
            }
            Action::Abort if state == "working" => json!({"type":"abort"}),
            _ => {
                send(stream.get_mut(), &false)?;
                return Ok(None);
            }
        };
        let (response, _) = self.request(command)?;
        send(
            stream.get_mut(),
            &response["success"]
                .as_bool()
                .context("Missing Pi acknowledgement")?,
        )?;
        Ok(None)
    }
}

fn status(
    agent: Agent,
    worker: &str,
    id: &str,
    state: &str,
    model: Option<Model>,
) -> Result<Status> {
    Ok(Status {
        agent: agent.id().into(),
        worker: worker.into(),
        cwd: env::current_dir()?
            .to_str()
            .context("Non-UTF-8 directory")?
            .into(),
        permissions: None,
        profile: profile(agent),
        pid: std::process::id(),
        id: id.to_owned(),
        state: state.into(),
        model,
    })
}

fn listen(
    listener: UnixListener,
    mut handle: impl FnMut(UnixStream) -> Result<Option<UnixStream>> + Send + 'static,
) -> mpsc::Receiver<UnixStream> {
    let (shutdown, ending) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            // A client may close at any point. Never retry its request.
            if let Ok(Some(client)) = handle(stream) {
                let _ = shutdown.send(client);
                break;
            }
        }
    });
    ending
}

struct WorkerSocket(PathBuf);

impl Drop for WorkerSocket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn supervise(
    mut child: Child,
    agent: Agent,
    worker: &str,
    id: &str,
    handle: impl FnMut(UnixStream) -> Result<Option<UnixStream>> + Send + 'static,
    clean_exit: impl FnOnce(ExitStatus) -> Result<bool>,
) -> Result<()> {
    // A wedged provider may not answer a status request. Keep stop verification
    // independent of its RPC pipe, and leave escalation to the owner of Child.
    let path = local::socket(agent, worker)?;
    let control = path.with_extension("stop");
    let identity = status(agent, worker, id, "managed", None)?;
    let listener = UnixListener::bind(&control)?;
    let control = WorkerSocket(control);
    let stopping = listen(listener, move |mut stream| {
        stream.set_read_timeout(Some(TIMEOUT))?;
        stream.set_write_timeout(Some(TIMEOUT))?;
        send(&mut stream, &identity)?;
        let mut reader = BufReader::new(stream);
        if reader.fill_buf()?.is_empty() {
            return Ok(None);
        }
        let request: String = receive(&mut reader)?;
        Ok((request == "stop").then(|| reader.into_inner()))
    });
    let listener = UnixListener::bind(&path)?;
    let socket = WorkerSocket(path);
    let ending = listen(listener, handle);
    let task_worker = env::var("MAESTRO_TASK_WORKER").as_deref() == Ok(worker);
    let mut supervised = task_worker;
    let mut stop = None;
    let exit = loop {
        if supervised && task::owner().is_none() {
            supervised = task::orphan(worker).is_err();
        }
        if let Some(exit) = child.try_wait()? {
            break exit;
        }
        if let Some((_, deadline)) = &stop {
            if Instant::now() >= *deadline {
                child.kill()?;
                break child.wait()?;
            }
            thread::sleep(Duration::from_millis(25));
        } else {
            match stopping.recv_timeout(Duration::from_millis(250)) {
                Ok(client) => {
                    let worker = worker.to_owned();
                    let id = id.to_owned();
                    stop = Some((client, Instant::now() + Duration::from_secs(2)));
                    thread::spawn(move || local::close_agent(agent, &worker, &id));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break child.wait()?,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    };
    drop(socket);
    drop(control);
    if task_worker && task::owner().is_none() {
        // Cleanup is best effort. A disk error cannot undo a verified agent exit.
        let _ = task::finish_orphan(agent, worker, id);
    }
    if let Some((mut client, _)) = stop {
        let _ = send(&mut client, &true);
    } else if let Ok(mut client) = ending.try_recv() {
        let _ = send(&mut client, &clean_exit(exit)?);
    }
    Ok(())
}

pub fn serve(id: &str) -> Result<()> {
    // A terminal hangup must not terminate a chat after its TUI has exited.
    nix::unistd::setsid()?;
    ensure!(crate::is_conversation_id(id), "Invalid worker ID");
    let mut command = agent_command(Agent::Pi);
    if env::var("MAESTRO_TASK_REVIEW").as_deref() == Ok(id) {
        // Exclude known writers without enabling tools the user has disabled.
        command.args([
            "--exclude-tools",
            "bash,edit,write,codemode,tool_search,mcp__*",
        ]);
    }
    // Pi reloads extensions from disk for the lifetime of the worker.
    let extension = parent::pi(&mut command, id)?;
    let mut calls = extension
        .as_ref()
        .map(|_| parent::CollectCalls::new(&parent::server_name(id)));
    let mut child = command
        .args(["--mode", "rpc", "--session-id", id])
        .env_remove("OSC7577_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = Arc::new(Mutex::new(child.stdin.take().unwrap()));
    let output = BufReader::new(child.stdout.take().unwrap());
    let (tx, responses) = mpsc::channel();
    let live = live::Broadcast::default();
    let mut rpc = Rpc {
        permissions: None,
        agent_pid: child.id(),
        stdin,
        responses,
        live: live.clone(),
        sequence: 0,
    };
    // The listener must be able to close Pi's stdin without waiting for stdout EOF.
    let stdin = Arc::downgrade(&rpc.stdin);
    let prompt = PiPrompt::default();
    let pending = prompt.clone();
    thread::spawn(move || -> Result<()> {
        // get_state only reports activity. A failed turn can be idle too.
        let mut failed = false;
        for line in output.lines() {
            let event: Value = serde_json::from_str(&line?)?;
            if let Some(calls) = &mut calls {
                calls.pi(&live, &event);
            }
            live.update(&event);
            match event["type"].as_str() {
                Some("response") if event["command"] == "prompt" => {
                    let client = pending
                        .lock()
                        .unwrap()
                        .take_if(|(id, _)| event["id"] == *id);
                    if let Some((_, mut stream)) = client
                        && let Some(success) = event["success"].as_bool()
                    {
                        let _ = send(&mut stream, &success);
                    }
                }
                Some("response") => {
                    let _ = tx.send((event, failed));
                }
                Some("agent_start") => failed = false,
                Some("turn_end") => failed = event["message"]["stopReason"] == "error",
                Some("agent_settled") if event["aborted"] == true => failed = false,
                Some("extension_ui_request")
                    if matches!(
                        event["method"].as_str(),
                        Some("select" | "confirm" | "input" | "editor")
                    ) =>
                {
                    if let Some(request) = approval::Request::pi(&event) {
                        live.enqueue(request);
                    } else if let Some(stdin) = stdin.upgrade() {
                        live.unsupported();
                        send(
                            &mut *stdin.lock().unwrap(),
                            &json!({"type":"extension_ui_response", "id":event["id"], "cancelled":true}),
                        )?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    });
    rpc.state(id)?;
    let session = id.to_owned();
    supervise(
        child,
        Agent::Pi,
        id,
        id,
        move |stream| rpc.handle(stream, &session, &prompt),
        |exit| Ok(exit.success()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_ready_pi_can_receive_a_prompt() -> Result<()> {
        let mut response = json!({"success": true, "data": {
            "sessionId": "one", "isStreaming": false, "isCompacting": false, "model": {"id":"local"}
        }});
        assert!(verified_state(&response, "other", false).is_err());
        assert_eq!(verified_state(&response, "one", true)?, "error");
        assert!(can_prompt(verified_state(&response, "one", false)?));
        response["data"]["isStreaming"] = json!(true);
        assert!(!can_prompt(verified_state(&response, "one", true)?));
        response["data"]["isStreaming"] = Value::Null;
        assert!(verified_state(&response, "one", false).is_err());
        Ok(())
    }

    #[test]
    fn shutdown_requires_the_same_conversation_and_no_pending_work() -> Result<()> {
        let mut response = json!({"success": true, "data": {
            "sessionId": "one", "isStreaming": false, "isCompacting": false,
            "model": {"id":"local"}, "pendingMessageCount": 0
        }});
        assert!(can_end(&response, "one", true)?);
        assert!(can_end(&response, "other", false).is_err());
        for key in ["isStreaming", "isCompacting"] {
            response["data"][key] = json!(true);
            assert!(!can_end(&response, "one", false)?);
            response["data"][key] = json!(false);
        }
        for count in [json!(1), Value::Null] {
            response["data"]["pendingMessageCount"] = count;
            assert!(!can_end(&response, "one", false)?);
        }
        Ok(())
    }

    #[test]
    fn disconnected_acknowledgement_is_not_success() {
        assert!(receive::<bool>(&mut &b"true"[..]).is_err());
        assert!(receive::<bool>(&mut &b""[..]).is_err());
    }
}
