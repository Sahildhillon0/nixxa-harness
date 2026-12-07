//! The client and the service, against a language server that lives in the test.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use nixxa_contracts::{Diagnostic, Location, Outcome, Position, Range, SandboxAction, Severity};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, duplex, split};
use tokio::task::JoinHandle;

use super::rpc::{read_message, write_message};
use super::{Files, Lsp, LspConfig, Spawn, Transport};

#[derive(Clone, Copy, Default)]
struct Behavior {
    progress_never_ends: bool,
    die_after_initialize: bool,
    ignore_hover: bool,
    publishes_only_changes: bool,
    reencodes_uris: bool,
}

fn range(line: u32, from: u32, to: u32) -> Value {
    json!({"start": {"line": line, "character": from}, "end": {"line": line, "character": to}})
}

async fn serve(io: DuplexStream, behavior: Behavior, answered: Arc<AtomicBool>) {
    let (read, mut write) = split(io);
    let mut read = BufReader::new(read);
    let mut documents: HashMap<String, (String, i64)> = HashMap::new();
    let mut last_sent: HashMap<String, Vec<Value>> = HashMap::new();
    while let Ok(Some(message)) = read_message(&mut read).await {
        let id = message.get("id").cloned();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let uri = params.pointer("/textDocument/uri").and_then(Value::as_str).unwrap_or("").to_string();
        let reply = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
        match message.get("method").and_then(Value::as_str) {
            None => {
                if message.get("id") == Some(&json!(9000)) {
                    answered.store(true, Ordering::SeqCst);
                }
            }
            Some("initialize") => {
                let _ = write_message(&mut write, &reply(json!({"capabilities": {}}))).await;
                if behavior.die_after_initialize {
                    return;
                }
            }
            Some("textDocument/didOpen") => {
                let document = &params["textDocument"];
                let text = document["text"].as_str().unwrap_or("").to_string();
                documents.insert(uri, (text, document["version"].as_i64().unwrap_or(0)));
            }
            Some("textDocument/didChange") => {
                let text = params["contentChanges"][0]["text"].as_str().unwrap_or("").to_string();
                documents.insert(uri, (text, params["textDocument"]["version"].as_i64().unwrap_or(0)));
            }
            Some("textDocument/didSave") => {
                let progress = |kind: &str| json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "check", "value": {"kind": kind}}});
                let create = json!({"jsonrpc": "2.0", "id": 9000, "method": "window/workDoneProgress/create", "params": {"token": "check"}});
                let _ = write_message(&mut write, &create).await;
                let _ = write_message(&mut write, &progress("begin")).await;
                if let Some((text, version)) = documents.get(&uri) {
                    let found: Vec<Value> = text
                        .lines()
                        .enumerate()
                        .filter_map(|(line, content)| {
                            let at = content.find("ERROR")?;
                            let from = content[..at].encode_utf16().count() as u32;
                            Some(json!({"range": range(line as u32, from, from + 5), "severity": 1, "code": "E0001", "message": "found ERROR"}))
                        })
                        .collect();
                    let unchanged = behavior.publishes_only_changes && last_sent.get(&uri) == Some(&found);
                    if !unchanged {
                        let shown = if behavior.reencodes_uris { uri.replace("%2B", "+") } else { uri.clone() };
                        let published = json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": shown, "version": version, "diagnostics": found}});
                        last_sent.insert(uri.clone(), found);
                        let _ = write_message(&mut write, &published).await;
                    }
                }
                if !behavior.progress_never_ends {
                    let _ = write_message(&mut write, &progress("end")).await;
                }
            }
            Some("textDocument/definition") => {
                let here = json!({"uri": uri, "range": range(0, 0, 3)});
                let elsewhere = json!({"uri": "file:///elsewhere/lib.rs", "range": range(0, 0, 3)});
                let _ = write_message(&mut write, &reply(json!([here, elsewhere]))).await;
            }
            Some("textDocument/references") => {
                let later = json!({"uri": uri, "range": range(2, 4, 7)});
                let first = json!({"uri": uri, "range": range(0, 0, 3)});
                let _ = write_message(&mut write, &reply(json!([later, first]))).await;
            }
            Some("textDocument/hover") if !behavior.ignore_hover => {
                let hover = json!({"contents": {"kind": "markdown", "value": "fn demo()"}});
                let _ = write_message(&mut write, &reply(hover)).await;
            }
            Some(_) if id.is_some() && !behavior.ignore_hover => {
                let error = json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}});
                let _ = write_message(&mut write, &error).await;
            }
            Some(_) => {}
        }
    }
}

struct EndsWithServer(JoinHandle<()>);

impl Drop for EndsWithServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct FakeSpawn {
    behavior: Behavior,
    installed: bool,
    spawned: Arc<AtomicUsize>,
    answered: Arc<AtomicBool>,
}

#[async_trait]
impl Spawn for FakeSpawn {
    fn installed(&self, _program: &str) -> bool {
        self.installed
    }

