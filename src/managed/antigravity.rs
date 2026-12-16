use std::{
    collections::BTreeMap,
    env,
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
    path::Path,
    process::{Child, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};

use super::{
    Action, Model, Permission, Permissions, Rpc,
    approval::Request,
    live::Broadcast,
    local, send,
    skills::{self, Skill},
};
use crate::{
    Agent,
    history::worker::{Change, Record},
    is_conversation_id,
};
use serde_json::{Value, json};

fn model(id: &str) -> Option<Model> {
    (!id.is_empty()
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)))
    .then(|| {
        let (base, effort) = match id.rsplit_once('-') {
            Some((base, level @ ("low" | "medium" | "high" | "xhigh" | "max"))) => {
                (base, Some(level.into()))
            }
            _ => (id, None),
        };
        Model {
            provider: "antigravity".into(),
            id: base.into(),
            effort,
        }
    })
}

pub(super) fn models(cwd: &str) -> Result<Vec<Model>> {
    let output = super::agent_command(Agent::Antigravity)
        .arg("models")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .context("Cannot start agy. Check your PATH.")?;
    ensure!(
        output.status.success(),
        "Cannot list Antigravity models. Check agy login and your connection."
    );
    let choices: Vec<_> = std::str::from_utf8(&output.stdout)?
        .lines()
        .filter_map(|line| model(line.split_once('\t')?.0))
        .collect();
    ensure!(!choices.is_empty(), "No Antigravity models available.");
    Ok(choices)
}

fn catalog(result: &Value, cwd: &Path, home: &Path) -> Result<Vec<Skill>> {
    ensure!(
        result["status"] == "SUCCESS"
            && result["num_turns"] == 0
            && result["conversation_id"] == ""
            && result["usage"]["total_tokens"] == 0
            && result["command"]["name"] == "skills",
        "Unverified Antigravity skill catalog"
    );
    let rows = result["command"]["data"]["skills"]
        .as_array()
        .context("Missing Antigravity skills")?;
    let project = cwd.join(".agents/skills");
    let user = home.join(".agents/skills");
    let mut available = Vec::new();
    for row in rows {
        let (Some(name), Some(path), Some(description)) = (
            row["name"].as_str(),
            row["path"].as_str(),
            row["description"].as_str(),
        ) else {
            continue;
        };
        let file = Path::new(path);
        if row["builtin"] != false
            || name.is_empty()
            || name.contains(['/', ':'])
            || name.contains(char::is_control)
            || name.contains(char::is_whitespace)
            || !(file.starts_with(&project) || file.starts_with(&user))
            || file
                .components()
                .any(|c| c == std::path::Component::ParentDir)
            || !file.ends_with("SKILL.md")
            || !file.is_file()
        {
            continue;
        }
        available.push(Skill {
            name: name.into(),
            native_name: name.into(),
            description: crate::plain(description),
            path: path.into(),
            project: file.starts_with(&project),
        });
    }
    Ok(skills::ranked(available))
}

pub(super) fn skills(cwd: &Path) -> Result<Vec<Skill>> {
    // Older versions can treat a print-mode command as a paid prompt.
    let version = super::agent_command(Agent::Antigravity)
        .arg("--version")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        version.status.success()
            && semver::Version::parse(std::str::from_utf8(&version.stdout)?.trim())
                .is_ok_and(|v| v >= semver::Version::new(1, 5, 16)),
        "Shared skills require agy 1.5.16 or later."
    );
    let output = super::agent_command(Agent::Antigravity)
        .args(["--output-format", "json", "-p", "/skills"])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "Cannot list Antigravity skills. Check agy login."
    );
    let result = serde_json::from_slice(&output.stdout).context("Invalid Antigravity catalog")?;
    catalog(
        &result,
        cwd,
        &env::home_dir().context("Missing home directory")?,
    )
}

fn option<'a>(config: &'a Value, id: &str) -> Option<&'a Value> {
    config.as_array()?.iter().find(|c| c["id"] == id)
}

fn value<'a>(config: &'a Value, id: &str) -> Option<&'a str> {
    option(config, id)?["currentValue"].as_str()
}

fn offered(config: &Value, key: &str, choice: &str) -> bool {
    option(config, key)
        .and_then(|o| o["options"].as_array())
        .is_some_and(|options| options.iter().any(|o| o["value"] == choice))
}

fn mode_name(mode: Permission) -> Option<&'static str> {
    match mode {
        Permission::Default => Some("default"),
        Permission::Plan => Some("plan"),
        Permission::AcceptEdits => Some("accept-edits"),
        Permission::Auto => Some("auto"),
        _ => None,
    }
}

