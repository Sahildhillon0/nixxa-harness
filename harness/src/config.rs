//! The user's config file, `<config dir>/nixxa/config.toml`. Only the harness reads it (D-007)
//! and hands each module its own typed part.
//!
//! Today it configures user-added MCP servers (Stage 12, D-143):
//!
//! ```toml
//! [mcp.github]
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-github"]
//! read_only = false
//! [mcp.github.credentials]
//! GITHUB_TOKEN = "github:work"
//!
//! [mcp.docs]
//! url = "https://mcp.example.com/mcp"
//! [mcp.docs.credentials]
//! Authorization = "example:default"
//! ```
//!
//! A server runs on the host unless it says `run = "sandbox"`, in which case the sandbox
//! runs it (D-147); it is never quietly moved between the two.
//!
//! It may also turn a built-in knowledge source off, or say where it lives (D-148):
//!
//! ```toml
//! [knowledge.vault]
//! path = "/home/you/notes"
//! [knowledge.codegraph]
//! enabled = false
//! ```
//!
//! And the mode every session starts in (D-163, D-165), Auto unless it says otherwise:
//!
//! ```toml
//! default_mode = "ask"   # or "auto" or "plan"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use nixxa_contracts::{AccountRef, ApprovalMode};
use serde::Deserialize;

/// What the config file says.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Config {
    /// User-added MCP servers, in name order.
    pub(crate) mcp: Vec<McpServer>,
    /// Per-source knowledge settings, in id order.
    pub(crate) knowledge: Vec<KnowledgeSource>,
    /// The mode each session starts in (`default_mode`): Auto, Ask or Plan, never LOCKED.
    pub(crate) default_mode: ApprovalMode,
    /// `update_check = false`: no daily check for a new release (D-189).
    pub(crate) update_check_off: bool,
}

impl Default for Config {
    /// No file, or nothing in it: sessions start in Auto (D-163).
    fn default() -> Self {
        Self { mcp: Vec::new(), knowledge: Vec::new(), default_mode: ApprovalMode::Auto, update_check_off: false }
    }
}

impl Config {
    /// The setting for a built-in source id, if the file says anything.
    pub(crate) fn knowledge(&self, id: &str) -> Option<&KnowledgeSource> {
        self.knowledge.iter().find(|source| source.id == id)
    }
}

/// One built-in knowledge source's settings (`[knowledge.<id>]`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KnowledgeSource {
    /// The source id: `mem`, `vault`, `codegraph`, `context7` or `skills`.
    pub(crate) id: String,
    /// Whether the source is on (the panel can turn it back on for a session).
    pub(crate) enabled: bool,
    /// Where it lives, for the sources that live somewhere (`mem`'s data folder, the vault).
    pub(crate) path: Option<PathBuf>,
}

/// The built-in source ids the file may name.
const KNOWN_SOURCES: [&str; 5] = ["mem", "vault", "codegraph", "context7", "skills"];

/// One user-added MCP server.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct McpServer {
    pub(crate) name: String,
    pub(crate) transport: Kind,
    pub(crate) run: Run,
    pub(crate) read_only: bool,
    /// Credentials from accounts: the environment variable (or `Authorization` header) and the
    /// account it comes from.
    pub(crate) credentials: Vec<(String, AccountRef)>,
}

/// How a server is reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Stdio { command: String, args: Vec<String> },
    Http { url: String },
}

/// Where a server runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Run {
    Host,
    Sandbox,
}

/// Reads the file at `path`, if there is one. A file that can't be read or understood is a
/// problem for the conversation, never a reason to stop, and nothing from it is used.
pub(crate) fn read(path: Option<&Path>) -> (Config, Vec<String>) {
    match path.map(inspect) {
        None | Some(Inspected::Missing) => (Config::default(), Vec::new()),
        Some(Inspected::Unusable(why)) => (unusable(), vec![why]),
        Some(Inspected::Parsed(config, problems)) => (config, problems),
    }
}

