//! The Obsidian vault as a knowledge source: the user's notes, searched and read, and each
//! session written back as a note.
//!
//! A vault is a folder of Markdown, so Obsidian need not be running and no plugin is needed
//! (D-012). Discovery reads Obsidian's own registry and takes the open vault, else the most
//! recently used one; a path the user configured replaces it.
//!
//! Everything stays inside the vault: a path is refused if it is absolute, climbs out with `..`,
//! resolves through a link to somewhere else, or names Obsidian's own `.obsidian` folder (read
//! or written). Writes only add files, with a fresh name, written whole and renamed into place;
//! nothing is ever deleted, renamed or overwritten.

#[cfg(test)]
mod tests;

use std::io::Write;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use nixxa_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, PrimerSection, SourceId,
    SourceInfo, SourceStatus, ToolSpec, WorkspaceInfo,
};

use crate::paths::{Platform, obsidian_vault};

/// The source's id: what the status bar shows.
const ID: &str = "vault";
const NAME: &str = "Obsidian vault";
/// The folder session notes go to, unless the user chose another.
const SESSION_FOLDER: &str = "Sessions";
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// The most of the primer that reaches the model.
const PRIMER_CAP: usize = 16 * 1024;
/// The most of one note that is read while searching or following links.
const NOTE_MAX: u64 = 1024 * 1024;
/// How many notes a search returns unless it asks otherwise, and the most it may ask.
const SEARCH_DEFAULT: u64 = 10;
const SEARCH_MAX: u64 = 50;

/// The user's Obsidian vault.
pub struct Obsidian {
    vault: Option<PathBuf>,
    sessions: String,
}

impl Obsidian {
    /// The vault Obsidian has open (else the one used last), if Obsidian and a vault are found.
    #[must_use]
    pub fn discover() -> Self {
        let vault = obsidian_vault(Platform::current(), &|name| std::env::var_os(name), &|path| {
            std::fs::read_to_string(path).ok()
        })
        .filter(|vault| vault.is_dir());
        Self::at(vault)
    }

    /// The vault at `vault`, which the user configured.
    #[must_use]
    pub fn in_vault(vault: PathBuf) -> Self {
        Self::at(Some(vault))
    }

    /// The folder session notes are written to, relative to the vault's root.
    #[must_use]
    pub fn with_sessions(mut self, folder: impl Into<String>) -> Self {
        self.sessions = folder.into();
        self
    }

    fn at(vault: Option<PathBuf>) -> Self {
        Self { vault, sessions: SESSION_FOLDER.into() }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    fn ready(&self) -> bool {
        self.vault.is_some()
    }

    fn root(&self) -> Result<&Path, KnowledgeError> {
        self.vault.as_deref().ok_or_else(|| KnowledgeError::SourceUnavailable(Self::source()))
    }

    fn known(source: &SourceId) -> Result<(), KnowledgeError> {
        if source.as_str() == ID { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }

    /// A note inside the vault, by a path relative to its root: no escape, no `.obsidian`.
    fn note(&self, relative: &str) -> Result<PathBuf, KnowledgeError> {
        let root = self.root()?;
        let asked = Path::new(relative);
        if asked.is_absolute() || relative.trim().is_empty() {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a path inside the vault")));
        }
        if asked.components().any(|part| !matches!(part, Component::Normal(_))) {
            return Err(KnowledgeError::Other(format!("`{relative}` leaves the vault")));
        }
        if asked.components().any(|part| hidden(part.as_os_str())) {
            return Err(KnowledgeError::Other(format!("`{relative}` is in Obsidian's own folder")));
        }
        if !markdown(asked) {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a Markdown note")));
        }
        let path = root.join(asked);
        let real = std::fs::canonicalize(&path)
            .map_err(|err| KnowledgeError::Other(format!("`{relative}` can't be reached: {err}")))?;
        let real_root = std::fs::canonicalize(root)
            .map_err(|err| KnowledgeError::Other(format!("the vault can't be reached: {err}")))?;
        if !real.starts_with(&real_root) {
            return Err(KnowledgeError::Other(format!("`{relative}` resolves outside the vault")));
        }
        if !real.is_file() {
            return Err(KnowledgeError::Other(format!("`{relative}` is not a file")));
        }
        Ok(real)
    }

    /// Every Markdown note in the vault, in path order, without following links or looking in
    /// hidden folders (`.obsidian`, `.trash`).
    fn notes(&self) -> Result<Vec<PathBuf>, KnowledgeError> {
        let root = self.root()?;
        let mut notes = Vec::new();
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            let entries = match std::fs::read_dir(&folder) {
                Ok(entries) => entries,
                Err(err) if folder == root => {
                    return Err(KnowledgeError::Other(format!("the vault can't be read: {err}")));
                }
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let Ok(kind) = entry.file_type() else { continue };
                let path = entry.path();
                if kind.is_dir() {
                    folders.push(path);
                } else if kind.is_file() && markdown(&path) {
                    notes.push(path);
                }
            }
        }
        notes.sort();
        Ok(notes)
    }

    /// The project note for `workspace`: one named after it, else one whose frontmatter says
    /// `project: <name>`. An exact name wins, then the shortest path.
    fn project_note(&self, workspace: &WorkspaceInfo) -> Result<Option<PathBuf>, KnowledgeError> {
        let wanted = workspace.name.trim().to_lowercase();
        if wanted.is_empty() {
            return Ok(None);
        }
        let mut found: Vec<(u8, usize, PathBuf)> = Vec::new();
        for note in self.notes()? {
            let stem = note.file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default();
            let text = read_note(&note).unwrap_or_default();
            let by_project = frontmatter(&text).is_some_and(|front| {
                front.lines().any(|line| {
                    let Some((key, value)) = line.split_once(':') else { return false };
                    key.trim().eq_ignore_ascii_case("project")
                        && value.trim().trim_matches(['"', '\'']).to_lowercase() == wanted
                })
            });
            let rank = if stem == wanted {
                0
            } else if by_project {
                1
            } else if stem.contains(&wanted) {
                2
            } else {
                continue;
            };
            let depth = note.components().count();
            found.push((rank, depth, note));
        }
        found.sort();
        Ok(found.into_iter().next().map(|(_, _, note)| note))
    }
}

#[async_trait]
impl Knowledge for Obsidian {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = if self.ready() { SourceStatus::Ready } else { SourceStatus::Missing };
        vec![SourceInfo { id: Self::source(), name: NAME.into(), status }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        if self.ready() { specs() } else { Vec::new() }
    }

