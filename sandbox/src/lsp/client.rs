//! A language-server client over a pair of pipes: start-up, documents, requests, and the
//! wait for diagnostics to settle.
//!
//! A server publishes diagnostics whenever it likes, and rust-analyzer does so in two stages
//! (its own analysis, then `cargo check`, which reports its progress). So diagnostics are
//! settled when the server reports no work in progress and has published or reported nothing for
//! a quiet moment, and the answer says when that didn't happen in time instead of guessing.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

use super::{rpc, uri};

type Writer = Arc<tokio::sync::Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// The time limits of a client.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timeouts {
    /// For the answer to `initialize`.
    pub start: Duration,
    /// For every other request.
    pub request: Duration,
    /// How long the server must be silent for its diagnostics to count as settled.
    pub quiet: Duration,
    /// How long after a change a publish for an older version of the document stands as the
    /// current answer: a server that publishes only what changed (rust-analyzer) says nothing
    /// for an edit that leaves a file as clean as it was.
    pub stale: Duration,
}

/// What a document sync did.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Synced {
    /// The version the server now has.
    pub version: i64,
    /// Whether the text differed from what the server had, so its answer is yet to come.
    pub changed: bool,
}

struct Published {
    version: Option<i64>,
    items: Vec<Value>,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
    published: HashMap<String, Published>,
    progress: HashSet<String>,
    last_activity: Option<Instant>,
    closed: Option<String>,
}

struct Shared {
    state: Mutex<State>,
    changed: Notify,
}

struct Document {
    version: i64,
    text: String,
}

/// What a document is filed under: its path, because a server may spell the same URI differently
/// from us (rust-analyzer leaves `+`, `@` and `(` unencoded, our encoder doesn't).
fn key(uri: &str) -> String {
    uri::to_path(uri).map_or_else(|| uri.to_string(), |path| path.to_string_lossy().into_owned())
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A started server and its open documents.
pub(crate) struct Client {
    writer: Writer,
    shared: Arc<Shared>,
    next_id: AtomicU64,
    timeouts: Timeouts,
    documents: Mutex<HashMap<String, Document>>,
    reader: JoinHandle<()>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Client {
    /// Starts talking to a server: reads what it sends, and does the `initialize` handshake for
    /// the workspace at `root_uri`.
    pub(crate) async fn start(
        reader: Box<dyn AsyncRead + Send + Unpin>,
        writer: Box<dyn AsyncWrite + Send + Unpin>,
        root_uri: &str,
        timeouts: Timeouts,
    ) -> Result<Self, String> {
        let writer: Writer = Arc::new(tokio::sync::Mutex::new(writer));
        let shared = Arc::new(Shared { state: Mutex::new(State::default()), changed: Notify::new() });
        let task = tokio::spawn(read_loop(reader, Arc::clone(&writer), Arc::clone(&shared)));
        let client = Self {
            writer,
            shared,
            next_id: AtomicU64::new(1),
            timeouts,
            documents: Mutex::new(HashMap::new()),
            reader: task,
        };
        let name = root_uri.rsplit('/').next().unwrap_or("workspace");
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "nixxa"},
            "rootUri": root_uri,
            "workspaceFolders": [{"uri": root_uri, "name": name}],
            "capabilities": {
                "textDocument": {
                    "synchronization": {"didSave": true},
                    "publishDiagnostics": {"versionSupport": true},
                    "definition": {"linkSupport": true},
                    "references": {},
                    "hover": {"contentFormat": ["plaintext", "markdown"]},
                },
                "window": {"workDoneProgress": true},
                "workspace": {"configuration": true, "workspaceFolders": true},
            },
        });
        client.call("initialize", params, timeouts.start).await?;
        client.notify("initialized", json!({})).await?;
        Ok(client)
    }

    /// Whether the server is still there.
    pub(crate) fn is_alive(&self) -> bool {
        locked(&self.shared.state).closed.is_none()
    }

    /// Makes the server's copy of the document `text`: opened the first time, replaced after a
    /// change, left alone when it is the same.
    pub(crate) async fn sync(&self, uri: &str, language_id: &str, text: &str) -> Result<Synced, String> {
        enum Step {
            Open,
            Change,
            Same,
        }
        let (version, step) = {
            let mut documents = locked(&self.documents);
            match documents.get_mut(uri) {
                None => {
                    documents.insert(uri.to_string(), Document { version: 1, text: text.to_string() });
                    (1, Step::Open)
                }
                Some(document) if document.text == text => (document.version, Step::Same),
                Some(document) => {
                    document.version += 1;
                    document.text = text.to_string();
                    (document.version, Step::Change)
                }
            }
        };
        match step {
            Step::Open => {
                let document = json!({"uri": uri, "languageId": language_id, "version": version, "text": text});
                self.notify("textDocument/didOpen", json!({"textDocument": document})).await?;
            }
            Step::Change => {
                let document = json!({"uri": uri, "version": version});
                let changes = json!([{"text": text}]);
                self.notify("textDocument/didChange", json!({"textDocument": document, "contentChanges": changes}))
                    .await?;
            }
            Step::Same => return Ok(Synced { version, changed: false }),
        }
        self.notify("textDocument/didSave", json!({"textDocument": {"uri": uri}})).await?;
        Ok(Synced { version, changed: true })
    }

    /// What the server reports for a document it has just been given, once that has settled or
    /// `deadline` has passed; and whether it settled.
    pub(crate) async fn diagnostics(&self, uri: &str, synced: Synced, deadline: Instant) -> (Vec<Value>, bool) {
        let since = Instant::now();
        loop {
            let notified = self.shared.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let (items, settled, closed) = {
                let state = locked(&self.shared.state);
                let published = state.published.get(&key(uri));
                let current = since.elapsed() >= self.timeouts.stale
                    || published.is_none_or(|p| p.version.is_none_or(|version| version >= synced.version));
                let silent = state.last_activity.is_none_or(|at| at.elapsed() >= self.timeouts.quiet);
                let waited = !synced.changed || since.elapsed() >= self.timeouts.quiet;
                let items = published.map(|p| p.items.clone()).unwrap_or_default();
                (items, state.progress.is_empty() && silent && waited && current, state.closed.is_some())
            };
            if settled || closed {
                return (items, settled);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return (items, false);
            }
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep(left.min(self.timeouts.quiet / 2).max(Duration::from_millis(5))) => {}
            }
        }
    }

    /// One request with the usual time limit.
    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params, self.timeouts.request).await
    }

    async fn call(&self, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = locked(&self.shared.state);
            if let Some(why) = &state.closed {
                return Err(why.clone());
            }
            state.pending.insert(id, tx);
        }
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(why) = self.send(&message).await {
            locked(&self.shared.state).pending.remove(&id);
            return Err(why);
        }
        match tokio::time::timeout(limit, rx).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err("the server stopped before it answered".into()),
            Err(_) => {
                locked(&self.shared.state).pending.remove(&id);
                let _ = self.notify("$/cancelRequest", json!({"id": id})).await;
                Err(format!("{method} got no answer in {} seconds", limit.as_secs()))
            }
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let result = rpc::write_message(&mut *self.writer.lock().await, message).await;
        if let Err(why) = &result {
            close(&self.shared, why.clone());
        }
        result
    }
}

