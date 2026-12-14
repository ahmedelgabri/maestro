use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(super) enum Completion {
    Completed(String),
    Failed,
    Cancelled,
}

// A child gets exactly one prompt. Keep only the public final answer and
// require a native terminal event; idle and preview text are not evidence.
#[derive(Default)]
pub(super) struct Turn {
    codex_id: Option<String>,
    candidate: Option<String>,
    pub result: Option<Completion>,
}

impl Turn {
    fn finish(&mut self, success: bool, cancelled: bool) {
        let answer = self.candidate.take().filter(|s| !s.trim().is_empty());
        self.result = Some(if cancelled {
            Completion::Cancelled
        } else if success && let Some(text) = answer {
            Completion::Completed(text)
        } else {
            Completion::Failed
        });
    }

    pub fn pi(&mut self, event: &Value) {
        if self.result.is_some() {
            return;
        }
        match event["type"].as_str() {
            Some("agent_start" | "turn_start") => self.candidate = None,
            Some("turn_end") => {
                let message = &event["message"];
                if message["role"] == "assistant" && message["stopReason"] == "stop" {
                    self.candidate = Some(
                        message["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter(|b| b["type"] == "text")
                            .filter_map(|b| b["text"].as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    );
                }
            }
            Some("agent_settled") => {
                self.finish(event["aborted"] == false, event["aborted"] == true)
            }
            Some("response")
                if event["command"] == "prompt" && event["data"]["disposition"] == "handled" =>
            {
                self.finish(false, false)
            }
            _ => {}
        }
    }

    pub fn claude(&mut self, event: &Value) {
        if self.result.is_some()
            || event["type"] != "result"
            || !event["parent_tool_use_id"].is_null()
        {
            return;
        }
        self.candidate = event["result"].as_str().map(String::from);
        self.finish(
            event["subtype"] == "success" && event["is_error"] == false,
            event["terminal_reason"] == "aborted_streaming",
        );
    }

    pub fn codex(&mut self, event: &Value) {
        if self.result.is_some() {
            return;
        }
        let p = &event["params"];
        match event["method"].as_str() {
            Some("turn/started") => {
                self.codex_id = p["turn"]["id"].as_str().map(String::from);
                self.candidate = None;
            }
            _ if self.codex_id.is_none() => {}
            Some("item/completed")
                if p["turnId"].as_str() == self.codex_id.as_deref()
                    && p["item"]["type"] == "agentMessage" =>
            {
                self.candidate = p["item"]["text"].as_str().map(String::from);
            }
            Some("turn/completed") if p["turn"]["id"].as_str() == self.codex_id.as_deref() => {
                let turn = &p["turn"];
                self.finish(
                    turn["status"] == "completed" && turn["error"].is_null(),
                    turn["status"] == "interrupted",
                );
            }
            _ => {}
        }
    }

    pub fn antigravity(&mut self, event: &Value, text: &str) {
        if self.result.is_some() {
            return;
        }
        let reason = &event["result"]["stopReason"];
        self.candidate = Some(text.into());
        self.finish(
            reason == "end_turn" && event["error"].is_null(),
            reason == "cancelled",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_terminal_public_answer_can_complete_a_child() {
        let mut pi = Turn::default();
        pi.pi(&json!({"type":"turn_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"thinking","text":"hidden"},{"type":"text","text":"answer"}]}}));
        assert_eq!(pi.result, None);
        pi.pi(&json!({"type":"agent_settled","aborted":false}));
        let mut codex = Turn::default();
        codex.codex(&json!({"method":"turn/started","params":{"turn":{"id":"a"}}}));
        codex.codex(&json!({"method":"item/completed","params":{"turnId":"a","item":{"type":"agentMessage","text":"answer"}}}));
        codex.codex(&json!({"method":"turn/completed","params":{"turn":{"id":"wrong","status":"completed"}}}));
        assert_eq!(codex.result, None);
        codex.codex(
            &json!({"method":"turn/completed","params":{"turn":{"id":"a","status":"completed"}}}),
        );
        let mut claude = Turn::default();
        claude.claude(
            &json!({"type":"result","subtype":"success","is_error":false,"result":"answer"}),
        );
        let mut agy = Turn::default();
        agy.antigravity(&json!({"result":{"stopReason":"end_turn"}}), "answer");
        for turn in [pi, codex, claude, agy] {
            assert_eq!(turn.result, Some(Completion::Completed("answer".into())));
        }
        let mut failed = Turn::default();
        failed.claude(
            &json!({"type":"result","subtype":"success","is_error":true,"result":"private error"}),
        );
        assert_eq!(failed.result, Some(Completion::Failed));
        let mut aborted = Turn::default();
        aborted.antigravity(&json!({"result":{"stopReason":"cancelled"}}), "partial");
        assert_eq!(aborted.result, Some(Completion::Cancelled));
    }
}
