use std::{
    env,
    io::{self, BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
};

use anyhow::{Result, ensure};
use serde_json::{Value, json};

use super::{Action, Status, TIMEOUT, local, receive, send, task::tools};
use crate::Agent;

// Do not change tool catalogs or system prompts for ordinary chats while
// delegation and native permission handling are still being verified.
pub(super) fn enabled() -> bool {
    env::var("MAESTRO_AGENT_TOOLS").is_ok_and(|value| value == "1")
}

pub(super) const CONTEXT_INPUT: &str =
    "Maestro context takes no arguments. Use {} without a request field.";

pub(super) struct Registered {
    pub name: String,
    pub scope: Option<tools::Scope>,
}

impl Registered {
    pub fn review(&self, name: &str, args: &Value) -> Option<String> {
        if name == "context" && args == &json!({}) {
            let shared = if self.scope.is_some() {
                "agent, model, effort and authorized delegation scope including file paths"
            } else {
                "agent, model, effort and delegation availability"
            };
            return Some(format!(
                "Read Maestro context\nShare this chat's {shared} with the current agent."
            ));
        }
        self.scope.as_ref()?.describe(name, args)
    }
}

pub(super) fn config(agent: Agent, worker: &str) -> Result<(Registered, Value)> {
    let path = local::socket(agent, worker)?;
    // A fixed server name could merge with a native server's configuration.
    let name = format!("maestro_{}", &worker[..8]);
    let mut args = vec![json!("agent-tools"), json!(path)];
    let scope = tools::Scope::load();
    if scope.is_some() {
        args.push(json!("--tasks"));
    }
    let spec = json!({"command":env::current_exe()?, "args":args});
    Ok((Registered { name, scope }, spec))
}

pub(super) fn pi(command: &mut Command, worker: &str) -> Result<()> {
    // Pi has no per-session MCP config flag. Use its normal shell tool without
    // enabling shell access or modifying the user's agent directory.
    let mut instruction = String::from(concat!(
        "If asked about this Maestro chat's agent, model or effort and bash is available, run exactly: ",
        r#"exec "$MAESTRO_BIN" agent-tools "$MAESTRO_SOCKET" --context"#,
    ));
    if tools::Scope::load().is_some() {
        instruction.push_str(r#"
For requested delegation, check --context first. Use bash to call each Maestro tool with a single JSON line on stdin using a quoted heredoc, e.g.
exec "$MAESTRO_BIN" agent-tools "$MAESTRO_SOCKET" --call <<'MAESTRO'
{"name":"collect","arguments":{"request":"<uuid>"}}
MAESTRO
Tools: "#);
        instruction.push_str(&json!(tools::catalog()).to_string());
    }
    command
        .env("MAESTRO_BIN", env::current_exe()?)
        .env("MAESTRO_SOCKET", local::socket(Agent::Pi, worker)?)
        .args(["--append-system-prompt", &instruction]);
    Ok(())
}

#[cfg(target_os = "macos")]
fn parent_pid(pid: u32) -> Result<u32> {
    let output = Command::new("/bin/ps")
        .env_clear()
        .args(["-p", &pid.to_string(), "-o", "ppid="])
        .output()?;
    ensure!(output.status.success(), "Unknown tool process");
    Ok(std::str::from_utf8(&output.stdout)?.trim().parse()?)
}

#[cfg(target_os = "linux")]
fn parent_pid(pid: u32) -> Result<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    Ok(status
        .lines()
        .find_map(|s| s.strip_prefix("PPid:"))
        .ok_or_else(|| anyhow::anyhow!("Unknown tool process"))?
        .trim()
        .parse()?)
}

pub(super) fn authorize(stream: &UnixStream, agent_pid: u32) -> Result<()> {
    let peer = local::peer_pid(stream)?;
    ensure!(parent_pid(peer)? == agent_pid, "Unrelated tool process");
    Ok(())
}

fn invoke(socket: &Path, params: &Value) -> Result<Value> {
    let agent = nix::unistd::getppid().as_raw();
    ensure!(agent > 1, "Detached tool");
    let stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let worker = local::peer_pid(&stream)?;
    ensure!(parent_pid(agent as u32)? == worker, "Wrong worker");
    let mut stream = BufReader::new(stream);
    let status: Status = receive(&mut stream)?;
    ensure!(
        status.pid == worker && crate::is_conversation_id(&status.id),
        "Invalid worker"
    );
    if params["name"] == "context" {
        send(stream.get_mut(), &Action::ParentContext)?;
    } else {
        stream
            .get_ref()
            .set_read_timeout(Some(std::time::Duration::from_secs(220)))?;
        send(stream.get_mut(), &Action::ParentTool(params.clone()))?;
    }
    let response: Value = receive(&mut stream)?;
    ensure!(response.is_object(), "Unverified tool");
    Ok(response)
}

pub(super) fn valid(params: &Value, tasks: bool) -> bool {
    let Some(fields) = params.as_object() else {
        return false;
    };
    if fields
        .keys()
        .any(|key| !matches!(key.as_str(), "name" | "arguments" | "_meta"))
    {
        return false;
    }
    match params["name"].as_str() {
        Some("context") => params
            .get("arguments")
            .is_none_or(|args| args == &json!({})),
        Some(name) if tasks => tools::valid(name, &params["arguments"]),
        _ => false,
    }
}

fn reply(
    request: &Value,
    ready: &mut bool,
    tasks: bool,
    call: impl FnOnce() -> Result<Value>,
) -> Option<Value> {
    let id = request.get("id")?;
    let error = |code: i32, message: &str| json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}});
    if request["jsonrpc"] != "2.0" || !(id.is_string() || id.is_i64()) {
        return Some(error(-32600, "Invalid request"));
    }
    let params = &request["params"];
    let result = match request["method"].as_str().unwrap_or_default() {
        "initialize" if !*ready => {
            *ready = true;
            json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}},
                "serverInfo":{"name":"maestro","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" if *ready => {
            let mut catalog = vec![json!({
                "name":"context","description":format!("Inspect this chat's agent, model, effort and delegation scope. {CONTEXT_INPUT}"),
                "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
                "annotations":{"readOnlyHint":true}
            })];
            if tasks {
                catalog.extend(tools::catalog());
            }
            json!({"tools":catalog})
        }
        "tools/call" if *ready => {
            if !valid(params, tasks) {
                let message = if params["name"] == "context" {
                    CONTEXT_INPUT
                } else {
                    "Invalid Maestro tool or arguments"
                };
                return Some(error(-32602, message));
            }
            let (text, failed) = match call() {
                Ok(data) => (data.to_string(), data.get("error").is_some()),
                Err(_) => ("Cannot verify this Maestro chat.".into(), true),
            };
            json!({"content":[{"type":"text","text":text}],"isError":failed})
        }
        _ => return Some(error(-32601, "Unsupported method")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn serve(socket: &Path, once: bool, tasks: bool, call: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    if once {
        return send(&mut out, &invoke(socket, &json!({"name":"context"}))?);
    }
    if call {
        let params: Value = receive(&mut io::stdin().lock())?;
        ensure!(valid(&params, true), "Invalid tool or arguments");
        return send(&mut out, &invoke(socket, &params)?);
    }
    let mut ready = false;
    for line in io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        if let Some(response) = reply(&request, &mut ready, tasks, || {
            invoke(socket, &request["params"])
        }) {
            send(&mut out, &response)?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_peer_must_be_a_direct_child_of_the_managed_agent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("tools");
        let listener = std::os::unix::net::UnixListener::bind(&path)?;
        let _client = UnixStream::connect(&path)?;
        let (peer, _) = listener.accept()?;
        authorize(&peer, nix::unistd::getppid().as_raw() as u32)?;
        assert!(authorize(&peer, std::process::id()).is_err());
        Ok(())
    }

    #[test]
    fn only_a_scoped_context_request_can_reach_the_worker() {
        let mut ready = false;
        let mut request = json!({"id":4,"jsonrpc":"2.0","method":"tools/call","params":{"name":"context","arguments":{}}});
        let denied = || -> Result<Value> { panic!("unexpected worker access") };
        let reject = |m: &Value, ready: &mut bool| {
            assert!(
                reply(m, ready, false, denied)
                    .unwrap()
                    .get("error")
                    .is_some()
            );
        };
        reject(&request, &mut ready);
        let init = json!({"id":"init","jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":"2025-06-18"}});
        assert!(
            reply(&init, &mut ready, false, denied).unwrap()["result"]["capabilities"]["tools"]
                .is_object()
        );
        let mut other = request.clone();
        other["params"]["arguments"] = json!({"request":{}});
        let invalid = reply(&other, &mut ready, true, denied).unwrap();
        assert_eq!(invalid["error"]["code"], -32602);
        assert!(
            invalid["error"]["message"]
                .as_str()
                .unwrap()
                .contains("no arguments")
        );
        other["params"]["arguments"] = json!({"parent":"unrelated"});
        reject(&other, &mut ready);
        other["params"] = json!({"name":"delegate"});
        reject(&other, &mut ready);
        let response = reply(&request, &mut ready, false, || {
            anyhow::bail!("private path")
        })
        .unwrap();
        assert_eq!(response["result"]["isError"], true);
        assert!(!response.to_string().contains("private path"));
        let response = reply(&request, &mut ready, false, || Ok(json!({"agent":"pi"}))).unwrap();
        assert_eq!(response["id"], 4);
        assert_eq!(
            response["result"]["content"][0]["text"],
            r#"{"agent":"pi"}"#
        );
        request.as_object_mut().unwrap().remove("id");
        assert!(reply(&request, &mut ready, false, denied).is_none());
    }
}
