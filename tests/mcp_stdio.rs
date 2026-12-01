//! `peek mcp` as an MCP host runs it: a child process speaking JSON-RPC over stdin and stdout.
//! Any other byte on stdout would corrupt the channel, so every line must be a JSON-RPC reply.

use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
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
    let requests = [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "stdio-test", "version": "0"},
        }}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
               "params": {"name": "list_spreadsheets", "arguments": {}}}),
    ];
    let mut child = Command::new(env!("CARGO_BIN_EXE_peek"))
        .arg("mcp")
        .env("PEEK_HOME", home.path())
        .env_remove("PEEK_CREDENTIALS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in &requests {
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
    let replies: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}")))
        .collect();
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
        json!([{"alias": "accounts", "id": ID}])
    );
}