fn changes(tool: &Value) -> Vec<Change> {
    let Some(content) = tool["content"].as_array() else {
        return Vec::new();
    };
    content
        .iter()
        .filter(|part| part["type"] == "diff")
        .map(|part| {
            let old = match &part["oldText"] {
                Value::Null => "",
                text => text.as_str()?,
            };
            Some(Change::from_text(
                part["path"].as_str()?,
                old,
                part["newText"].as_str()?,
            ))
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

pub(super) fn proposed_patch(tool: &Value, previous: Option<&[Change]>) -> Option<String> {
    let content = tool["content"].as_array()?;
    // A partial preview cannot authorize the whole operation.
    for part in content {
        let path = part["path"].as_str()?;
        if part["type"] != "diff"
            || !Path::new(path).is_absolute()
            || path.contains(char::is_control)
            || part.get("oldText").is_none()
        {
            return None;
        }
    }
    if !tool["locations"].is_null() {
        for location in tool["locations"].as_array()? {
            if !content.iter().any(|part| part["path"] == location["path"]) {
                return None;
            }
        }
    }
    let changes = changes(tool);
    if changes.is_empty() || previous.is_some_and(|p| p != changes) {
        return None;
    }
    changes.iter().map(Change::review).collect()
}

fn cancelled(id: &Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":{"outcome":"cancelled"}}})
}

#[derive(Default)]
struct State {
    session: String,
    opening: Option<u64>,
    commands: BTreeMap<String, String>,
    registered: Option<super::parent::Registered>,
    maestro_calls: BTreeMap<String, Value>,
    models: Vec<Model>,
    config: Value,
    changing: Option<u64>,
    prompt: Option<u64>,
    cancelling: bool,
    failed: bool,
    disconnected: bool,
    history: Vec<Record>,
    text: String,
    tools: BTreeMap<String, String>,
    patches: BTreeMap<String, Vec<Change>>,
}

impl State {
    fn enabled(&self, mut candidates: Vec<Skill>) -> Vec<Skill> {
        // ACP advertises commands, not paths. Only the native skill list supplies the latter.
        candidates.retain(|s| self.commands.get(&s.name) == Some(&s.description));
        candidates
    }

    // A timed-out configuration request can still change the model later.
    fn config_reply(&mut self, event: &Value) {
        if self.changing.is_some() && self.changing == event["id"].as_u64() {
            self.changing = None;
            self.config = event["result"]["configOptions"].clone();
        }
    }

    fn permissions(&self) -> Permissions {
        let mut modes = Permissions::live(Agent::Antigravity, Permission::Unconfirmed);
        modes.choices.retain(|&mode| {
            mode_name(mode).is_some_and(|name| offered(&self.config, "mode", name))
        });
        if self.changing.is_none()
            && let Some(&mode) = modes
                .choices
                .iter()
                .find(|&&mode| mode_name(mode) == value(&self.config, "mode"))
        {
            modes.current = mode;
        }
        modes
    }

    fn available_models(&self) -> Vec<Model> {
        // ACP scopes thought_level options to the active base model only.
        let current = value(&self.config, "model");
        self.models
            .iter()
            .filter(|m| {
                current != Some(&m.id)
                    || m.effort
                        .as_deref()
                        .is_none_or(|level| offered(&self.config, "thought_level", level))
            })
            .cloned()
            .collect()
    }

    fn selected(&self) -> Option<Model> {
        if self.changing.is_some() {
            return None;
        }
        let base = value(&self.config, "model")?;
        let level = value(&self.config, "thought_level");
        self.models
            .iter()
            .find(|m| m.id == base && m.effort.as_deref() == level)
            .cloned()
    }

    fn status(&self) -> &'static str {
        if self.disconnected {
            "disconnected"
        } else if self.prompt.is_some() {
            "working"
        } else if self.failed {
            "error"
        } else {
            "idle"
        }
    }

    fn publish(&self, live: &Broadcast, delta: &str) {
        live.antigravity(
            self.prompt.is_some(),
            self.history.len(),
            delta,
            &self.tools,
        );
    }

    fn flush(&mut self) {
        if !self.text.is_empty() {
            self.history
                .push(Record::Reply(std::mem::take(&mut self.text)));
        }
    }

    fn complete(&mut self, live: &Broadcast, event: &Value) {
        live.complete_antigravity(event, &self.text);
        self.flush();
        self.failed = !matches!(
            event["result"]["stopReason"].as_str(),
            Some("end_turn" | "cancelled" | "max_tokens" | "max_turn_requests")
        );
        if self.failed {
            self.history.push(Record::Error);
        }
        self.prompt = None;
        self.cancelling = false;
        self.tools.clear();
        self.maestro_calls.clear();
        self.patches.clear();
        self.publish(live, "");
    }

    fn tool_name<'a>(&self, tool: &'a Value) -> &'a str {
        match tool["kind"].as_str() {
            // ACP also tags MCP calls as execute. A title is not proof of the server or input.
            Some("execute") if tool["name"] == "call_mcp_tool" => {
                let args = &tool["args"];
                if let Some(server) = &self.registered
                    && args["ServerName"] == server.name
                    && args.as_object().is_some_and(|fields| fields.len() == 3)
                    && tool["rawInput"] == *args
                    && tool["locations"].is_null()
                    && tool["content"].is_null()
                    && let Some(name) = args["ToolName"].as_str()
                    && server.review(name, &args["Arguments"]).is_some()
                {
                    return name;
                }
                "tool"
            }
            Some("execute") => "command",
            Some("edit") => "edit",
            Some("read") => "read",
            Some("search") => "search",
            _ => "tool",
        }
    }

    fn update(&mut self, live: &Broadcast, params: &Value) -> Vec<Value> {
        let mut withdrawn = Vec::new();
        if self.session.is_empty() || params["sessionId"] != self.session {
            return withdrawn;
        }
        let update = &params["update"];
        match update["sessionUpdate"].as_str() {
            Some("available_commands_update") => {
                self.commands = update["availableCommands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|command| {
                        Some((
                            command["name"].as_str()?.to_owned(),
                            crate::plain(command["description"].as_str()?),
                        ))
                    })
                    .collect();
            }
            Some("config_option_update") => self.config = update["configOptions"].clone(),
            _ if self.prompt.is_none() => {}
            Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                if let Some(text) = update["content"]["text"].as_str() {
                    self.text.push_str(text);
                    self.publish(live, text);
                }
            }
            Some("tool_call" | "tool_call_update") => {
                let Some(id) = update["toolCallId"].as_str() else {
                    return withdrawn;
                };
                let name = self.tool_name(update);
                let revised = ["name", "args", "rawInput", "kind", "content", "locations"]
                    .iter()
                    .any(|key| update.get(key).is_some());
                let finished = matches!(update["status"].as_str(), Some("completed" | "failed"));
                let prior = if finished || revised {
                    self.maestro_calls.remove(id)
                } else {
                    None
                };
                if let Some(input) = &prior
                    && input["ToolName"] == "collect"
                    && update["sessionUpdate"] == "tool_call_update"
                    && update["status"] == "completed"
                    && update["kind"] == "execute"
                    && update["name"] == "call_mcp_tool"
                    && update["args"] == *input
                    && update["rawInput"] == *input
                    && let Some(request) = input["Arguments"]["request_id"].as_str()
                    && let Some(text) = update["rawOutput"].as_str()
                    && let Some([part]) = update["content"].as_array().map(Vec::as_slice)
                    && part["type"] == "content"
                    && part["content"]["type"] == "text"
                    && part["content"]["text"] == text
                {
                    live.received(request, text);
                }
                if !finished && update["name"] == "call_mcp_tool" && name != "tool" {
                    self.maestro_calls.insert(id.into(), update["args"].clone());
                }
                // Invalidate a pending decision before computing a replacement diff.
                if finished {
                    live.finish_item(id);
                } else if revised {
                    withdrawn = live.cancel_requests(Some(id));
                }
                let edit = name == "edit"
                    || (update.get("kind").is_none()
                        && self.tools.get(id).is_some_and(|s| s == "edit"));
                if !edit {
                    self.patches.remove(id);
                } else if ["content", "rawInput", "locations"]
                    .iter()
                    .any(|key| update.get(key).is_some())
                {
                    let replacement = changes(update);
                    // An empty entry distinguishes a withdrawn patch from a tool
                    // whose first diff will arrive with its permission request.
                    if !replacement.is_empty()
                        || self.patches.contains_key(id)
                        || !withdrawn.is_empty()
                    {
                        self.patches.insert(id.into(), replacement);
                    }
                }
                if finished {
                    self.flush();
                    let success = update["status"] == "completed";
                    let changes = self
                        .patches
                        .remove(id)
                        .filter(|_| success)
                        .unwrap_or_default();
                    self.history.push(Record::Tool {
                        name: self.tools.remove(id).unwrap_or_else(|| name.into()),
                        success,
                        changes,
                    });
                } else if update.get("kind").is_some()
                    || !self.tools.contains_key(id)
                    || prior.is_some()
                {
                    self.tools.insert(id.into(), name.into());
                }
                self.publish(live, "");
            }
            _ => {}
        }
        withdrawn
    }

    fn permission(&self, live: &Broadcast, event: &Value) -> Option<Value> {
        let params = &event["params"];
        if self.prompt.is_some()
            && !self.cancelling
            && params["sessionId"] == self.session
            && let Some(id) = params["toolCall"]["toolCallId"].as_str()
            && let Some(active) = self.tools.get(id)
            && active == self.tool_name(&params["toolCall"])
            && (params["toolCall"]["name"] != "call_mcp_tool"
                || self.maestro_calls.get(id) == Some(&params["toolCall"]["args"]))
            && let Some(request) = Request::antigravity(
                event,
                active,
                self.patches.get(id).map(Vec::as_slice),
                self.registered.as_ref(),
            )
        {
            live.enqueue(request);
            return None;
        }
        live.unsupported();
        Some(cancelled(&event["id"]))
    }
}

