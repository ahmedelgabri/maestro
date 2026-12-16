use std::{
    env, fs,
    io::{BufRead, BufReader},
    os::unix::{fs::MetadataExt, net::UnixStream},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use uuid::Uuid;

use super::skills::{self, Skill};
use super::{Action, Model, Permission, Permissions, Rpc, live::Broadcast, local, send};
use crate::Agent;
use tempfile::TempDir;

fn plugin_name(project: bool) -> &'static str {
    if project { "ma-project" } else { "ma-user" }
}

fn skill_plugins(command: &mut Command, cwd: &str) -> Result<TempDir> {
    // Only expose skills. Passing .agents itself as a plugin would also load hooks and MCP config.
    let plugins = tempfile::tempdir()?;
    for (project, root) in [
        (true, Path::new(cwd).to_owned()),
        (false, env::home_dir().context("Missing home directory")?),
    ] {
        let skills = root.join(".agents/skills");
        if skills.is_dir() {
            let plugin = plugins.path().join(plugin_name(project));
            fs::create_dir(&plugin)?;
            std::os::unix::fs::symlink(skills, plugin.join("skills"))?;
            command.arg("--plugin-dir").arg(plugin);
        }
    }
    Ok(plugins)
}

fn catalog(commands: &Value, plugins: &TempDir, cwd: &Path) -> Vec<Skill> {
    let user = env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| env::home_dir().map(|p| p.join(".claude")));
    let mut available = Vec::new();
    for command in commands.as_array().into_iter().flatten() {
        let Some(native) = command["name"].as_str() else {
            continue;
        };
        let (plugin, name) = native.split_once(':').unwrap_or(("", native));
        if name.is_empty()
            || name.contains(['/', ':'])
            || name.contains(char::is_whitespace)
            || name.contains(char::is_control)
            || matches!(name, "." | "..")
        {
            continue;
        }
        let (project, path) = if plugin.is_empty() {
            // Claude deduplicates skills that resolve to the same file under both roots.
            let local = cwd.join(".claude/skills").join(name).join("SKILL.md");
            if local.is_file() {
                (true, local)
            } else if let Some(user) = &user {
                (false, user.join("skills").join(name).join("SKILL.md"))
            } else {
                continue;
            }
        } else {
            let project = plugin == plugin_name(true);
            if !project && plugin != plugin_name(false) {
                continue;
            }
            let Ok(dir) = fs::read_link(plugins.path().join(plugin).join("skills")) else {
                continue;
            };
            (project, dir.join(name).join("SKILL.md"))
        };
        if path.is_file()
            && let Some(path) = path.to_str()
        {
            available.push(Skill {
                name: name.into(),
                native_name: native.into(),
                project,
                path: path.into(),
                description: crate::plain(command["description"].as_str().unwrap_or_default()),
            });
        }
    }
    skills::ranked(available)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClaudeWorkspace {
    pub cwd: String,
    profile: [Option<std::ffi::OsString>; 3],
    device: u64,
    inode: u64,
}

impl std::fmt::Display for ClaudeWorkspace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Claude Code needs workspace approval.")
    }
}

impl std::error::Error for ClaudeWorkspace {}

impl ClaudeWorkspace {
    pub(super) fn authorize(cwd: &str, approval: Option<&Self>) -> Result<Self> {
        ensure!(
            crate::project::resolve(Path::new(cwd))? == cwd,
            "Project changed. Select it again."
        );
        let meta = fs::metadata(cwd)?;
        let current = Self {
            cwd: cwd.into(),
            profile: super::profile(Agent::Claude),
            device: meta.dev(),
            inode: meta.ino(),
        };
        if let Some(approval) = approval {
            ensure!(
                approval == &current,
                "Project or Claude profile changed. Review workspace trust again."
            );
        } else if !saved_trust(Path::new(cwd))? {
            return Err(current.into());
        }
        Ok(current)
    }
}

