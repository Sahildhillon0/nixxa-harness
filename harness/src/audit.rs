//! The audit export (#4, Stage 14): a stored session as hash-chained JSONL, and as Markdown and
//! HTML for people.
//!
//! * Every JSONL record carries its sequence number and the SHA-256 of the record before it
//!   (`prev`), so an edited line shows at once, and a removed one breaks the chain after it. A
//!   final `seal` record repeats the count, so a removed line (or a removed tail) is caught too.
//!   [`verify`] checks all of it.
//! * What is recorded: the session's header, every message as stored (the form the model saw,
//!   already scrubbed), every action with its verdict, who or what approved it, its checkpoint
//!   and its observation, every network request an action made, and every secret redaction (as
//!   the placeholder left behind: the value was never stored anywhere).
//! * Exports keep secrets redacted: the session is stored scrubbed (D-074), and this only adds
//!   the placeholders' names and where they are, never a value.

use std::path::{Path, PathBuf};

use nixxa_contracts::{ActionRecord, Content, Message, NetRequest, SessionRecord, Timestamp};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The first record's `prev`: nothing came before it.
const GENESIS: &str = "genesis";

/// The three forms of one export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Export {
    /// The hash-chained audit log, one JSON object per line.
    pub(crate) jsonl: String,
    /// The same for people, in Markdown.
    pub(crate) markdown: String,
    /// The same for people, as one HTML page.
    pub(crate) html: String,
    /// How many audit records the chain holds (the seal's count).
    pub(crate) records: usize,
    /// The SHA-256 of the seal's line: the head of the chain. The chain is unkeyed, so it only
    /// shows an edit when this is kept somewhere the file's editor can't change.
    pub(crate) head: String,
}

/// The files an export was written to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) jsonl: PathBuf,
    pub(crate) markdown: PathBuf,
    pub(crate) html: PathBuf,
    pub(crate) records: usize,
    /// The chain's head hash, to keep apart from the files.
    pub(crate) head: String,
}

/// Builds the three forms of `record`'s audit, `exported_at` being now.
pub(crate) fn build(record: &SessionRecord, exported_at: Timestamp) -> Export {
    let mut chain = Chain::default();
    chain.push(json!({
        "kind": "session",
        "id": record.info.id.as_str(),
        "workspace": &record.info.workspace.name,
        "root": record.info.workspace.root.display().to_string(),
        "account": record.info.account.to_string(),
        "started_at": record.info.started_at.0,
        "started": stamp(record.info.started_at.0),
        "exported_at": exported_at.0,
        "exported": stamp(exported_at.0),
    }));
    let mut redactions: Vec<(u64, String, String)> = Vec::new();
    for (index, message) in record.messages.iter().enumerate() {
        chain.push(json!({
            "kind": "message",
            "at": message.at.0,
            "when": stamp(message.at.0),
            "role": message.role,
            "content": &message.content,
        }));
        for placeholder in placeholders(&serde_json::to_value(&message.content).unwrap_or(Value::Null)) {
            redactions.push((message.at.0, format!("message {index}"), placeholder));
        }
    }
    for action in &record.actions {
        chain.push(action_record(action));
        if let Some(observation) = &action.observation {
            for request in &observation.network {
                chain.push(network_record(action, request));
            }
        }
        let mut searched = json!({ "request": &action.request, "observation": &action.observation });
        if let Some(checkpoint) = &action.checkpoint {
            searched["checkpoint"] = json!(checkpoint.as_str());
        }
        for placeholder in placeholders(&searched) {
            redactions.push((action.at.0, format!("action {}", action.request.id), placeholder));
        }
    }
    for (at, source, placeholder) in redactions {
        chain.push(json!({
            "kind": "redaction",
            "at": at,
            "when": stamp(at),
            "where": source,
            "placeholder": placeholder,
            "secret_kind": secret_kind(&placeholder),
            "note": "the value was replaced before it was stored; it is nowhere in this export",
        }));
    }
    let records = chain.records();
    chain.push(json!({ "kind": "seal", "records": records }));
    let head = chain.prev.clone();
    let jsonl = chain.lines.join("\n") + "\n";
    let markdown = markdown(record, exported_at, &jsonl);
    let html = html("Nixxa audit", markdown_body(record, exported_at, records));
    Export { jsonl, markdown, html, records, head }
}