struct Chat {
    rpc: Rpc,
    id: String,
    state: Arc<Mutex<State>>,
}

impl Chat {
    fn connect(child: &mut Child) -> Self {
        let output = BufReader::new(child.stdout.take().unwrap());
        let (tx, responses) = mpsc::channel();
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let live = Broadcast::default();
        let rpc = Rpc {
            permissions: None,
            agent_pid: child.id(),
            stdin: Arc::new(Mutex::new(child.stdin.take().unwrap())),
            responses,
            sequence: 0,
            live: live.clone(),
        };
        let stdin = Arc::downgrade(&rpc.stdin);
        thread::spawn(move || {
            for line in output.lines() {
                let Some(event) = line
                    .ok()
                    .and_then(|line| serde_json::from_str::<Value>(&line).ok())
                else {
                    break;
                };
                if event["jsonrpc"] != "2.0" {
                    break;
                }
                let mut state = shared.lock().unwrap();
                match event["method"].as_str() {
                    Some("session/update") => {
                        let withdrawn = state.update(&live, &event["params"]);
                        drop(state);
                        if !withdrawn.is_empty() {
                            let Some(stdin) = stdin.upgrade() else { break };
                            let mut input = stdin.lock().unwrap();
                            if withdrawn
                                .iter()
                                .any(|id| send(&mut *input, &cancelled(id)).is_err())
                            {
                                break;
                            }
                        }
                    }
                    Some(method) if event.get("id").is_some() => {
                        let reply = if method == "session/request_permission" {
                            state.permission(&live, &event)
                        } else {
                            Some(
                                json!({"jsonrpc":"2.0","id":event["id"],"error":{"code":-32601,"message":"Unsupported request"}}),
                            )
                        };
                        drop(state);
                        if let Some(reply) = reply {
                            let Some(stdin) = stdin.upgrade() else { break };
                            if send(&mut *stdin.lock().unwrap(), &reply).is_err() {
                                break;
                            }
                        }
                    }
                    Some(_) => {}
                    None if state.prompt.is_some() && event["id"].as_u64() == state.prompt => {
                        state.complete(&live, &event)
                    }
                    None => {
                        // The first command list can arrive before the startup thread wakes.
                        if state.opening.is_some() && state.opening == event["id"].as_u64() {
                            state.opening = None;
                            if let Some(id) = event["result"]["sessionId"]
                                .as_str()
                                .filter(|s| is_conversation_id(s))
                            {
                                state.session = id.into();
                            }
                        }
                        state.config_reply(&event);
                        if tx.send((event, false)).is_err() {
                            break;
                        }
                    }
                }
            }
            shared.lock().unwrap().disconnected = true;
            live.cancel_requests(None);
        });
        Self {
            rpc,
            id: String::new(),
            state,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.rpc.sequence += 1;
        let id = self.rpc.sequence;
        let command = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let (mut event, _) = self.rpc.exchange(&command, |r| r["id"] == id)?;
        ensure!(
            event.get("result").is_some() && event.get("error").is_none(),
            "Antigravity rejected {method}"
        );
        Ok(event["result"].take())
    }

    fn start(
        &mut self,
        cwd: &str,
        selected: &Model,
        worker: &str,
        permission: Permission,
    ) -> Result<()> {
        let init = self.call(
            "initialize",
            json!({
                "protocolVersion":1,"clientCapabilities":{},
                "clientInfo":{"name":"maestro","version":env!("CARGO_PKG_VERSION")}
            }),
        )?;
        ensure!(
            init["protocolVersion"] == 1
                && init["agentCapabilities"]["sessionCapabilities"]["close"].is_object(),
            "Unsupported Antigravity ACP version"
        );
        let mut servers = Vec::new();
        if super::parent::enabled() {
            let (server, mut spec) = super::parent::config(Agent::Antigravity, worker)?;
            spec["name"] = json!(server.name);
            self.state.lock().unwrap().registered = Some(server);
            spec["env"] = json!([]);
            servers.push(spec);
        }
        self.state.lock().unwrap().opening = Some(self.rpc.sequence + 1);
        let mut session = self.call("session/new", json!({"cwd":cwd,"mcpServers":servers}))?;
        self.id = session["sessionId"]
            .as_str()
            .filter(|id| is_conversation_id(id))
            .context("Invalid Antigravity session")?
            .into();
        {
            let mut state = self.state.lock().unwrap();
            ensure!(state.session == self.id, "Antigravity session changed");
            state.models = session["models"]["availableModels"]
                .as_array()
                .context("No session models")?
                .iter()
                .filter_map(|m| model(m["modelId"].as_str()?))
                .collect();
            state.config = session["configOptions"].take();
            ensure!(
                state.selected().is_some_and(
                    |m| Some(m) == session["models"]["currentModelId"].as_str().and_then(model)
                ),
                "Unconfirmed Antigravity model"
            );
        }
        self.select(selected)?;
        if let Some(name) = mode_name(permission) {
            self.set("mode", name)?;
        }
        let current = self.state.lock().unwrap().permissions().current;
        ensure!(
            permission.accepts(current),
            "Unconfirmed Antigravity permissions"
        );
        Ok(())
    }

    fn set(&mut self, key: &str, choice: &str) -> Result<()> {
        {
            let mut state = self.state.lock().unwrap();
            ensure!(
                state.changing.is_none(),
                "Awaiting Antigravity configuration"
            );
            ensure!(
                offered(&state.config, key, choice),
                "Unknown Antigravity option"
            );
            state.changing = Some(self.rpc.sequence + 1);
        }
        let result = self.call(
            "session/set_config_option",
            json!({"sessionId":self.id,"configId":key,"value":choice}),
        )?;
        ensure!(
            value(&result["configOptions"], key) == Some(choice)
                && value(&self.state.lock().unwrap().config, key) == Some(choice),
            "Unconfirmed Antigravity option"
        );
        Ok(())
    }

    fn select(&mut self, selected: &Model) -> Result<()> {
        let config = self.state.lock().unwrap().config.clone();
        ensure!(
            self.state
                .lock()
                .unwrap()
                .models
                .iter()
                .any(|m| selected.accepts(m)),
            "Model unavailable"
        );
        if value(&config, "model") != Some(&selected.id) {
            self.set("model", &selected.id)?;
        }
        if let Some(level) = &selected.effort {
            let needs_change =
                value(&self.state.lock().unwrap().config, "thought_level") != Some(level);
            if needs_change {
                self.set("thought_level", level)?;
            }
        }
        ensure!(
            self.state
                .lock()
                .unwrap()
                .selected()
                .is_some_and(|m| selected.accepts(&m)),
            "Antigravity model or effort changed"
        );
        Ok(())
    }

    fn handle(&mut self, stream: UnixStream, worker: &str) -> Result<Option<UnixStream>> {
        let (status, model) = {
            let state = self.state.lock().unwrap();
            self.rpc.permissions = Some(state.permissions());
            (state.status(), state.selected())
        };
        let Some((mut stream, action)) =
            self.rpc
                .handshake(stream, Agent::Antigravity, worker, &self.id, status, model)?
        else {
            return Ok(None);
        };
        if matches!(action, Action::Skills) {
            let state = self.state.clone();
            let cwd = env::current_dir()?;
            thread::spawn(move || {
                if let Ok(available) = skills(&cwd) {
                    let enabled = state.lock().unwrap().enabled(available);
                    let _ = send(stream.get_mut(), &enabled);
                }
            });
            return Ok(None);
        }
        let candidates = if matches!(action, Action::Prompt { skill: Some(_), .. }) {
            skills(&env::current_dir()?)
        } else {
            Ok(Vec::new())
        };
        let mut state = self.state.lock().unwrap();
        let accepted = match action {
            Action::Transcript(from) => {
                let messages = state
                    .history
                    .get(from..)
                    .context("History changed")?
                    .to_vec();
                drop(state);
                thread::spawn(move || {
                    let _ = send(stream.get_mut(), &messages);
                });
                return Ok(None);
            }
            Action::Models => {
                send(stream.get_mut(), &state.available_models())?;
                return Ok(None);
            }
            _ if state.disconnected => false,
            _ if action.checks_permissions()
                && self.rpc.permissions.as_ref() != Some(&state.permissions()) =>
            {
                false
            }
            Action::End(_) if state.prompt.is_none() => {
                drop(state);
                self.call("session/close", json!({"sessionId":self.id}))?;
                return Ok(Some(stream.into_inner()));
            }
            Action::SetPermission(next) if state.prompt.is_none() => {
                drop(state);
                self.set("mode", mode_name(next).context("Unsupported mode")?)?;
                true
            }
            Action::SetModel(next)
                if state.prompt.is_none() && state.models.iter().any(|m| next.accepts(m)) =>
            {
                drop(state);
                self.select(&next)?;
                true
            }
            Action::Prompt { text, model, skill }
                if state.prompt.is_none()
                    && state.selected().as_ref() == Some(&model)
                    && !text.trim().is_empty() =>
            {
                let prompt = if let Some(path) = skill {
                    let available = candidates.map(|s| state.enabled(s));
                    let Some(command) = skills::slash(available, &text, &path) else {
                        send(stream.get_mut(), &false)?;
                        return Ok(None);
                    };
                    command
                } else {
                    text.clone()
                };
                self.rpc.sequence += 1;
                let id = self.rpc.sequence;
                // ACP sends the response only when the turn ends. Never block the listener on it.
                send(
                    &mut *self.rpc.stdin.lock().unwrap(),
                    &json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{"sessionId":self.id,"prompt":[{"type":"text","text":prompt}]}}),
                )?;
                state.prompt = Some(id);
                state.failed = false;
                state.history.push(Record::User(text));
                state.publish(&self.rpc.live, "");
                true
            }
            Action::Abort if state.prompt.is_some() && !state.cancelling => {
                state.cancelling = true;
                let mut stdin = self.rpc.stdin.lock().unwrap();
                let pending = self.rpc.live.cancel_requests(None);
                send(
                    &mut *stdin,
                    &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.id}}),
                )?;
                for id in pending {
                    send(&mut *stdin, &cancelled(&id))?;
                }
                true
            }
            _ => false,
        };
        send(stream.get_mut(), &accepted)?;
        Ok(None)
    }
}