fn saved_trust(cwd: &Path) -> Result<bool> {
    // Print mode does not prompt. Never let a trusted parent cover a nested checkout.
    let config = env::var_os("CLAUDE_CONFIG_DIR")
        .map(std::path::PathBuf::from)
        .or_else(env::home_dir)
        .context("Cannot locate Claude Code profile")?
        .join(".claude.json");
    let stored = fs::read(config)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    if let Some(settings) = stored {
        for dir in cwd.ancestors() {
            let project = &settings["projects"][dir.to_str().context("Invalid project")?];
            if let Some(accepted) = project["hasTrustDialogAccepted"].as_bool() {
                return Ok(accepted);
            }
            if dir.join(".jj").try_exists()? || dir.join(".git").try_exists()? {
                break;
            }
        }
    }
    Ok(false)
}

fn mode_name(mode: Permission) -> Option<&'static str> {
    match mode {
        Permission::Default => Some("default"),
        Permission::Plan => Some("plan"),
        Permission::AcceptEdits => Some("acceptEdits"),
        Permission::Auto => Some("auto"),
        Permission::DontAsk => Some("dontAsk"),
        Permission::Bypass => Some("bypassPermissions"),
        _ => None,
    }
}

fn reported_mode(value: &Value) -> Permission {
    Permission::choices(Agent::Claude)
        .iter()
        .copied()
        .find(|&mode| mode_name(mode).is_some_and(|name| value == name))
        .unwrap_or(Permission::Unconfirmed)
}

struct Chat {
    rpc: Rpc,
    mode_updates: mpsc::Receiver<Permission>,
    id: String,
    models: Vec<Model>,
    plugins: TempDir,
    commands: Value,
    aliases: std::collections::BTreeMap<String, String>,
}