/// Writes the export of `record` into `dir` (made if needed), returning the files.
pub(crate) fn write(dir: &Path, record: &SessionRecord, exported_at: Timestamp) -> Result<Written, String> {
    let export = build(record, exported_at);
    // Never write a log whose chain doesn't verify (it always should: this is a bug guard).
    verify(&export.jsonl).map_err(|broken| format!("the audit chain doesn't verify: {broken}"))?;
    private_dir(dir).map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    let name: String = record
        .info
        .id
        .as_str()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let jsonl = dir.join(format!("{name}.jsonl"));
    let markdown = dir.join(format!("{name}.md"));
    let html = dir.join(format!("{name}.html"));
    for (path, text) in [(&jsonl, &export.jsonl), (&markdown, &export.markdown), (&html, &export.html)] {
        private_file(path, text).map_err(|err| format!("could not write {}: {err}", path.display()))?;
    }
    Ok(Written { jsonl, markdown, html, records: export.records, head: export.head })
}

/// Makes `dir` (and its parents) if needed; on Unix the export directory itself is the owner's
/// only (0700), as the session store is: an export holds the whole session.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes `text` to `path`, readable by the owner only on Unix (0600), also when the file was
/// already there with wider permissions.
fn private_file(path: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(text.as_bytes())
}

/// Checks an exported JSONL audit file, returning how many records its chain holds and its
/// head hash (to compare with one kept apart from the file).
pub(crate) fn verify_file(path: &Path) -> Result<(usize, String), String> {
    let text = std::fs::read_to_string(path).map_err(|err| format!("{}: {err}", path.display()))?;
    let records = verify(&text).map_err(|broken| format!("{}: {broken}", path.display()))?;
    Ok((records, head(&text)))
}

/// A chain's head: the SHA-256 of its last line (the seal).
pub(crate) fn head(jsonl: &str) -> String {
    hash(jsonl.lines().rfind(|line| !line.trim().is_empty()).unwrap_or_default())
}

/// One action as an audit record.
fn action_record(action: &ActionRecord) -> Value {
    json!({
        "kind": "action",
        "at": action.at.0,
        "when": stamp(action.at.0),
        "id": action.request.id.as_str(),
        "request": &action.request,
        "verdict": &action.verdict,
        "approved_by": &action.approved_by,
        "checkpoint": action.checkpoint.as_ref().map(nixxa_contracts::CheckpointId::as_str),
        "observation": &action.observation,
    })
}

/// One network request, with the action it came from.
fn network_record(action: &ActionRecord, request: &NetRequest) -> Value {
    json!({
        "kind": "network",
        "at": request.time.0,
        "when": stamp(request.time.0),
        "action": action.request.id.as_str(),
        "host": &request.host,
        "port": request.port,
        "method": request.method.as_deref(),
        "url": request.url.as_deref(),
        "result": &request.result,
        "bytes_up": request.bytes_up,
        "bytes_down": request.bytes_down,
        "duration_ms": request.duration_ms,
    })
}

/// The hash chain being built: each record's line, and the hash of the last.
#[derive(Debug, Default)]
struct Chain {
    lines: Vec<String>,
    prev: String,
}

impl Chain {
    /// Adds one record: its sequence number and the previous record's hash, then its own line.
    fn push(&mut self, mut body: Value) {
        let seq = self.lines.len();
        let prev = if seq == 0 { GENESIS.to_string() } else { std::mem::take(&mut self.prev) };
        if let Some(fields) = body.as_object_mut() {
            fields.insert("seq".into(), json!(seq));
            fields.insert("prev".into(), json!(prev));
        }
        let line = serde_json::to_string(&body).expect("a record is JSON");
        self.prev = hash(&line);
        self.lines.push(line);
    }

    /// How many records came before the seal being pushed.
    fn records(&self) -> usize {
        self.lines.len()
    }
}

/// A record's hash: the SHA-256 of its line exactly as written, in lowercase hex.
fn hash(line: &str) -> String {
    let digest = Sha256::digest(line.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Why a chain doesn't verify.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Broken {
    /// A line isn't a JSON object.
    NotARecord { line: usize },
    /// A record's sequence number isn't its line's.
    OutOfOrder { line: usize, seq: u64 },
    /// A record's `prev` isn't the hash of the line before it.
    Chain { line: usize },
    /// The seal says a different number of records.
    Count { line: usize, sealed: u64, found: usize },
    /// The last record isn't the seal (a removed tail, or no export at all).
    Unsealed,
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotARecord { line } => write!(f, "line {line} is not a JSON object"),
            Self::OutOfOrder { line, seq } => {
                write!(f, "line {line} says it is record {seq}: a record is missing or moved")
            }
            Self::Chain { line } => {
                write!(f, "line {line} doesn't follow the record before it: a line was removed or edited")
            }
            Self::Count { line, sealed, found } => {
                write!(f, "line {line}: the seal says {sealed} records, the chain has {found}")
            }
            Self::Unsealed => write!(f, "the chain doesn't end with its seal: the last line was removed"),
        }
    }
}

