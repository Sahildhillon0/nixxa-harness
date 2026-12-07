//! MCP over streamable HTTP: each message is a POST, and the answer comes back as one JSON body
//! or as a server-sent event stream that ends with it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use super::{McpError, Transport};

/// How much of an error page is kept, to say what went wrong.
const BODY_KEPT: usize = 200;

/// A server at a URL.
pub(crate) struct Http {
    client: reqwest::Client,
    url: String,
    bearer: Option<String>,
    session: Mutex<Option<String>>,
    protocol: Mutex<Option<String>>,
    next: AtomicU64,
    timeout: Duration,
}

impl Http {
    /// A server at `url`; with `bearer`, every request carries it as `Authorization: Bearer`.
    pub(crate) fn new(url: &str, bearer: Option<String>, timeout: Duration) -> Self {
        Self {
            client: reqwest::Client::new(),
            url: url.to_string(),
            bearer,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            next: AtomicU64::new(1),
            timeout,
        }
    }

    /// Posts `message`; with `wanted`, returns the message that answers that request id.
    async fn post(&self, message: &Value, wanted: Option<u64>) -> Result<Option<Value>, McpError> {
        let mut request = self
            .client
            .post(&self.url)
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(message.to_string());
        if let Some(bearer) = &self.bearer {
            request = request.header(AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(session) = self.session.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(protocol) = self.protocol.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            request = request.header("MCP-Protocol-Version", protocol);
        }
        let response = request.send().await.map_err(|err| McpError::Network(err.without_url().to_string()))?;
        let status = response.status();
        if let Some(session) = response.headers().get("mcp-session-id").and_then(|value| value.to_str().ok()) {
            *self.session.lock().unwrap_or_else(PoisonError::into_inner) = Some(session.to_string());
        }
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let body: String = body.trim().chars().take(BODY_KEPT).collect();
            return Err(McpError::Http { status: status.as_u16(), body });
        }
        let Some(wanted) = wanted else { return Ok(None) };
        let streamed = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|kind| kind.contains("text/event-stream"));
        if !streamed {
            let body = response.text().await.map_err(|err| McpError::Network(err.without_url().to_string()))?;
            let parsed: Value = serde_json::from_str(&body).map_err(|err| McpError::Protocol(err.to_string()))?;
            return Ok(Some(
                find_answer(parsed, wanted)
                    .ok_or_else(|| McpError::Protocol("the response does not answer the request".into()))?,
            ));
        }
        let mut stream = response.bytes_stream();
        let mut buffer = String::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|err| McpError::Network(err.without_url().to_string()))?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(data) = next_event(&mut buffer) {
                if let Some(answer) =
                    serde_json::from_str::<Value>(&data).ok().and_then(|event| find_answer(event, wanted))
                {
                    return Ok(Some(answer));
                }
            }
        }
        Err(McpError::Closed(String::new()))
    }
}

#[async_trait]
impl Transport for Http {
    async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let message = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let answer = tokio::time::timeout(self.timeout, self.post(&message, Some(id)))
            .await
            .map_err(|_| McpError::Timeout(self.timeout))??
            .ok_or_else(|| McpError::Protocol("no answer".into()))?;
        let result = super::answer_of(&answer)?;
        if method == "initialize" {
            let version = result.get("protocolVersion").and_then(Value::as_str).map(str::to_string);
            *self.protocol.lock().unwrap_or_else(PoisonError::into_inner) = version;
        }
        Ok(result)
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        tokio::time::timeout(self.timeout, self.post(&message, None))
            .await
            .map_err(|_| McpError::Timeout(self.timeout))?
            .map(|_| ())
    }
}

/// The message in `body` (one, or a batch) that answers request `id`.
fn find_answer(body: Value, id: u64) -> Option<Value> {
    let answers =
        |message: &Value| message.get("id").and_then(Value::as_u64) == Some(id) && message.get("method").is_none();
    match body {
        Value::Array(batch) => batch.into_iter().find(answers),
        message if answers(&message) => Some(message),
        _ => None,
    }
}

/// Takes the next complete server-sent event off `buffer` and returns its data.
fn next_event(buffer: &mut String) -> Option<String> {
    loop {
        let normalised = buffer.replace("\r\n", "\n");
        let end = normalised.find("\n\n")?;
        let event: String = normalised[..end].to_string();
        *buffer = normalised[end + 2..].to_string();
        let data: Vec<&str> = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
            .collect();
        if !data.is_empty() {
            return Some(data.join("\n"));
        }
    }
}
