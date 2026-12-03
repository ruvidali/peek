//! `peek mcp` as an MCP host runs it: a child process speaking JSON-RPC over stdin and stdout.
//! Any other byte on stdout would corrupt the channel, so every line must be a JSON-RPC reply.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

const KEY_PEM: &str = include_str!("../src/testdata/throwaway-test-key.pem");
const ID: &str = "1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789-_abcd";

#[test]
fn stdout_carries_only_json_rpc_replies() {
    let home = tempfile::tempdir().unwrap();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let private = |name: &str, contents: String| {
        let path = home.path().join(name);
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    let key = json!({
        "type": "service_account",
        "project_id": "acme-prod",
        "private_key_id": "0123abcd",
        "private_key": KEY_PEM,
        "client_email": "peek-bot@acme-prod.iam.gserviceaccount.com",
        "token_uri": "https://oauth2.googleapis.com/token",
    });
    private("service-account.json", key.to_string());
    private(
        "config.toml",
        format!("[[sheet]]\nalias = \"accounts\"\nid = \"{ID}\"\nagent = \"read\"\n"),
    );
    let (stdout, replies) = exchange(
        home.path(),
        &handshake_then(&[json!({
            "name": "list_spreadsheets", "arguments": {}
        })]),
    );
    let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
    assert_eq!(ids, [&json!(1), &json!(2), &json!(3)], "{stdout}");
    assert!(
        replies
            .iter()
            .all(|r| r["jsonrpc"] == "2.0" && r.get("error").is_none())
    );
    let mut tools: Vec<&str> = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    tools.sort_unstable();
    assert_eq!(
        tools,
        [
            "count",
            "get_headers",
            "list_spreadsheets",
            "list_tabs",
            "read_columns"
        ]
    );
    assert_eq!(
        replies[2]["result"]["structuredContent"]["spreadsheets"],
        json!([{"alias": "accounts", "id": ID, "agent": "read"}])
    );
}

/// MCP hosts often show only "failed to start", so `peek mcp` without a key still serves, and
/// every tool call answers with the setup step instead.
#[test]
fn without_a_key_every_tool_call_names_the_setup_step() {
    let home = tempfile::tempdir().unwrap();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let calls = [
        json!({"name": "list_spreadsheets", "arguments": {}}),
        json!({"name": "count", "arguments": {"spreadsheet": "accounts", "tab": "Accounts"}}),
    ];
    let (stdout, replies) = exchange(home.path(), &handshake_then(&calls));
    let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
    assert_eq!(
        ids,
        [&json!(1), &json!(2), &json!(3), &json!(4)],
        "{stdout}"
    );
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 5);
    let missing = format!(
        "no service-account key at {}. Run `peek auth guide` for the setup steps, then \
         `peek auth import <downloaded-key.json>`",
        home.path().join("service-account.json").display()
    );
    for reply in &replies[2..] {
        assert_eq!(reply["result"]["isError"], json!(true), "{reply}");
        assert_eq!(
            reply["result"]["content"],
            json!([{"type": "text", "text": missing}]),
            "{reply}"
        );
    }
}

/// An MCP host runs peek with no terminal, so the commands that approve an agent's proposal or
/// change what agents may do refuse to start there, and print nothing on stdout.
#[test]
fn commands_that_approve_or_grant_refuse_without_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    for args in [&["review"][..], &["sheet", "grant", "accounts", "propose"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_peek"))
            .args(args)
            .env("PEEK_HOME", home.path())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains("interactive terminal"),
            "{args:?}: {stderr}"
        );
        assert!(out.stdout.is_empty(), "{args:?}");
    }
}

/// An agent proposes an edit over stdio, then asks what became of it, against the demo
/// workbook so no key or network is needed. The proposal waits for a human, so the second
/// call reads it back as awaiting_human, and every stdout line is a JSON-RPC reply.
/// `cargo test --features demo`
#[cfg(feature = "demo")]
#[test]
fn an_agent_proposes_over_stdio_and_reads_back_the_proposal() {
    use std::io::{BufRead, BufReader, Read};
    let mut child = Command::new(env!("CARGO_BIN_EXE_peek"))
        .args(["mcp", "--demo"])
        .env_remove("PEEK_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut ask = |request: Value| -> Value {
        writeln!(stdin, "{request}").unwrap();
        if request.get("id").is_none() {
            return Value::Null;
        }
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
    };
    let [initialize, initialized, list] = handshake_then(&[])
        .try_into()
        .expect("three handshake messages");
    ask(initialize);
    ask(initialized);
    let tools = ask(list);
    let mut names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "count",
            "get_headers",
            "get_proposal",
            "list_spreadsheets",
            "list_tabs",
            "propose_edit",
            "read_columns"
        ]
    );
    let call = |id: u32, name: &str, arguments: Value| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
               "params": {"name": name, "arguments": arguments}})
    };
    let proposed = ask(call(
        3,
        "propose_edit",
        json!({
            "spreadsheet": "demo",
            "tab": "Accounts",
            "edit": {"kind": "update", "row": 3, "rows": [{"Status": "Closed"}]},
            "note": "Paid in full",
        }),
    ));
    let proposed = &proposed["result"]["structuredContent"];
    assert_eq!(proposed["status"], "awaiting_human", "{proposed}");
    assert_eq!(
        proposed["diff"],
        json!([{"cell": "C3", "column": "Status", "before": "Open", "after": "Closed"}])
    );
    let change = proposed["change_id"].clone();
    let tracked = ask(call(4, "get_proposal", json!({"change_id": change})));
    let tracked = &tracked["result"]["structuredContent"];
    assert_eq!(tracked["change_id"], change);
    assert_eq!(tracked["status"], "awaiting_human");
    drop(stdin);
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "", "nothing but replies on stdout");
    let status = child.wait().unwrap();
    assert!(status.success());
}

/// `initialize`, then `tools/list`, then one `tools/call` per entry of `calls`, numbered from 1.
fn handshake_then(calls: &[Value]) -> Vec<Value> {
    let mut requests = vec![
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    ];
    for (call, id) in calls.iter().zip(3..) {
        requests.push(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": call}));
    }
    requests
}

/// Runs `peek mcp` with `home` as its home, sends `requests`, closes stdin, and returns stdout
/// with every line parsed as JSON. The process must exit cleanly.
fn exchange(home: &Path, requests: &[Value]) -> (String, Vec<Value>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_peek"))
        .arg("mcp")
        .env("PEEK_HOME", home)
        .env_remove("PEEK_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        writeln!(stdin, "{request}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let replies = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}")))
        .collect();
    (stdout, replies)
}