impl Chat {
    fn start(
        cwd: &str,
        id: &str,
        model: Option<&Model>,
        approval: Option<&ClaudeWorkspace>,
        permission: Permission,
    ) -> Result<(Self, Child, thread::JoinHandle<Result<bool>>)> {
        ClaudeWorkspace::authorize(cwd, approval)?;
        let mut command = super::agent_command(Agent::Claude);
        command.current_dir(cwd).args([
            "--print",
            "--verbose",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--include-partial-messages",
            "--replay-user-messages",
            "--permission-prompts",
            if model.is_some() { "host" } else { "none" },
            "--session-id",
            id,
        ]);
        let plugins = skill_plugins(&mut command, cwd)?;
        let mut registered = None;
        if let Some(model) = model {
            command.args(["--model", &model.id, "--permission-prompt-tool", "stdio"]);
            if let Some(name) = mode_name(permission) {
                command.args([
                    "--permission-mode",
                    if permission == Permission::Default {
                        "manual"
                    } else {
                        name
                    },
                ]);
            }
            if super::parent::enabled() {
                let (server, spec) = super::parent::config(Agent::Claude, id)?;
                command
                    .arg("--mcp-config")
                    .arg(json!({"mcpServers":{(&server.name):spec}}).to_string());
                registered = Some(server);
            }
        } else {
            command.arg("--no-session-persistence");
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Cannot start Claude Code")?;
        let (tx, responses) = mpsc::channel();
        let live = Broadcast::default();
        let (mode_tx, mode_updates) = mpsc::channel();
        let rpc = Rpc {
            permissions: None,
            agent_pid: child.id(),
            stdin: Arc::new(Mutex::new(child.stdin.take().unwrap())),
            responses,
            sequence: 0,
            live: live.clone(),
        };
        let mut chat = Self {
            rpc,
            mode_updates,
            id: id.into(),
            models: Vec::new(),
            commands: Value::Null,
            plugins,
            aliases: Default::default(),
        };
        let output = BufReader::new(child.stdout.take().unwrap());
        let expected = id.to_owned();
        let stdin = Arc::downgrade(&chat.rpc.stdin);
        let reader = thread::spawn(move || -> Result<bool> {
            let mut calls = registered
                .as_ref()
                .map(|s| super::parent::CollectCalls::new(&s.name));
            let mut result_error = false;
            let mut failed = false;
            for line in output.lines() {
                let event: Value = serde_json::from_str(&line?)?;
                if let Some(session) = event.get("session_id") {
                    ensure!(session == &expected, "Claude Code session changed");
                }
                // Control replies can precede every session event. Match request_id and
                // verify the initialized PID on this child's private stdio channel.
                if event["type"] == "control_response" {
                    tx.send((event, failed))?;
                    continue;
                }
                if event["type"] == "control_cancel_request" {
                    live.withdraw(&event["request_id"]);
                    continue;
                }
                if event["type"] == "control_request" {
                    if live.running()
                        && let Some(request) =
                            super::approval::Request::claude(&event, registered.as_ref())
                    {
                        live.enqueue(request);
                    } else if let Some(stdin) = stdin.upgrade() {
                        live.unsupported();
                        let response = denied_request(&event, registered.as_ref());
                        send(
                            &mut *stdin.lock().unwrap(),
                            &json!({"type":"control_response","response":response}),
                        )?;
                    }
                    continue;
                }
                if event["session_id"] != expected {
                    continue;
                }
                if !event["parent_tool_use_id"].is_null() {
                    continue;
                }
                if event["type"] == "system"
                    && let Some(value) = event
                        .get("permissionMode")
                        .or_else(|| event.get("permission_mode"))
                {
                    let _ = mode_tx.send(reported_mode(value));
                }
                if let Some(calls) = &mut calls {
                    calls.claude(&live, &event);
                }
                live.claude(&event);
                match event["type"].as_str() {
                    Some("command_lifecycle") if event["state"] == "queued" => {
                        result_error = false;
                        failed = false;
                        tx.send((event, failed))?;
                    }
                    Some("result") => {
                        result_error = event["is_error"] == true;
                        failed = result_error && event["terminal_reason"] != "aborted_streaming";
                    }
                    _ => {}
                }
            }
            Ok(result_error)
        });
        let mut initialized = chat
            .control(json!({"subtype":"initialize"}))
            .context("Claude Code did not initialize. Check the CLI and its settings.")?
            .0;
        ensure!(
            initialized["pid"] == child.id() && initialized["session_state"] == "idle",
            "Unverified Claude Code process"
        );
        if model.is_some() {
            let actual = reported_mode(&initialized["current_permission_mode"]);
            ensure!(
                permission.accepts(actual),
                "Claude Code permissions changed"
            );
            chat.rpc.permissions = Some(Permissions::live(Agent::Claude, actual));
        }
        chat.commands = initialized["commands"].take();
        let (_, current) = chat.state()?;
        for entry in initialized["models"]
            .as_array()
            .context("Missing Claude Code model catalog")?
        {
            if let Some(id) = entry["resolvedModel"].as_str().filter(|id| !id.is_empty()) {
                // The native alias avoids a provider probe for a full model string.
                if let Some(alias) = entry["value"].as_str().filter(|v| *v != "default") {
                    chat.aliases.insert(id.into(), alias.into());
                }
                let choice = Model {
                    provider: current.provider.clone(),
                    id: id.into(),
                    effort: None,
                };
                let levels = entry["supportedEffortLevels"]
                    .as_array()
                    .filter(|_| entry["supportsEffort"] == true)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str);
                for variant in choice.variants(levels) {
                    if !chat.models.contains(&variant) {
                        chat.models.push(variant);
                    }
                }
            }
        }
        if let Some(model) = model {
            ensure!(
                model.accepts(&current) && chat.models.iter().any(|m| model.accepts(m)),
                "Unconfirmed Claude Code model"
            );
        }
        Ok((chat, child, reader))
    }

    fn control(&mut self, request: Value) -> Result<(Value, bool)> {
        let id = Uuid::new_v4().to_string();
        let command = json!({"type":"control_request","request_id":id,"request":request});
        let (mut event, failed) = self.rpc.exchange(&command, |e| {
            e["type"] == "control_response" && e["response"]["request_id"] == id
        })?;
        ensure!(
            event["response"]["subtype"] == "success",
            "Claude Code rejected control request"
        );
        Ok((event["response"]["response"].take(), failed))
    }