    async fn primer(&self, workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        if !self.ready() {
            return Ok(Primer::default());
        }
        let Some(note) = self.project_note(workspace)? else {
            return Ok(Primer::default());
        };
        let root = self.root()?;
        let text = read_note(&note)
            .ok_or_else(|| KnowledgeError::Other(format!("the project note {} can't be read", shown(&note, root))))?;
        let title = format!("Project note: {}", shown(&note, root));
        Ok(Primer { sections: vec![PrimerSection { source: Self::source(), title, body: capped(&text, PRIMER_CAP) }] })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        if !self.ready() {
            return Err(KnowledgeError::SourceUnavailable(source.clone()));
        }
        let answer = match tool {
            "search" => self.search(&args)?,
            "read" => self.read(&args)?,
            "links" => self.links(&args)?,
            other => return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: other.into() }),
        };
        Ok(Observation::new(id, Outcome::Text { content: capped(&answer, RESULT_CAP) }))
    }

    async fn record(
        &self,
        id: ActionId,
        source: &SourceId,
        entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        let root = self.root()?;
        if entry.body.trim().is_empty() && entry.title.trim().is_empty() {
            return Err(KnowledgeError::Other("the note is empty, so nothing was written".into()));
        }
        let folder = self.session_folder()?;
        std::fs::create_dir_all(&folder)
            .map_err(|err| KnowledgeError::Other(format!("the session folder can't be made: {err}")))?;
        let title = if entry.title.trim().is_empty() { "Session".to_string() } else { entry.title.clone() };
        let note = free_name(&folder, file_name(&title));
        let text = session_note(&title, &entry);
        write_new(&note, &text)?;
        Ok(Observation::new(id, Outcome::Recorded { location: Some(shown(&note, root)) }))
    }
}

impl Obsidian {
    /// The folder session notes go to, checked to stay inside the vault and out of `.obsidian`.
    fn session_folder(&self) -> Result<PathBuf, KnowledgeError> {
        let root = self.root()?;
        let folder = Path::new(&self.sessions);
        if folder.is_absolute()
            || folder.as_os_str().is_empty()
            || folder.components().any(|part| !matches!(part, Component::Normal(_)))
            || folder.components().any(|part| hidden(part.as_os_str()))
        {
            return Err(KnowledgeError::Other(format!("`{}` is not a folder inside the vault", self.sessions)));
        }
        Ok(root.join(folder))
    }