pub fn serve(worker: &str, model: Model) -> Result<()> {
    nix::unistd::setsid()?;
    local::socket(Agent::Antigravity, worker)?;
    let cwd = env::current_dir()?;
    let permission = Permission::receive(Agent::Antigravity)?;
    let mut child = super::agent_command(Agent::Antigravity)
        .args(["acp", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut chat = Chat::connect(&mut child);
    if let Err(error) = chat.start(
        cwd.to_str().context("Invalid project")?,
        &model,
        worker,
        permission,
    ) {
        if !chat.id.is_empty() {
            let _ = chat.call("session/close", json!({"sessionId":chat.id}));
        }
        drop(chat);
        let _ = child.wait();
        return Err(error);
    }
    let id = chat.id.clone();
    let location = worker.to_string();
    super::supervise(
        child,
        Agent::Antigravity,
        worker,
        &id,
        move |s| chat.handle(s, &location),
        |exit| Ok(exit.success()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{history::History, managed::Preview};
    use std::{io::BufReader, time::Duration};

    fn active() -> State {
        State {
            session: "ours".into(),
            prompt: Some(3),
            history: vec![Record::User("go".into())],
            ..Default::default()
        }
    }

    fn observe(state: &mut State, live: &Broadcast, update: Value) {
        state.update(live, &json!({"sessionId":"ours","update":update}));
    }

    fn reconnect(live: &Broadcast) -> Result<Preview> {
        let (worker, client) = UnixStream::pair()?;
        client.set_read_timeout(Some(Duration::from_secs(2)))?;
        live.subscribe(worker);
        super::super::receive(&mut BufReader::new(client))
    }

    #[test]
    fn skills_require_native_paths_and_the_current_sessions_command() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        let path = project.join(".agents/skills/ember/SKILL.md");
        let user = root.path().join(".agents/skills/ember/SKILL.md");
        for file in [&path, &user] {
            std::fs::create_dir_all(file.parent().unwrap())?;
            std::fs::write(file, "")?;
        }
        let mut data = json!({
            "status":"SUCCESS","num_turns":0,"conversation_id":"","usage":{"total_tokens":0},
            "command":{"name":"skills","data":{"skills":[
                {"name":"ember","description":"Personal","builtin":false,"path":user},
                {"name":"ember","description":"Workspace","builtin":false,"path":path,"model_invocable":false},
                {"name":"hidden","builtin":true,"path":path},
                {"name":"outside","builtin":false,"path":"/elsewhere/.agents/skills/x/SKILL.md"}
            ]}}
        });
        let skills = catalog(&data, &project, root.path())?;
        assert_eq!(skills.len(), 1);
        assert!(skills[0].project);
        let mut state = active();
        let live = Broadcast::default();
        let update = json!({"sessionUpdate":"available_commands_update","availableCommands":[
            {"name":"ember","description":"Workspace"},{"name":"compact","description":"Builtin"}
        ]});
        state.update(&live, &json!({"sessionId":"another","update":update}));
        assert!(state.enabled(skills.clone()).is_empty());
        observe(&mut state, &live, update);
        let enabled = state.enabled(skills.clone());
        assert_eq!(
            skills::slash(
                Ok(enabled.clone()),
                "$ember inspect @file",
                path.to_str().unwrap()
            )
            .as_deref(),
            Some("/ember inspect @file")
        );
        assert!(skills::slash(Ok(enabled), "$ember test", user.to_str().unwrap()).is_none());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"available_commands_update","availableCommands":[{"name":"ember","description":"Personal"}]}),
        );
        assert!(state.enabled(skills).is_empty());
        data["num_turns"] = json!(1);
        assert!(catalog(&data, &project, root.path()).is_err());
        Ok(())
    }

    #[test]
    fn permission_choices_match_the_live_profile_not_just_the_cli_flags() {
        let mut state = State {
            config: json!([{"id":"mode","currentValue":"plan","options":[{"value":"default"},{"value":"plan"}]}]),
            ..Default::default()
        };
        assert_eq!(
            state.permissions().choices,
            [Permission::Default, Permission::Plan]
        );
        assert_eq!(state.permissions().current, Permission::Plan);
        state.config[0]["options"]
            .as_array_mut()
            .unwrap()
            .push(json!({"value":"auto"}));
        assert!(state.permissions().choices.contains(&Permission::Auto));
        state.changing = Some(8);
        assert_eq!(state.permissions().current, Permission::Unconfirmed);
    }

    #[test]
    fn current_efforts_are_limited_to_the_active_acp_options() {
        let mut state = active();
        state.models = [
            "gemini-4-neon-low",
            "gemini-4-neon-medium",
            "gemini-4-neon-high",
            "gemini-4-carbon-medium",
        ]
        .into_iter()
        .filter_map(model)
        .collect();
        state.config = json!([
            {"id":"model","currentValue":"gemini-4-neon"},
            {"id":"thought_level","currentValue":"low","options":[{"value":"low"},{"value":"high"}]}
        ]);
        let choices = state.available_models();
        assert_eq!(choices.len(), 3);
        assert!(!choices.contains(&model("gemini-4-neon-medium").unwrap()));
        assert!(choices.contains(&model("gemini-4-carbon-medium").unwrap()));
    }

    #[test]
    fn only_a_confirmed_variant_can_be_used_after_a_switch() {
        let mut state = active();
        let live = Broadcast::default();
        let config = |level: &str| {
            json!([
                {"id":"model","currentValue":"gemini-4-neon","options":[{"value":"gemini-4-neon"}]},
                {"id":"thought_level","currentValue":level,"options":[{"value":"low"},{"value":"high"}]},
                {"id":"mode","currentValue":"default"}
            ])
        };
        state.models = vec![
            model("gemini-4-neon-low").unwrap(),
            model("gemini-4-neon-high").unwrap(),
        ];
        state.config = config("high");
        assert_eq!(state.selected(), model("gemini-4-neon-high"));
        state.changing = Some(7);
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"config_option_update","configOptions":config("low")}),
        );
        assert_eq!(state.selected(), None);
        state.config_reply(&json!({"id":6,"result":{"configOptions":config("high")}}));
        assert_eq!(state.selected(), None);
        state.config_reply(&json!({"id":7,"result":{"configOptions":config("low")}}));
        assert_eq!(state.selected(), model("gemini-4-neon-low"));
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"config_option_update","configOptions":config("unknown")}),
        );
        assert_eq!(state.selected(), None);
    }

    #[test]
    fn removed_diff_cannot_be_shown_as_a_completed_edit() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call","kind":"edit","toolCallId":"a","content":[
                {"type":"diff","path":"/repo/a","oldText":"old","newText":"withdrawn"}
            ]}),
        );
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed","content":[]}),
        );
        assert!(!serde_json::to_string(&state.history)?.contains("withdrawn"));
        Ok(())
    }

    #[test]
    fn revised_edit_without_a_replacement_diff_cannot_reuse_the_old_proposal() -> Result<()> {
        for revision in [
            json!({"locations":[{"path":"/repo/b"}]}),
            json!({"rawInput":{"TargetFile":"/repo/b"}}),
            json!({"content":[]}),
        ] {
            let live = Broadcast::default();
            let mut state = active();
            let tool = json!({"sessionUpdate":"tool_call","kind":"edit","toolCallId":"a","content":[
                {"type":"diff","path":"/repo/a","oldText":"old","newText":"withdrawn"}
            ]});
            let mut request = json!({"id":8,"params":{"sessionId":"ours","toolCall":tool,"options":[
                {"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}});
            observe(&mut state, &live, tool);
            assert!(state.permission(&live, &request).is_none());
            let ticket = reconnect(&live)?.ticket.unwrap();

            let mut update = revision;
            update["sessionUpdate"] = json!("tool_call_update");
            update["toolCallId"] = json!("a");
            observe(&mut state, &live, update);
            assert!(live.answer(&ticket, 1).is_none());
            request["id"] = json!(9);
            let stale = state.permission(&live, &request);
            observe(
                &mut state,
                &live,
                json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed"}),
            );
            assert!(!serde_json::to_string(&state.history)?.contains("withdrawn"));
            assert_eq!(stale, Some(cancelled(&json!(9))));
        }
        Ok(())
    }

    #[test]
    fn edit_approval_requires_all_proposed_hunks_and_expires_on_revision() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        let mut tool = json!({"sessionUpdate":"tool_call","kind":"edit","toolCallId":"a","status":"pending","content":[
            {"type":"diff","path":"/repo/a","oldText":"old\n","newText":"new\n"},
            {"type":"diff","path":"/repo/b","oldText":null,"newText":"created\n"}
        ]});
        let mut event = json!({"id":8,"params":{"sessionId":"ours","toolCall":tool,"options":[
            {"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}});
        observe(&mut state, &live, tool.clone());
        assert!(state.permission(&live, &event).is_none());
        let frame = reconnect(&live)?;
        assert!(!serde_json::to_string(&frame)?.contains("created"));
        let ticket = frame.ticket.unwrap();
        let review = live.review(&ticket).unwrap();
        assert_eq!(review.choices, ["Decline", "Allow once"]);
        let patch = review.patch.unwrap();
        for row in ["/repo/a", "-old", "+new", "/repo/b", "+created"] {
            assert!(patch.contains(row));
        }
        tool["content"][0]["newText"] = json!("revised\n");
        let revoked=state.update(&live,&json!({"sessionId":"ours","update":{"sessionUpdate":"tool_call_update","toolCallId":"a","content":tool["content"]}}));
        assert_eq!(revoked, vec![json!(8)]);
        assert!(live.answer(&ticket, 1).is_none());
        assert!(state.permission(&live, &event).is_some());
        event["params"]["toolCall"] = tool;
        event["id"] = json!(9);
        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        assert_eq!(
            live.answer(&ticket, 0).unwrap()["result"]["outcome"]["optionId"],
            "no"
        );
        event["params"]["toolCall"]["content"][1]["newText"] = Value::Null;
        assert!(Request::antigravity(&event, "edit", None, None).is_none());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"failed"}),
        );
        assert!(!serde_json::to_string(&state.history)?.contains("revised"));
        Ok(())
    }

    #[test]
    fn only_the_matching_completed_acp_call_confirms_delivery() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        state.publish(&live, "");
        state.registered = Some(super::super::parent::Registered {
            name: "maestro_test".into(),
            scope: Some(Default::default()),
        });
        let claim = super::super::task::tests::Claim::new(Agent::Antigravity, &live)?;
        let input = json!({"ServerName":"maestro_test","ToolName":"collect",
            "Arguments":{"request_id":claim.result["request_id"]}});
        let mut call = json!({"sessionUpdate":"tool_call","kind":"execute","name":"call_mcp_tool",
            "status":"in_progress","toolCallId":"a","args":input,"rawInput":input});
        let start = call.clone();
        observe(&mut state, &live, start.clone());
        call["sessionUpdate"] = json!("tool_call_update");
        call["status"] = json!("completed");
        call["rawOutput"] = json!(claim.result.to_string());
        call["content"] =
            json!([{"type":"content","content":{"type":"text","text":call["rawOutput"]}}]);
        state.update(&live, &json!({"sessionId":"other","update":call}));
        for (field, value) in [
            ("/toolCallId", json!("other")),
            ("/status", json!("failed")),
            ("/rawInput/ServerName", json!("other")),
            ("/args/ToolName", json!("delegate")),
            ("/rawOutput", json!("{")),
            ("/content/0/content/type", json!("image")),
        ] {
            let mut wrong = call.clone();
            *wrong.pointer_mut(field).unwrap() = value;
            observe(&mut state, &live, wrong);
            assert!(!claim.delivered());
            observe(&mut state, &live, start.clone());
        }
        observe(&mut state, &live, call);
        assert!(claim.delivered());
        Ok(())
    }

    #[test]
    fn only_the_registered_context_tool_can_request_a_read_only_review() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        let input = json!({"ServerName":"maestro_01234567","ToolName":"context","Arguments":{}});
        let tool = json!({"sessionUpdate":"tool_call","kind":"execute","name":"call_mcp_tool",
            "status":"pending","toolCallId":"a","args":input,"rawInput":input});
        let event = json!({"id":8,"params":{"sessionId":"ours","toolCall":tool,"options":[
            {"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]}});
        observe(&mut state, &live, tool.clone());
        assert_eq!(state.permission(&live, &event), Some(cancelled(&json!(8))));

        state.registered = Some(crate::managed::parent::Registered {
            name: "maestro_01234567".into(),
            scope: None,
        });
        observe(&mut state, &live, tool.clone());
        for (field, value) in [
            ("ServerName", json!("maestro_76543210")),
            ("ToolName", json!("delegate")),
            ("Arguments", json!({"parent":"other"})),
            ("extra", json!(true)),
        ] {
            let mut other = event.clone();
            for key in ["args", "rawInput"] {
                other["params"]["toolCall"][key][field] = value.clone();
                assert_eq!(state.permission(&live, &other), Some(cancelled(&json!(8))));
            }
        }
        assert!(!live.blocked());
        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        let review = live.review(&ticket).unwrap();
        assert_eq!(review.choices, ["Decline", "Allow once"]);
        assert!(review.details.contains("Maestro context"));
        assert_eq!(
            live.answer(&ticket, 1).unwrap()["result"]["outcome"]["optionId"],
            "allow"
        );
        assert!(live.answer(&ticket, 1).is_none());

        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update",
            "toolCallId":"a","args":{"ToolName":"other"}}),
        );
        assert!(live.answer(&ticket, 1).is_none());
        assert_eq!(state.permission(&live, &event), Some(cancelled(&json!(8))));
        Ok(())
    }

    #[test]
    fn delegated_approval_pins_the_server_and_the_exact_task() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        let registered = crate::managed::parent::Registered {
            name: "maestro_test".into(),
            scope: Some(serde_json::from_value(json!({"project":"/project",
                "models":{"pi":{"provider":"offline","id":"test"}},"files":["example"]}))?),
        };
        let args = json!({"request_id":uuid::Uuid::new_v4().to_string(),"agent":"pi","access":"review","files":["example"],"task":"Check example"});
        let mut claude = json!({"request_id":"one","request":{"subtype":"can_use_tool","tool_name":"mcp__maestro_test__delegate","input":args}});
        let request = Request::claude(&claude, Some(&registered)).unwrap();
        assert_eq!(request.review.choices[0], "Decline");
        assert!(request.review.details.contains("Check example"));
        claude["request"]["tool_name"] = json!("mcp__maestro_other__delegate");
        assert!(Request::claude(&claude, Some(&registered)).is_none());
        state.registered = Some(registered);
        let input = json!({"ServerName":"maestro_test","ToolName":"delegate","Arguments":args});
        let tool = json!({"sessionUpdate":"tool_call","kind":"execute","name":"call_mcp_tool",
            "status":"pending","toolCallId":"a","args":input,"rawInput":input});
        let mut event = json!({"id":8,"params":{"sessionId":"ours","toolCall":tool,"options":[
            {"optionId":"allow","kind":"allow_once"},{"optionId":"deny","kind":"reject_once"}]}});
        observe(&mut state, &live, tool);
        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        assert!(
            live.review(&ticket)
                .unwrap()
                .details
                .contains("Check example")
        );
        for field in ["args", "rawInput"] {
            event["params"]["toolCall"][field]["Arguments"]["task"] = json!("Other task");
        }
        assert!(state.permission(&live, &event).is_some());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","args":{}}),
        );
        assert!(live.answer(&ticket, 1).is_none());

        for name in ["inspect", "cancel"] {
            let input = json!({"ServerName":"maestro_test","ToolName":name,
                "Arguments":{"request_id":args["request_id"]}});
            let tool = &mut event["params"]["toolCall"];
            tool["args"] = input.clone();
            tool["rawInput"] = input;
            observe(&mut state, &live, tool.clone());
            assert!(state.permission(&live, &event).is_none());
            let ticket = reconnect(&live)?.ticket.unwrap();
            let review = live.review(&ticket).unwrap();
            assert!(
                review
                    .details
                    .contains(args["request_id"].as_str().unwrap())
            );
            assert_eq!(review.choices, ["Decline", "Allow once"]);
            assert!(live.answer(&ticket, 0).is_some());
        }
        Ok(())
    }

    #[test]
    fn permission_requires_a_matching_active_command_and_one_time_choice() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        let tool = json!({"sessionUpdate":"tool_call","kind":"execute","status":"pending","toolCallId":"a","rawInput":{"CommandLine":"touch marker","toolSummary":"hidden"}});
        let mut event = json!({"id":8,"params":{"sessionId":"ours","toolCall":tool,"options":[
            {"optionId":"forever","kind":"allow_always"},
            {"optionId":"yes","kind":"allow_once"},{"optionId":"no","kind":"reject_once"}]}});
        assert!(state.permission(&live, &event).is_some());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call","kind":"read","status":"pending","toolCallId":"a"}),
        );
        assert!(state.permission(&live, &event).is_some());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"failed"}),
        );
        observe(&mut state, &live, tool.clone());
        event["params"]["sessionId"] = json!("another");
        assert!(state.permission(&live, &event).is_some());
        event["params"]["sessionId"] = json!("ours");
        assert!(state.permission(&live, &event).is_none());
        let frame = reconnect(&live)?;
        assert!(!serde_json::to_string(&frame)?.contains("marker"));
        let ticket = frame.ticket.unwrap();
        let review = live.review(&ticket).unwrap();
        assert_eq!(review.choices, ["Decline", "Allow once"]);
        assert!(review.details.contains("touch marker"));
        assert_eq!(
            live.answer(&ticket, 1).unwrap()["result"]["outcome"]["optionId"],
            "yes"
        );
        assert!(live.answer(&ticket, 1).is_none());
        event["id"] = json!(9);
        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","rawInput":{"CommandLine":"changed"}}),
        );
        assert!(live.answer(&ticket, 1).is_none());
        event["id"] = json!(10);
        event["params"]["toolCall"]["rawInput"]["CommandLine"] = json!("changed");
        assert!(state.permission(&live, &event).is_none());
        let ticket = reconnect(&live)?.ticket.unwrap();
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"a","status":"completed"}),
        );
        assert!(live.answer(&ticket, 1).is_none());
        event["params"]["toolCall"]["rawInput"]["unknown"] = json!("hidden");
        assert!(Request::antigravity(&event, "command", None, None).is_none());
        Ok(())
    }

    #[test]
    fn cancelled_and_failed_turns_keep_partial_text_and_hide_provider_errors() -> Result<()> {
        let live = Broadcast::default();
        for (result, status) in [
            (json!({"result":{"stopReason":"cancelled"}}), "idle"),
            (json!({"error":{"message":"secret"}}), "error"),
        ] {
            let mut state = active();
            state.text = "partial".into();
            state.complete(&live, &result);
            assert_eq!(state.status(), status);
            assert!(super::super::can_prompt(state.status()));
            assert!(!reconnect(&live)?.running);
            let mut history = History::live("ours", "/project", state.history);
            assert_eq!(history.message(1)?.text, "partial");
            if status == "error" {
                assert_eq!(history.message(2)?.author, "Antigravity error");
                assert!(!history.message(2)?.text.contains("secret"));
            } else {
                assert_eq!(history.len, 2);
            }
        }
        Ok(())
    }

    #[test]
    fn reconnect_keeps_public_text_and_completed_edits_but_not_private_events() -> Result<()> {
        let live = Broadcast::default();
        let mut state = active();
        let text = |text: &str| json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}});
        state.update(
            &live,
            &json!({"sessionId":"another","update":text("secret")}),
        );
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"secret"}}),
        );
        observe(&mut state, &live, text("Hello "));
        observe(&mut state, &live, text("世界"));
        assert_eq!(reconnect(&live)?.text, "Hello 世界");
        let mut history = History::live("ours", "/project", state.history.clone());
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call","toolCallId":"x","kind":"edit","status":"in_progress","rawInput":{"args":"secret"}}),
        );
        observe(
            &mut state,
            &live,
            json!({"sessionUpdate":"tool_call_update","toolCallId":"x","status":"completed","rawOutput":"secret","content":[
            {"type":"diff","path":"example","oldText":"unchanged\nbefore","newText":"unchanged\nafter"}]}),
        );
        observe(&mut state, &live, text("Done"));
        state.complete(&live, &json!({"result":{"stopReason":"end_turn"}}));
        let frame = reconnect(&live)?;
        assert!(!frame.running && frame.text.is_empty());
        assert_eq!(frame.saved, 4);
        assert!(!serde_json::to_string(&state.history)?.contains("secret"));
        history.append(1, state.history[1..].to_vec())?;
        assert_eq!(history.message(1)?.text, "Hello 世界");
        assert_eq!(history.message(2)?.text, "edit · ok · +1 -1");
        assert_eq!(history.message(3)?.text, "Done");
        assert_eq!(history.edit_position(0, 3, false)?, Some(2));
        let mut rows = Vec::new();
        history.edit(2, |line, sign, text| {
            rows.push(format!("{line}{sign}{text}"))
        })?;
        assert!(rows.contains(&"2-before".into()) && rows.contains(&"2+after".into()));
        assert!(history.append(1, vec![]).is_err());
        Ok(())
    }
}
