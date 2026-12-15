//! User-added MCP servers as knowledge sources: each server the user configured is one source,
//! offering what it lists.
//!
//! The harness reads the servers from `config.toml` and resolves their credentials through
//! `accounts`; this module only runs them, over stdio on the host or over streamable HTTP, and
//! turns their tools into the contract's. Its tools are treated as mutating (a mutating one asks
//! in Ask mode, D-145) unless the user marked the server read-only (D-143). Nothing here reads
//! config.

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use nixxa_contracts::{
    ActionId, Knowledge, KnowledgeEntry, KnowledgeError, Observation, Outcome, Primer, Secret, SourceId, SourceInfo,
    SourceStatus, ToolSpec, WorkspaceInfo,
};
use tokio::sync::Mutex;

use crate::codegraph::find_on_path;
use crate::mcp::{Client, Http, McpTool, REQUEST_TIMEOUT, Spawn, Stdio};

/// The most of one answer that reaches the model.
const RESULT_CAP: usize = 32 * 1024;
/// How long a server that failed is left alone before the tool list tries it again; a direct
/// call still tries at once.
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// What a server is given of this process's environment, besides its credentials.
const PASSED_ON: [&str; 12] = [
    "PATH",
    "HOME",
    "USERPROFILE",
    "SYSTEMROOT",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "APPDATA",
    "LOCALAPPDATA",
    "SHELL",
    "COMSPEC",
];

/// How a server is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// A program on this machine, spoken to over its stdin and stdout.
    Stdio {
        /// The program, found on `PATH`.
        command: String,
        args: Vec<String>,
        /// Credentials from `accounts`, passed as environment variables.
        env: Vec<(String, Secret)>,
    },
    /// An HTTP endpoint.
    Http {
        url: String,
        /// The account's key, sent as a bearer token.
        key: Option<Secret>,
    },
}

/// One user-added server, as the harness configured it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerConfig {
    /// The source's id, and the name the user gave it.
    pub name: String,
    pub transport: Transport,
    /// Its tools change nothing (the user said so); by default they may, and the gate treats
    /// them as mutating.
    pub read_only: bool,
}

/// A running connection and what it offers.
struct Up {
    client: Client,
    tools: Vec<McpTool>,
}

#[derive(Default)]
struct Link {
    up: Option<Up>,
    failed: Option<String>,
    /// When a failed server may be tried again by the tool list.
    retry_at: Option<Instant>,
}

/// One server and its connection, started when first needed.
struct Server {
    config: ServerConfig,
    /// The program, for a stdio server found on `PATH`.
    program: Option<PathBuf>,
    link: Mutex<Link>,
}

/// The user's MCP servers.
pub struct UserMcp {
    servers: Vec<Server>,
    /// What a stdio server runs in.
    cwd: PathBuf,
}

impl UserMcp {
    /// The servers, reached from `cwd` when they run on the host.
    #[must_use]
    pub fn new(servers: Vec<ServerConfig>, cwd: PathBuf) -> Self {
        let servers = servers
            .into_iter()
            .map(|config| {
                let program = match &config.transport {
                    Transport::Stdio { command, .. } => find_on_path(command),
                    Transport::Http { .. } => None,
                };
                Server { config, program, link: Mutex::new(Link::default()) }
            })
            .collect();
        Self { servers, cwd }
    }

    fn server(&self, source: &SourceId) -> Result<&Server, KnowledgeError> {
        self.servers
            .iter()
            .find(|server| server.config.name == source.as_str())
            .ok_or_else(|| KnowledgeError::SourceUnavailable(source.clone()))
    }

    async fn start(&self, server: &Server) -> Result<Up, String> {
        let client = match &server.config.transport {
            Transport::Stdio { args, env, .. } => {
                let program = server.program.clone().ok_or_else(|| "the program was not found on PATH".to_string())?;
                let mut passed: Vec<(String, String)> = PASSED_ON
                    .iter()
                    .filter_map(|name| Some(((*name).to_string(), std::env::var(name).ok()?)))
                    .collect();
                passed.extend(env.iter().map(|(name, secret)| (name.clone(), secret.expose().to_string())));
                let spawn = Spawn { program, args: args.clone(), cwd: self.cwd.clone(), env: passed };
                let stdio = Stdio::spawn(&spawn, REQUEST_TIMEOUT).map_err(|err| err.to_string())?;
                Client::connect(stdio).await.map_err(|err| err.to_string())?
            }
            Transport::Http { url, key } => {
                // A key never goes over plain http to another machine (where the server runs is
                // the user's choice, but a secret in the clear isn't).
                let url = match key {
                    Some(_) => {
                        crate::mcp::checked_base(url).map_err(|why| format!("the server URL is refused: {why}"))?
                    }
                    None => url.clone(),
                };
                let http = Http::new(&url, key.as_ref().map(|key| key.expose().to_string()), REQUEST_TIMEOUT);
                Client::connect(http).await.map_err(|err| err.to_string())?
            }
        };
        let tools = client.tools().await.map_err(|err| err.to_string())?;
        Ok(Up { client, tools })
    }

