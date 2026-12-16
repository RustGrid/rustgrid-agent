use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Stdio},
};

fn exchange(frames: &str) -> Vec<Value> {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("missing.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_rustgrid-agent"))
        .arg("--config")
        .arg(&config)
        .args(["mcp", "serve"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(frames.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    assert!(!config.exists());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("secret-sentinel"));
    stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
const START: &str = r#"{"jsonrpc":"2.0","id":"start","method":"initialize","params":{"protocolVersion":"unknown","clientInfo":{"name":"test","version":"1"},"capabilities":{}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
"#;
#[test]
fn discovery_and_missing_credentials() {
    let replies = exchange(&format!(
        "{START}{}",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"rustgrid_status","arguments":{}}}
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}
{"jsonrpc":"2.0","id":3,"method":"ping"}
"#
    ));
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["id"], "start");
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true)
    );
    assert_eq!(tools[0]["name"], "rustgrid_status");
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let status: Value =
        serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(
        status,
        json!({"credentialsAvailable":false,"readOnly":true})
    );
    assert_eq!(replies[3]["result"], json!({}));
}
#[test]
fn errors_are_bounded_and_do_not_echo_input() {
    let mut frames = String::from(
        "secret-sentinel\n[]\n{\"jsonrpc\":\"2.0\",\"method\":\"tools/list\",\"id\":12}\n",
    );
    frames.push_str(START);
    for name in ["create_ticket", "dispatch_agent_run", "rustgrid_status"] {
        frames.push_str(&format!("{}\n",json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":{"key":"secret-sentinel"}}})));
    }
    let replies = exchange(&frames);
    assert_eq!(replies.len(), 7);
    for (i, code) in [
        (0, -32700),
        (1, -32600),
        (2, -32002),
        (4, -32602),
        (5, -32602),
        (6, -32602),
    ] {
        assert_eq!(replies[i]["error"]["code"], code);
    }
}
