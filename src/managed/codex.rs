use std::{
    collections::HashMap,
    env,
    io::{BufRead, BufReader},
    os::unix::net::UnixStream,
    process::{Child, Stdio},
    sync::{Arc, Mutex, OnceLock, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

use super::{
    Action, Model, Permission, Permissions, Rpc,
    live::Broadcast,
    local, send,
    skills::{self, Skill},
};
use crate::{Agent, is_conversation_id};

#[derive(Default)]
struct Approvals {
    registered: Option<super::parent::Registered>,
    turn: Option<String>,
    patches: HashMap<String, Value>,
}

impl Approvals {
    fn request(&self, event: &Value, thread: Option<&String>) -> Option<super::approval::Request> {
        let params = &event["params"];
        if params["threadId"] != *thread? || params["turnId"] != *self.turn.as_ref()? {
            return None;
        }
        // Codex correlates MCP approvals by request ID, not by tool item ID.
        if event["method"] == "mcpServer/elicitation/request" {
            return super::approval::Request::codex_mcp(event, self.registered.as_ref()?);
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
                    if let Some(server) = &self.registered
                        && server.scope.is_some()
                        && item["type"] == "mcpToolCall"
                        && item["server"] == server.name
                        && item["tool"] == "collect"
                        && item["status"] == "completed"
                        && item["error"].is_null()
                        && item["environmentId"].is_null()
                        && let Some(request) = super::parent::collect_id(&item["arguments"])
                    {
                        live.received_content(request, &item["result"]["content"]);
                    }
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

fn permissions(settings: &Value) -> Permission {
    let policy = settings
        .get("sandboxPolicy")
        .unwrap_or(&settings["sandbox"]);
    let review = settings["approvalsReviewer"].as_str();
    let approval = settings["approvalPolicy"].as_str();
    match (policy["type"].as_str(), approval, review) {
        (Some("dangerFullAccess"), Some("never"), _) => Permission::Bypass,
        (Some("dangerFullAccess"), _, _) | (None, _, _) => Permission::Unconfirmed,
        (Some("readOnly"), Some("on-request"), Some("user"))
            if policy["networkAccess"] == false =>
        {
            Permission::ReadOnly
        }
        (Some("workspaceWrite"), Some("on-request"), Some(reviewer))
            if policy["networkAccess"] == false
                && policy["writableRoots"]
                    .as_array()
                    .is_some_and(Vec::is_empty) =>
        {
            match reviewer {
                "user" => Permission::Workspace,
                "auto_review" => Permission::Auto,
                _ => Permission::Native,
            }
        }
        _ => Permission::Native,
    }
}

fn override_permissions(params: &mut Value, mode: Permission, launch: bool) -> Result<()> {
    let (sandbox, policy) = match mode {
        Permission::Native if launch => return Ok(()),
        Permission::ReadOnly => ("read-only", "readOnly"),
        Permission::Workspace | Permission::Auto => ("workspace-write", "workspaceWrite"),
        Permission::Bypass => ("danger-full-access", "dangerFullAccess"),
        _ => anyhow::bail!("Unsupported Codex permissions"),
    };
    if launch {
        params["sandbox"] = json!(sandbox);
    } else {
        params["sandboxPolicy"] = json!({"type":policy});
    }
    params["approvalPolicy"] = json!(if mode == Permission::Bypass {
        "never"
    } else {
        "on-request"
    });
    params["approvalsReviewer"] = json!(if mode == Permission::Auto {
        "auto_review"
    } else {
        "user"
    });
    Ok(())
}

struct Server {
    rpc: Rpc,
    mode_updates: mpsc::Receiver<Permission>,
    thread: Arc<OnceLock<String>>,
    defaults: HashMap<String, String>,
    cwd: String,
}

impl Server {
    fn connect(cwd: &str, worker: Option<&str>) -> Result<(Self, Child)> {
        let mut command = super::agent_command(Agent::Codex);
        command.args(["app-server", "--stdio"]);
        let mut approvals = Approvals::default();
        if let Some(worker) = worker
            && super::parent::enabled()
        {
            let (server, spec) = super::parent::config(Agent::Codex, worker)?;
            for field in ["command", "args"] {
                command.arg("-c").arg(format!(
                    "mcp_servers.{}.{field}={}",
                    server.name, spec[field]
                ));
            }
            approvals.registered = Some(server);
        }
        let mut child = command
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start Codex app-server")?;
        let (tx, responses) = mpsc::channel();
        let (mode_tx, mode_updates) = mpsc::channel();
        let rpc = Rpc {
            permissions: None,
            agent_pid: child.id(),
            stdin: Arc::new(Mutex::new(child.stdin.take().unwrap())),
            responses,
            sequence: 0,
            live: Broadcast::default(),
        };
        let mut server = Self {
            rpc,
            mode_updates,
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
                        Some("thread/settings/updated") => {
                            let _ = mode_tx.send(permissions(&event["params"]["threadSettings"]));
                        }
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
            json!({"clientInfo":{"name":"maestro","version":env!("CARGO_PKG_VERSION")},"capabilities":{"experimentalApi":worker.is_some()}}),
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
    fn start(mut server: Server, mut model: Model, permission: Permission) -> Result<Self> {
        ensure!(
            server.catalog()?.iter().any(|m| model.accepts(m)),
            "Model unavailable"
        );
        let mut params = json!({"cwd":server.cwd,"model":model.id});
        override_permissions(&mut params, permission, true)?;
        let start = server.call("thread/start", params)?;
        let actual = permissions(&start);
        ensure!(permission.accepts(actual), "Unconfirmed Codex permissions");
        server.rpc.permissions = Some(Permissions::live(Agent::Codex, actual));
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
        if let Some(mode) = self.server.mode_updates.try_iter().last() {
            self.server.rpc.permissions = Some(Permissions::live(Agent::Codex, mode));
        }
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
        let shown = self.server.rpc.permissions.clone();
        let state = self.state()?;
        let accepted = match action {
            _ if action.checks_permissions() && self.server.rpc.permissions != shown => false,
            Action::Skills => {
                send(stream.get_mut(), &self.server.skills()?)?;
                return Ok(None);
            }
            Action::Models => {
                send(stream.get_mut(), &self.server.catalog()?)?;
                return Ok(None);
            }
            Action::End(_) if state != "working" => return Ok(Some(stream.into_inner())),
            Action::SetPermission(next) if super::can_prompt(state) => {
                let mut params = json!({"threadId":self.id});
                override_permissions(&mut params, next, false)?;
                // The response is empty. Only the matching thread's notification reports the applied policy.
                self.server.rpc.permissions =
                    Some(Permissions::live(Agent::Codex, Permission::Unconfirmed));
                self.server.call("thread/settings/update", params)?;
                let actual = self.server.mode_updates.recv_timeout(super::TIMEOUT)?;
                self.server.rpc.permissions = Some(Permissions::live(Agent::Codex, actual));
                actual == next
            }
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
    let mut chat = Chat::start(server, model, Permission::receive(Agent::Codex)?)?;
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
    fn receipt_requires_the_active_turn_and_registered_collect_result() -> Result<()> {
        let live = Broadcast::default();
        let mut approvals = Approvals {
            registered: Some(super::super::parent::Registered {
                name: "maestro_test".into(),
                scope: Some(Default::default()),
            }),
            ..Default::default()
        };
        let start = json!({"method":"turn/started","params":{"turn":{"id":"active"}}});
        approvals.observe(&live, &start);
        live.codex(&start);
        let claim = super::super::task::tests::Claim::new(Agent::Codex, &live)?;
        let event = json!({"method":"item/completed","params":{"turnId":"active","item":{
            "id":"call","type":"mcpToolCall","server":"maestro_test","tool":"collect",
            "arguments":{"request_id":claim.result["request_id"]},"status":"completed",
            "result":{"content":[{"type":"text","text":claim.result.to_string()}]}
        }}});
        for (field, value) in [
            ("/params/turnId", "old"),
            ("/params/item/server", "other"),
            ("/params/item/tool", "inspect"),
            ("/params/item/status", "failed"),
            ("/params/item/arguments/request_id", "other"),
            ("/params/item/result/content/0/text", "{"),
        ] {
            let mut other = event.clone();
            *other.pointer_mut(field).unwrap() = json!(value);
            approvals.observe(&live, &other);
            assert!(!claim.delivered());
        }
        approvals.observe(&live, &event);
        assert!(claim.delivered());
        Ok(())
    }

    #[test]
    fn codex_maestro_approval_uses_the_native_request_not_an_item_id() {
        let thread = String::from("thread");
        let live = Broadcast::default();
        let mut approvals = Approvals::default();
        approvals.observe(
            &live,
            &json!({"method":"turn/started","params":{"turn":{"id":"turn"}}}),
        );
        let args = json!({"request_id": uuid::Uuid::new_v4().to_string(), "agent":"pi",
            "access":"review","files":["example"],"task":"Check example"});
        let event = json!({"id":8, "method":"mcpServer/elicitation/request","params":{
            "threadId":"thread", "turnId":"turn", "serverName":"maestro_test",
            "mode":"form","message":"Untrusted display text",
            "requestedSchema":{"type":"object","properties":{}},
            "_meta":{"codex_approval_kind":"mcp_tool_call","tool_name":"delegate",
                "tool_params":args,"persist":["session","always"]}
        }});
        assert!(approvals.request(&event, Some(&thread)).is_none());
        approvals.registered = Some(crate::managed::parent::Registered {
            name: "maestro_test".into(),
            scope: Some(
                serde_json::from_value(json!({"project":"/project",
                "models":{"pi":{"provider":"offline","id":"test"}},"files":["example"]}))
                .unwrap(),
            ),
        });
        let request = approvals
            .request(&event, Some(&thread))
            .expect("registered Maestro call");
        assert_eq!(request.review.choices, ["Decline", "Allow once"]);
        assert!(request.review.details.contains("Check example"));
        assert!(!request.review.details.contains("Untrusted"));
        let ticket = request.ticket.clone();
        live.enqueue(request);
        approvals.observe(
            &live,
            &json!({"method":"serverRequest/resolved","params":{"requestId":8}}),
        );
        assert!(live.answer(&ticket, 1).is_none());
        for (choice, action) in ["decline", "accept"].into_iter().enumerate() {
            let request = approvals.request(&event, Some(&thread)).unwrap();
            let ticket = request.ticket.clone();
            live.enqueue(request);
            assert_eq!(
                live.answer(&ticket, choice),
                Some(json!({"id":8,"result":{"action":action}}))
            );
            assert!(live.answer(&ticket, choice).is_none());
        }
        for (path, value) in [
            ("/params/turnId", json!("old")),
            ("/params/threadId", json!("other")),
            ("/params/serverName", json!("other")),
            ("/params/mode", json!("url")),
            (
                "/params/requestedSchema/properties",
                json!({"token":{"type":"string"}}),
            ),
            (
                "/params/_meta/codex_approval_kind",
                json!("tool_suggestion"),
            ),
            ("/params/_meta/tool_name", json!("other")),
            ("/params/_meta/tool_params/files", json!(["private"])),
        ] {
            let mut changed = event.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(
                approvals.request(&changed, Some(&thread)).is_none(),
                "{path}"
            );
        }
    }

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
