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
//! A server runs on the host unless it says `run = "sandbox"`; the sandbox can't start one
//! yet, and it is never quietly moved to the host (D-143).

use std::collections::BTreeMap;
use std::path::Path;

use nixxa_contracts::AccountRef;
use serde::Deserialize;

/// What the config file says.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Config {
    /// User-added MCP servers, in name order.
    pub(crate) mcp: Vec<McpServer>,
}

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
    let Some(path) = path else { return (Config::default(), Vec::new()) };
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Config::default(), Vec::new()),
        Err(err) => (Config::default(), vec![format!("{} can't be read: {err}", path.display())]),
    }
}

/// Understands the file's text.
fn parse(text: &str) -> (Config, Vec<String>) {
    let raw: Raw = match toml::from_str(text) {
        Ok(raw) => raw,
        Err(err) => return (Config::default(), vec![format!("the config file isn't understood: {err}")]),
    };
    let mut config = Config::default();
    let mut problems = Vec::new();
    for (name, server) in raw.mcp {
        match server.into_server(&name) {
            Ok(server) => config.mcp.push(server),
            Err(why) => problems.push(format!("MCP server `{name}`: {why}")),
        }
    }
    (config, problems)
}

#[derive(Deserialize, Default)]
struct Raw {
    #[serde(default)]
    mcp: BTreeMap<String, RawServer>,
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
}
