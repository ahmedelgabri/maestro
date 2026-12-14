use std::{
    collections::HashMap,
    env,
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{
    Action, Model, Rpc,
    live::Broadcast,
    local, send,
    skills::{self, Skill},
};
use crate::{Agent, is_conversation_id};

#[derive(Default)]
struct Approvals {
    turn: Option<String>,
    patches: HashMap<String, Value>,
}

impl Approvals {
    fn request(&self, event: &Value, thread: Option<&String>) -> Option<super::approval::Request> {
        let params = &event["params"];
        if params["threadId"] != *thread? || params["turnId"] != *self.turn.as_ref()? {
            return None;
        }
        let changes = self.patches.get(params["itemId"].as_str()?);
        super::approval::Request::codex(event, changes)
    }

    fn observe(&mut self, live: &Broadcast, event: &Value) {
        let p = &event["params"];
        let item = &p["item"];
        match event["method"].as_str() {
            Some("turn/started" | "turn/completed") => {
                self.patches.clear();
                self.turn = if event["method"] == "turn/started" {
                    p["turn"]["id"].as_str().map(str::to_owned)
                } else {
                    None
                };
            }
            Some("serverRequest/resolved") => live.withdraw(&p["requestId"]),
            _ if self.turn.is_none() || p["turnId"].as_str() != self.turn.as_deref() => {}
            Some("item/completed") => {
                if let Some(id) = item["id"].as_str() {
                    live.finish_item(id);
                    self.patches.remove(id);
                }
            }
            Some("item/started" | "item/fileChange/patchUpdated") => {
                let (id, changes) =
                    if event["method"] == "item/started" && item["type"] == "fileChange" {
                        (&item["id"], &item["changes"])
                    } else {
                        (&p["itemId"], &p["changes"])
                    };
                if let Some(id) = id.as_str() {
                    if self.patches.get(id).is_some_and(|old| old != changes) {
                        live.revise_patch(id, changes);
                    }
                    self.patches.insert(id.into(), changes.clone());
                }
            }
            _ => {}
        }
    }
}

struct Server {
    rpc: Rpc,
    thread: Arc<OnceLock<String>>,
    defaults: HashMap<String, String>,
    cwd: String,
}

impl Server {
    fn connect(cwd: &str, worker: Option<&str>) -> Result<(Self, Child)> {
        let mut command = Command::new("codex");
        command.args(["app-server", "--stdio"]);
        if let Some(worker) = worker
            && super::parent::enabled()
        {
            let (name, spec) = super::parent::config(Agent::Codex, worker)?;
            for field in ["command", "args"] {
                command
                    .arg("-c")
                    .arg(format!("mcp_servers.{name}.{field}={}", spec[field]));
            }
        }
        let mut child = command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start Codex app-server")?;
        let (tx, responses) = mpsc::channel();
        let rpc = Rpc {
            agent_pid: child.id(),
            stdin: Arc::new(Mutex::new(child.stdin.take().unwrap())),
            responses,
            sequence: 0,
            live: Broadcast::default(),
        };
        let mut server = Self {
            rpc,
            thread: Arc::default(),
            defaults: HashMap::new(),
            cwd: cwd.into(),
        };
        let stdin = Arc::downgrade(&server.rpc.stdin);
        let output = BufReader::new(child.stdout.take().unwrap());
        let live = server.rpc.live.clone();
        let id = server.thread.clone();
        thread::spawn(move || -> Result<()> {
            let mut failed = false;
            let mut approvals = Approvals::default();
            for line in output.lines() {
                let event: Value = serde_json::from_str(&line?)?;
                if event.get("method").is_none() {
                    tx.send((event, failed))?;
                } else if let Some(request) = event.get("id") {
                    if let Some(pending) = approvals.request(&event, id.get()) {
                        live.enqueue(pending);
                    } else if let Some(stdin) = stdin.upgrade() {
                        live.unsupported();
                        send(
                            &mut *stdin.lock().unwrap(),
                            &json!({"id":request,"error":{"code":-32601,"message":"Unsupported request"}}),
                        )?;
                    }
                } else if let Some(thread) = id.get()
                    && event["params"]["threadId"] == *thread
                {
                    match event["method"].as_str() {
                        Some("turn/started") => failed = false,
                        Some("turn/completed") => {
                            failed = event["params"]["turn"]["status"] == "failed"
                        }
                        _ => {}
                    }
                    approvals.observe(&live, &event);
                    live.codex(&event);
                }
            }
            Ok(())
        });
        let init = server.call(
            "initialize",
            json!({"clientInfo":{"name":"maestro","version":env!("CARGO_PKG_VERSION")}}),
        );
        if init.is_err() {
            drop(server);
            let _ = child.wait();
            anyhow::bail!("Cannot initialize Codex app-server");
        }
        send(
            &mut *server.rpc.stdin.lock().unwrap(),
            &json!({"method":"initialized"}),
        )?;
        Ok((server, child))
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let (mut reply, _) = self.rpc.request(json!({"method":method,"params":params}))?;
        ensure!(reply.get("result").is_some(), "Codex rejected {method}");
        Ok(reply["result"].take())
    }

    fn skills(&mut self) -> Result<Vec<Skill>> {
        let response = self.call("skills/list", json!({"cwds":[self.cwd]}))?;
        skills::codex(&response, &self.cwd)
    }

    fn catalog(&mut self) -> Result<Vec<Model>> {
        let config = self.call("config/read", json!({"cwd":self.cwd}))?;
        // config/read leaves the built-in provider unset. Verify it again on thread/start.
        let provider = match config["config"].get("model_provider") {
            Some(Value::String(name)) => name.as_str(),
            None | Some(Value::Null) if config["config"].is_object() => "openai",
            _ => anyhow::bail!("Unknown Codex provider"),
        };
        self.defaults.clear();
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = self.call("model/list", json!({"cursor":cursor}))?;
            for model in page["data"].as_array().context("Missing Codex catalog")? {
                if model["hidden"] != true
                    && let Some(id) = model["model"].as_str()
                {
                    let choice = Model {
                        provider: provider.into(),
                        id: id.into(),
                        effort: None,
                    };
                    let variants = choice.variants(
                        model["supportedReasoningEfforts"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|m| m["reasoningEffort"].as_str()),
                    );
                    if let Some(level) = config["config"]["model_reasoning_effort"]
                        .as_str()
                        .filter(|s| variants.iter().any(|m| m.effort.as_deref() == Some(*s)))
                        .or_else(|| model["defaultReasoningEffort"].as_str())
                    {
                        self.defaults.insert(id.into(), level.into());
                    }
                    models.extend(variants);
                }
            }
            if page["nextCursor"].is_null() {
                return Ok(models);
            }
            ensure!(page["nextCursor"] != cursor, "Invalid Codex catalog cursor");
            cursor = page["nextCursor"].clone();
        }
    }
}

