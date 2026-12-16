use std::{
    collections::{BTreeMap, VecDeque},
    io::{self, BufRead, BufReader},
    os::unix::net::UnixStream,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Action, Review, approval::Request, send, verified_channel};
use crate::{Session, plain};

#[derive(Default, Deserialize, Serialize)]
pub struct Preview {
    pub running: bool,
    pub text: String,
    pub started: Option<u64>,
    pub activity: String,
    pub saved: u64,
    pub ticket: Option<String>,
    #[serde(default)]
    pub unsupported: bool,
}

#[derive(Default)]
struct Progress {
    turn: u64,
    task: Option<super::completion::Turn>,
    assignments: BTreeMap<String, super::Assignment>,
    receipts: BTreeMap<String, (String, rusqlite::Connection)>,
    version: u64,
    requests: VecDeque<Request>,
    unsupported: bool,
    running: bool,
    saved: u64,
    started: Option<u64>,
    blocks: BTreeMap<u64, String>,
    tools: BTreeMap<String, String>,
    retry: Option<u64>,
}

impl Progress {
    fn begin_turn(&mut self) {
        self.turn += 1;
        self.running = true;
        self.receipts.clear();
        self.unsupported = false;
    }

    fn end_turn(&mut self) {
        self.running = false;
        self.receipts.clear();
        self.requests.clear();
    }

    fn apply(&mut self, event: &Value) -> bool {
        if let Some(task) = &mut self.task {
            task.pi(event);
        }
        match event["type"].as_str() {
            Some("response")
                if event["command"] == "prompt"
                    && event["data"]["disposition"] == "handled"
                    && !self.running =>
            {
                self.requests.clear();
            }
            Some("agent_start" | "turn_start" | "agent_settled") => {
                match event["type"].as_str() {
                    Some("agent_start") => self.begin_turn(),
                    Some("agent_settled") => self.end_turn(),
                    _ => self.running = true,
                }
                self.started = None;
                self.blocks.clear();
                self.tools.clear();
                self.retry = None;
                self.saved += 1;
            }
            Some("message_start") if event["message"]["role"] == "assistant" => {
                self.started = event["message"]["timestamp"].as_u64();
                self.blocks.clear();
            }
            Some("message_update") if self.started.is_some() => {
                let update = &event["assistantMessageEvent"];
                let Some(i) = update["contentIndex"].as_u64() else {
                    return false;
                };
                match update["type"].as_str() {
                    Some("text_delta") => {
                        let Some(text) = update["delta"].as_str() else {
                            return false;
                        };
                        self.blocks.entry(i).or_default().push_str(text);
                    }
                    Some("text_end") => {
                        let Some(text) = update["content"].as_str() else {
                            return false;
                        };
                        self.blocks.insert(i, text.to_owned());
                    }
                    _ => return false,
                }
            }
            Some("message_end") => {
                if event["message"]["role"] == "assistant" {
                    self.started = None;
                    self.blocks.clear();
                }
                self.saved += 1;
            }
            Some("tool_execution_start") => {
                let Some(id) = event["toolCallId"].as_str() else {
                    return false;
                };
                let name = event["toolName"].as_str().unwrap_or("tool");
                self.tools.insert(id.into(), plain(name));
            }
            Some("tool_execution_end") => {
                let Some(id) = event["toolCallId"].as_str() else {
                    return false;
                };
                self.tools.remove(id);
            }
            Some("auto_retry_start") => self.retry = event["attempt"].as_u64(),
            Some("auto_retry_end") => self.retry = None,
            _ => return false,
        }
        self.version += 1;
        true
    }

