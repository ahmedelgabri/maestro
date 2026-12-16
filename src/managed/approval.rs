use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
pub struct Review {
    pub details: String,
    pub patch: Option<String>,
    pub choices: Vec<String>,
}

// Only the opaque ticket goes in a live frame. Native inputs and responses stay in the worker.
pub(super) struct Request {
    pub ticket: String,
    pub native: Value,
    pub item: Option<String>,
    pub review: Review,
    pub replies: Vec<Value>,
    pub expires: Option<Instant>,
    pub local: Option<std::sync::mpsc::Sender<bool>>,
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str().filter(|s| !s.trim().is_empty())
}

fn patch(prefix: char, text: &str) -> String {
    text.split('\n')
        .map(|s| format!("{prefix}{s}"))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Request {
    fn new(native: &Value, details: String) -> Self {
        Self {
            ticket: Uuid::new_v4().to_string(),
            native: native.clone(),
            item: None,
            review: Review {
                details,
                patch: None,
                choices: Vec::new(),
            },
            replies: Vec::new(),
            expires: None,
            local: None,
        }
    }

    fn option(&mut self, label: &str, reply: Value) {
        self.review.choices.push(label.into());
        self.replies.push(reply);
    }

    pub fn local(details: String, reply: std::sync::mpsc::Sender<bool>) -> Self {
        let mut request = Self::new(&json!({"local":Uuid::new_v4().to_string()}), details);
        request.local = Some(reply);
        request.option("Decline", Value::Null);
        request.option("Allow once", Value::Null);
        request
    }

    pub fn pi(event: &Value) -> Option<Self> {
        let id = field(event, "id")?;
        let title = field(event, "title")?;
        let mut request = Self::new(&event["id"], format!("Pi extension · {title}"));
        if let Some(timeout) = event.get("timeout") {
            request.expires =
                Some(Instant::now().checked_add(Duration::from_millis(timeout.as_u64()?))?);
        }
        match event["method"].as_str()? {
            "confirm" => {
                request
                    .review
                    .details
                    .push_str(&format!("\n{}", event["message"].as_str()?));
                for (choice, confirmed) in [("Decline", false), ("Confirm", true)] {
                    request.option(
                        choice,
                        json!({"type":"extension_ui_response","id":id,"confirmed":confirmed}),
                    );
                }
            }
            "select" => {
                request.option(
                    "Cancel",
                    json!({"type":"extension_ui_response","id":id,"cancelled":true}),
                );
                for value in event["options"].as_array()? {
                    let label = value.as_str()?;
                    if label.trim().is_empty() || label.contains(char::is_control) {
                        return None;
                    }
                    request.option(
                        label,
                        json!({"type":"extension_ui_response","id":id,"value":label}),
                    );
                }
            }
            _ => return None,
        }
        Some(request)
    }

    fn agy_command(tool: &Value) -> Option<String> {
        let input = &tool["rawInput"];
        // The summary is not the command. Do not consent to hidden arguments.
        if input.as_object()?.keys().any(|k| {
            !matches!(
                k.as_str(),
                "CommandLine" | "Cwd" | "WaitMsBeforeAsync" | "SafeToAutoRun" | "toolSummary"
            )
        }) {
            return None;
        }
        let mut details = format!("Run command\n$ {}", field(input, "CommandLine")?);
        if input.get("Cwd").is_some() {
            details.push_str(&format!("\nDirectory: {}", field(input, "Cwd")?));
        }
        Some(details)
    }

    pub fn antigravity(
        event: &Value,
        active: &str,
        previous: Option<&[crate::history::worker::Change]>,
        registered: Option<&super::parent::Registered>,
    ) -> Option<Self> {
        let id = &event["id"];
        if !id.is_string() && !id.is_i64() {
            return None;
        }
        let params = &event["params"];
        let tool = &params["toolCall"];
        let mut request = match (active, tool["kind"].as_str()?) {
            (_, "execute")
                if tool["name"] == "call_mcp_tool"
                    && tool["args"]["ToolName"] == active
                    && tool["status"] == "pending" =>
            {
                Self::new(id, registered?.review(active, &tool["args"]["Arguments"])?)
            }
            ("command", "execute") => Self::new(id, Self::agy_command(tool)?),
            ("edit", "edit") => {
                let mut request = Self::new(id, "Change files".into());
                request.review.patch = Some(super::antigravity::proposed_patch(tool, previous)?);
                request
            }
            _ => return None,
        };
        request.item = Some(field(tool, "toolCallId")?.into());
        let options = params["options"].as_array()?;
        for (kind, label) in [("reject_once", "Decline"), ("allow_once", "Allow once")] {
            let mut matching = options.iter().filter(|o| o["kind"] == kind);
            let option = field(matching.next()?, "optionId")?;
            if matching.next().is_some()
                || options.iter().filter(|o| o["optionId"] == option).count() != 1
            {
                return None;
            }
            request.option(
                label,
                json!({
                    "jsonrpc":"2.0","id":id,
                    "result":{"outcome":{"outcome":"selected","optionId":option}}
                }),
            );
        }
        Some(request)
    }

    pub fn claude(event: &Value, registered: Option<&super::parent::Registered>) -> Option<Self> {
        let id = field(event, "request_id")?;
        let req = &event["request"];
        let input = &req["input"];
        if req["subtype"] != "can_use_tool"
            || !req["agent_id"].is_null()
            || !event["parent_tool_use_id"].is_null()
        {
            return None;
        }
        let tool = field(req, "tool_name")?;
        let mut details = match tool {
            "Bash" => format!("Run command\n$ {}", field(input, "command")?),
            "Read" => format!("Read file\n{}", field(input, "file_path")?),
            "Edit" => {
                let mode = if input["replace_all"] == true {
                    "Replace all"
                } else {
                    "Edit"
                };
                format!(
                    "{mode} · {}\n{}\n{}",
                    field(input, "file_path")?,
                    patch('-', input["old_string"].as_str()?),
                    patch('+', input["new_string"].as_str()?)
                )
            }
            "Write" => format!(
                "Write entire file (may overwrite)\n{}\n{}",
                field(input, "file_path")?,
                patch('+', input["content"].as_str()?)
            ),
            _ => {
                let server = registered?;
                let name = tool.strip_prefix(&format!("mcp__{}__", server.name))?;
                server.review(name, input)?
            }
        };
        if let Some(path) = field(req, "blocked_path") {
            details.push_str(&format!("\nBlocked path: {path}"));
        }
        if input["dangerouslyDisableSandbox"] == true {
            details.push_str("\nOutside the sandbox");
        }
        if input["run_in_background"] == true {
            details.push_str("\nRun in background");
        }
        let mut request = Self::new(&event["request_id"], details);
        let reply = |body: Value| json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":body}});
        request.option(
            "Decline",
            reply(json!({"behavior":"deny","message":"User declined this request."})),
        );
        request.option(
            "Allow once",
            reply(json!({"behavior":"allow","updatedInput":input})),
        );
        Some(request)
    }

    fn files(changes: &Value) -> Option<String> {
        let mut text = String::new();
        for change in changes.as_array()? {
            let kind = &change["kind"];
            let path = field(change, "path")?;
            let diff = change["diff"].as_str()?;
            let content = match field(kind, "type")? {
                "add" => patch('+', diff),
                "delete" => patch('-', diff),
                "update" => diff.into(),
                _ => return None,
            };
            let rename = field(kind, "move_path").map_or(String::new(), |p| format!(" → {p}"));
            text.push_str(&format!("\n{path}{rename}\n{content}"));
        }
        if text.is_empty() {
            return None;
        }
        Some(text)
    }

    pub fn revise(&mut self, changes: &Value) {
        self.ticket = Uuid::new_v4().to_string();
        self.review.patch = Self::files(changes);
        if self.review.patch.is_none() {
            self.review.details = "Cannot verify the updated patch. Decline this request.".into();
            self.review.choices.truncate(1);
            self.replies.truncate(1);
        }
    }

    pub fn codex_mcp(event: &Value, server: &super::parent::Registered) -> Option<Self> {
        let id = &event["id"];
        let params = &event["params"];
        let meta = &params["_meta"];
        if (!id.is_i64() && !id.is_string())
            || params["serverName"] != server.name
            || !params["environmentId"].is_null()
            || params["mode"] != "form"
            || params["requestedSchema"] != json!({"type":"object","properties":{}})
            || meta["codex_approval_kind"] != "mcp_tool_call"
            || !meta["source"].is_null()
            || !meta["codex_requires_user_input"].is_null()
        {
            return None;
        }
        // Display the validated arguments, never the server's message or abbreviated fields.
        let details = server.review(field(meta, "tool_name")?, &meta["tool_params"])?;
        let mut request = Self::new(id, details);
        for (choice, action) in [("Decline", "decline"), ("Allow once", "accept")] {
            request.option(choice, json!({"id":id,"result":{"action":action}}));
        }
        Some(request)
    }

    pub fn codex(event: &Value, changes: Option<&Value>) -> Option<Self> {
        let id = &event["id"];
        if !id.is_i64() && !id.is_string() {
            return None;
        }
        let params = &event["params"];
        let item = field(params, "itemId")?;
        let mut proposed = None;
        let mut details = match event["method"].as_str()? {
            "item/commandExecution/requestApproval" => {
                if (!params["kind"].is_null() && params["kind"] != "command")
                    || !params["additionalPermissions"].is_null()
                {
                    return None;
                }
                let mut text = match field(params, "command") {
                    Some(command) => format!("Run command\n$ {command}"),
                    None if params["networkApprovalContext"].is_object() => "Network access".into(),
                    _ => return None,
                };
                if let Some(dir) = field(params, "cwd") {
                    text.push_str(&format!("\nDirectory: {dir}"));
                }
                if let Some(env) = field(params, "environmentId") {
                    text.push_str(&format!("\nEnvironment: {env}"));
                }
                if !params["networkApprovalContext"].is_null() {
                    let net = &params["networkApprovalContext"];
                    text.push_str(&format!(
                        "\nNetwork: {}://{}",
                        field(net, "protocol")?,
                        field(net, "host")?
                    ));
                }
                text
            }
            "item/fileChange/requestApproval" if params["grantRoot"].is_null() => {
                proposed = Some(Self::files(changes?)?);
                "Change files".into()
            }
            _ => return None,
        };
        if let Some(reason) = field(params, "reason") {
            details.push_str(&format!("\nReason: {reason}"));
        }
        let mut request = Self::new(id, details);
        request.item = Some(item.into());
        request.review.patch = proposed;
        let available = |decision: &str| {
            params["availableDecisions"].is_null()
                || params["availableDecisions"]
                    .as_array()
                    .is_some_and(|options| options.iter().any(|d| d == decision))
        };
        // Codex can offer only cancel (interrupt the turn), not decline (continue the turn).
        let reject = if available("decline") {
            ("Decline", "decline")
        } else if available("cancel") {
            ("Cancel turn", "cancel")
        } else {
            return None;
        };
        for (choice, decision) in [
            reject,
            ("Allow once", "accept"),
            ("Allow for this session", "acceptForSession"),
        ] {
            if !available(decision) {
                continue;
            }
            request.option(choice, json!({"id":id,"result":{"decision":decision}}));
        }
        Some(request)
    }
}