pub(super) fn models(cwd: &str) -> Result<Vec<Model>> {
    lookup(cwd, Server::catalog)
}

pub(super) fn skills(cwd: &str) -> Result<Vec<Skill>> {
    lookup(cwd, Server::skills)
}

fn lookup<T>(cwd: &str, query: fn(&mut Server) -> Result<T>) -> Result<T> {
    let (mut server, mut child) = Server::connect(cwd, None)?;
    let result = query(&mut server);
    drop(server);
    ensure!(child.wait()?.success(), "Codex lookup failed");
    result
}

struct Chat {
    server: Server,
    id: String,
    model: Model,
    next: Option<Model>,
    turn: Option<String>,
}

impl Chat {
    fn start(mut server: Server, mut model: Model) -> Result<Self> {
        ensure!(
            server.catalog()?.iter().any(|m| model.accepts(m)),
            "Model unavailable"
        );
        let start = server.call("thread/start", json!({"cwd":server.cwd,"model":model.id}))?;
        let thread = &start["thread"];
        let id = thread["id"]
            .as_str()
            .context("Missing Codex thread")?
            .to_owned();
        ensure!(
            is_conversation_id(&id)
                && thread["historyMode"] == "paginated"
                && thread["cwd"] == server.cwd
                && start["model"] == model.id
                && start["modelProvider"] == model.provider,
            "Unverified Codex thread"
        );
        model.effort = start["reasoningEffort"].as_str().map(str::to_owned);
        server.thread.set(id.clone()).unwrap();
        Ok(Self {
            server,
            id,
            model,
            next: None,
            turn: None,
        })
    }