    async fn spawn(&self, _command: &[String]) -> Result<Transport, String> {
        self.spawned.fetch_add(1, Ordering::SeqCst);
        let (ours, theirs) = duplex(1 << 20);
        let task = tokio::spawn(serve(theirs, self.behavior, Arc::clone(&self.answered)));
        let (reader, writer) = split(ours);
        Ok(Transport { reader: Box::new(reader), writer: Box::new(writer), guard: Box::new(EndsWithServer(task)) })
    }
}

#[derive(Default)]
struct MemFiles(Mutex<HashMap<String, String>>);

impl MemFiles {
    fn set(&self, path: &str, text: &str) {
        self.0.lock().unwrap().insert(path.to_string(), text.to_string());
    }
}

#[async_trait]
impl Files for MemFiles {
    async fn read(&self, path: &str) -> Result<String, String> {
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err(format!("`{path}` is outside the workspace"));
        }
        let key = path.trim_start_matches("./");
        self.0.lock().unwrap().get(key).cloned().ok_or_else(|| format!("no such file: {path}"))
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("nixxa+lsp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Fixture {
    _scratch: Scratch,
    lsp: Lsp,
    files: MemFiles,
    spawned: Arc<AtomicUsize>,
    answered: Arc<AtomicBool>,
}

fn config() -> LspConfig {
    LspConfig {
        start_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        settle_timeout: Duration::from_secs(10),
        ..LspConfig::default()
    }
}

fn fixture(behavior: Behavior, installed: bool, config: LspConfig, has_project: bool) -> Fixture {
    let scratch = Scratch::new();
    if has_project {
        std::fs::write(scratch.0.join("Cargo.toml"), "[package]\n").unwrap();
    }
    let spawned = Arc::new(AtomicUsize::new(0));
    let answered = Arc::new(AtomicBool::new(false));
    let spawner = FakeSpawn { behavior, installed, spawned: Arc::clone(&spawned), answered: Arc::clone(&answered) };
    let lsp = Lsp::new(scratch.0.clone(), config, Box::new(spawner));
    let files = MemFiles::default();
    files.set("src/lib.rs", "fn demo() {}\nlet s = 1;\ndemo();\n");
    Fixture { _scratch: scratch, lsp, files, spawned, answered }
}

impl Fixture {
    async fn run(&self, action: SandboxAction) -> Outcome {
        self.lsp.run(&action, &self.files).await.0
    }

    async fn diagnostics(&self, path: &str) -> Outcome {
        self.run(SandboxAction::Diagnostics { paths: vec![path.into()] }).await
    }

