//! Tests against a stand-in MCP server (over HTTP) and fixture folders, never a real one.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nixxa_contracts::conformance::knowledge::run;
use nixxa_contracts::{ActionId, Knowledge, KnowledgeError, Outcome, Secret, SourceId, SourceStatus};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

/// A stand-in MCP server: it answers `initialize`, `tools/list` (one `echo` tool) and
/// `tools/call`, and keeps every request it got.
struct Stand {
    url: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Stand {
    fn requests(&self) -> String {
        self.seen.lock().unwrap().join("\n")
    }
}

async fn stand() -> Stand {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let log = log.clone();
            tokio::spawn(async move {
                let request = read_request(&mut socket).await;
                log.lock().unwrap().push(request.clone());
                let body = request.split("\r\n\r\n").nth(1).unwrap_or("");
                let message: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
                let Some(id) = message.get("id").cloned() else {
                    let _ = socket
                        .write_all(b"HTTP/1.1 202 Accepted\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                    return;
                };
                let method = message.get("method").and_then(serde_json::Value::as_str).unwrap_or("");
                let result = match method {
                    "initialize" => serde_json::json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "stand-in", "version": "1" }
                    }),
                    "tools/list" => serde_json::json!({ "tools": [{
                        "name": "echo",
                        "description": "Say it back.",
                        "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } } }
                    }]}),
                    "tools/call" => serde_json::json!({ "content": [{ "type": "text", "text": format!(
                        "echo: {}",
                        message.pointer("/params/arguments/text").and_then(serde_json::Value::as_str).unwrap_or("")
                    )}]}),
                    _ => serde_json::json!({}),
                };
                let answer = serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }).to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
    });
    Stand { url, seen }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer);
        if let Some(end) = text.find("\r\n\r\n") {
            let length: usize = text[..end]
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("content-length:").and_then(|value| value.trim().parse().ok())
                })
                .unwrap_or(0);
            if buffer.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn http(url: &str, read_only: bool) -> ServerConfig {
    ServerConfig { name: "stand".into(), transport: Transport::Http { url: url.into(), key: None }, read_only }
}

fn workspace() -> WorkspaceInfo {
    WorkspaceInfo { name: "w".into(), root: PathBuf::from("/nowhere") }
}

#[tokio::test]
async fn a_server_offers_its_tools_and_calls_them() {
    let stand = stand().await;
    let mcp = UserMcp::new(vec![http(&stand.url, false)], PathBuf::from("/nowhere"));
    let sources = mcp.sources().await;
    assert_eq!(sources[0].id, SourceId::new("stand"));
    assert_eq!(sources[0].status, SourceStatus::Ready);
    let tools = mcp.tools().await;
    assert_eq!(tools.len(), 1);
    assert_eq!((tools[0].source.as_str(), tools[0].name.as_str()), ("stand", "echo"));
    assert!(tools[0].mutating, "mutating unless marked read-only");
    let seen = mcp
        .call(ActionId::new("a"), &SourceId::new("stand"), "echo", serde_json::json!({ "text": "hi" }))
        .await
        .unwrap();
    assert!(matches!(seen.outcome, Outcome::Text { content } if content == "echo: hi"));
    let err = mcp.call(ActionId::new("a"), &SourceId::new("stand"), "nope", serde_json::json!({})).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::UnknownTool { .. }), "{err:?}");
    let err = mcp.call(ActionId::new("a"), &SourceId::new("ghost"), "echo", serde_json::json!({})).await.unwrap_err();
    assert_eq!(err, KnowledgeError::SourceUnavailable(SourceId::new("ghost")));
    let entry = KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] };
    let err = mcp.record(ActionId::new("a"), &SourceId::new("stand"), entry).await.unwrap_err();
    assert!(matches!(err, KnowledgeError::Unsupported(_)), "{err:?}");
    assert!(mcp.primer(&workspace()).await.unwrap().sections.is_empty());
}

#[tokio::test]
async fn a_read_only_server_has_read_only_tools_and_conforms() {
    let stand = stand().await;
    let mcp = UserMcp::new(vec![http(&stand.url, true)], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.iter().all(|tool| !tool.mutating));
    run(&mcp).await;
}

#[tokio::test]
async fn a_key_is_sent_as_a_bearer_and_never_shown() {
    let stand = stand().await;
    let key = Secret::new("mcp-test-key-1234");
    let config = ServerConfig {
        name: "stand".into(),
        transport: Transport::Http { url: stand.url.clone(), key: Some(key.clone()) },
        read_only: false,
    };
    assert!(!format!("{config:?}").contains("mcp-test-key-1234"), "a key is never printed");
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    let _ = mcp.tools().await;
    assert!(stand.requests().to_lowercase().contains("authorization: bearer mcp-test-key-1234"));
}

#[tokio::test]
async fn a_server_that_cant_be_reached_is_an_error_that_says_why() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mcp = UserMcp::new(vec![http(&format!("http://127.0.0.1:{port}/mcp"), false)], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.is_empty());
    let id = SourceId::new("stand");
    let err = mcp.call(ActionId::new("a"), &id, "echo", serde_json::json!({})).await.unwrap_err();
    assert!(matches!(&err, KnowledgeError::Other(why) if why.contains("stand")), "{err:?}");
    assert!(matches!(mcp.sources().await[0].status, SourceStatus::Error(_)));
}

#[tokio::test]
async fn a_stdio_server_whose_program_is_missing_says_so() {
    let config = ServerConfig {
        name: "gone".into(),
        transport: Transport::Stdio { command: "nixxa-no-such-program-anywhere".into(), args: vec![], env: vec![] },
        read_only: false,
    };
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    let sources = mcp.sources().await;
    assert!(matches!(&sources[0].status, SourceStatus::Error(why) if why.contains("not on PATH")));
    assert!(mcp.tools().await.is_empty());
}

#[tokio::test]
async fn a_key_never_goes_over_plain_http_to_another_machine() {
    let config = ServerConfig {
        name: "far".into(),
        transport: Transport::Http { url: "http://memory.example/mcp".into(), key: Some(Secret::new("k-1234")) },
        read_only: false,
    };
    let mcp = UserMcp::new(vec![config], PathBuf::from("/nowhere"));
    assert!(mcp.tools().await.is_empty());
    let sources = mcp.sources().await;
    assert!(
        matches!(&sources[0].status, SourceStatus::Error(why) if why.contains("not on this machine")),
        "{:?}",
        sources[0].status
    );
}

#[test]
fn a_failed_server_rests_before_the_tool_list_tries_it_again() {
    assert!(!cooling(&Link::default()));
    let cooling_now = Link {
        failed: Some("down".into()),
        retry_at: Some(std::time::Instant::now() + RETRY_AFTER),
        ..Link::default()
    };
    assert!(cooling(&cooling_now));
    let over = Link { retry_at: Some(std::time::Instant::now() - RETRY_AFTER), ..Link::default() };
    assert!(!cooling(&over), "the wait is over");
}