    fn claude(&mut self, event: &Value) -> bool {
        if let Some(task) = &mut self.task {
            task.claude(event);
        }
        match event["type"].as_str() {
            Some("command_lifecycle") if event["state"] == "queued" => {
                self.begin_turn();
                self.saved += 1;
            }
            Some("system") if event["subtype"] == "api_retry" => {
                self.retry = event["attempt"].as_u64();
            }
            Some("stream_event") => {
                let part = &event["event"];
                match part["type"].as_str() {
                    Some("message_start") => {
                        self.blocks.clear();
                        self.tools.clear();
                        self.retry = None;
                    }
                    Some("content_block_delta") if part["delta"]["type"] == "text_delta" => {
                        let (Some(index), Some(text)) =
                            (part["index"].as_u64(), part["delta"]["text"].as_str())
                        else {
                            return false;
                        };
                        self.blocks.entry(index).or_default().push_str(text);
                    }
                    Some("content_block_start") if part["content_block"]["type"] == "tool_use" => {
                        let tool = &part["content_block"];
                        let (Some(id), Some(name)) = (tool["id"].as_str(), tool["name"].as_str())
                        else {
                            return false;
                        };
                        self.tools.insert(id.into(), plain(name));
                    }
                    _ => return false,
                }
            }
            Some("assistant") => {
                self.blocks.clear();
                self.saved += 1;
            }
            Some("user") => {
                if let Some(parts) = event["message"]["content"].as_array() {
                    for part in parts {
                        if let Some(id) = part["tool_use_id"].as_str() {
                            self.tools.remove(id);
                        }
                    }
                }
                self.saved += 1;
            }
            Some("result") => {
                self.end_turn();
                self.retry = None;
                self.tools.clear();
                self.blocks.clear();
                self.saved += 1;
            }
            _ => return false,
        }
        self.version += 1;
        true
    }

    fn codex(&mut self, event: &Value) -> bool {
        if let Some(task) = &mut self.task {
            task.codex(event);
        }
        let params = &event["params"];
        match event["method"].as_str() {
            Some("turn/started" | "turn/completed") => {
                if event["method"] == "turn/started" {
                    self.requests.clear();
                    self.begin_turn();
                } else {
                    self.end_turn();
                }
                self.tools.clear();
                self.blocks.clear();
                self.saved += 1;
            }
            Some("item/agentMessage/delta") => {
                let Some(delta) = params["delta"].as_str() else {
                    return false;
                };
                self.blocks.entry(0).or_default().push_str(delta);
            }
            Some("item/started" | "item/completed") => {
                let item = &params["item"];
                let Some(id) = item["id"].as_str() else {
                    return false;
                };
                if event["method"] == "item/completed" {
                    if item["type"] == "agentMessage" {
                        self.blocks.clear();
                    }
                    self.tools.remove(id);
                    self.saved += 1;
                } else {
                    let name = match item["type"].as_str() {
                        Some("commandExecution") => "command",
                        Some("fileChange") => "edit",
                        Some("mcpToolCall" | "dynamicToolCall") => "tool",
                        Some("webSearch") => "search",
                        _ => return false,
                    };
                    self.tools.insert(id.into(), name.into());
                }
            }
            _ => return false,
        }
        self.version += 1;
        true
    }

    fn preview(&self) -> Preview {
        let activity = if let Some(attempt) = self.retry {
            format!("retry {attempt}")
        } else {
            self.tools
                .values()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let text = self
            .blocks
            .values()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        Preview {
            running: self.running,
            text: crate::plain_lines(&text),
            activity,
            started: self.started,
            saved: self.saved,
            ticket: self.requests.front().map(|r| r.ticket.clone()),
            unsupported: self.unsupported,
        }
    }
}

#[derive(Clone, Default)]
pub(super) struct Broadcast(Arc<(Mutex<Progress>, Condvar)>);

impl Broadcast {
    fn change_requests<T>(&self, change: impl FnOnce(&mut VecDeque<Request>) -> T) -> T {
        let (state, changed) = &*self.0;
        let mut current = state.lock().unwrap();
        let previous = current.requests.front().map(|r| r.ticket.clone());
        current
            .requests
            .retain(|r| r.expires.is_none_or(|t| Instant::now() < t));
        let result = change(&mut current.requests);
        if current.requests.front().map(|r| &r.ticket) != previous.as_ref() {
            current.version += 1;
            changed.notify_all();
        }
        result
    }

    pub fn enqueue(&self, request: Request) {
        self.change_requests(|queue| {
            if queue.iter().any(|r| r.native == request.native) {
                queue.retain(|r| r.native != request.native);
            } else {
                queue.push_back(request);
            }
        });
    }