    fn spawned(&self) -> usize {
        self.spawned.load(Ordering::SeqCst)
    }
}

fn at(line: u32, column: u32) -> Position {
    Position { line, column }
}

#[tokio::test]
async fn diagnostics_come_back_in_the_agents_positions() {
    let f = fixture(Behavior::default(), true, config(), true);
    f.files.set("src/lib.rs", "let s = \"🦀\"; ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("./src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(
        diagnostics,
        vec![Diagnostic {
            path: "src/lib.rs".into(),
            range: Range { start: at(1, 14), end: at(1, 19) },
            severity: Severity::Error,
            message: "found ERROR".into(),
            code: Some("E0001".into()),
        }]
    );
    assert!(f.answered.load(Ordering::SeqCst), "the server's own requests are answered");
}

#[tokio::test]
async fn a_changed_file_is_asked_again_and_a_clean_one_is_clean() {
    let f = fixture(Behavior::default(), true, config(), true);
    let clean = f.diagnostics("src/lib.rs").await;
    assert_eq!(clean, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    f.files.set("src/lib.rs", "fn demo() {}\nERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].range.start, at(2, 1));
    f.files.set("src/lib.rs", "fn demo() {}\n");
    assert_eq!(f.diagnostics("src/lib.rs").await, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    assert_eq!(f.spawned(), 1, "one server for the language, kept");
}

#[tokio::test]
async fn a_server_that_spells_the_uri_differently_is_still_heard() {
    let f = fixture(Behavior { reencodes_uris: true, ..Behavior::default() }, true, config(), true);
    f.files.set("src/lib.rs", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(settled);
    assert_eq!(diagnostics.len(), 1, "a workspace path with a + in it must not make the answer empty");
}

#[tokio::test]
async fn a_server_that_only_publishes_changes_settles_on_a_clean_edit_of_a_clean_file() {
    let f = fixture(Behavior { publishes_only_changes: true, ..Behavior::default() }, true, config(), true);
    assert_eq!(f.diagnostics("src/lib.rs").await, Outcome::Diagnostics { diagnostics: vec![], settled: true });
    f.files.set("src/lib.rs", "fn demo() {}\nlet t = 2;\n");
    let again = tokio::time::timeout(Duration::from_secs(5), f.diagnostics("src/lib.rs"))
        .await
        .expect("a clean answer comes well before the settle limit");
    assert_eq!(again, Outcome::Diagnostics { diagnostics: vec![], settled: true });
}

#[tokio::test]
async fn work_that_never_ends_is_reported_as_not_settled() {
    let slow = LspConfig { settle_timeout: Duration::from_millis(700), ..config() };
    let f = fixture(Behavior { progress_never_ends: true, ..Behavior::default() }, true, slow, true);
    f.files.set("src/lib.rs", "ERROR\n");
    let Outcome::Diagnostics { diagnostics, settled } = f.diagnostics("src/lib.rs").await else {
        panic!("expected diagnostics")
    };
    assert!(!settled, "a server still working must not look finished");
    assert_eq!(diagnostics.len(), 1, "what it had published so far is still reported");
}

#[tokio::test]
async fn definition_references_and_hover_answer_in_workspace_paths() {
    let f = fixture(Behavior::default(), true, config(), true);
    let definition = f.run(SandboxAction::Definition { path: "src/lib.rs".into(), position: at(1, 1) }).await;
    let here = |start: Position, end: Position| Location { path: "src/lib.rs".into(), range: Range { start, end } };
    assert_eq!(
        definition,
        Outcome::Locations { locations: vec![here(at(1, 1), at(1, 4))] },
        "a place outside the workspace is left out"
    );
    let references = f
        .run(SandboxAction::References { path: "src/lib.rs".into(), position: at(1, 4), include_declaration: true })
        .await;
    assert_eq!(
        references,
        Outcome::Locations { locations: vec![here(at(1, 1), at(1, 4)), here(at(3, 5), at(3, 8))] },
        "ordered by position"
    );
    let hover = f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(3, 1) }).await;
    assert_eq!(hover, Outcome::Hover { text: Some("fn demo()".into()) });
}

#[tokio::test]
async fn no_server_to_ask_is_an_answer_not_an_error() {
    let f = fixture(Behavior::default(), true, config(), true);
    f.files.set("README.md", "# hi\n");
    let Outcome::NoLanguageServer { why } = f.diagnostics("README.md").await else { panic!("expected no server") };
    assert!(why.contains("README.md"), "{why}");

    let no_project = fixture(Behavior::default(), true, config(), false);
    let Outcome::NoLanguageServer { why } = no_project.diagnostics("src/lib.rs").await else {
        panic!("expected no server")
    };
    assert!(why.contains("Cargo.toml"), "{why}");

    let not_installed = fixture(Behavior::default(), false, config(), true);
    let Outcome::NoLanguageServer { why } = not_installed.diagnostics("src/lib.rs").await else {
        panic!("expected no server")
    };
    assert!(why.contains("rust-analyzer"), "{why}");
    assert_eq!(f.spawned() + no_project.spawned() + not_installed.spawned(), 0, "nothing was started");
}

#[tokio::test]
async fn bad_arguments_are_refused_before_any_server_starts() {
    let f = fixture(Behavior::default(), true, config(), true);
    let refused = [
        SandboxAction::Diagnostics { paths: vec![] },
        SandboxAction::Diagnostics { paths: vec!["../outside.rs".into()] },
        SandboxAction::Diagnostics { paths: vec!["src/missing.rs".into()] },
        SandboxAction::Definition { path: "src/lib.rs".into(), position: at(0, 1) },
        SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 0) },
        SandboxAction::Hover { path: "/etc/passwd".into(), position: at(1, 1) },
        SandboxAction::Hover { path: "src/lib.rs".into(), position: at(99, 1) },
    ];
    for action in refused {
        let outcome = f.run(action.clone()).await;
        assert!(matches!(outcome, Outcome::Failed { .. }), "{action:?} must be refused, got {outcome:?}");
    }
    assert_eq!(f.spawned(), 1, "only the last one, a line past the end, needed a server to be read at all");
}

#[tokio::test]
async fn a_request_that_gets_no_answer_fails_in_time() {
    let impatient = LspConfig { request_timeout: Duration::from_millis(300), ..config() };
    let f = fixture(Behavior { ignore_hover: true, ..Behavior::default() }, true, impatient, true);
    let Outcome::Failed { message } =
        f.run(SandboxAction::Hover { path: "src/lib.rs".into(), position: at(1, 1) }).await
    else {
        panic!("expected a failure")
    };
    assert!(message.contains("no answer"), "{message}");
}

#[tokio::test]
async fn a_server_that_keeps_dying_is_given_up_on_until_reset() {
    let f = fixture(Behavior { die_after_initialize: true, ..Behavior::default() }, true, config(), true);
    let mut last = None;
    for _ in 0..6 {
        last = Some(f.diagnostics("src/lib.rs").await);
    }
    let Some(Outcome::NoLanguageServer { why }) = last else { panic!("expected no server, got {last:?}") };
    assert!(why.contains("not started again"), "{why}");
    assert_eq!(f.spawned(), 3, "the first start and two restarts, then no more");
    f.lsp.stop().await;
    let _ = f.diagnostics("src/lib.rs").await;
    assert_eq!(f.spawned(), 4, "a reset forgets that it died");
}
