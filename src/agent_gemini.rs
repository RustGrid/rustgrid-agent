//! Gemini CLI `--output-format stream-json` to canonical agent events.
//!
//! Gemini CLI prints one JSON object per line: `init`, `message` (the user
//! prompt, then assistant text in `delta` chunks), `tool_use`, `tool_result`,
//! `error` (a non-fatal warning), and a closing `result` that carries the
//! session's aggregate usage. It reports no per-call usage, so a Gemini
//! session's consumption reaches telemetry once, on `turn.completed`.
//!
//! Two gaps against the canonical stream are deliberate:
//! - A shell tool result says only `success` or `error`; the command's exit
//!   code goes to the model, not to stdout. Shell items therefore carry no
//!   `exit_code`, and a command without a known zero exit never counts as
//!   focused validation evidence.
//! - Assistant text streams in chunks. Chunks are joined into one
//!   `agent_message` item, emitted when the next tool call or the result
//!   arrives.

use std::collections::HashMap;

use serde_json::{Value, json};

/// Whether a raw Gemini CLI output line shows the session making progress:
/// tool calls, tool results, visible text, and session boundaries do;
/// warnings and unknown records do not.
pub(crate) fn gemini_output_is_meaningful_activity(line: &str) -> bool {
    let Ok(event) = serde_json::from_str::<Value>(line) else {
        return true;
    };
    match event.get("type").and_then(Value::as_str) {
        Some("message") => event
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| !content.trim().is_empty()),
        Some("init" | "tool_use" | "tool_result" | "result") => true,
        Some(_) => false,
        None => true,
    }
}

/// Stateful translator. Tool results name their call by `tool_id`, so pending
/// calls are kept until their result arrives.
#[derive(Default)]
pub(crate) struct GeminiStreamTranslator {
    session_id: Option<String>,
    pending: HashMap<String, Value>,
    text: String,
    messages: usize,
}