    pub fn cancel_requests(&self, item: Option<&str>) -> Vec<Value> {
        self.change_requests(|queue| {
            let mut ids = Vec::new();
            queue.retain(|request| {
                if item.is_none() || request.item.as_deref() == item {
                    if request.local.is_none() {
                        ids.push(request.native.clone());
                    }
                    false
                } else {
                    true
                }
            });
            ids
        })
    }

    pub fn withdraw(&self, native: &Value) {
        self.change_requests(|q| q.retain(|r| &r.native != native));
    }

    pub fn revise_patch(&self, item: &str, changes: &Value) {
        self.change_requests(|q| {
            for request in q
                .iter_mut()
                .filter(|r| r.item.as_deref() == Some(item) && r.review.patch.is_some())
            {
                request.revise(changes);
            }
        });
    }

    pub fn finish_item(&self, item: &str) {
        self.change_requests(|q| q.retain(|r| r.item.as_deref() != Some(item)));
    }

    pub fn unsupported(&self) {
        let (state, changed) = &*self.0;
        let mut current = state.lock().unwrap();
        current.unsupported = true;
        current.version += 1;
        changed.notify_all();
    }

    pub fn blocked(&self) -> bool {
        self.change_requests(|q| !q.is_empty())
    }

    pub fn review(&self, ticket: &str) -> Option<Review> {
        self.change_requests(|q| {
            q.front()
                .filter(|r| r.ticket == ticket)
                .map(|r| r.review.clone())
        })
    }

    pub fn answer(&self, ticket: &str, choice: usize) -> Option<Value> {
        // Consume before writing: an uncertain reply must never be replayed by a second TUI.
        self.change_requests(|q| {
            let request = q.front()?;
            if request.ticket != ticket || choice >= request.replies.len() {
                return None;
            }
            let mut answer = q.pop_front()?;
            if let Some(local) = answer.local {
                local.send(choice == 1).ok()?;
                return Some(Value::Null);
            }
            Some(answer.replies.swap_remove(choice))
        })
    }

    pub fn ask(&self, details: String) -> bool {
        let (send, receive) = std::sync::mpsc::channel();
        let request = Request::local(details, send);
        let id = request.native.clone();
        self.enqueue(request);
        let allowed = receive
            .recv_timeout(Duration::from_secs(90))
            .unwrap_or(false);
        self.withdraw(&id);
        allowed
    }

    pub fn expect_receipt(
        &self,
        turn: Option<u64>,
        request: String,
        parent: String,
        db: rusqlite::Connection,
    ) -> Result<()> {
        let mut current = self.0.0.lock().unwrap();
        anyhow::ensure!(
            current.running && Some(current.turn) == turn,
            "Parent turn ended"
        );
        current.receipts.insert(request, (parent, db));
        Ok(())
    }

    pub fn received_content(&self, request: &str, content: &Value) {
        if let Some([part]) = content.as_array().map(Vec::as_slice)
            && part["type"] == "text"
            && let Some(text) = part["text"].as_str()
        {
            self.received(request, text);
        }
    }

    pub fn received(&self, request: &str, text: &str) {
        let Ok(result) = serde_json::from_str::<Value>(text) else {
            return;
        };
        // A parallel status check can finish after the actual claim.
        if result["request_id"] != request || !result["attempt"].is_string() {
            return;
        }
        let mut current = self.0.0.lock().unwrap();
        if current.running
            && let Some((parent, db)) = current.receipts.remove(request)
        {
            drop(current);
            // Any mismatch or write failure leaves the durable claim uncertain.
            let _ = super::task::acknowledge(&db, &parent, request, result);
        }
    }

    pub fn remember(&self, worker: String, assignment: super::Assignment) {
        self.0
            .0
            .lock()
            .unwrap()
            .assignments
            .insert(worker, assignment);
    }

    pub fn assignment(&self, worker: &str) -> Option<super::Assignment> {
        self.0.0.lock().unwrap().assignments.get(worker).cloned()
    }

    pub fn arm_task(&self) -> bool {
        let mut progress = self.0.0.lock().unwrap();
        if progress.task.is_some() {
            return false;
        }
        progress.task = Some(Default::default());
        true
    }

