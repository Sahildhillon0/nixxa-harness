//! CodeGraph (`codegraph serve --mcp`) as a knowledge source: a code index of the workspace that
//! answers "who calls this" and "what does this touch" in one call instead of a search for each.
//!
//! It is a source only when the workspace has been indexed (a `.codegraph/` folder, which the
//! user asks for) and the `codegraph` program is installed; otherwise it is missing, which is
//! not an error. Its tools only read, so a call needs no approval (D-132); the cost is that an
//! answer can quote any indexed file, including ones the project policy asks first for, which
//! unlike the repo map it cannot be told to leave out.

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use nixxa_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, SourceId, SourceInfo,
    SourceStatus, ToolSpec, WorkspaceInfo,
};
use tokio::sync::Mutex;

use crate::mcp::{Client, McpTool, REQUEST_TIMEOUT, Spawn, Stdio};

/// The source's id.
const ID: &str = "codegraph";
const PROGRAM: &str = "codegraph";
/// The folder an index lives in, which is what says a workspace has one.
const INDEX_DIR: &str = ".codegraph";
/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// How long building an index may take.
const INDEX_TIMEOUT: Duration = Duration::from_secs(600);
/// What the server and the indexer are given of this process's environment; nothing else.
const PASSED_ON: [&str; 10] =
    ["PATH", "HOME", "USERPROFILE", "SYSTEMROOT", "TMPDIR", "TEMP", "TMP", "LANG", "APPDATA", "LOCALAPPDATA"];

/// A running server and what it offers.
struct Up {
    client: Client,
    tools: Vec<McpTool>,
}

/// The connection, started when it is first needed and again after it breaks.
#[derive(Default)]
struct Link {
    up: Option<Up>,
    failed: Option<String>,
}

/// CodeGraph for one workspace.
pub struct CodeGraph {
    root: PathBuf,
    launch: Option<Spawn>,
    link: Mutex<Link>,
}

impl CodeGraph {
    /// CodeGraph for the workspace at `root`, using the `codegraph` found on `PATH`.
    #[must_use]
    pub fn discover(root: PathBuf) -> Self {
        let mut env: Vec<(String, String)> =
            PASSED_ON.iter().filter_map(|name| Some(((*name).to_string(), std::env::var(name).ok()?))).collect();
        env.push(("CODEGRAPH_TELEMETRY".into(), "0".into()));
        let launch = find_on_path(PROGRAM).map(|program| Spawn {
            program,
            args: vec!["serve".into(), "--mcp".into(), "--path".into(), root.display().to_string()],
            cwd: root.clone(),
            env,
        });
        Self::new(root, launch)
    }

    fn new(root: PathBuf, launch: Option<Spawn>) -> Self {
        Self { root, launch, link: Mutex::new(Link::default()) }
    }

    fn source() -> SourceId {
        SourceId::new(ID)
    }

    fn indexed(&self) -> bool {
        self.launch.is_some() && self.root.join(INDEX_DIR).is_dir()
    }

    async fn start(launch: &Spawn) -> Result<Up, String> {
        let stdio = Stdio::spawn(launch, REQUEST_TIMEOUT).map_err(|err| err.to_string())?;
        let client = Client::connect(stdio).await.map_err(|err| err.to_string())?;
        let tools = client.tools().await.map_err(|err| err.to_string())?;
        Ok(Up { client, tools })
    }

    /// The connection, started if it is not up; what stopped it from starting is remembered for
    /// the source's status.
    async fn up<'a>(&self, link: &'a mut Link) -> Result<&'a Up, KnowledgeError> {
        let Some(launch) = self.launch.as_ref().filter(|_| self.indexed()) else {
            return Err(KnowledgeError::SourceUnavailable(Self::source()));
        };
        if link.up.is_none() {
            match Self::start(launch).await {
                Ok(up) => {
                    link.failed = None;
                    link.up = Some(up);
                }
                Err(why) => {
                    link.failed = Some(why.clone());
                    return Err(KnowledgeError::Other(format!("CodeGraph did not start: {why}")));
                }
            }
        }
        link.up.as_ref().ok_or_else(|| KnowledgeError::SourceUnavailable(Self::source()))
    }

    fn known(source: &SourceId) -> Result<(), KnowledgeError> {
        if source.as_str() == ID { Ok(()) } else { Err(KnowledgeError::SourceUnavailable(source.clone())) }
    }
}