    fn state(&mut self) -> Result<&'static str> {
        let (reply, failed) = self
            .server
            .rpc
            .request(json!({"method":"thread/read", "params":{"threadId":self.id}}))?;
        let thread = &reply["result"]["thread"];
        ensure!(
            thread["id"] == self.id
                && thread["cwd"] == self.server.cwd
                && thread["modelProvider"] == self.model.provider
                && thread["model"] == self.model.id
                && thread["reasoningEffort"].as_str() == self.model.effort.as_deref(),
            "Codex target changed"
        );
        match thread["status"]["type"].as_str() {
            Some("active") => Ok("working"),
            // A failed turn can leave the verified, loaded thread in systemError.
            Some("systemError") => Ok("error"),
            Some("idle") => Ok(if failed { "error" } else { "idle" }),
            _ => anyhow::bail!("Codex thread unavailable"),
        }
    }

    fn selected(&self) -> &Model {
        self.next.as_ref().unwrap_or(&self.model)
    }

    fn handle(&mut self, stream: UnixStream, worker: &str) -> Result<Option<UnixStream>> {
        let state = self.state()?;
        let Some((mut stream, action)) = self.server.rpc.handshake(
            stream,
            Agent::Codex,
            worker,
            &self.id,
            state,
            Some(self.selected().clone()),
        )?
        else {
            return Ok(None);
        };
        let state = self.state()?;
        let accepted = match action {
            Action::Skills => {
                send(stream.get_mut(), &self.server.skills()?)?;
                return Ok(None);
            }
            Action::Models => {
                send(stream.get_mut(), &self.server.catalog()?)?;
                return Ok(None);
            }
            Action::End if state != "working" => return Ok(Some(stream.into_inner())),
            Action::SetModel(mut model) if state != "working" => {
                let available = self.server.catalog()?;
                if model.effort.is_none() {
                    model.effort = self.server.defaults.get(&model.id).cloned();
                }
                if !available.contains(&model) {
                    send(stream.get_mut(), &false)?;
                    return Ok(None);
                }
                // Codex applies model overrides on turn/start, not when the picker closes.
                self.next = Some(model);
                true
            }
            Action::Prompt { text, model, skill }
                if super::can_prompt(state)
                    && &model == self.selected()
                    && !text.trim().is_empty() =>
            {
                let mut input = vec![json!({"type":"text","text":text})];
                if let Some(path) = skill {
                    let Some(skill) = skills::resolve(self.server.skills(), &text, &path) else {
                        send(stream.get_mut(), &false)?;
                        return Ok(None);
                    };
                    input.push(json!({"type":"skill","name":skill.name,"path":skill.path}));
                }
                let (reply, _) = self.server.rpc.request(json!({"method":"turn/start","params":{"threadId":self.id,"model":model.id,"effort":model.effort,"input":input}}))?;
                if reply.get("error").is_some() {
                    false
                } else {
                    self.turn = Some(
                        reply["result"]["turn"]["id"]
                            .as_str()
                            .context("Unconfirmed Codex turn")?
                            .into(),
                    );
                    self.model = model;
                    self.next = None;
                    self.state()?;
                    true
                }
            }
            Action::Abort if state == "working" && self.turn.is_some() => {
                self.server.call(
                    "turn/interrupt",
                    json!({"threadId":self.id,"turnId":self.turn}),
                )?;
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
    local::socket(Agent::Codex, worker)?;
    let cwd = env::current_dir()?;
    let (server, child) = Server::connect(cwd.to_str().context("Invalid project")?, Some(worker))?;
    let mut chat = Chat::start(server, model)?;
    let id = chat.id.clone();
    let location = worker.to_owned();
    super::supervise(
        child,
        Agent::Codex,
        worker,
        &id,
        move |stream| chat.handle(stream, &location),
        |exit| Ok(exit.success()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_approval_matches_thread_turn_patch_and_request() {
        let live = Broadcast::default();
        let thread = String::from("thread");
        let mut approvals = Approvals::default();
        let mut event = json!({"id":42,"method":"item/fileChange/requestApproval",
            "params":{"threadId":"thread","turnId":"turn","itemId":"edit"}});
        approvals.observe(
            &live,
            &json!({"method":"turn/started","params":{"turn":{"id":"turn"}}}),
        );
        assert!(approvals.request(&event, Some(&thread)).is_none());
        let patch = json!({"method":"item/started","params":{"turnId":"turn","item":{
            "id":"edit","type":"fileChange","changes":[{"kind":{"type":"update"},"path":"main.rs","diff":"-red\n+blue"}]}}});
        approvals.observe(&live, &patch);
        assert!(
            approvals
                .request(&event, Some(&"other".to_string()))
                .is_none()
        );
        event["params"]["turnId"] = json!("old");
        assert!(approvals.request(&event, Some(&thread)).is_none());
        event["params"]["turnId"] = json!("turn");
        let request = approvals.request(&event, Some(&thread)).unwrap();
        let ticket = request.ticket.clone();
        live.enqueue(request);
        assert!(
            live.review(&ticket)
                .unwrap()
                .patch
                .unwrap()
                .contains("main.rs\n-red\n+blue")
        );
        approvals.observe(
            &live,
            &json!({"method":"serverRequest/resolved","params":{"requestId":42}}),
        );
        assert!(live.answer(&ticket, 1).is_none());
        let request = approvals.request(&event, Some(&thread)).unwrap();
        let new_ticket = request.ticket.clone();
        live.enqueue(request);
        assert!(live.answer(&ticket, 1).is_none());
        let revised = json!({"method":"item/fileChange/patchUpdated","params":{"itemId":"edit","turnId":"turn","changes":[{"kind":{"type":"update"},"path":"main.rs","diff":"-red\n+green"}]}});
        approvals.observe(&live, &revised);
        assert!(live.answer(&new_ticket, 2).is_none());
        let request = approvals.request(&event, Some(&thread)).unwrap();
        assert!(request.review.patch.as_deref().unwrap().contains("+green"));
        live.withdraw(&json!(42));
        let new_ticket = request.ticket.clone();
        live.enqueue(request);
        assert_eq!(
            live.answer(&new_ticket, 2),
            Some(json!({"id":42,"result":{"decision":"acceptForSession"}}))
        );
    }

    #[test]
    fn codex_command_without_decline_defaults_to_cancelling_the_turn() {
        let mut event = json!({"id":7, "method":"item/commandExecution/requestApproval", "params":{
            "itemId":"command", "kind":"command","command":"/usr/bin/touch codex-ok",
            "availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["touch"]}},"cancel"]
        }});
        let request = super::super::approval::Request::codex(&event, None).unwrap();
        assert_eq!(request.review.choices, ["Cancel turn", "Allow once"]);
        assert_eq!(
            request.replies[0],
            json!({"id":7,"result":{"decision":"cancel"}})
        );
        assert_eq!(
            request.replies[1],
            json!({"id":7,"result":{"decision":"accept"}})
        );
        event["params"]["availableDecisions"] = json!(["accept"]);
        assert!(super::super::approval::Request::codex(&event, None).is_none());
    }

    #[test]
    fn codex_only_offers_native_decisions_for_the_requested_scope() {
        let mut event = json!({"id":"req","method":"item/commandExecution/requestApproval","params":{
            "itemId":"item","command":"cargo test","cwd":"/repo","availableDecisions":["accept","decline"]}});
        let request = super::super::approval::Request::codex(&event, None).unwrap();
        assert_eq!(request.review.choices, ["Decline", "Allow once"]);
        assert!(request.review.details.contains("cargo test"));
        assert_eq!(
            request.replies[0],
            json!({"id":"req","result":{"decision":"decline"}})
        );
        event["params"]["additionalPermissions"] = json!({"network":{"enabled":true}});
        assert!(super::super::approval::Request::codex(&event, None).is_none());
        event["params"] = json!({"itemId":"network","networkApprovalContext":{"host":"example.org","protocol":"https"}});
        let network = super::super::approval::Request::codex(&event, None).unwrap();
        assert!(network.review.details.contains("https://example.org"));
    }
}