impl GeminiStreamTranslator {
    pub(crate) fn translate(&mut self, line: &str) -> Vec<String> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let Ok(event) = serde_json::from_str::<Value>(trimmed) else {
            return vec![trimmed.to_owned()];
        };
        let events = match event.get("type").and_then(Value::as_str) {
            Some("init") => self.init(&event),
            Some("message") => self.message(&event),
            Some("tool_use") => self.tool_use(&event),
            Some("tool_result") => self.tool_result(&event),
            Some("error") => self.warning(&event),
            Some("result") => self.result(&event),
            _ => Vec::new(),
        };
        events.into_iter().map(|event| event.to_string()).collect()
    }

    fn init(&mut self, event: &Value) -> Vec<Value> {
        let mut events = Vec::new();
        if let Some(session_id) = event.get("session_id").and_then(Value::as_str) {
            self.session_id = Some(session_id.to_owned());
            events.push(json!({"type": "thread.started", "thread_id": session_id}));
        }
        events.push(json!({"type": "turn.started"}));
        events
    }

    fn message(&mut self, event: &Value) -> Vec<Value> {
        if event.get("role").and_then(Value::as_str) != Some("assistant") {
            return Vec::new();
        }
        let content = event
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let delta = event.get("delta").and_then(Value::as_bool).unwrap_or(false);
        if delta {
            self.text.push_str(content);
            return Vec::new();
        }
        let mut events = self.flush_text();
        self.text.push_str(content);
        events.extend(self.flush_text());
        events
    }

    /// The assistant text gathered since the last flush, as one item.
    fn flush_text(&mut self) -> Vec<Value> {
        let text = std::mem::take(&mut self.text);
        if text.trim().is_empty() {
            return Vec::new();
        }
        self.messages += 1;
        let session = self.session_id.as_deref().unwrap_or("gemini");
        vec![json!({
            "type": "item.completed",
            "item": {"id": format!("{session}:message:{}", self.messages), "type": "agent_message", "text": text}
        })]
    }

    fn tool_use(&mut self, event: &Value) -> Vec<Value> {
        let mut events = self.flush_text();
        if let Some(item) = tool_item(event) {
            let id = item["id"].as_str().unwrap_or_default().to_owned();
            events.push(json!({"type": "item.started", "item": item.clone()}));
            self.pending.insert(id, item);
        }
        events
    }

    fn tool_result(&mut self, event: &Value) -> Vec<Value> {
        let Some(mut item) = event
            .get("tool_id")
            .and_then(Value::as_str)
            .and_then(|id| self.pending.remove(id))
        else {
            return Vec::new();
        };
        let failed = event.get("status").and_then(Value::as_str) != Some("success");
        let output = event
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let error = event
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or(output);
        item["status"] = json!(if failed { "failed" } else { "completed" });
        if item["type"] == "command_execution" {
            item["aggregated_output"] = json!(output);
        } else {
            item["result"] = json!(output);
        }
        if failed {
            item["error"] = json!({"message": error});
        }
        vec![json!({"type": "item.completed", "item": item})]
    }

    fn warning(&mut self, event: &Value) -> Vec<Value> {
        let message = event
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.trim().is_empty())
            .unwrap_or("Gemini CLI reported a warning");
        vec![json!({"type": "error", "message": message})]
    }

    fn result(&mut self, event: &Value) -> Vec<Value> {
        let mut events = self.flush_text();
        // Calls without a result were interrupted by the session ending.
        events.extend(self.pending.drain().map(|(_, mut item)| {
            item["status"] = json!("cancelled");
            json!({"type": "item.completed", "item": item})
        }));
        if event.get("status").and_then(Value::as_str) == Some("success") {
            let mut completed = json!({"type": "turn.completed"});
            if let Some(usage) = event.get("stats").and_then(canonical_usage) {
                completed["usage"] = usage;
            }
            events.push(completed);
        } else {
            let message = event
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .unwrap_or("Gemini CLI session failed")
                .to_owned();
            events.push(json!({"type": "error", "message": message}));
            events.push(json!({"type": "turn.failed", "error": {"message": message}}));
        }
        events
    }
}