    fn search(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let query = args.get("query").and_then(serde_json::Value::as_str).map(str::trim).unwrap_or("");
        if query.is_empty() {
            return Err(KnowledgeError::Other("`query` is missing: say what to look for".into()));
        }
        let limit = match args.get("limit") {
            None => SEARCH_DEFAULT,
            Some(value) => value
                .as_u64()
                .filter(|limit| (1..=SEARCH_MAX).contains(limit))
                .ok_or_else(|| KnowledgeError::Other(format!("`limit` must be 1 to {SEARCH_MAX}")))?,
        };
        let root = self.root()?;
        let wanted = query.to_lowercase();
        let mut hits: Vec<(u32, PathBuf, String)> = Vec::new();
        for note in self.notes()? {
            let Some(text) = read_note(&note) else { continue };
            let stem = note.file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default();
            let lower = text.to_lowercase();
            let in_body = lower.matches(&wanted).count();
            let score = if stem == wanted {
                100
            } else if stem.contains(&wanted) {
                40
            } else if in_body > 0 {
                0
            } else {
                continue;
            };
            let score = score + u32::try_from(in_body.min(10)).unwrap_or(10);
            let snippet = snippet(&text, &wanted);
            hits.push((score, note, snippet));
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        if hits.is_empty() {
            return Ok(format!("No notes in the vault match `{query}`."));
        }
        let total = hits.len();
        let mut out = format!("{total} note(s) match `{query}` in {}:\n", root.display());
        for (_, note, snippet) in hits.into_iter().take(usize::try_from(limit).unwrap_or(usize::MAX)) {
            out.push_str(&format!("\n{}", shown(&note, root)));
            if !snippet.is_empty() {
                out.push_str(&format!("\n  {snippet}"));
            }
        }
        Ok(out)
    }

    fn read(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let path = args.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        let note = self.note(path)?;
        let text = read_note(&note).ok_or_else(|| KnowledgeError::Other(format!("`{path}` can't be read")))?;
        Ok(format!("{} ({} bytes):\n\n{}", path.trim_start_matches(['/', '\\']), text.len(), text))
    }

    fn links(&self, args: &serde_json::Value) -> Result<String, KnowledgeError> {
        let path = args.get("path").and_then(serde_json::Value::as_str).unwrap_or("");
        let direction = args.get("direction").and_then(serde_json::Value::as_str).unwrap_or("both");
        if !matches!(direction, "both" | "out" | "in") {
            return Err(KnowledgeError::Other("`direction` is both, out or in".into()));
        }
        let note = self.note(path)?;
        let root = self.root()?;
        let target = note.file_stem().map(|stem| stem.to_string_lossy().to_lowercase()).unwrap_or_default();
        let mut out = String::new();
        if direction != "in" {
            let text = read_note(&note).unwrap_or_default();
            let links = wikilinks(&text);
            out.push_str(&format!("Links out of `{}`:\n", shown(&note, root)));
            if links.is_empty() {
                out.push_str("- (none)\n");
            }
            for link in links {
                out.push_str(&format!("- [[{link}]]\n"));
            }
        }
        if direction != "out" {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&format!("Notes linking to `{}`:\n", shown(&note, root)));
            let mut incoming = Vec::new();
            for other in self.notes()? {
                if other == note {
                    continue;
                }
                let Some(text) = read_note(&other) else { continue };
                let links = wikilinks(&text);
                if links.iter().any(|link| resolves(link, &other, &target)) {
                    incoming.push(shown(&other, root));
                }
            }
            if incoming.is_empty() {
                out.push_str("- (none)\n");
            }
            for other in incoming {
                out.push_str(&format!("- {other}\n"));
            }
        }
        Ok(out)
    }
}

/// The tools the vault offers: read-only ones. Writing is the session's own note, not a tool.
fn specs() -> Vec<ToolSpec> {
    let source = || Obsidian::source();
    vec![
        ToolSpec {
            source: source(),
            name: "search".into(),
            description:
                "Search the user's Obsidian vault by file name, frontmatter, tag or text. Returns the matching notes with a line of context."
                    .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "What to look for, in plain words." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": SEARCH_MAX, "description": "How many notes at most (default 10)." }
                },
                "required": ["query"]
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "read".into(),
            description: "Read one note of the user's Obsidian vault, by the path `search` or `links` showed."
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The note's path, relative to the vault." }
                },
                "required": ["path"]
            }),
            mutating: false,
        },
        ToolSpec {
            source: source(),
            name: "links".into(),
            description:
                "Follow a note's `[[wikilinks]]` and find its backlinks: what it points to and what points to it."
                    .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The note's path, relative to the vault." },
                    "direction": { "type": "string", "enum": ["both", "out", "in"], "description": "Which way to look (default both)." }
                },
                "required": ["path"]
            }),
            mutating: false,
        },
    ]
}

/// Whether a path part is one of Obsidian's own (hidden) folders or files.
fn hidden(part: &std::ffi::OsStr) -> bool {
    part.to_string_lossy().starts_with('.')
}

fn markdown(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("md"))
}

/// A note's text, up to what searching reads; `None` if it can't be read.
fn read_note(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > NOTE_MAX {
        let mut file = std::fs::File::open(path).ok()?;
        let mut kept = Vec::with_capacity(usize::try_from(NOTE_MAX).unwrap_or(0));
        std::io::Read::read_to_end(&mut std::io::Read::take(&mut file, NOTE_MAX), &mut kept).ok()?;
        return Some(String::from_utf8_lossy(&kept).into_owned());
    }
    std::fs::read_to_string(path).ok()
}

