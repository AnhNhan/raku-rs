//! Protocol transcript: launch the real binary and speak newline-delimited
//! JSON-RPC over its stdio, like an MCP client host would.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn spawn_server() -> (Child, mpsc::Receiver<String>) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_rakuten-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rakuten-mcp");
    let stdout = child.stdout.take().unwrap();
    // Reader thread owns the pipe; recv_timeout gives the test a bounded wait.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if tx.send(std::mem::take(&mut line)).is_err() {
                break;
            }
        }
    });
    (child, rx)
}

fn read_line(rx: &mpsc::Receiver<String>) -> String {
    rx.recv_timeout(Duration::from_secs(15))
        .expect("no JSON-RPC response from the server")
}

#[test]
fn initialize_and_list_tools() {
    let (mut child, rx) = spawn_server();
    let mut stdin = child.stdin.take().unwrap();

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-06-18","capabilities":{{}},"clientInfo":{{"name":"probe","version":"0"}}}}}}"#
    )
    .unwrap();
    let init: serde_json::Value = serde_json::from_str(&read_line(&rx)).unwrap();
    assert_eq!(init["id"], 1, "initialize response: {init}");
    assert!(init["result"]["serverInfo"]["name"].is_string());

    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#
    )
    .unwrap();
    writeln!(
        stdin,
        r#"{{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{{}}}}"#
    )
    .unwrap();

    // Responses may arrive out of order relative to other messages; scan until id 2.
    let mut names: Vec<String> = Vec::new();
    for _ in 0..10 {
        let line = read_line(&rx);
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if msg["id"] == 2 {
            names = msg["result"]["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect();
            break;
        }
    }
    names.sort();
    assert_eq!(
        names,
        vec!["download", "job_status", "list_files", "resolve_link"]
    );

    drop(stdin);
    let _ = child.kill();
}