    pub fn completion(&self) -> Option<super::completion::Completion> {
        self.0.0.lock().unwrap().task.as_ref()?.result.clone()
    }

    pub fn complete_antigravity(&self, event: &Value, text: &str) {
        if let Some(task) = &mut self.0.0.lock().unwrap().task {
            task.antigravity(event, text);
        }
    }

    pub fn update(&self, event: &Value) {
        let (state, changed) = &*self.0;
        if state.lock().unwrap().apply(event) {
            changed.notify_all();
        }
    }

    pub fn active_turn(&self) -> Option<u64> {
        let progress = self.0.0.lock().unwrap();
        progress.running.then_some(progress.turn)
    }

    pub fn running(&self) -> bool {
        self.0.0.lock().unwrap().running
    }

    pub fn claude(&self, event: &Value) {
        let (state, changed) = &*self.0;
        if state.lock().unwrap().claude(event) {
            changed.notify_all();
        }
    }

    pub fn codex(&self, event: &Value) {
        let (state, changed) = &*self.0;
        if state.lock().unwrap().codex(event) {
            changed.notify_all();
        }
    }

    pub fn antigravity(
        &self,
        running: bool,
        saved: usize,
        delta: &str,
        tools: &BTreeMap<String, String>,
    ) {
        let (state, changed) = &*self.0;
        let mut current = state.lock().unwrap();
        if running && !current.running {
            current.begin_turn();
        }
        if !running {
            current.end_turn();
        }
        if !running || current.saved != saved as u64 {
            current.blocks.clear();
        }
        if !delta.is_empty() {
            current.blocks.entry(0).or_default().push_str(delta);
        }
        current.tools.clone_from(tools);
        current.saved = saved as u64;
        current.version += 1;
        changed.notify_all();
    }

    pub fn subscribe(&self, mut stream: UnixStream) {
        // Slow readers must not block Pi's stdout, or accumulate a queue of obsolete frames.
        let shared = self.clone();
        thread::spawn(move || {
            let (state, changed) = &*shared.0;
            let mut last = None;
            loop {
                let frame = {
                    let (current, _) = changed
                        .wait_timeout_while(state.lock().unwrap(), Duration::from_secs(3), |s| {
                            Some(s.version) == last
                        })
                        .unwrap();
                    if Some(current.version) == last {
                        None
                    } else {
                        last = Some(current.version);
                        Some(current.preview())
                    }
                };
                // A heartbeat also detects a reader that closed an idle chat.
                if send(&mut stream, &frame).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        });
    }
}

pub struct Watch {
    input: BufReader<UnixStream>,
    partial: Vec<u8>,
}

impl Watch {
    pub fn open(target: &Session) -> Result<Self> {
        let mut input = verified_channel(target)?;
        send(input.get_mut(), &Action::Watch)?;
        input.get_mut().set_nonblocking(true)?;
        Ok(Self {
            input,
            partial: Vec::new(),
        })
    }