/// Maps a Gemini CLI tool call onto the canonical item type telemetry and the
/// worker guards already understand.
fn tool_item(event: &Value) -> Option<Value> {
    let id = event.get("tool_id").and_then(Value::as_str)?;
    let name = event.get("tool_name").and_then(Value::as_str)?;
    let input = event.get("parameters").cloned().unwrap_or(Value::Null);
    let text = |field: &str| {
        input
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let item = match name {
        "run_shell_command" => json!({
            "id": id,
            "type": "command_execution",
            "command": text("command"),
            "status": "in_progress"
        }),
        "write_file" | "replace" => json!({
            "id": id,
            "type": "file_change",
            "changes": [{"path": text("file_path"), "kind": if name == "write_file" { "add" } else { "update" }}],
            "status": "in_progress"
        }),
        "google_web_search" | "web_fetch" => json!({
            "id": id,
            "type": "web_search",
            "query": input.get("query").or_else(|| input.get("prompt")).cloned().unwrap_or(Value::Null),
            "status": "in_progress"
        }),
        _ => json!({
            "id": id,
            "type": "mcp_tool_call",
            "server": "gemini_cli",
            "tool": name,
            "arguments": input,
            "status": "in_progress"
        }),
    };
    Some(item)
}

/// Converts Gemini CLI session stats into the canonical `turn.completed`
/// usage shape. `input_tokens` already includes the `cached` share. Gemini
/// counts thinking tokens apart from `output_tokens` and bills them as
/// output, so the canonical `output_tokens` includes them and
/// `reasoning_output_tokens` names them; they are the part of
/// `total_tokens` that is neither input nor output.
pub(crate) fn canonical_usage(stats: &Value) -> Option<Value> {
    let count = |field: &str| stats.get(field).and_then(Value::as_u64);
    let input_tokens = count("input_tokens")?;
    let visible_output = count("output_tokens")?;
    let cached = count("cached").unwrap_or(0).min(input_tokens);
    let thoughts = count("total_tokens")
        .and_then(|total| total.checked_sub(input_tokens)?.checked_sub(visible_output))
        .unwrap_or(0);
    let output_tokens = visible_output.checked_add(thoughts)?;
    Some(json!({
        "input_tokens": input_tokens,
        "cached_input_tokens": cached,
        "output_tokens": output_tokens,
        "reasoning_output_tokens": thoughts,
        "total_tokens": input_tokens.checked_add(output_tokens)?
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shapes captured from Gemini CLI 0.73.0
    // `--output-format stream-json --approval-mode yolo`, prompt on stdin.
    const INIT: &str = r#"{"type":"init","timestamp":"2026-12-15T09:46:10.384Z","session_id":"c86daddc-48de-49e5-9fcd-e4fdd3ac3b6b","model":"gemini-4-carbon"}"#;
    const PROMPT: &str = r#"{"type":"message","timestamp":"2026-12-15T09:46:10.384Z","role":"user","content":"Probe the shell then write a note.\n"}"#;
    const SHELL: &str = r#"{"type":"tool_use","timestamp":"2026-12-15T09:46:10.405Z","tool_name":"run_shell_command","tool_id":"run_shell_command__run_shell_command_1797327970396_0","parameters":{"command":"cargo test parser::","description":"probe"}}"#;
    const SHELL_DONE: &str = r#"{"type":"tool_result","timestamp":"2026-12-15T09:46:10.437Z","tool_id":"run_shell_command__run_shell_command_1797327970396_0","status":"success","output":"hi"}"#;
    const WRITE: &str = r#"{"type":"tool_use","timestamp":"2026-12-15T09:46:10.443Z","tool_name":"write_file","tool_id":"write_file__write_file_1797327970441_0","parameters":{"file_path":"note.txt","content":"x\n"}}"#;
    const WRITE_DONE: &str = r#"{"type":"tool_result","timestamp":"2026-12-15T09:46:10.448Z","tool_id":"write_file__write_file_1797327970441_0","status":"success"}"#;
    const READ: &str = r#"{"type":"tool_use","timestamp":"2026-12-15T09:47:33.844Z","tool_name":"read_file","tool_id":"read_file__read_file_1797328053843_0","parameters":{"file_path":"missing.txt"}}"#;
    const READ_FAILED: &str = r#"{"type":"tool_result","timestamp":"2026-12-15T09:47:33.846Z","tool_id":"read_file__read_file_1797328053843_0","status":"error","output":"File not found.","error":{"type":"file_not_found","message":"File not found: /w/missing.txt"}}"#;
    const TEXT_A: &str = r#"{"type":"message","timestamp":"2026-12-15T09:46:10.451Z","role":"assistant","content":"All ","delta":true}"#;
    const TEXT_B: &str = r#"{"type":"message","timestamp":"2026-12-15T09:46:10.451Z","role":"assistant","content":"done.","delta":true}"#;
    const RESULT: &str = r#"{"type":"result","timestamp":"2026-12-15T09:46:10.452Z","status":"success","stats":{"total_tokens":330,"input_tokens":303,"output_tokens":21,"cached":12,"input":291,"duration_ms":69,"tool_calls":2,"models":{"gemini-4-carbon":{"total_tokens":330,"input_tokens":303,"output_tokens":21,"cached":12,"input":291}}}}"#;
    const FAILED: &str = r#"{"type":"result","timestamp":"2026-12-15T09:47:47.451Z","status":"error","error":{"type":"Error","message":"[API Error: Model gateway token is not valid for this model.]"},"stats":{"total_tokens":0,"input_tokens":0,"output_tokens":0,"cached":0,"input":0,"duration_ms":0,"tool_calls":0,"models":{}}}"#;

    fn translate_all(lines: &[&str]) -> Vec<Value> {
        let mut translator = GeminiStreamTranslator::default();
        lines
            .iter()
            .flat_map(|line| translator.translate(line))
            .map(|line| serde_json::from_str(&line).unwrap())
            .collect()
    }

    #[test]
    fn a_session_becomes_a_canonical_turn() {
        let events = translate_all(&[
            INIT, PROMPT, SHELL, SHELL_DONE, WRITE, WRITE_DONE, TEXT_A, TEXT_B, RESULT,
        ]);
        let types = events
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            types,
            [
                "thread.started",
                "turn.started",
                "item.started",
                "item.completed",
                "item.started",
                "item.completed",
                "item.completed",
                "turn.completed"
            ]
        );
        assert_eq!(
            events[0]["thread_id"],
            "c86daddc-48de-49e5-9fcd-e4fdd3ac3b6b"
        );
        let shell = &events[3]["item"];
        assert_eq!(shell["type"], "command_execution");
        assert_eq!(shell["command"], "cargo test parser::");
        assert_eq!(shell["status"], "completed");
        assert_eq!(shell["aggregated_output"], "hi");
        assert!(
            shell.get("exit_code").is_none(),
            "Gemini CLI does not report the exit code"
        );
        let write = &events[5]["item"];
        assert_eq!(write["type"], "file_change");
        assert_eq!(write["changes"][0]["path"], "note.txt");
        assert_eq!(write["changes"][0]["kind"], "add");
        let message = &events[6]["item"];
        assert_eq!(message["type"], "agent_message");
        assert_eq!(message["text"], "All done.");
        assert_eq!(
            events[7]["usage"],
            json!({
                "input_tokens": 303,
                "cached_input_tokens": 12,
                "output_tokens": 27,
                "reasoning_output_tokens": 6,
                "total_tokens": 330
            })
        );
    }

    #[test]
    fn a_failing_tool_and_a_failing_session_are_reported_as_failures() {
        let events = translate_all(&[INIT, READ, READ_FAILED, SHELL, FAILED]);
        let read = &events[3]["item"];
        assert_eq!(read["type"], "mcp_tool_call");
        assert_eq!(read["tool"], "read_file");
        assert_eq!(read["status"], "failed");
        assert_eq!(read["error"]["message"], "File not found: /w/missing.txt");
        // The shell call never got a result before the session failed.
        assert_eq!(events[5]["item"]["status"], "cancelled");
        assert_eq!(events[6]["type"], "error");
        assert_eq!(events[7]["type"], "turn.failed");
        assert_eq!(
            events[7]["error"]["message"],
            "[API Error: Model gateway token is not valid for this model.]"
        );
    }

    #[test]
    fn text_before_a_tool_call_is_its_own_message() {
        let events = translate_all(&[INIT, TEXT_A, SHELL, TEXT_B, RESULT]);
        let messages = events
            .iter()
            .filter(|event| event["item"]["type"] == "agent_message")
            .map(|event| event["item"]["text"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(messages, ["All ", "done."]);
    }

    #[test]
    fn warnings_and_plain_lines_pass_through() {
        let events = translate_all(&[
            r#"{"type":"error","timestamp":"t","severity":"warning","message":"Retrying after 429"}"#,
        ]);
        assert_eq!(
            events,
            [json!({"type": "error", "message": "Retrying after 429"})]
        );
        assert_eq!(
            GeminiStreamTranslator::default().translate("plain diagnostic"),
            ["plain diagnostic"]
        );
    }

    #[test]
    fn activity_counts_progress_but_not_warnings_or_empty_text() {
        for line in [INIT, SHELL, SHELL_DONE, TEXT_A, RESULT, "not json"] {
            assert!(gemini_output_is_meaningful_activity(line), "{line}");
        }
        for line in [
            r#"{"type":"error","severity":"warning","message":"slow"}"#,
            r#"{"type":"message","role":"assistant","content":"  ","delta":true}"#,
        ] {
            assert!(!gemini_output_is_meaningful_activity(line), "{line}");
        }
    }
}