/// Checks a JSONL audit log's chain, returning how many records it holds before the seal, or
/// what is broken.
pub(crate) fn verify(jsonl: &str) -> Result<usize, Broken> {
    let lines: Vec<&str> = jsonl.lines().filter(|line| !line.trim().is_empty()).collect();
    let mut prev = GENESIS.to_string();
    let mut records = 0usize;
    let mut sealed: Option<u64> = None;
    for (index, line) in lines.iter().enumerate() {
        if sealed.is_some() {
            return Err(Broken::NotARecord { line: index + 1 });
        }
        let record: Value = serde_json::from_str(line).map_err(|_| Broken::NotARecord { line: index + 1 })?;
        let Some(object) = record.as_object() else {
            return Err(Broken::NotARecord { line: index + 1 });
        };
        let seq = object.get("seq").and_then(Value::as_u64).unwrap_or(u64::MAX);
        if seq != index as u64 {
            return Err(Broken::OutOfOrder { line: index + 1, seq });
        }
        if object.get("prev").and_then(Value::as_str) != Some(prev.as_str()) {
            return Err(Broken::Chain { line: index + 1 });
        }
        if object.get("kind").and_then(Value::as_str) == Some("seal") {
            sealed = object.get("records").and_then(Value::as_u64);
        } else {
            records += 1;
        }
        prev = hash(line);
    }
    match sealed {
        None => Err(Broken::Unsealed),
        Some(count) if count as usize != records => {
            Err(Broken::Count { line: lines.len(), sealed: count, found: records })
        }
        Some(_) => Ok(records),
    }
}