fn close(shared: &Shared, why: String) {
    let mut state = locked(&shared.state);
    if state.closed.is_none() {
        for (_, waiting) in state.pending.drain() {
            let _ = waiting.send(Err(why.clone()));
        }
        state.closed = Some(why);
    }
    drop(state);
    shared.changed.notify_waiters();
}

async fn read_loop(reader: Box<dyn AsyncRead + Send + Unpin>, writer: Writer, shared: Arc<Shared>) {
    let mut reader = BufReader::new(reader);
    let why = loop {
        match rpc::read_message(&mut reader).await {
            Ok(Some(message)) => handle(&message, &writer, &shared).await,
            Ok(None) => break "the server closed its output".to_string(),
            Err(why) => break why,
        }
    };
    close(&shared, why);
}

async fn handle(message: &Value, writer: &Writer, shared: &Shared) {
    let method = message.get("method").and_then(Value::as_str);
    match (message.get("id"), method) {
        (Some(id), Some(method)) => {
            let result = if method == "workspace/configuration" {
                let wanted = message.pointer("/params/items").and_then(Value::as_array).map_or(0, Vec::len);
                Value::Array(vec![Value::Null; wanted])
            } else {
                Value::Null
            };
            let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
            let _ = rpc::write_message(&mut *writer.lock().await, &answer).await;
        }
        (Some(id), None) => {
            let Some(id) = id.as_u64() else { return };
            let answer = match message.get("error") {
                Some(error) => {
                    let text = error.get("message").and_then(Value::as_str).unwrap_or("an error");
                    Err(text.to_string())
                }
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            if let Some(waiting) = locked(&shared.state).pending.remove(&id) {
                let _ = waiting.send(answer);
            }
        }
        (None, Some("textDocument/publishDiagnostics")) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let Some(uri) = params.get("uri").and_then(Value::as_str) else { return };
            let items = params.get("diagnostics").and_then(Value::as_array).cloned().unwrap_or_default();
            let version = params.get("version").and_then(Value::as_i64);
            let mut state = locked(&shared.state);
            state.published.insert(key(uri), Published { version, items });
            state.last_activity = Some(Instant::now());
            drop(state);
            shared.changed.notify_waiters();
        }
        (None, Some("$/progress")) => {
            let token = match message.pointer("/params/token") {
                Some(Value::String(token)) => token.clone(),
                Some(other) => other.to_string(),
                None => return,
            };
            let mut state = locked(&shared.state);
            match message.pointer("/params/value/kind").and_then(Value::as_str) {
                Some("begin") => {
                    state.progress.insert(token);
                }
                Some("end") => {
                    state.progress.remove(&token);
                }
                _ => {}
            }
            state.last_activity = Some(Instant::now());
            drop(state);
            shared.changed.notify_waiters();
        }
        _ => {}
    }
}