    fn state(&mut self) -> Result<(&'static str, Model)> {
        let (settings, failed) = self.control(json!({"subtype":"get_settings"}))?;
        if let Some(mode) = self.mode_updates.try_iter().last() {
            self.rpc.permissions = Some(Permissions::live(Agent::Claude, mode));
        }
        let applied = &settings["applied"];
        let model = Model {
            provider: applied["apiProvider"]
                .as_str()
                .context("Unknown Claude Code provider")?
                .into(),
            id: applied["model"]
                .as_str()
                .context("Unknown Claude Code model")?
                .into(),
            effort: applied["effort"].as_str().map(str::to_owned),
        };
        let state = if self.rpc.live.running() {
            "working"
        } else if failed {
            "error"
        } else {
            "idle"
        };
        Ok((state, model))
    }

    fn handle(&mut self, stream: UnixStream) -> Result<Option<UnixStream>> {
        let (state, model) = self.state()?;
        let Some((mut stream, action)) = self.rpc.handshake(
            stream,
            Agent::Claude,
            &self.id,
            &self.id,
            state,
            Some(model),
        )?
        else {
            return Ok(None);
        };
        let shown = self.rpc.permissions.clone();
        let (state, current) = self.state()?;
        let cwd = env::current_dir()?;
        let accepted = match action {
            _ if action.checks_permissions() && self.rpc.permissions != shown => false,
            Action::Skills => {
                send(
                    stream.get_mut(),
                    &catalog(&self.commands, &self.plugins, &cwd),
                )?;
                return Ok(None);
            }
            Action::Models => {
                send(stream.get_mut(), &self.models)?;
                return Ok(None);
            }
            Action::End(_) if state != "working" => return Ok(Some(stream.into_inner())),
            Action::SetPermission(next) if super::can_prompt(state) => {
                let mode = mode_name(next).context("Unsupported Claude Code mode")?;
                let permissions = self
                    .rpc
                    .permissions
                    .as_mut()
                    .context("Missing permissions")?;
                permissions.current = Permission::Unconfirmed;
                let (reply, _) =
                    self.control(json!({"subtype":"set_permission_mode","mode":mode}))?;
                let actual = reported_mode(&reply["mode"]);
                self.rpc.permissions = Some(Permissions::live(Agent::Claude, actual));
                actual == next
            }
            Action::SetModel(model)
                if state != "working" && self.models.iter().any(|m| model.accepts(m)) =>
            {
                if !model.same_model(&current) {
                    let alias = self.aliases.get(&model.id).unwrap_or(&model.id);
                    let (response, _) =
                        self.control(json!({"subtype":"set_model","model":alias}))?;
                    ensure!(response["model"] == model.id, "Unconfirmed model");
                }
                // A null override clears the previous model's run-local effort.
                self.control(json!({"subtype":"apply_flag_settings","settings":{"effortLevel":model.effort}}))?;
                ensure!(
                    model.accepts(&self.state()?.1),
                    "Unconfirmed Claude model or effort"
                );
                true
            }
            Action::Prompt {
                mut text,
                model,
                skill,
            } if super::can_prompt(state) && model == current && !text.trim().is_empty() => {
                if let Some(path) = skill {
                    let available = catalog(&self.commands, &self.plugins, &cwd);
                    let Some(command) = skills::slash(Ok(available), &text, &path) else {
                        send(stream.get_mut(), &false)?;
                        return Ok(None);
                    };
                    text = command;
                }
                let uuid = Uuid::new_v4().to_string();
                let prompt = json!({"type":"user","uuid":uuid,"session_id":self.id,"parent_tool_use_id":null,"message":{"role":"user","content":text}});
                self.rpc.exchange(&prompt, |event| {
                    event["type"] == "command_lifecycle"
                        && event["command_uuid"] == uuid
                        && event["state"] == "queued"
                })?;
                true
            }
            Action::Abort if state == "working" => {
                self.control(json!({"subtype":"interrupt"}))?;
                true
            }
            _ => false,
        };
        send(stream.get_mut(), &accepted)?;
        Ok(None)
    }
}