/// Every `‹secret:…›` placeholder in the strings of `value`, in order, once each.
fn placeholders(value: &Value) -> Vec<String> {
    fn walk(value: &Value, found: &mut Vec<String>) {
        match value {
            Value::String(text) => {
                let mut rest = text.as_str();
                while let Some(start) = rest.find('‹') {
                    rest = &rest[start..];
                    let Some(end) = rest.find('›') else { break };
                    let after = end + '›'.len_utf8();
                    let candidate = &rest[..after];
                    if candidate.starts_with("‹secret:") && !found.iter().any(|known| known == candidate) {
                        found.push(candidate.to_string());
                    }
                    rest = &rest[after..];
                }
            }
            Value::Array(items) => items.iter().for_each(|item| walk(item, found)),
            Value::Object(fields) => fields.values().for_each(|field| walk(field, found)),
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, &mut found);
    found
}

/// A placeholder's kind: `‹secret:aws-access-key#3f2a›` is an `aws-access-key`.
fn secret_kind(placeholder: &str) -> String {
    placeholder.trim_start_matches("‹secret:").trim_end_matches('›').split('#').next().unwrap_or_default().to_string()
}

/// Milliseconds since the epoch as `YYYY-MM-DD HH:MM:SS UTC`.
fn stamp(ms: u64) -> String {
    crate::sessions::stamp(Timestamp(ms))
}

/// An action's description in one line: its kind and what it acts on.
fn describe(request: &nixxa_contracts::ActionRequest) -> String {
    let (kind, target) = crate::ui::describe(request);
    format!("{kind} {target}")
}

// -------------------------------------------------------------------------------------------
// The human-readable forms
// -------------------------------------------------------------------------------------------

/// One line of a message's content for people: the text, or what the action was.
fn content_words(message: &Message) -> String {
    match &message.content {
        Content::Text { text } => text.clone(),
        Content::Summary { text } => format!("(summary) {text}"),
        Content::Reasoning { provider, .. } => format!("(reasoning from {provider}, not shown)"),
        Content::Plan { plan } => {
            let steps: Vec<String> = plan
                .steps
                .iter()
                .map(|step| match step {
                    nixxa_contracts::PlanStep::Patch { path, .. } => format!("edit {path}"),
                    nixxa_contracts::PlanStep::Exec { command, .. } => format!("run `{command}`"),
                })
                .collect();
            format!("(plan) {}\n{}", plan.summary, steps.join("\n"))
        }
        Content::Action { request } => format!("(action) {} {}", request.id, describe(request)),
        Content::Observation { observation } => format!("(result) {}", outcome_words(&observation.outcome)),
    }
}

/// An outcome in a few words or its whole text.
fn outcome_words(outcome: &nixxa_contracts::Outcome) -> String {
    use nixxa_contracts::Outcome;
    match outcome {
        Outcome::Exec { exit_code, stdout, stderr } => {
            format!("exit {exit_code:?}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}")
        }
        Outcome::Started { job } => format!("started {job}"),
        Outcome::Text { content } | Outcome::File { content, .. } => content.clone(),
        Outcome::Patched { diff, .. } => diff.clone(),
        Outcome::Listing { entries } => entries.iter().map(|entry| entry.name.clone()).collect::<Vec<_>>().join("\n"),
        Outcome::Written { bytes } => format!("wrote {bytes} bytes"),
        Outcome::Recorded { location } => {
            format!("recorded{}", location.as_deref().map(|l| format!(" at {l}")).unwrap_or_default())
        }
        Outcome::Diagnostics { diagnostics, settled } => {
            let mut lines: Vec<String> = diagnostics
                .iter()
                .map(|d| format!("{}:{}:{} {}", d.path, d.range.start.line, d.range.start.column, d.message))
                .collect();
            if !settled {
                lines.push("(the server had not settled)".into());
            }
            lines.join("\n")
        }
        Outcome::Locations { locations } => locations
            .iter()
            .map(|l| format!("{}:{}:{}", l.path, l.range.start.line, l.range.start.column))
            .collect::<Vec<_>>()
            .join("\n"),
        Outcome::Hover { text } => text.clone().unwrap_or_default(),
        Outcome::NoLanguageServer { why } => format!("no language server: {why}"),
        Outcome::Denied { reason } => format!("refused: {reason}"),
        Outcome::Failed { message } => format!("failed: {message}"),
    }
}

/// Who or what approved an action, in words.
fn approval_words(action: &ActionRecord) -> String {
    use nixxa_contracts::ApprovedBy;
    match &action.approved_by {
        None => String::new(),
        Some(ApprovedBy::User) => " · approved by the user".into(),
        Some(ApprovedBy::Auto) => " · approved by Auto".into(),
        Some(ApprovedBy::Plan) => " · approved with its plan".into(),
        Some(ApprovedBy::Policy(rule)) => format!(" · allowed by the policy ({rule})"),
        Some(ApprovedBy::Ci) => " · approved by CI".into(),
    }
}

/// The verdict in words.
fn verdict_words(verdict: &nixxa_contracts::Verdict) -> String {
    match verdict {
        nixxa_contracts::Verdict::Allow => "allowed".into(),
        nixxa_contracts::Verdict::Ask(reason) => format!("asked: {reason}"),
        nixxa_contracts::Verdict::Deny(reason) => format!("refused: {reason}"),
    }
}

/// The Markdown export: the header, then messages, actions and their network requests.
fn markdown(record: &SessionRecord, exported_at: Timestamp, jsonl: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!("# Nixxa session {}\n\n", record.info.id));
    out.push_str(&format!(
        "- workspace: {} (`{}`)\n- account: {}\n- started: {}\n- exported: {}\n\n",
        record.info.workspace.name,
        record.info.workspace.root.display(),
        record.info.account,
        stamp(record.info.started_at.0),
        stamp(exported_at.0)
    ));
    out.push_str("## Messages\n\n");
    for message in &record.messages {
        out.push_str(&format!("### {:?} · {}\n\n", message.role, stamp(message.at.0)));
        out.push_str(&fenced(&content_words(message)));
        out.push('\n');
    }
    out.push_str("## Actions\n\n");
    for action in &record.actions {
        out.push_str(&format!(
            "### {} · {} · {}{} · {}\n\n",
            action.request.id,
            describe(&action.request),
            verdict_words(&action.verdict),
            approval_words(action),
            stamp(action.at.0)
        ));
        if let Some(checkpoint) = &action.checkpoint {
            out.push_str(&format!("checkpoint: `{checkpoint}`\n\n"));
        }
        if let Some(observation) = &action.observation {
            out.push_str(&fenced(&outcome_words(&observation.outcome)));
            out.push('\n');
            for request in &observation.network {
                out.push_str(&format!("- network: {}\n", network_words(request)));
            }
            if !observation.network.is_empty() {
                out.push('\n');
            }
        }
    }
    out.push_str("## Verification\n\n");
    out.push_str(
        "The JSONL export beside this file is hash-chained: every record carries the SHA-256 of the \
         one before it, and a seal repeats the count. Nixxa checks it when it writes the export; \
         `nixxa` refuses an export whose chain is broken. The chain has no key: it shows an \
         accidental or partial change, but whoever can rewrite the JSONL can rebuild the whole \
         chain (and this file). To show a deliberate edit, keep the head hash below somewhere \
         else, and compare it with what `nixxa --verify` prints.\n\n",
    );
    out.push_str(&format!("The chain's head: `{}`\n", head(jsonl)));
    out
}