/// What reading the file found, telling a file nothing is used from apart from one whose bad
/// entries are skipped (for `nixxa doctor`, D-186).
pub(crate) enum Inspected {
    Missing,
    /// Unreadable, or not TOML: nothing from it is used.
    Unusable(String),
    /// Used, without the entries the problems name.
    Parsed(Config, Vec<String>),
}

pub(crate) fn inspect(path: &Path) -> Inspected {
    match std::fs::read_to_string(path) {
        Ok(text) => match understand(&text) {
            Ok((config, problems)) => Inspected::Parsed(config, problems),
            Err(why) => Inspected::Unusable(why),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Inspected::Missing,
        Err(err) => Inspected::Unusable(format!("{} can't be read: {err}", path.display())),
    }
}

/// What a file that can't be used gives: nothing from it, and sessions start in Ask, since it
/// may have said so (D-165).
fn unusable() -> Config {
    Config { default_mode: ApprovalMode::Ask, ..Config::default() }
}

/// Understands the file's text.
fn understand(text: &str) -> Result<(Config, Vec<String>), String> {
    let raw: Raw = toml::from_str(text).map_err(|err| format!("the config file isn't understood: {err}"))?;
    let mut config = Config::default();
    let mut problems = Vec::new();
    for (name, server) in raw.mcp {
        match server.into_server(&name) {
            Ok(server) => config.mcp.push(server),
            Err(why) => problems.push(format!("MCP server `{name}`: {why}")),
        }
    }
    match raw.default_mode.as_deref().map(str::trim) {
        None | Some("auto") => {}
        Some("ask") => config.default_mode = ApprovalMode::Ask,
        Some("plan") => config.default_mode = ApprovalMode::Plan,
        // A value it can't use starts sessions in Ask, the mode that asks first, and says so
        // (D-165); LOCKED is entered by hand only (`m`).
        Some(other) => {
            config.default_mode = ApprovalMode::Ask;
            problems.push(format!(
                "`default_mode = \"{other}\"` isn't `auto`, `ask` or `plan` (LOCKED is chosen with m, never at \
                 start): sessions start in Ask"
            ));
        }
    }
    for (name, source) in raw.knowledge {
        match source.into_source(&name) {
            Ok(source) => config.knowledge.push(source),
            Err(why) => problems.push(format!("knowledge source `{name}`: {why}")),
        }
    }
    config.update_check_off = raw.update_check == Some(false);
    Ok((config, problems))
}

#[derive(Deserialize, Default)]
struct Raw {
    default_mode: Option<String>,
    update_check: Option<bool>,
    #[serde(default)]
    mcp: BTreeMap<String, RawServer>,
    #[serde(default)]
    knowledge: BTreeMap<String, RawKnowledge>,
}

#[derive(Deserialize, Default)]
struct RawKnowledge {
    enabled: Option<bool>,
    path: Option<String>,
}

impl RawKnowledge {
    fn into_source(self, name: &str) -> Result<KnowledgeSource, String> {
        if !KNOWN_SOURCES.contains(&name) {
            return Err(format!("`{name}` isn't a source Nixxa knows: {}", KNOWN_SOURCES.join(", ")));
        }
        let path = match self.path {
            Some(path) if path.trim().is_empty() => return Err("its `path` is empty".into()),
            Some(_path) if !matches!(name, "mem" | "vault") => {
                return Err("its `path` only applies to mem and vault".into());
            }
            Some(path) => Some(PathBuf::from(path)),
            None => None,
        };
        Ok(KnowledgeSource { id: name.to_string(), enabled: self.enabled.unwrap_or(true), path })
    }
}

#[derive(Deserialize, Default)]
struct RawServer {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    url: Option<String>,
    run: Option<String>,
    read_only: Option<bool>,
    #[serde(default)]
    credentials: BTreeMap<String, String>,
}

impl RawServer {
    fn into_server(self, name: &str) -> Result<McpServer, String> {
        if name.is_empty()
            || name.len() > 64
            || !name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("its name must be 1 to 64 letters, digits, `-`, `_` or `.`".into());
        }
        let transport = match (self.command, self.url) {
            (Some(command), None) if !command.trim().is_empty() => Kind::Stdio { command, args: self.args },
            (None, Some(url)) if !url.trim().is_empty() => Kind::Http { url },
            (Some(_), Some(_)) => return Err("it has both `command` and `url`: give one".into()),
            (None, None) => return Err("it needs a `command` or a `url`".into()),
            _ => return Err("its `command` or `url` is empty".into()),
        };
        let run = match self.run.as_deref().map(str::trim) {
            None | Some("") | Some("host") => Run::Host,
            Some("sandbox") => Run::Sandbox,
            Some(other) => return Err(format!("`run = \"{other}\"` isn't `host` or `sandbox`")),
        };
        let mut credentials = Vec::new();
        for (variable, from) in self.credentials {
            if variable.is_empty() || variable.chars().any(|c| c.is_control()) {
                return Err("a credential needs a plain name".into());
            }
            let (provider, account) = from
                .split_once(':')
                .filter(|(provider, account)| !provider.is_empty() && !account.is_empty())
                .ok_or_else(|| format!("the credential `{variable}` must name an account as `provider:account`"))?;
            credentials.push((variable, AccountRef::new(provider, account)));
        }
        Ok(McpServer {
            name: name.to_string(),
            transport,
            run,
            read_only: self.read_only.unwrap_or(false),
            credentials,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The text as `read` would give it: a file that isn't understood gives nothing and Ask.
    fn parse(text: &str) -> (Config, Vec<String>) {
        understand(text).unwrap_or_else(|why| (unusable(), vec![why]))
    }

    #[test]
    fn a_bad_entry_is_skipped_but_a_file_that_isnt_toml_is_unusable() {
        let ok = understand("[mcp.good]\ncommand = \"echo\"\n[mcp.bad]\n").expect("the file is used");
        assert_eq!((ok.0.mcp.len(), ok.1.len()), (1, 1), "the good server is kept, the bad one named");
        assert!(understand("default_mode = [\n").is_err());
    }

    fn server(text: &str) -> (Config, Vec<String>) {
        parse(text)
    }

    #[test]
    fn a_stdio_server_with_credentials_is_read() {
        let (config, problems) = server(
            r#"
            [mcp.github]
            command = "npx"
            args = ["-y", "server-github"]
            [mcp.github.credentials]
            GITHUB_TOKEN = "github:work"
            "#,
        );
        assert_eq!(problems, Vec::<String>::new());
        let server = &config.mcp[0];
        assert_eq!(server.name, "github");
        assert_eq!(
            server.transport,
            Kind::Stdio { command: "npx".into(), args: vec!["-y".into(), "server-github".into()] }
        );
        assert_eq!(server.run, Run::Host);
        assert!(!server.read_only);
        assert_eq!(server.credentials, [("GITHUB_TOKEN".to_string(), AccountRef::new("github", "work"))]);
    }

    #[test]
    fn an_http_read_only_sandbox_server_is_read() {
        let (config, problems) = server(
            r#"
            [mcp.docs]
            url = "https://mcp.example.com/mcp"
            run = "sandbox"
            read_only = true
            "#,
        );
        assert_eq!(problems, Vec::<String>::new());
        assert_eq!(config.mcp[0].transport, Kind::Http { url: "https://mcp.example.com/mcp".into() });
        assert_eq!(config.mcp[0].run, Run::Sandbox);
        assert!(config.mcp[0].read_only);
    }

    #[test]
    fn a_bad_server_is_said_and_left_out() {
        let cases = [
            ("[mcp.a]\n", "command` or a `url"),
            ("[mcp.a]\ncommand = \"x\"\nurl = \"https://x\"\n", "both"),
            ("[mcp.a]\ncommand = \"x\"\nrun = \"moon\"\n", "isn't `host` or `sandbox`"),
            ("[mcp.a]\ncommand = \"x\"\n[mcp.a.credentials]\nK = \"no-colon\"\n", "provider:account"),
            ("[mcp.\"bad name\"]\ncommand = \"x\"\n", "its name"),
        ];
        for (text, wanted) in cases {
            let (config, problems) = server(text);
            assert!(config.mcp.is_empty(), "{text}: {config:?}");
            assert_eq!(problems.len(), 1, "{text}: {problems:?}");
            assert!(problems[0].contains(wanted), "{text}: {problems:?}");
        }
    }

    #[test]
    fn knowledge_sources_are_read_with_their_paths() {
        let (config, problems) = server(
            r#"
            [knowledge.vault]
            path = "/home/you/notes"
            [knowledge.codegraph]
            enabled = false
            "#,
        );
        assert_eq!(problems, Vec::<String>::new());
        assert!(config.knowledge("vault").unwrap().enabled);
        assert_eq!(config.knowledge("vault").unwrap().path, Some(PathBuf::from("/home/you/notes")));
        assert!(!config.knowledge("codegraph").unwrap().enabled);
        assert_eq!(config.knowledge("mem"), None);
    }

    #[test]
    fn a_bad_knowledge_source_is_said_and_left_out() {
        let cases = [
            ("[knowledge.nope]\nenabled = false\n", "isn't a source Nixxa knows"),
            ("[knowledge.vault]\npath = \"\"\n", "its `path` is empty"),
            ("[knowledge.codegraph]\npath = \"/x\"\n", "only applies to mem and vault"),
        ];
        for (text, wanted) in cases {
            let (config, problems) = server(text);
            assert!(config.knowledge.is_empty(), "{text}: {config:?}");
            assert_eq!(problems.len(), 1, "{text}: {problems:?}");
            assert!(problems[0].contains(wanted), "{text}: {problems:?}");
        }
    }

    #[test]
    fn a_file_that_isnt_toml_uses_nothing() {
        let (config, problems) = server("[mcp.a\ncommand = ");
        assert!(config.mcp.is_empty());
        assert!(problems[0].contains("isn't understood"), "{problems:?}");
    }

    #[test]
    fn no_file_is_no_config_and_a_missing_one_is_not_a_problem() {
        assert_eq!(read(None), (Config::default(), Vec::new()));
        let missing = std::env::temp_dir().join("nixxa-no-config-file.toml");
        assert_eq!(read(Some(&missing)), (Config::default(), Vec::new()));
    }

    #[test]
    fn sessions_start_in_auto_unless_default_mode_says_otherwise() {
        assert_eq!(parse("").0.default_mode, ApprovalMode::Auto);
        assert_eq!(Config::default().default_mode, ApprovalMode::Auto);
        for (value, mode) in [("auto", ApprovalMode::Auto), ("ask", ApprovalMode::Ask), ("plan", ApprovalMode::Plan)] {
            let (config, problems) = parse(&format!("default_mode = \"{value}\""));
            assert_eq!((config.default_mode, problems.len()), (mode, 0), "{value}");
        }
    }

    #[test]
    fn a_start_mode_that_cant_be_used_starts_in_ask_and_says_so() {
        for value in ["locked", "yolo"] {
            let (config, problems) = parse(&format!("default_mode = \"{value}\""));
            assert_eq!(config.default_mode, ApprovalMode::Ask, "{value}");
            assert!(problems[0].contains("sessions start in Ask"), "{problems:?}");
        }
        let (config, problems) = parse("default_mode = ");
        assert_eq!(
            (config.default_mode, problems.len()),
            (ApprovalMode::Ask, 1),
            "an unreadable file may have said ask"
        );
    }
}