    /// The connection, started if it is not up; what stopped it is remembered for the status.
    async fn up<'a>(&self, server: &'a Server, link: &'a mut Link) -> Result<&'a Up, KnowledgeError> {
        if link.up.is_none() {
            match self.start(server).await {
                Ok(up) => {
                    link.failed = None;
                    link.retry_at = None;
                    link.up = Some(up);
                }
                Err(why) => {
                    link.failed = Some(why.clone());
                    link.retry_at = Some(Instant::now() + RETRY_AFTER);
                    return Err(KnowledgeError::Other(format!("{}: {why}", server.config.name)));
                }
            }
        }
        link.up.as_ref().ok_or_else(|| KnowledgeError::SourceUnavailable(SourceId::new(&server.config.name)))
    }
}

/// Whether a server that failed should be left alone for now: the tool list skips it rather
/// than starting it again on every step.
fn cooling(link: &Link) -> bool {
    link.up.is_none() && link.retry_at.is_some_and(|at| at > Instant::now())
}

/// The status of one server: its program (for stdio), then its last failure.
fn status(server: &Server, link: &Link) -> SourceStatus {
    if let (Transport::Stdio { command, .. }, None) = (&server.config.transport, &server.program) {
        return SourceStatus::Error(format!("`{command}` is not on PATH"));
    }
    match &link.failed {
        Some(why) => SourceStatus::Error(why.clone()),
        None => SourceStatus::Ready,
    }
}

#[async_trait]
impl Knowledge for UserMcp {
    async fn sources(&self) -> Vec<SourceInfo> {
        let mut all = Vec::new();
        for server in &self.servers {
            let status = status(server, &*server.link.lock().await);
            all.push(SourceInfo { id: SourceId::new(&server.config.name), name: server.config.name.clone(), status });
        }
        all
    }

    async fn tools(&self) -> Vec<ToolSpec> {
        let mut all = Vec::new();
        for server in &self.servers {
            let mut link = server.link.lock().await;
            if cooling(&link) {
                continue;
            }
            let Ok(up) = self.up(server, &mut link).await else { continue };
            all.extend(up.tools.iter().map(|tool| ToolSpec {
                source: SourceId::new(&server.config.name),
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema: tool.input_schema.clone(),
                mutating: !server.config.read_only,
            }));
        }
        all
    }

    async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
        Ok(Primer::default())
    }

    async fn call(
        &self,
        id: ActionId,
        source: &SourceId,
        tool: &str,
        args: serde_json::Value,
    ) -> Result<Observation, KnowledgeError> {
        let server = self.server(source)?;
        let mut link = server.link.lock().await;
        let up = self.up(server, &mut link).await?;
        if !up.tools.iter().any(|offered| offered.name == tool) {
            return Err(KnowledgeError::UnknownTool { source_id: source.clone(), tool: tool.into() });
        }
        match up.client.call(tool, args).await {
            Ok(result) if result.is_error => {
                Err(KnowledgeError::Other(format!("{}: {}", server.config.name, capped(&result.text))))
            }
            Ok(result) => Ok(Observation::new(id, Outcome::Text { content: capped(&result.text) })),
            Err(err) => {
                link.up = None;
                link.failed = Some(err.to_string());
                Err(KnowledgeError::Other(format!("{}: {err}", server.config.name)))
            }
        }
    }

    async fn record(
        &self,
        _id: ActionId,
        source: &SourceId,
        _entry: KnowledgeEntry,
    ) -> Result<Observation, KnowledgeError> {
        self.server(source)?;
        Err(KnowledgeError::Unsupported("an MCP server takes no records".into()))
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