fn denied_request(event: &Value, registered: Option<&super::parent::Registered>) -> Value {
    let id = &event["request_id"];
    let request = &event["request"];
    if request["subtype"] != "can_use_tool" {
        return json!({"subtype":"error","request_id":id,"error":"Unsupported request"});
    }
    // Claude asks the host before forwarding arguments to the MCP server.
    let message = if registered
        .is_some_and(|s| request["tool_name"] == format!("mcp__{}__context", s.name))
        && request["input"] != json!({})
    {
        super::parent::CONTEXT_INPUT
    } else {
        "Unsupported permission request"
    };
    json!({"subtype":"success","request_id":id,"response":{"behavior":"deny","message":message}})
}

fn lookup(cwd: &str, approval: Option<&ClaudeWorkspace>) -> Result<(Vec<Model>, Vec<Skill>)> {
    let (chat, mut child, _) = Chat::start(
        cwd,
        &Uuid::new_v4().to_string(),
        None,
        approval,
        Permission::Native,
    )?;
    let choices = (
        chat.models,
        catalog(&chat.commands, &chat.plugins, Path::new(cwd)),
    );
    drop(chat.rpc);
    ensure!(child.wait()?.success(), "Claude Code catalog lookup failed");
    Ok(choices)
}

pub(super) fn models(cwd: &str, approval: Option<&ClaudeWorkspace>) -> Result<Vec<Model>> {
    Ok(lookup(cwd, approval)?.0)
}

pub(super) fn skills(cwd: &str, approval: Option<&ClaudeWorkspace>) -> Result<Vec<Skill>> {
    Ok(lookup(cwd, approval)?.1)
}

#[test]
fn malformed_context_input_is_denied_before_the_mcp_call() {
    let server = super::parent::Registered {
        name: "maestro_test".into(),
        scope: None,
    };
    let mut event = json!({"request_id":"one","request":{
        "subtype":"can_use_tool","tool_name":"mcp__maestro_test__context","input":{"request":{}}
    }});
    assert!(super::approval::Request::claude(&event, Some(&server)).is_none());
    let denial = denied_request(&event, Some(&server));
    assert_eq!(denial["response"]["behavior"], "deny");
    assert_eq!(denial["response"]["message"], super::parent::CONTEXT_INPUT);
    assert_ne!(denied_request(&event, None), denial);
    event["request"]["input"] = json!({});
    let valid = super::approval::Request::claude(&event, Some(&server)).unwrap();
    assert_eq!(valid.review.choices, ["Decline", "Allow once"]);
    assert_eq!(
        valid.replies[1]["response"]["response"]["updatedInput"],
        json!({})
    );
}

pub fn serve(id: &str, model: Model) -> Result<()> {
    nix::unistd::setsid()?;
    local::socket(Agent::Claude, id)?;
    let cwd = env::current_dir()?;
    let permission = Permission::receive(Agent::Claude)?;
    let approval: ClaudeWorkspace = super::receive(&mut std::io::stdin().lock())?;
    let (mut chat, child, reader) = Chat::start(
        cwd.to_str().context("Invalid project")?,
        id,
        Some(&model),
        Some(&approval),
        permission,
    )?;
    super::supervise(
        child,
        Agent::Claude,
        id,
        id,
        move |stream| chat.handle(stream),
        |status| {
            // After stdin EOF, Claude exits 1 for an error result, including an interrupted turn.
            let result_error = reader
                .join()
                .map_err(|_| anyhow::anyhow!("Claude Code stream failed"))??;
            let ended = status.success() || (status.code() == Some(1) && result_error);
            Ok(ended)
        },
    )
}