/// A network request in words.
fn network_words(request: &NetRequest) -> String {
    let result = match &request.result {
        nixxa_contracts::NetResult::Allowed => "allowed".to_string(),
        nixxa_contracts::NetResult::Blocked { reason } => format!("blocked: {reason}"),
    };
    format!(
        "{}:{} {}{} · {result} · {} up / {} down · {} ms",
        request.host,
        request.port,
        request.method.as_deref().unwrap_or(""),
        request.url.as_deref().map(|url| format!(" {url}")).unwrap_or_default(),
        request.bytes_up,
        request.bytes_down,
        request.duration_ms
    )
}

/// `text` as a fenced block, so the agent's own Markdown can't restructure the report.
fn fenced(text: &str) -> String {
    let mut fence = String::from("```");
    while text.contains(&fence) {
        fence.push('`');
    }
    format!("{fence}\n{}\n{fence}", text.trim_end_matches('\n'))
}

/// The HTML body, from the same data.
fn markdown_body(record: &SessionRecord, exported_at: Timestamp, records: usize) -> Vec<(String, String)> {
    let mut body: Vec<(String, String)> = Vec::new();
    body.push(("h1".into(), format!("Nixxa session {}", record.info.id)));
    body.push((
        "p".into(),
        format!(
            "workspace {} · account {} · started {} · exported {} · {records} audit records",
            record.info.workspace.name,
            record.info.account,
            stamp(record.info.started_at.0),
            stamp(exported_at.0)
        ),
    ));
    body.push(("h2".into(), "Messages".into()));
    for message in &record.messages {
        body.push(("h3".into(), format!("{:?} · {}", message.role, stamp(message.at.0))));
        body.push(("pre".into(), content_words(message)));
    }
    body.push(("h2".into(), "Actions".into()));
    for action in &record.actions {
        body.push((
            "h3".into(),
            format!(
                "{} · {} · {}{} · {}",
                action.request.id,
                describe(&action.request),
                verdict_words(&action.verdict),
                approval_words(action),
                stamp(action.at.0)
            ),
        ));
        if let Some(observation) = &action.observation {
            body.push(("pre".into(), outcome_words(&observation.outcome)));
            for request in &observation.network {
                body.push(("li".into(), network_words(request)));
            }
        }
    }
    body.push((
        "p".into(),
        "The JSONL export is hash-chained: each record carries the SHA-256 of the one before it, and a seal repeats the count."
            .into(),
    ));
    body
}

