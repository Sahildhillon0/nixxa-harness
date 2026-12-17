//! CI artifacts are separate from both the history database and the checkout's index.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;

use nixxa_contracts::{Event, SessionRecord, Timestamp, Verdict};
use nixxa_controller::scrub::{Scrubbed, Scrubber};
use serde_json::Value;

use super::Run;
use crate::audit;

pub(super) struct Files {
    events: Box<dyn Write>,
    audit: File,
    patch: File,
    summary: File,
    exclude: Vec<PathBuf>,
    scrubber: Arc<Scrubber>,
}

fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.write(true).create_new(true).open(path)
}

impl Files {
    pub(super) fn open(args: &Run, scrubber: Arc<Scrubber>) -> io::Result<Self> {
        fs::create_dir_all(&args.output)?;
        let mut exclude = Vec::new();
        let mut open = |path: &Path| -> io::Result<File> {
            let file = create(path)?;
            exclude.push(path.canonicalize()?);
            Ok(file)
        };
        Ok(Self {
            events: match &args.events {
                Some(path) => Box::new(open(path)?),
                None => Box::new(io::stdout()),
            },
            audit: open(&args.output.join("audit.jsonl"))?,
            patch: open(&args.output.join("changes.patch"))?,
            summary: open(&args.output.join("summary.md"))?,
            exclude,
            scrubber,
        })
    }

    pub(super) fn event(&mut self, event: &Event) -> io::Result<()> {
        // Proposals and prompt reasons can quote raw model output.
        let mut value = serde_json::to_value(event)?;
        clean(&mut value, &self.scrubber);
        writeln!(self.events, "{value}")?;
        self.events.flush()
    }

    pub(super) fn finish(mut self, record: &SessionRecord, status: ExitCode) -> Result<(), String> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_err(|e| e.to_string())?;
        let timestamp = Timestamp(u64::try_from(now.as_millis()).map_err(|e| e.to_string())?);
        let export = audit::build(record, timestamp);
        audit::verify(&export.jsonl).map_err(|e| e.to_string())?;
        self.audit.write_all(export.jsonl.as_bytes()).map_err(|e| e.to_string())?;
        let patch = diff(&record.info.workspace.root, &self.exclude, &self.scrubber)
            .map_err(|e| format!("git diff failed (run in a Git workspace): {e}"))?;
        self.patch.write_all(patch.text.as_bytes()).map_err(|e| e.to_string())?;
        let denied = record.actions.iter().filter(|a| matches!(a.verdict, Verdict::Deny(_))).count();
        let blocked = !patch.found.is_empty();
        let result = if blocked {
            "failed: possible secrets in patch"
        } else if status == ExitCode::SUCCESS {
            "completed"
        } else if status == ExitCode::from(3) {
            "stopped at budget"
        } else {
            "failed"
        };
        // No model-controlled Markdown, mentions or remote images in PR comments.
        writeln!(
            self.summary,
            "## Nixxa CI: {result}\n\n{} actions, {denied} denied. Patch: {} bytes, {} redactions.\n\n\
             Audit: {} records. SHA-256 head: `{}`",
            record.actions.len(),
            patch.text.len(),
            patch.found.len(),
            export.records,
            export.head
        )
        .map_err(|e| e.to_string())?;
        if blocked {
            return Err("patch contains possible secrets; refusing publication".into());
        }
        Ok(())
    }
}

fn clean(value: &mut Value, scrubber: &Scrubber) {
    match value {
        Value::String(text) => *text = scrubber.scrub(text).text,
        Value::Array(items) => items.iter_mut().for_each(|item| clean(item, scrubber)),
        Value::Object(map) => map.values_mut().for_each(|v| clean(v, scrubber)),
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

/// A throwaway index makes new, non-ignored files visible without staging anything.
fn diff(root: &Path, exclude: &[PathBuf], scrubber: &Scrubber) -> io::Result<Scrubbed> {
    let root = root.canonicalize()?;
    let dir = std::env::temp_dir().join(format!("nixxa-ci-index-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let git = || {
        let mut cmd = Command::new("git");
        cmd.current_dir(&root).env_clear().env("GIT_INDEX_FILE", dir.join("index"));
        for name in ["PATH", "SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd
    };
    let checked = |cmd: &mut Command| {
        let output = cmd.output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!("git returned {}", output.status)));
        }
        Ok(output.stdout)
    };
    let result = (|| {
        if git().args(["rev-parse", "--verify", "--quiet", "HEAD"]).output()?.status.success() {
            checked(git().args(["read-tree", "HEAD"]))?;
        } else {
            checked(git().args(["read-tree", "--empty"]))?;
        }
        let mut add = git();
        add.args(["add", "--intent-to-add", "--", "."]);
        for path in exclude {
            if let Ok(rel) = path.strip_prefix(&root) {
                add.arg(format!(":(exclude,literal){}", rel.to_string_lossy().replace('\\', "/")));
            }
        }
        checked(&mut add)?;
        let render =
            |mode: &str| checked(git().args(["diff", mode, "--no-ext-diff", "--no-textconv", "--no-color", "--", "."]));
        let patch = String::from_utf8(render("--binary")?).map_err(|_| io::Error::other("patch isn't UTF-8"))?;
        if !patch.contains("\nGIT binary patch\n") {
            return Ok(scrubber.scrub(&patch));
        }
        // Git compresses and encodes binary hunks. Inspect the unencoded changes instead;
        // replacing bytes in a binary patch would corrupt it, so withhold the whole patch on a hit.
        let raw = render("--text")?;
        let found = scrubber.find(&String::from_utf8_lossy(&raw));
        Ok(Scrubbed { text: if found.is_empty() { patch } else { String::new() }, found })
    })();
    fs::remove_dir_all(dir)?;
    result
}