#[async_trait]
impl Knowledge for CodeGraph {
    async fn sources(&self) -> Vec<SourceInfo> {
        let status = if !self.indexed() {
            SourceStatus::Missing
        } else {
            self.link.lock().await.failed.clone().map_or(SourceStatus::Ready, SourceStatus::Error)
        };
        vec![SourceInfo { id: Self::source(), name: "CodeGraph".into(), status }]
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut link = self.link.lock().await;
        match self.up(&mut link).await {
            Ok(up) => up
                .tools
                .iter()
                .map(|tool| ToolSpec {
                    source: Self::source(),
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    input_schema: tool.input_schema.clone(),
                    mutating: false,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer { sections: Vec::new() })
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        let mut link = self.link.lock().await;
        let up = self.up(&mut link).await?;
        if !up.tools.iter().any(|offered| offered.name == tool) {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        match up.client.call(tool, args).await {
            Ok(result) if result.is_error => Err(KnowledgeError::Other(format!("CodeGraph: {}", capped(&result.text)))),
            Ok(result) => Ok(Observation::new(id, Outcome::Text { content: capped(&result.text) })),
            Err(err) => {
                link.up = None;
                link.failed = Some(err.to_string());
                Err(KnowledgeError::Other(format!("CodeGraph: {err}")))
            }
        }
    }

    async fn record(
        &self,
        _id: ActionId,
        source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        Self::known(source)?;
        Err(KnowledgeError::Unsupported("CodeGraph is read-only".into()))
    }

    async fn index(&self, source: &SourceId, workspace: &WorkspaceInfo) -> Result<String, KnowledgeError> {
        Self::known(source)?;
        let Some(launch) = &self.launch else {
            return Err(KnowledgeError::Other("the `codegraph` program was not found on PATH".into()));
        };
        let (args, done) = index_command(&workspace.root);
        let indexer = Spawn {
            args: args.iter().map(|arg| (*arg).to_string()).collect(),
            cwd: workspace.root.clone(),
            ..launch.clone()
        };
        let ran = tokio::time::timeout(INDEX_TIMEOUT, indexer.command().output())
            .await
            .map_err(|_| {
                KnowledgeError::Other(format!("`codegraph {}` took over {} s", args.join(" "), INDEX_TIMEOUT.as_secs()))
            })?
            .map_err(|err| KnowledgeError::Other(format!("could not run `codegraph`: {err}")))?;
        if !ran.status.success() {
            let said = String::from_utf8_lossy(&ran.stderr);
            return Err(KnowledgeError::Other(format!("`codegraph {}` failed: {}", args.join(" "), said.trim())));
        }
        *self.link.lock().await = Link::default();
        Ok(done.into())
    }
}

/// What indexes `root` and what to say it did: a first index is built, an existing one brought up
/// to date. `-y` keeps the indexer from asking anything: nothing is there to answer it.
fn index_command(root: &Path) -> (&'static [&'static str], &'static str) {
    if root.join(INDEX_DIR).is_dir() {
        (&["sync"], "brought the index up to date")
    } else {
        (&["init", "-y"], "built the index")
    }
}

/// `text` cut to what may reach the model, with a note when it was.
fn capped(text: &str) -> String {
    if text.len() <= RESULT_CAP {
        return text.to_string();
    }
    let cut = (0..=RESULT_CAP).rev().find(|&at| text.is_char_boundary(at)).unwrap_or(0);
    format!("{}\n[answer cut at {} KiB]", &text[..cut], RESULT_CAP / 1024)
}

/// The first `name` on `PATH` that is a file, trying the extensions Windows runs.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT")
            .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into())
            .split(';')
            .map(str::to_ascii_lowercase)
            .collect()
    } else {
        vec![String::new()]
    };
    std::env::split_paths(&path)
        .flat_map(|dir| extensions.iter().map(move |extension| dir.join(format!("{name}{extension}"))))
        .find(|candidate| candidate.is_file())
}