    pub fn ready(&mut self) -> bool {
        !matches!(self.input.fill_buf(), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }

    pub fn latest(&mut self) -> Result<Option<Preview>> {
        let mut latest = None;
        loop {
            match self.input.read_until(b'\n', &mut self.partial) {
                Ok(0) => anyhow::bail!("Live updates disconnected"),
                Ok(_) => {
                    let frame: Option<Preview> = serde_json::from_slice(&self.partial)?;
                    self.partial.clear();
                    if frame.is_some() {
                        latest = frame;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(latest),
                Err(e) => return Err(e.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parallel_status_does_not_consume_a_claim_and_receipts_expire_at_turn_end() -> Result<()> {
        use super::super::task::tests::Claim;
        let live = Broadcast::default();
        live.update(&json!({"type":"agent_start"}));
        let first = Claim::new(crate::Agent::Pi, &live)?;
        let second = Claim::new(crate::Agent::Pi, &live)?;
        let request = first.result["request_id"].as_str().unwrap();
        live.received(
            request,
            &json!({"request_id":request,"status":"running"}).to_string(),
        );
        assert!(!first.delivered());
        live.received(request, &first.result.to_string());
        assert!(first.delivered());
        live.update(&json!({"type":"agent_settled"}));
        assert!(live.0.0.lock().unwrap().receipts.is_empty());
        live.update(&json!({"type":"agent_start"}));
        live.received(
            second.result["request_id"].as_str().unwrap(),
            &second.result.to_string(),
        );
        assert!(!second.delivered());
        Ok(())
    }

    #[test]
    fn local_approval_is_once_only_and_never_sent_to_the_agent() {
        let live = Broadcast::default();
        let (send, receive) = std::sync::mpsc::channel();
        let request = Request::local("Trust this child workspace?".into(), send);
        let ticket = request.ticket.clone();
        live.enqueue(request);
        assert_eq!(live.review(&ticket).unwrap().choices[0], "Decline");
        assert_eq!(live.answer(&ticket, 1), Some(Value::Null));
        assert!(receive.recv().unwrap());
        assert!(live.answer(&ticket, 1).is_none());
        let (send, receive) = std::sync::mpsc::channel();
        live.enqueue(Request::local("another".into(), send));
        assert!(live.cancel_requests(None).is_empty());
        assert!(receive.recv().is_err());
    }

    #[test]
    fn permission_tickets_are_private_single_use_and_cannot_answer_a_later_request() {
        let live = Broadcast::default();
        let event = json!({"request_id":"native","request":{"subtype":"can_use_tool","tool_name":"Edit",
            "input":{"file_path":"a.rs","old_string":"red","new_string":"blue","description":"private"}}});
        let request = Request::claude(&event, None).unwrap();
        let first = request.ticket.clone();
        live.enqueue(request);
        let frame = live.0.0.lock().unwrap().preview();
        assert_eq!(frame.ticket.as_ref(), Some(&first));
        let serialized = serde_json::to_string(&frame).unwrap();
        for secret in ["private", "a.rs", "native", "blue"] {
            assert!(!serialized.contains(secret));
        }
        let review = live.review(&first).unwrap();
        assert!(review.details.contains("-red\n+blue") && !review.details.contains("private"));
        let second=Request::claude(&json!({"request_id":"second","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"cargo test"}}}),None).unwrap();
        let ticket = second.ticket.clone();
        live.enqueue(second);
        assert!(live.answer(&ticket, 1).is_none());
        assert!(live.answer(&first, 2).is_none());
        let allow = live.answer(&first, 1).unwrap();
        assert_eq!(allow["response"]["request_id"], "native");
        assert_eq!(
            allow["response"]["response"],
            json!({"behavior":"allow","updatedInput":event["request"]["input"]})
        );
        assert!(live.answer(&first, 1).is_none());
        assert_eq!(
            live.answer(&ticket, 0).unwrap()["response"]["response"]["behavior"],
            "deny"
        );
        assert!(!live.blocked());
        live.enqueue(Request::claude(&event, None).unwrap());
        live.claude(&json!({"type":"result"}));
        assert!(!live.blocked());
    }

    #[test]
    fn pi_select_preserves_native_options_and_enforces_deadlines() {
        let live = Broadcast::default();
        let mut event =
            json!({"id":"abc","method":"select","title":"Proceed?","options":["Allow","Block"]});
        let request = Request::pi(&event).unwrap();
        let ticket = request.ticket.clone();
        live.enqueue(request);
        assert_eq!(
            live.review(&ticket).unwrap().choices,
            ["Cancel", "Allow", "Block"]
        );
        assert_eq!(
            live.answer(&ticket, 2).unwrap(),
            json!({"type":"extension_ui_response","id":"abc","value":"Block"})
        );
        event["timeout"] = json!(0);
        let expired = Request::pi(&event).unwrap();
        let ticket = expired.ticket.clone();
        live.enqueue(expired);
        assert!(live.answer(&ticket, 1).is_none());
        assert!(!live.blocked());
    }

    #[test]
    fn claude_only_publishes_public_text_and_tool_names() {
        let mut live = Progress::default();
        live.claude(&json!({"type":"command_lifecycle","state":"queued"}));
        for (kind, text) in [
            ("thinking_delta", "secret"),
            ("text_delta", "public"),
            ("input_json_delta", "secret"),
        ] {
            live.claude(&json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":kind,"text":text}}}));
        }
        live.claude(&json!({"type":"stream_event","event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"a","name":"Read","input":"secret"}}}));
        let frame = live.preview();
        assert!(frame.running);
        assert_eq!(frame.activity, "Read");
        assert_eq!(frame.text, "public");
        live.claude(&json!({"type":"result","errors":["secret"]}));
        let frame = live.preview();
        assert!(!frame.running && frame.activity.is_empty() && frame.text.is_empty());
    }

    #[test]
    fn codex_streams_public_text_and_activity_without_tool_or_reasoning_payloads() {
        let mut live = Progress::default();
        live.codex(&json!({"method":"turn/started"}));
        live.codex(&json!({"method":"item/reasoning/textDelta","params":{"delta":"private"}}));
        live.codex(&json!({"method":"item/started","params":{"item":{"id":"a","type":"commandExecution","command":"private"}}}));
        live.codex(&json!({"method":"item/agentMessage/delta","params":{"delta":"hello"}}));
        let frame = live.preview();
        assert!(frame.running);
        assert_eq!(frame.activity, "command");
        assert_eq!(frame.text, "hello");
        live.codex(&json!({"method":"turn/completed","params":{"turn":{"error":"private"}}}));
        let frame = live.preview();
        assert!(!frame.running && frame.activity.is_empty() && frame.text.is_empty());
    }

    #[test]
    fn only_public_text_is_streamed_and_saved_messages_replace_the_preview() {
        let mut live = Progress::default();
        live.apply(&json!({"type":"message_start","message":{"role":"assistant","timestamp":42}}));
        for (index, kind, value) in [
            (0, "thinking_delta", "secret reasoning"),
            (3, "text_delta", "later"),
            (1, "text_delta", "hé"),
            (1, "text_delta", "llo"),
            (2, "toolcall_delta", "secret arguments"),
        ] {
            live.apply(&json!({"type":"message_update","assistantMessageEvent":{
                "contentIndex":index,"type":kind,"delta":value
            }}));
        }
        assert_eq!(live.preview().text, "héllo\nlater");
        live.apply(&json!({"type":"message_update","assistantMessageEvent":{
            "type":"text_end","contentIndex":1,"content":"corrected\u{1b}text"
        }}));
        assert_eq!(live.preview().text, "corrected text\nlater");
        live.apply(&json!({"type":"message_end","message":{"role":"assistant"}}));
        assert!(live.preview().text.is_empty());
        assert_eq!(live.preview().saved, 1);
    }

    #[test]
    fn a_partial_socket_frame_does_not_block_or_replace_the_last_complete_preview() -> Result<()> {
        use std::io::Write;
        let (mut writer, reader) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let mut watch = Watch {
            input: BufReader::new(reader),
            partial: Vec::new(),
        };
        let mut first = serde_json::to_vec(&Preview {
            text: "λ".into(),
            ..Default::default()
        })?;
        first.push(b'\n');
        let split = first.iter().position(|b| *b == 0xce).unwrap() + 1;
        writer.write_all(&first[..split])?;
        assert!(watch.latest()?.is_none());
        writer.write_all(&first[split..])?;
        writer.write_all(b"null\n")?;
        assert_eq!(watch.latest()?.unwrap().text, "λ");
        assert!(!watch.ready());
        Ok(())
    }

    #[test]
    fn concurrent_tools_and_retries_never_publish_payloads() {
        let mut live = Progress::default();
        for name in ["read", "bash"] {
            live.apply(
                &json!({"type":"tool_execution_start","toolCallId":name,"toolName":name,
                "args":{"text":"secret"}}),
            );
        }
        assert_eq!(live.preview().activity, "bash, read");
        live.apply(&json!({"type":"tool_execution_end","toolCallId":"bash","result":"private"}));
        assert_eq!(live.preview().activity, "read");
        live.apply(&json!({"type":"auto_retry_start","attempt":2,"errorMessage":"private"}));
        assert_eq!(live.preview().activity, "retry 2");
        live.apply(&json!({"type":"agent_settled","aborted":true}));
        assert!(live.preview().activity.is_empty());
    }
}