/// The frontmatter's text (between the `---` lines), if the note starts with one.
fn frontmatter(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("---")?;
    let rest = rest.strip_prefix("\r\n").or_else(|| rest.strip_prefix('\n'))?;
    let end = rest.find("\n---")?;
    Some(&rest[..end])
}

/// A note's path as the model sees it: relative to the vault, with `/` on every OS.
fn shown(path: &Path, root: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative.components().map(|part| part.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// The line with the first match of `wanted` (already lower-case), trimmed to a readable length.
fn snippet(text: &str, wanted: &str) -> String {
    for line in text.lines() {
        if line.to_lowercase().contains(wanted) {
            let line = line.trim();
            let cut = (0..=160.min(line.len())).rev().find(|&at| line.is_char_boundary(at)).unwrap_or(0);
            return if cut < line.len() { format!("{}…", &line[..cut]) } else { line.to_string() };
        }
    }
    String::new()
}

/// The `[[targets]]` of a note, without an alias or a heading.
fn wikilinks(text: &str) -> Vec<String> {
    let mut links = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("[[") {
        rest = &rest[start + 2..];
        let Some(end) = rest.find("]]") else { break };
        let inner = &rest[..end];
        rest = &rest[end + 2..];
        let target = inner.split('|').next().unwrap_or(inner);
        let target = target.split('#').next().unwrap_or(target).trim();
        if !target.is_empty() {
            links.push(target.to_string());
        }
    }
    links
}

/// Whether `link`, written in `from`, points at the note stem `target` (both lower-case).
fn resolves(link: &str, from: &Path, target: &str) -> bool {
    let link = link.trim().trim_end_matches(".md").to_lowercase();
    if link == target {
        return true;
    }
    let folder = from.parent().map(|parent| {
        parent.components().map(|part| part.as_os_str().to_string_lossy().to_lowercase()).collect::<Vec<_>>().join("/")
    });
    let Some(folder) = folder.filter(|folder| !folder.is_empty()) else { return false };
    link == format!("{folder}/{target}")
}

fn file_name(title: &str) -> String {
    let cleaned: String =
        title
            .chars()
            .map(|c| {
                if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                    ' '
                } else {
                    c
                }
            })
            .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let cleaned = cleaned.trim_matches(['.', ' ']);
    let short: String = cleaned.chars().take(80).collect();
    if short.is_empty() { "Session".into() } else { short }
}

/// `name.md`, or the first free `name 2.md`, `name 3.md`… nothing is overwritten.
fn free_name(folder: &Path, name: String) -> PathBuf {
    let first = folder.join(format!("{name}.md"));
    if !first.exists() {
        return first;
    }
    for number in 2..1000 {
        let candidate = folder.join(format!("{name} {number}.md"));
        if !candidate.exists() {
            return candidate;
        }
    }
    folder.join(format!("{name} {}.md", std::process::id()))
}

fn session_note(title: &str, entry: &KnowledgeEntry) -> String {
    let mut out = String::from("---\nsource: nixxa\n");
    out.push_str(&format!("title: \"{}\"\n", title.replace('"', "'").replace('\n', " ")));
    if !entry.tags.is_empty() {
        let tags: Vec<String> = entry.tags.iter().map(|tag| format!("\"{}\"", tag.replace('"', "'"))).collect();
        out.push_str(&format!("tags: [{}]\n", tags.join(", ")));
    }
    out.push_str("---\n\n");
    if !title.trim().is_empty() {
        out.push_str(&format!("# {}\n\n", title.trim()));
    }
    out.push_str(entry.body.trim_end());
    out.push('\n');
    out
}

/// Writes a new note whole, through a temporary file beside it, then moves it into place.
fn write_new(path: &Path, text: &str) -> Result<(), KnowledgeError> {
    let folder = path.parent().unwrap_or(Path::new("."));
    let temporary = folder.join(format!(".nixxa-{}-{}.tmp", std::process::id(), text.len()));
    let failed = |err: std::io::Error| KnowledgeError::Other(format!("the note can't be written: {err}"));
    {
        let mut file = std::fs::File::create(&temporary).map_err(failed)?;
        file.write_all(text.as_bytes()).map_err(failed)?;
        file.sync_all().map_err(failed)?;
    }
    std::fs::rename(&temporary, path).map_err(|err| {
        let _ = std::fs::remove_file(&temporary);
        KnowledgeError::Other(format!("the note can't be written: {err}"))
    })
}

/// `text` cut to `cap`, with a note when it was.
fn capped(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let cut = (0..=cap).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[cut at {} KiB]", &text[..cut], cap / 1024)
}