/// A whole HTML page from tagged parts.
fn html(title: &str, body: Vec<(String, String)>) -> String {
    let mut out = format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<title>{}</title>\n\
         <style>body{{font-family:system-ui,sans-serif;max-width:60rem;margin:2rem auto;padding:0 1rem;}}\
         pre{{background:#f4f4f4;padding:.5rem;overflow-x:auto;white-space:pre-wrap;}}</style>\n</head>\n<body>\n",
        escape(title)
    );
    for (tag, text) in body {
        out.push_str(&format!("<{tag}>{}</{tag}>\n", escape(&text)));
    }
    out.push_str("</body>\n</html>\n");
    out
}

/// `text` with HTML's special characters escaped.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use nixxa_contracts::{
        AccountRef, Action, ActionId, ActionRequest, ApprovedBy, Message, NetRequest, NetResult, Observation, Outcome,
        Role, SandboxAction, SessionId, SessionInfo, Timestamp, Verdict, WorkspaceInfo,
    };

    use super::*;

    fn request() -> ActionRequest {
        ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: None,
        }
    }

    /// A stored session with one action that ran a command, made two network requests (one
    /// blocked), and a message holding a redacted secret.
    fn session() -> SessionRecord {
        let mut observation = Observation::new(
            ActionId::new("a1"),
            Outcome::Exec { exit_code: Some(1), stdout: "ok\n".into(), stderr: "boom\n".into() },
        );
        observation.network = vec![
            NetRequest {
                time: Timestamp(4),
                job: None,
                host: "crates.io".into(),
                port: 443,
                method: None,
                url: None,
                bytes_up: 10,
                bytes_down: 20,
                duration_ms: 5,
                result: NetResult::Allowed,
            },
            NetRequest {
                time: Timestamp(5),
                job: None,
                host: "evil.example".into(),
                port: 443,
                method: None,
                url: None,
                bytes_up: 0,
                bytes_down: 0,
                duration_ms: 1,
                result: NetResult::Blocked { reason: "not allowed".into() },
            },
        ];
        SessionRecord {
            info: SessionInfo {
                id: SessionId::new("s1"),
                workspace: WorkspaceInfo { name: "demo".into(), root: PathBuf::from("/tmp/demo") },
                account: AccountRef::new("anthropic", "default"),
                started_at: Timestamp(1),
                first_message: Some("hello".into()),
            },
            messages: vec![
                Message::text(Role::User, "hello ‹secret:aws-access-key#abcd›", Timestamp(2)),
                Message::text(Role::Agent, "Running the tests.", Timestamp(3)),
                Message {
                    role: Role::Observation,
                    content: Content::Observation { observation: observation.clone() },
                    at: Timestamp(6),
                },
            ],
            actions: vec![ActionRecord {
                request: request(),
                verdict: Verdict::Allow,
                approved_by: Some(ApprovedBy::User),
                observation: Some(observation),
                checkpoint: Some(nixxa_contracts::CheckpointId::new("run-1.2")),
                at: Timestamp(6),
            }],
        }
    }

    #[test]
    fn the_audit_shows_every_action_who_approved_it_and_every_network_request() {
        let export = build(&session(), Timestamp(10));
        let records: Vec<Value> =
            export.jsonl.lines().map(|line| serde_json::from_str(line).expect("each line is JSON")).collect();
        let kinds: Vec<&str> = records.iter().filter_map(|r| r["kind"].as_str()).collect();
        assert_eq!(kinds.iter().filter(|k| **k == "action").count(), 1, "{kinds:?}");
        assert_eq!(kinds.iter().filter(|k| **k == "network").count(), 2, "both requests: {kinds:?}");
        assert_eq!(kinds.iter().filter(|k| **k == "redaction").count(), 1, "the placeholder: {kinds:?}");
        assert_eq!(kinds.last(), Some(&"seal"));
        let action = records.iter().find(|r| r["kind"] == "action").unwrap();
        assert_eq!(action["approved_by"]["by"], "user");
        assert_eq!(action["verdict"]["verdict"], "allow");
        assert_eq!(action["checkpoint"], "run-1.2");
        let network: Vec<&Value> = records.iter().filter(|r| r["kind"] == "network").collect();
        assert_eq!(network[0]["host"], "crates.io");
        assert_eq!(network[1]["host"], "evil.example");
        assert_eq!(network[1]["result"]["result"], "blocked");
        let redaction = records.iter().find(|r| r["kind"] == "redaction").unwrap();
        assert_eq!(redaction["secret_kind"], "aws-access-key");
        assert_eq!(redaction["placeholder"], "‹secret:aws-access-key#abcd›");
        // The value is nowhere (it never was: only the placeholder is stored).
        assert!(export.jsonl.contains("‹secret:aws-access-key#abcd›"));
        // People's forms show the same.
        assert!(export.markdown.contains("approved by the user"), "{}", export.markdown);
        assert!(export.markdown.contains("crates.io"), "{}", export.markdown);
        assert!(export.html.contains("evil.example"));
        assert!(!export.html.contains("<script>"));
    }

    #[test]
    fn the_chain_verifies_and_a_removed_or_edited_line_fails() {
        let export = build(&session(), Timestamp(10));
        assert_eq!(verify(&export.jsonl), Ok(export.records));
        let lines: Vec<String> = export.jsonl.lines().map(str::to_string).collect();
        // A removed line: the one after it doesn't follow.
        let removed: Vec<&str> =
            lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, line)| line.as_str()).collect();
        assert_eq!(
            verify(&removed.join("\n")),
            Err(Broken::OutOfOrder { line: 3, seq: 3 }),
            "the sequence shows it first"
        );
        // An edited line: its own hash changes, so the next one doesn't follow.
        let mut edited = lines.clone();
        edited[1] = edited[1].replace("\"hello", "\"hello there");
        assert_eq!(verify(&edited.join("\n")), Err(Broken::Chain { line: 3 }));
        // The last line removed: no seal.
        assert_eq!(verify(&lines[..lines.len() - 1].join("\n")), Err(Broken::Unsealed));
        // The seal's count edited (its prev made right again): the count shows it.
        let mut sealed_lines = lines.clone();
        let last = sealed_lines.len() - 1;
        let mut seal: Value = serde_json::from_str(&sealed_lines[last]).unwrap();
        seal["records"] = json!(999);
        seal["prev"] = json!(hash(&sealed_lines[last - 1]));
        sealed_lines[last] = serde_json::to_string(&seal).unwrap();
        assert_eq!(
            verify(&sealed_lines.join("\n")),
            Err(Broken::Count { line: lines.len(), sealed: 999, found: export.records })
        );
        // Not an audit log at all.
        assert_eq!(verify(""), Err(Broken::Unsealed));
    }

    #[test]
    fn the_files_are_written_named_by_session() {
        let dir = std::env::temp_dir().join(format!("nixxa-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let written = write(&dir, &session(), Timestamp(10)).expect("written");
        assert!(written.jsonl.ends_with("s1.jsonl"));
        let read = std::fs::read_to_string(&written.jsonl).unwrap();
        assert_eq!(verify(&read), Ok(written.records));
        assert!(written.markdown.exists() && written.html.exists());
        // The head is the seal's hash, in the Markdown too, and what verifying the file gives.
        assert_eq!(written.head, head(&read));
        assert_eq!(verify_file(&written.jsonl), Ok((written.records, written.head.clone())));
        assert!(std::fs::read_to_string(&written.markdown).unwrap().contains(&written.head));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir), 0o700, "the export directory is the owner's only, as the store is");
            for path in [&written.jsonl, &written.markdown, &written.html] {
                assert_eq!(mode(path), 0o600, "{}", path.display());
            }
            // A file already there with wider permissions is narrowed when written again.
            std::fs::set_permissions(&written.html, std::fs::Permissions::from_mode(0o644)).unwrap();
            write(&dir, &session(), Timestamp(11)).expect("written again");
            assert_eq!(mode(&written.html), 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The exit criterion, through the real store: a stored session exports every action, who
    /// approved it and every network request, the chain verifies, and a removed line fails it.
    #[tokio::test]
    async fn a_stored_sessions_export_has_every_action_approval_and_network_request() {
        use nixxa_contracts::{NewSession, Store as _};
        let dir = std::env::temp_dir().join(format!("nixxa-audit-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = nixxa_db::SqliteStore::open(dir.join("nixxa.db")).await.expect("store");
        let fixture = session();
        let info = store
            .create_session(NewSession {
                workspace: fixture.info.workspace.clone(),
                account: fixture.info.account.clone(),
                started_at: fixture.info.started_at,
            })
            .await
            .expect("session");
        for message in &fixture.messages {
            store.append_message(&info.id, message.clone()).await.expect("message");
        }
        for action in &fixture.actions {
            store.append_action(&info.id, action.clone()).await.expect("action");
        }
        let record = store.load_session(&info.id).await.expect("load");
        let written = write(&dir.join("exports"), &record, Timestamp(10)).expect("export");
        let jsonl = std::fs::read_to_string(&written.jsonl).expect("read");
        assert_eq!(verify(&jsonl), Ok(written.records));
        let records: Vec<Value> = jsonl.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(records.iter().filter(|r| r["kind"] == "action").count(), 1);
        assert_eq!(records.iter().filter(|r| r["kind"] == "network").count(), 2, "every request");
        let action = records.iter().find(|r| r["kind"] == "action").unwrap();
        assert_eq!(action["approved_by"]["by"], "user", "who approved it");
        assert_eq!(action["checkpoint"], "run-1.2");
        // A removed line fails the chain.
        let lines: Vec<&str> = jsonl.lines().collect();
        let removed =
            lines.iter().enumerate().filter(|(i, _)| *i != 2).map(|(_, line)| *line).collect::<Vec<_>>().join("\n");
        assert!(verify(&removed).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
