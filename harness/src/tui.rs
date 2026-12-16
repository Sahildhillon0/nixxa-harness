//! The terminal loop: owns the terminal, feeds keys and controller events into [`App`], draws.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, Event as TermEvent, EventStream,
};
use futures::StreamExt;
use nixxa_contracts::Credentials;
use nixxa_contracts::Knowledge;
use nixxa_contracts::{
    AccountRef, ActionId, Brain, KnowledgeEntry, OpenTerminal, Sandbox, SessionId, SourceId, SourceStatus, Store,
    TerminalEvent, TerminalSize, WorkspaceInfo,
};
use nixxa_controller::Command;
use nixxa_controller::scrub::Scrubber;
use nixxa_knowledge::fake::FakeKnowledge;
use nixxa_knowledge::{ClaudeMem, Context7, Obsidian};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::app::{ActivityState, App, Effect, Speaker};
use crate::place::Place;
use crate::ports::{UiEvent, UiLink};
use crate::settings::Settings;
use crate::setup::Setup;
use crate::wiring::{self, Models, Services};
use crate::workplace::{self, Workplace};
use crate::{browser, logging, paths, policy, ui};
use nixxa_accounts::StorageStatus;
use nixxa_accounts::methods::SignInError;
use nixxa_accounts::methods::anthropic::{self, AnthropicSignIn, AnthropicSignInConfig};
use nixxa_accounts::methods::openrouter::{OpenRouterConfig, OpenRouterSignIn};
use nixxa_contracts::{Credential, Secret};

use crate::setup::SignInKind;

/// How long quitting waits for the controller to end the session.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
/// How long quitting waits for the session to be written back to memory and the vault.
const WRITE_BACK_GRACE: Duration = Duration::from_secs(3);
/// How long the sandbox gets to start and answer once a sandboxed place is chosen.
const SANDBOX_START: Duration = Duration::from_secs(30);

/// Terminal output the UI loop may hold before the sandbox has to wait for it.
const TERMINAL_BACKLOG: usize = 16;

/// What the open terminal's task tells the UI loop, with the terminal's number (so a replaced
/// terminal's last words are dropped).
enum TermMsg {
    Opened(u64, Result<(), String>),
    Output(u64, Vec<u8>),
    Closed(u64, String),
}

/// What the UI loop asks of the open terminal.
enum TermOp {
    Write(Vec<u8>),
    Resize(TerminalSize),
}

/// The open terminal's task. Dropping it (or its `ops`) closes the terminal.
struct TermLink {
    number: u64,
    ops: mpsc::UnboundedSender<TermOp>,
    task: JoinHandle<()>,
}

/// What starting a session needs that doesn't change in the loop.
struct Fixed<'a> {
    workspace: &'a WorkspaceInfo,
    store: &'a Arc<dyn Store>,
    link: &'a UiLink,
    config: &'a crate::config::Config,
}

/// Once where the accounts are kept is settled (D-090): the stored account starts a session if
/// the workplace is chosen, or waits for it; with none, the setup screen opens.
async fn settle(
    found: &Models,
    app: &mut App,
    workplace: Option<&Workplace>,
    waiting: &mut Option<(Arc<dyn Brain>, AccountRef)>,
    session: &mut Option<Session>,
    continue_latest: &mut bool,
    fixed: &Fixed<'_>,
) {
    let Some(start) = choose_start(found, app).await else { return };
    match workplace {
        Some(place) => {
            let resume = continue_target(continue_latest, &**fixed.store, fixed.workspace, app).await;
            if let Some(services) =
                session_services(Some(found), fixed.workspace, fixed.config, app, &place.sandbox).await
            {
                *session = Some(start_session(
                    start,
                    fixed.workspace.clone(),
                    place,
                    fixed.store.clone(),
                    fixed.link,
                    resume,
                    services,
                ));
            }
        }
        None => *waiting = Some(start),
    }
}

fn effect_is_keep(effect: &Effect) -> bool {
    matches!(effect, Effect::KeepKeychain)
}

/// The account and brain to start with, from what is stored; or the setup screen when there is
/// none, or its brain can't be made.
async fn choose_start(found: &Models, app: &mut App) -> Option<(Arc<dyn Brain>, AccountRef)> {
    // The account pinned to this directory first (D-105); a pin that can't be used is said.
    let start = match found.pinned(&app.root).await {
        Ok(Some(account)) => {
            app.note(format!("This directory is pinned to {account}."));
            Some(account)
        }
        Ok(None) => found.start_account().await,
        Err(why) => {
            app.note(why);
            found.start_account().await
        }
    };
    match start {
        Some(account) => match found.brain_for(&account).await {
            Ok(brain) => {
                tracing::info!(account = %account, "starting with the active account");
                Some((brain, account))
            }
            Err(why) => {
                // A key from the environment with no model yet: pick one with that key (D-102).
                if let Some(provider) = Models::env_provider(&account) {
                    match found.list_env_models(provider).await {
                        Ok(models) if models.iter().any(|m| m.supports_tools != Some(false)) => {
                            app.note(format!(
                                "Using the {} key from the environment. Choose a model; only the choice is saved.",
                                provider.name
                            ));
                            app.setup = Some(Setup::env_picker(true, provider, models));
                            return None;
                        }
                        Ok(_) => app.note(format!(
                            "{} offers the environment's key no model that can use tools.",
                            provider.name
                        )),
                        Err(err) => {
                            app.note(format!("The {} key in the environment didn't work: {err}", provider.name))
                        }
                    }
                    app.setup = Some(Setup::new(true));
                    return None;
                }
                app.note(why);
                app.setup = Some(match found.local_url(&account).await {
                    Some(url) => Setup::local(true, &url),
                    None => Setup::new(true),
                });
                None
            }
        },
        None => {
            app.open_setup(true);
            None
        }
    }
}

/// Opens the user's terminal and runs it: its output to the UI loop (waiting while the loop is
/// behind, so the sandbox holds the shell instead of anything piling up), and the loop's input
/// and resizes to it, in order. Ends when the terminal does, or when the loop lets go.
async fn run_terminal(
    sandbox: Arc<dyn Sandbox>,
    size: TerminalSize,
    number: u64,
    tx: mpsc::Sender<TermMsg>,
    mut ops: mpsc::UnboundedReceiver<TermOp>,
) {
    let OpenTerminal { terminal, mut events } = match sandbox.open_terminal(size).await {
        Ok(open) => open,
        Err(err) => {
            tracing::warn!(%err, "the terminal couldn't open");
            let _ = tx.send(TermMsg::Opened(number, Err(err.to_string()))).await;
            return;
        }
    };
    tracing::info!("terminal opened");
    if tx.send(TermMsg::Opened(number, Ok(()))).await.is_err() {
        return;
    }
    let output = async {
        while let Some(event) = events.next().await {
            match event {
                TerminalEvent::Output(bytes) => {
                    if tx.send(TermMsg::Output(number, bytes)).await.is_err() {
                        return;
                    }
                }
                TerminalEvent::Closed { reason } => {
                    tracing::info!("terminal closed");
                    let _ = tx.send(TermMsg::Closed(number, reason)).await;
                    return;
                }
            }
        }
        let _ = tx.send(TermMsg::Closed(number, "its output ended".into())).await;
    };
    let input = async {
        while let Some(op) = ops.recv().await {
            // A failure means it has ended; its Closed says why.
            let _ = match op {
                TermOp::Write(bytes) => terminal.write(&bytes).await,
                TermOp::Resize(size) => terminal.resize(size).await,
            };
        }
    };
    tokio::select! {
        () = output => {}
        () = input => {}
    }
}

/// A running session.
struct Session {
    commands: mpsc::Sender<Command>,
    task: JoinHandle<()>,
    brain: Arc<dyn Brain>,
    account: AccountRef,
    /// The sources a session's end is written back to (Stage 11).
    personal: Vec<Arc<dyn Knowledge>>,
    /// The session's sources as one set, for the write-back's on/off check (D-148).
    sources: Arc<nixxa_knowledge::Sources>,
}

/// Starts a controller for `account` and runs its loop in the background: a new session, or
/// the stored session `resume` (D-057).
fn start_session(
    (brain, account): (Arc<dyn Brain>, AccountRef),
    workspace: WorkspaceInfo,
    workplace: &Workplace,
    store: Arc<dyn Store>,
    ui: &UiLink,
    resume: Option<SessionId>,
    services: Services,
) -> Session {
    let (commands, rx) = mpsc::channel(32);
    let personal = services.personal.clone();
    let sources = Arc::clone(&services.sources);
    let mut controller = wiring::controller(brain.clone(), account.clone(), workspace, workplace, store, ui, services);
    let ui_tx = ui.tx.clone();
    let task = tokio::spawn(async move {
        let started = match &resume {
            Some(id) => {
                controller.resume_session(id).await.map_err(|err| format!("could not resume the session: {err}"))
            }
            None => controller.start_session().await.map_err(|err| format!("could not start a session: {err}")),
        };
        if let Err(message) = started {
            let _ = ui_tx.send(UiEvent::Controller(nixxa_contracts::Event::Error { turn: None, message }));
            return;
        }
        controller.run(rx).await;
    });
    Session { commands, task, brain, account, personal, sources }
}

/// A new session's scrubber (D-074) and library documentation (D-135), knowing every secret Nixxa holds (D-075), shared with the
/// app to show what a message will have replaced. Without one no session starts: nothing would
/// stand between a key and the provider.
async fn session_services(
    models: Option<&Models>,
    workspace: &WorkspaceInfo,
    config: &crate::config::Config,
    app: &mut App,
    sandbox: &Arc<dyn Sandbox>,
) -> Option<Services> {
    let scrubber = match Scrubber::new() {
        Ok(scrubber) => Arc::new(scrubber),
        Err(err) => {
            app.note(format!("No session can start: {err}."));
            return None;
        }
    };
    learn_secrets(models, &scrubber, app).await;
    // Secrets that come later (a cloud session, a renewed token) are learnt before they are
    // handed out, so text holding them is scrubbed from the start (D-114).
    if let Some(models) = models {
        let learner = scrubber.clone();
        models.credentials.on_new_secrets(Arc::new(move |prints| learner.set_known(prints)));
    }
    app.scrubber = Some(scrubber.clone());
    app.send_anyway.clear();
    let docs = match models {
        Some(models) => match models.docs_key().await {
            Ok(key) => Some(Arc::new(Context7::remote(key)) as Arc<dyn Knowledge>),
            Err(err) => {
                app.note(format!("Library documentation is off this session: the Context7 key can't be read ({err})."));
                None
            }
        },
        None => None,
    };
    let mut instructions = String::new();
    // Where each source lives, for the knowledge panel (`ctrl-k`, D-148).
    let mut details: std::collections::HashMap<SourceId, String> = std::collections::HashMap::new();
    let personal: Vec<Arc<dyn Knowledge>> = match models {
        // Found once per session: the user's own memory and vault, on the host. claude-mem is
        // told the project, so what a session writes is what the next one's primer finds.
        // `[knowledge.<id>] path` in the config overrides where mem and the vault live (D-148).
        Some(found) => {
            let mem = match config.knowledge("mem").and_then(|source| source.path.as_ref()) {
                Some(path) if path.is_dir() => ClaudeMem::in_dir(path.clone()),
                Some(path) => {
                    app.note(format!(
                        "claude-mem: {} is not a folder, so Nixxa looks where it usually lives.",
                        path.display()
                    ));
                    ClaudeMem::discover()
                }
                None => ClaudeMem::discover(),
            }
            .with_project(workspace.name.clone())
            .with_cwd(workspace.root.clone());
            details.insert(
                SourceId::new("mem"),
                mem.data_dir().map_or_else(
                    || "no claude-mem data folder was found".to_string(),
                    |path| path.display().to_string(),
                ),
            );
            let vault = match config.knowledge("vault").and_then(|source| source.path.as_ref()) {
                Some(path) if path.is_dir() => Obsidian::in_vault(path.clone()),
                Some(path) => {
                    app.note(format!(
                        "the vault: {} is not a folder, so Nixxa looks for a vault where it usually does.",
                        path.display()
                    ));
                    Obsidian::discover()
                }
                None => Obsidian::discover(),
            };
            details.insert(
                SourceId::new("vault"),
                vault.vault_path().map_or_else(|| "no vault was found".to_string(), |path| path.display().to_string()),
            );
            let mut personal: Vec<Arc<dyn Knowledge>> = vec![Arc::new(mem), Arc::new(vault)];
            let folders: Vec<(std::path::PathBuf, bool)> = [
                (crate::paths::skills_dir(), true),
                (Some(workspace.root.join(".nixxa").join("skills")), false),
                (Some(workspace.root.join(".claude").join("skills")), false),
            ]
            .into_iter()
            .filter_map(|(path, trusted)| path.map(|path| (path, trusted)))
            .collect();
            details.insert(
                SourceId::new("skills"),
                folders
                    .iter()
                    .map(|(path, trusted)| {
                        format!("{} ({})", path.display(), if *trusted { "yours" } else { "this project's" })
                    })
                    .collect::<Vec<_>>()
                    .join(", "),
            );
            let skills = Arc::new(nixxa_knowledge::Skills::discover(folders));
            // A skills source the config turns off isn't listed either: a listing without the
            // `load` tool would only invite calls that can't work (D-148).
            if config.knowledge("skills").is_none_or(|source| source.enabled) {
                instructions = skills.listing();
            }
            app.skills = Some(skills.clone());
            personal.push(skills);
            for server in &config.mcp {
                use crate::config::{Kind, Run};
                let detail = match &server.transport {
                    Kind::Stdio { command, args } => {
                        let place = if server.run == Run::Sandbox { "in the sandbox" } else { "on the host" };
                        let mut words = vec![command.as_str()];
                        words.extend(args.iter().map(String::as_str));
                        format!("{} — {place}", words.join(" "))
                    }
                    Kind::Http { url } => format!("{url} — remote"),
                };
                details.insert(SourceId::new(&server.name), detail);
            }
            let (servers, notes) = crate::wiring::mcp_servers(config, found, sandbox).await;
            for note in notes {
                app.note(note);
            }
            // One set per server, so turning one off in the panel (`ctrl-k`) leaves it unstarted
            // instead of starting it with its credentials and hiding its tools (D-148).
            for server in servers {
                personal.push(Arc::new(nixxa_knowledge::UserMcp::new(vec![server], workspace.root.clone())));
            }
            personal
        }
        // The scripted demo answers from the Stage 2 fake instead.
        None => vec![Arc::new(FakeKnowledge)],
    };
    if models.is_some() {
        // A missing source is not an error, but the session says it starts without it.
        let mut missing = Vec::new();
        for source in &personal {
            for info in source.sources().await {
                if info.status == SourceStatus::Missing {
                    missing.push(info.name);
                }
            }
        }
        if !missing.is_empty() {
            app.note(format!("Not found on this machine: {}. The session starts without it.", missing.join(", ")));
        }
    }
    // One set for the whole session (the controller reads it; the panel turns sources off
    // in it, D-148), with the config's off-switches in force from the start.
    let graph_dir = workspace.root.join(".codegraph");
    details.insert(
        SourceId::new("codegraph"),
        format!(
            "{} — {}",
            graph_dir.display(),
            if graph_dir.is_dir() { "indexed (run /index to refresh)" } else { "not indexed (run /index)" }
        ),
    );
    if docs.is_some() {
        details.insert(SourceId::new("context7"), "https://mcp.context7.com/mcp".into());
    }
    let mut parts: Vec<Arc<dyn Knowledge>> = personal.clone();
    parts.push(Arc::new(nixxa_knowledge::CodeGraph::discover(workspace.root.clone())));
    if let Some(docs) = &docs {
        parts.push(Arc::clone(docs));
    }
    let sources = Arc::new(nixxa_knowledge::Sources::new(parts));
    for source in &config.knowledge {
        if !source.enabled {
            sources.set_enabled(&SourceId::new(&source.id), false);
        }
    }
    app.knowledge_sources = Some(Arc::clone(&sources));
    app.knowledge_details = details;
    app.knowledge = None;
    Some(Services { scrubber, sources, personal, instructions })
}

/// Gives `scrubber` the fingerprints of every secret Nixxa holds now. With `--fake` it holds
/// none.
async fn learn_secrets(models: Option<&Models>, scrubber: &Scrubber, app: &mut App) {
    let Some(models) = models else { return };
    match models.credentials.fingerprints().await {
        Ok(prints) => scrubber.set_known(prints),
        Err(err) => app.note(format!(
            "Nixxa's own keys can't be recognised in text this session ({err}); known kinds of secret are still \
             replaced before anything reaches the model."
        )),
    }
}

/// With `--continue`, the first session to start is the latest one for this directory. Asked
/// once; says so when there is nothing to continue.
async fn continue_target(
    pending: &mut bool,
    store: &dyn Store,
    workspace: &WorkspaceInfo,
    app: &mut App,
) -> Option<SessionId> {
    if !std::mem::take(pending) {
        return None;
    }
    match wiring::latest_session(store, &workspace.root).await {
        Ok(Some(id)) => {
            tracing::info!("continuing the latest session for this directory");
            Some(id)
        }
        Ok(None) => {
            app.note("There is no earlier session in this directory to continue: starting a new one.");
            None
        }
        Err(err) => {
            app.note(format!("Couldn't look for an earlier session ({err}): starting a new one."));
            None
        }
    }
}

/// A sign-in problem, in words for the setup screen.
fn sign_in_words(err: &SignInError) -> String {
    let mut words = err.to_string();
    if let Some(first) = words.get_mut(0..1) {
        first.make_ascii_uppercase();
    }
    words
}

/// Ends a session in the background (the controller emits `SessionEnded`), leaving `entry`
/// behind in the user's memory and vault.
fn end_session(session: Session, entry: Option<KnowledgeEntry>) {
    tokio::spawn(async move {
        let personal = session.personal;
        let sources = session.sources;
        let _ = session.commands.send(Command::Shutdown).await;
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, session.task).await;
        leave(entry, &personal, &sources).await;
    });
}

/// The entry a session leaves behind, scrubbed like everything else that leaves it (D-074), or
/// `None` when the user said nothing.
fn write_back_entry(app: &App, workspace: &WorkspaceInfo) -> Option<KnowledgeEntry> {
    let mut entry = session_entry(app, workspace)?;
    if let Some(scrubber) = &app.scrubber {
        entry.title = scrubber.scrub(&entry.title).text;
        entry.body = scrubber.scrub(&entry.body).text;
    }
    Some(entry)
}

/// Leaves `entry` in every ready source at once: each shapes it its own way (claude-mem as a
/// memory, the vault as a note). A failure is logged, never shown as an error of the user's,
/// and none holds up the others.
async fn leave(entry: Option<KnowledgeEntry>, personal: &[Arc<dyn Knowledge>], sources: &nixxa_knowledge::Sources) {
    let Some(entry) = entry else { return };
    let id = ActionId::new(format!("write-back-{}", entry.title));
    let mut ready = Vec::new();
    for source in personal {
        for info in source.sources().await {
            // A source the user turned off this session gets no write-back either (D-148).
            if info.status == SourceStatus::Ready && sources.is_enabled(&info.id) {
                ready.push((source.clone(), info.id));
            }
        }
    }
    let writes = ready.iter().map(|(source, source_id)| {
        let (entry, id) = (entry.clone(), id.clone());
        async move {
            match source.record(id, source_id, entry).await {
                Ok(_) => tracing::info!(source = %source_id, "the session was written back"),
                Err(err) => tracing::warn!(source = %source_id, %err, "the session was not written back"),
            }
        }
    });
    if tokio::time::timeout(WRITE_BACK_GRACE, futures::future::join_all(writes)).await.is_err() {
        tracing::warn!("writing the session back took too long and was cut");
    }
}

/// What a session leaves behind: its first request as the title, the agent's last words as the
/// summary, and the actions it ran. `None` when the user said nothing.
fn session_entry(app: &App, workspace: &WorkspaceInfo) -> Option<KnowledgeEntry> {
    let session = app.session.as_ref()?;
    let said = |speaker: Speaker| {
        app.conversation
            .iter()
            .filter(move |entry| entry.speaker == speaker)
            .map(|entry| entry.text.trim())
            .filter(|text| !text.is_empty())
    };
    let first = said(Speaker::User).next()?;
    let title = first.lines().next().unwrap_or(first).trim();
    let title = if title.chars().count() > 60 {
        format!("{}…", title.chars().take(60).collect::<String>())
    } else {
        title.to_string()
    };
    let mut body = format!("A Nixxa session in `{}` (`{session}`).\n", workspace.name);
    if let Some(last) = said(Speaker::Agent).next_back() {
        body.push_str(&format!("\n## Summary\n\n{}\n", short(last, 2000)));
    }
    if !app.activity.is_empty() {
        body.push_str("\n## Actions\n\n");
        for activity in &app.activity {
            let (kind, target) = crate::ui::describe(&activity.request);
            let state = match activity.state {
                ActivityState::Proposed => "proposed",
                ActivityState::Asking => "asked",
                ActivityState::Running => "running",
                ActivityState::Done => "done",
                ActivityState::Denied => "denied",
                ActivityState::Failed => "failed",
            };
            body.push_str(&format!("- {kind}: {} ({state})\n", short(&target, 200)));
        }
    }
    Some(KnowledgeEntry { title, body, tags: vec!["nixxa".into(), "session".into()] })
}

/// `text` cut to `cap` characters.
fn short(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    format!("{}…", text.chars().take(cap).collect::<String>())
}

/// Where the agent works, in words for the conversation once the start-up question is answered.
fn place_note(workplace: &Workplace, workspace: &WorkspaceInfo) -> String {
    let root = workspace.root.display();
    let modes = "Every action asks first; shift-tab switches between Ask, Plan and Auto.";
    match workplace.place {
        _ if workplace.is_fake() => {
            format!("Working in the demo's in-memory sandbox: nothing on this machine is read or changed. {modes}")
        }
        Place::Sandbox => format!(
            "Working in an empty sandbox: your files aren't visible to the agent, and there is no internet. {modes}"
        ),
        Place::Here => format!(
            "Working in {root}, without isolation: the agent can read, edit and run commands on your real files there. {modes}"
        ),
        Place::SandboxHere => format!(
            "Working on {root} inside the sandbox: changes to it are real, but nothing else on this machine is reachable. {modes}"
        ),
        Place::SandboxCopy => {
            let copy = workplace.copy.as_deref().map(|c| c.display().to_string()).unwrap_or_default();
            format!(
                "Working on a copy of {root}, at {copy}: your real directory is not changed, and the copy stays there after you quit. {modes}"
            )
        }
    }
}

/// Sets up the chosen place and, for the sandboxed ones, starts the sandbox and waits for its
/// answer, so the status line shows the real backend before the first action and a start
/// failure is reported here. The setup itself (a copy, probing systemd) runs on a blocking thread.
async fn prepare(place: Place, workspace: WorkspaceInfo) -> Result<(Workplace, workplace::PolicyRead), String> {
    let shown = workspace.clone();
    let chosen = tokio::task::spawn_blocking(move || Workplace::new(place, &workspace))
        .await
        .map_err(|_| "setting up the workplace failed".to_string())??;
    let read = chosen.apply_policy(&shown, policy::user_file()).await;
    if place.sandboxed() {
        let started = match tokio::time::timeout(SANDBOX_START, chosen.sandbox.health()).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(format!("the sandbox did not start: {err}")),
            Err(_) => Err("the sandbox did not answer in time".to_string()),
        };
        if let Err(why) = started {
            if let Some(copy) = &chosen.copy {
                let _ = std::fs::remove_dir_all(copy);
            }
            return Err(why);
        }
    }
    Ok((chosen, read))
}

/// Runs the TUI until the user quits.
pub(crate) async fn run(settings: Settings) -> io::Result<()> {
    let workspace = wiring::workspace(&std::env::current_dir()?);
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let (config, config_problems) = crate::config::read(crate::paths::config_file().as_deref());
    let mut app = App::new(color);
    for problem in &config_problems {
        app.note(format!("Config: {problem}"));
    }
    let project_commands = workspace.root.join(".nixxa").join("commands");
    app.commands = crate::commands::Commands::read(crate::paths::commands_dir().as_deref(), Some(&project_commands));
    app.notifications.channels = settings.notify;
    // Asked on every launch; no session starts until it is answered.
    app.directory = workspace.root.display().to_string();
    app.root = workspace.root.clone();
    workplace::remove_old_scratch();
    workplace::remove_old_checkpoints();
    let mut blocked = workplace::blocked(&workspace.root, settings.fake);
    app.ask_place(blocked.clone());
    let mut workplace: Option<Workplace> = None;
    // A brain and account ready to go, waiting for the answer.
    let mut waiting: Option<(Arc<dyn Brain>, AccountRef)> = None;
    let log_filter = std::env::var("NIXXA_LOG").ok();
    match logging::init(paths::log_dir(), log_filter.as_deref()) {
        Ok(dir) => tracing::info!(version = env!("CARGO_PKG_VERSION"), logs = %dir.display(), "nixxa starting"),
        Err(why) => app.note(format!("logging is off: {why}")),
    }

    let (store, history_off) = wiring::store(settings.fake, paths::db_path()).await;
    if let Some(note) = history_off {
        app.note(note);
    }
    let mut continue_latest = settings.resume_latest;

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let link = UiLink::new(ui_tx.clone(), app.auto.clone());
    let mut session: Option<Session> = None;
    let mut models: Option<Arc<Models>> = None;
    // The running OpenRouter sign-in, and the key it produced until a model is chosen.
    let mut sign_in: Option<JoinHandle<()>> = None;
    let mut signed_in_key: Option<Secret> = None;
    // Anthropic's code-paste sign-in, waiting for the code the user pastes.
    let mut anthropic_sign_in: Option<anthropic::Pending> = None;
    if settings.fake {
        tracing::info!(brain = "scripted", "using the fake brain");
        waiting = Some(wiring::scripted());
    } else {
        match Models::new(&settings) {
            Ok(found) => {
                let found = Arc::new(found);
                app.setup_available = true;
                match found.storage().await {
                    // Accounts kept in the encrypted file on a day without a keychain are never
                    // dropped silently when it works again: the user moves them in or keeps the file.
                    StorageStatus::Ready => match paths::accounts_file().filter(|file| file.exists()) {
                        Some(file) => app.setup = Some(Setup::vault_found(&file.display().to_string())),
                        None => waiting = choose_start(&found, &mut app).await,
                    },
                    StorageStatus::Locked(problem) => {
                        tracing::warn!("the OS keychain refused access");
                        app.note(format!(
                            "The OS keychain is locked or refused access: {problem}. Unlock your keyring (or allow \
                             Nixxa to use it) and start again; until then your accounts can't be read or saved."
                        ));
                        waiting = choose_start(&found, &mut app).await;
                    }
                    StorageStatus::Unreadable(problem) => {
                        tracing::warn!("the account registry is unreadable");
                        let fallback =
                            if settings.env_keys.is_empty() { "" } else { " Keys from the environment still work." };
                        app.note(format!(
                            "The stored accounts can't be read: {problem}. Accounts can't be saved.{fallback}"
                        ));
                        waiting = choose_start(&found, &mut app).await;
                    }
                    // No keychain: offer the encrypted file, or ask for its passphrase (D-090);
                    // the session starts once it is open, or the user goes on without it.
                    StorageStatus::NoKeychain(problem) => {
                        tracing::warn!("the OS keychain is unavailable");
                        match paths::accounts_file() {
                            Some(file) => {
                                app.setup = Some(Setup::vault(&problem, &file.display().to_string(), file.exists()))
                            }
                            None => {
                                app.note(format!("The OS keychain can't be used: {problem}. Accounts can't be saved."));
                                waiting = choose_start(&found, &mut app).await;
                            }
                        }
                    }
                }
                models = Some(found);
            }
            Err(err) => app.note(err),
        }
    }

    // The user's terminal (`ctrl+t`), and its messages.
    let (term_tx, mut term_rx) = mpsc::channel::<TermMsg>(TERMINAL_BACKLOG);
    let mut shell: Option<TermLink> = None;
    let mut opened = 0u64;

    // `init` enters raw mode and the alternate screen and restores them on panic.
    let mut terminal = ratatui::init();
    // Focus reporting tells whether the user is looking (D-069); terminals without it never say
    // they lost focus, and then only the idle time counts.
    let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste, EnableFocusChange);
    let mut notifier = crate::notify::SystemNotifier;
    let mut keys = EventStream::new();
    let result = loop {
        if let Err(err) = terminal.draw(|frame| ui::draw(frame, &mut app)) {
            break Err(err);
        }
        // The terminal pane's size follows the layout; its shell is told of every change.
        if let (Some(size), Some(link)) = (app.terminal.take_resize(), &shell) {
            let _ = link.ops.send(TermOp::Resize(size));
        }
        let effects = tokio::select! {
            input = keys.next() => match input {
                Some(Ok(TermEvent::Key(key))) => app.handle_key(key),
                Some(Ok(TermEvent::Paste(text))) => app.paste(&text),
                Some(Ok(TermEvent::FocusGained)) => {
                    app.focus_changed(true);
                    Vec::new()
                }
                Some(Ok(TermEvent::FocusLost)) => {
                    app.focus_changed(false);
                    Vec::new()
                }
                Some(Ok(_)) => Vec::new(),
                Some(Err(err)) => break Err(err),
                None => break Ok(()),
            },
            Some(message) = term_rx.recv() => {
                let mut messages = vec![message];
                while let Ok(message) = term_rx.try_recv() {
                    messages.push(message);
                }
                let current = shell.as_ref().map(|link| link.number);
                let mut produced = Vec::new();
                for message in messages {
                    match message {
                        TermMsg::Opened(n, result) if Some(n) == current => {
                            if result.is_err() {
                                shell = None;
                            }
                            produced.extend(app.terminal_opened(result));
                        }
                        TermMsg::Output(n, bytes) if Some(n) == current => app.terminal_output(&bytes),
                        TermMsg::Closed(n, reason) if Some(n) == current => {
                            shell = None;
                            produced.extend(app.terminal_closed(reason));
                        }
                        _ => {}
                    }
                }
                produced
            }
            Some(event) = ui_rx.recv() => {
                let mut events = vec![event];
                // Take whatever else arrived, so a burst of deltas costs one redraw.
                while let Ok(event) = ui_rx.try_recv() {
                    events.push(event);
                }
                let mut produced = Vec::new();
                for event in events {
                    match &event {
                        UiEvent::VaultOpened(Err(why)) => {
                            if let Some(setup) = app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::VaultOpened(Ok(note)) => {
                            app.setup = None;
                            app.note(note.clone());
                            if let Some(found) = models.clone() {
                                let fixed = Fixed { workspace: &workspace, store: &store, link: &link, config: &config };
                                settle(&found, &mut app, workplace.as_ref(), &mut waiting, &mut session, &mut continue_latest, &fixed).await;
                            }
                            continue;
                        }
                        UiEvent::SignInStarted(Ok(url)) => {
                            let opened = browser::open(url);
                            if let Some(setup) = app.setup.as_mut() {
                                setup.sign_in_started(url.clone(), opened);
                            }
                            continue;
                        }
                        UiEvent::SignInStarted(Err(why)) | UiEvent::SignedIn(Err(why)) => {
                            tracing::warn!("OpenRouter sign-in failed");
                            if let Some(setup) = app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::SignedIn(Ok(key)) => {
                            tracing::info!("OpenRouter sign-in finished");
                            signed_in_key = Some(key.clone());
                            if let Some(setup) = app.setup.as_mut() {
                                setup.signed_in();
                            }
                            if let Some(found) = models.clone() {
                                let (ui_tx, key) = (ui_tx.clone(), key.clone());
                                tokio::spawn(async move {
                                    let result = found.list_openrouter_models(&key).await;
                                    let _ = ui_tx.send(UiEvent::ModelsListed(result));
                                });
                            }
                            continue;
                        }
                        UiEvent::AnthropicSignedIn(Err(why)) => {
                            sign_in = None;
                            tracing::warn!("Anthropic sign-in failed");
                            if let Some(setup) = app.setup.as_mut() {
                                setup.failed(why);
                            }
                            continue;
                        }
                        UiEvent::AnthropicSignedIn(Ok(credential)) => {
                            sign_in = None;
                            tracing::info!("Anthropic sign-in finished");
                            if let Some(setup) = app.setup.as_mut() {
                                setup.signed_in();
                            }
                            if let Some(found) = models.clone() {
                                let (ui_tx, credential) = (ui_tx.clone(), credential.clone());
                                tokio::spawn(async move {
                                    let result = found.save_anthropic_sign_in(credential).await;
                                    let _ = ui_tx.send(UiEvent::AccountSaved(result));
                                });
                            }
                            continue;
                        }
                        UiEvent::AccountSaved(Ok(info)) if info.account.provider.as_str() == wiring::OPENROUTER => {
                            signed_in_key = None;
                        }
                        // The user switched accounts (D-104): the open session thinks with the new
                        // one from its next turn, the conversation going on.
                        UiEvent::Switched(Ok(switch)) => match session.as_mut() {
                            Some(running) => {
                                running.account = switch.account.clone();
                                running.brain = switch.brain.clone();
                                drop(running.commands.send(Command::Switch(switch.clone())).await);
                            }
                            None => {
                                produced.extend(app.accounts_changed(Err("No session is open to switch.".into())));
                                continue;
                            }
                        },
                        _ => {}
                    }
                    let saved = match (&event, &models) {
                        (UiEvent::AccountSaved(Ok(info)), Some(found)) => Some((info.account.clone(), found.clone())),
                        _ => None,
                    };
                    produced.extend(receive(&mut app, event));
                    if let Some((account, found)) = saved {
                        // The new key is a secret Nixxa holds from now on.
                        if let Some(scrubber) = app.scrubber.clone() {
                            learn_secrets(Some(&found), &scrubber, &mut app).await;
                        }
                        // A key rotation for the account in use needs nothing: the brain reads the
                        // key on every request. Anything else starts a session with the new brain.
                        let rotation = session.as_ref().is_some_and(|s| s.account == account && account.provider.as_str() == wiring::ANTHROPIC);
                        if !rotation {
                            match found.brain_for(&account).await {
                                // An open session switches to it and goes on (D-104).
                                Ok(brain) => match session.as_mut() {
                                    Some(running) => {
                                        running.account = account.clone();
                                        running.brain = brain.clone();
                                        let switch = nixxa_controller::Switch { account: account.clone(), brain };
                                        drop(running.commands.send(Command::Switch(switch)).await);
                                        app.note(format!("Now using {account}; the conversation goes on."));
                                    }
                                    None => match &workplace {
                                        Some(place) => {
                                            let resume = continue_target(&mut continue_latest, &*store, &workspace, &mut app).await;
                                            if let Some(services) =
                                                session_services(models.as_deref(), &workspace, &config, &mut app, &place.sandbox).await
                                            {
                                                session = Some(start_session((brain, account), workspace.clone(), place, store.clone(), &link, resume, services));
                                            }
                                        }
                                        None => waiting = Some((brain, account)),
                                    },
                                },
                                Err(why) => app.note(why),
                            }
                        }
                    }
                }
                produced
            }
        };
        crate::notify::deliver(app.take_alerts(), &mut notifier);
        let mut quit = false;
        // A handler may queue more (confirming the checks sends them to the session).
        let mut effects: std::collections::VecDeque<Effect> = effects.into();
        while let Some(effect) = effects.pop_front() {
            match effect {
                // No session yet (setup), or it already ended: nothing to send to.
                Effect::Send(command) => {
                    // The checks in force go to the sessions started later too.
                    if let (Command::Checks(checks), Some(place)) = (&command, &workplace) {
                        place.set_checks(checks.clone());
                    }
                    if let Some(session) = &session {
                        drop(session.commands.send(command).await);
                    }
                }
                Effect::SaveKey(key) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_key(key).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::UseVault { passphrase, create } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.use_vault(passphrase, create).await.map(|file| {
                                format!("Your accounts are kept in the encrypted file {} this session.", file.display())
                            });
                            let _ = ui_tx.send(UiEvent::VaultOpened(result));
                        });
                    }
                }
                Effect::SkipVault | Effect::KeepKeychain => {
                    app.setup = None;
                    app.note(if effect_is_keep(&effect) {
                        match paths::accounts_file() {
                            Some(file) => format!(
                                "Using the keychain. The accounts in {} aren't used; it is left as it is.",
                                file.display()
                            ),
                            None => "Using the keychain.".to_string(),
                        }
                    } else {
                        let fallback =
                            if settings.env_keys.is_empty() { "" } else { " Keys from the environment still work." };
                        format!("Going on without a keychain: accounts can't be saved this session.{fallback}")
                    });
                    if let Some(found) = models.clone() {
                        let fixed = Fixed { workspace: &workspace, store: &store, link: &link, config: &config };
                        settle(
                            &found,
                            &mut app,
                            workplace.as_ref(),
                            &mut waiting,
                            &mut session,
                            &mut continue_latest,
                            &fixed,
                        )
                        .await;
                    }
                }
                Effect::ImportVault { passphrase } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.import_vault(passphrase).await;
                            let _ = ui_tx.send(UiEvent::VaultOpened(result));
                        });
                    }
                }
                Effect::ListKeyModels { provider, url, key } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.list_key_models(provider, &key, url.as_deref()).await;
                            let _ = ui_tx.send(UiEvent::ModelsListed(result));
                        });
                    }
                }
                Effect::SaveKeyProvider { provider, url, key, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_key_provider(provider, key, url, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::SaveCloud { profile, place, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_cloud(&profile, place, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::SaveEnvModel { provider, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_env_model(provider, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::ListModels(url) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.list_local_models(&url).await;
                            let _ = ui_tx.send(UiEvent::ModelsListed(result));
                        });
                    }
                }
                Effect::SaveLocal { url, model } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_local(&url, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                }
                Effect::StartSignIn(kind) => {
                    if let Some(old) = sign_in.take() {
                        old.abort();
                    }
                    anthropic_sign_in = None;
                    signed_in_key = None;
                    match kind {
                        SignInKind::OpenRouter => {
                            tracing::info!("OpenRouter sign-in started");
                            let ui_tx = ui_tx.clone();
                            sign_in = Some(tokio::spawn(async move {
                                let started = match OpenRouterSignIn::new(OpenRouterConfig::default()) {
                                    Ok(flow) => flow.start().await,
                                    Err(err) => Err(err),
                                };
                                let pending = match started {
                                    Ok((url, pending)) => {
                                        let _ = ui_tx.send(UiEvent::SignInStarted(Ok(url)));
                                        pending
                                    }
                                    Err(err) => {
                                        let _ = ui_tx.send(UiEvent::SignInStarted(Err(sign_in_words(&err))));
                                        return;
                                    }
                                };
                                let result = match pending.finish().await {
                                    Ok(Credential::BearerToken { token, .. }) => Ok(token),
                                    Ok(_) => Err("OpenRouter answered with an unexpected credential.".to_string()),
                                    Err(err) => Err(sign_in_words(&err)),
                                };
                                let _ = ui_tx.send(UiEvent::SignedIn(result));
                            }));
                        }
                        SignInKind::Anthropic(mode) => {
                            tracing::info!("Anthropic sign-in started");
                            match AnthropicSignIn::new(AnthropicSignInConfig::default())
                                .and_then(|flow| flow.start(mode))
                            {
                                Ok((url, pending)) => {
                                    anthropic_sign_in = Some(pending);
                                    let _ = ui_tx.send(UiEvent::SignInStarted(Ok(url)));
                                }
                                Err(err) => {
                                    let _ = ui_tx.send(UiEvent::SignInStarted(Err(sign_in_words(&err))));
                                }
                            }
                        }
                    }
                }
                Effect::FinishSignIn(code) => match anthropic_sign_in.take() {
                    Some(pending) => {
                        if let Some(old) = sign_in.take() {
                            old.abort();
                        }
                        let ui_tx = ui_tx.clone();
                        sign_in = Some(tokio::spawn(async move {
                            let result = pending.finish(code.expose()).await.map_err(|err| sign_in_words(&err));
                            let _ = ui_tx.send(UiEvent::AnthropicSignedIn(result));
                        }));
                    }
                    None => {
                        if let Some(setup) = app.setup.as_mut() {
                            setup.failed("The sign-in expired; start it again.");
                        }
                    }
                },
                Effect::CancelSignIn => {
                    if let Some(task) = sign_in.take() {
                        task.abort();
                        tracing::info!("OpenRouter sign-in cancelled");
                    }
                    if anthropic_sign_in.take().is_some() {
                        tracing::info!("Anthropic sign-in cancelled");
                    }
                    signed_in_key = None;
                }
                Effect::SaveOpenRouter { model } => match (models.clone(), signed_in_key.clone()) {
                    (Some(found), Some(key)) => {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_openrouter(key, &model).await;
                            let _ = ui_tx.send(UiEvent::AccountSaved(result));
                        });
                    }
                    _ => app.account_saved(&Err("The sign-in expired; sign in again.".into())),
                },
                Effect::ChoosePlace(choice) => {
                    let demo = settings.fake && choice == Place::Sandbox;
                    if choice.sandboxed() && !demo {
                        app.note(if choice == Place::SandboxCopy {
                            "Copying this directory and starting the sandbox…"
                        } else {
                            "Starting the sandbox…"
                        });
                        let _ = terminal.draw(|frame| ui::draw(frame, &mut app));
                    }
                    let ready = if demo {
                        let fake = Workplace::fake();
                        let read = fake.apply_policy(&workspace, policy::user_file()).await;
                        Ok((fake, read))
                    } else {
                        prepare(choice, workspace.clone()).await
                    };
                    match ready {
                        Ok((chosen, (sources, protection))) => {
                            tracing::info!(place = ?chosen.place, "workplace chosen");
                            app.here = chosen.place == Place::Here;
                            // @ mentions are the files the agent can see; the empty sandbox has none
                            // of the user's.
                            app.mentions_from(match chosen.place {
                                Place::Sandbox => None,
                                Place::SandboxCopy => chosen.copy.clone(),
                                Place::Here | Place::SandboxHere => Some(workspace.root.clone()),
                            });
                            app.note(place_note(&chosen, &workspace));
                            app.policy_in_force(sources, protection);
                            // Confirmed checks go to the first session; others wait for the user.
                            let (found, confirmed) = find_checks(&chosen, &workspace);
                            chosen.set_checks(match (&found, confirmed) {
                                (Some(checks), true) => checks.commands.clone(),
                                _ => Vec::new(),
                            });
                            let _ = app.checks_found(found, confirmed);
                            if let Some(why) = &chosen.undo_off {
                                app.note(format!("Undo is off for this run: {why}."));
                            }
                            if let Some((brain, account)) = waiting.take() {
                                let resume = continue_target(&mut continue_latest, &*store, &workspace, &mut app).await;
                                if let Some(services) =
                                    session_services(models.as_deref(), &workspace, &config, &mut app, &chosen.sandbox)
                                        .await
                                {
                                    session = Some(start_session(
                                        (brain, account),
                                        workspace.clone(),
                                        &chosen,
                                        store.clone(),
                                        &link,
                                        resume,
                                        services,
                                    ));
                                }
                            }
                            watch_sandbox(&chosen, &ui_tx);
                            workplace = Some(chosen);
                        }
                        Err(why) => {
                            // Never fall back to something less isolated (D-008): ask again, with
                            // this place shown as unavailable and why.
                            tracing::warn!(place = ?choice, "the chosen place can't be used");
                            app.note(format!("{why}. Choose again."));
                            blocked.retain(|(place, _)| *place != choice);
                            blocked.push((choice, why));
                            app.ask_place(blocked.clone());
                        }
                    }
                }
                Effect::ListAccounts => {
                    if let Some(found) = models.clone() {
                        let (store, ui_tx, here) = (store.clone(), ui_tx.clone(), app.root.clone());
                        tokio::spawn(async move {
                            let result = found.overview(&*store, &here).await;
                            let _ = ui_tx.send(UiEvent::AccountsListed(result));
                        });
                    }
                }
                Effect::SwitchAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found
                                .brain_for(&account)
                                .await
                                .map(|brain| nixxa_controller::Switch { account: account.clone(), brain })
                                .map_err(|why| format!("Couldn't switch to {account}: {why}"));
                            let _ = ui_tx.send(UiEvent::Switched(result));
                        });
                    }
                }
                Effect::DefaultAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.make_default(&account).await.map(|()| {
                                format!(
                                    "New sessions start with {account} (unless this directory is pinned to another)."
                                )
                            });
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::PinAccount(account) => {
                    if let Some(found) = models.clone() {
                        let (ui_tx, here) = (ui_tx.clone(), app.root.clone());
                        tokio::spawn(async move {
                            let done = match &account {
                                Some(account) => {
                                    format!("Pinned {account} to this directory: sessions started here use it.")
                                }
                                None => "Unpinned this directory: sessions started here use the default.".to_string(),
                            };
                            let result = found.pin(&here, account).await.map(|()| done);
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::RenameAccount { account, label } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found
                                .rename(&account, &label)
                                .await
                                .map(|info| format!("Renamed {account} to {}.", info.account));
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::LoadProfile(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.profile_view(&account).await;
                            let _ = ui_tx.send(UiEvent::ProfileLoaded(result));
                        });
                    }
                }
                Effect::SaveProfile { account, profile } => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.save_profile(&account, &profile).await.map(|()| account);
                            let _ = ui_tx.send(UiEvent::ProfileSaved(result));
                        });
                    }
                }
                Effect::RemoveAccount(account) => {
                    if let Some(found) = models.clone() {
                        let ui_tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let result = found.remove(&account).await;
                            let _ = ui_tx.send(UiEvent::AccountsChanged(result));
                        });
                    }
                }
                Effect::ListSessions => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.list_sessions().await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::SessionsListed(result));
                    });
                }
                Effect::SearchSessions(query) => {
                    let (store, ui_tx) = (store.clone(), ui_tx.clone());
                    tokio::spawn(async move {
                        let result = store.search(&query).await.map_err(|err| err.to_string());
                        let _ = ui_tx.send(UiEvent::SessionsFound { query, result });
                    });
                }
                Effect::Resume(id) => {
                    // The running session is saved as it goes: ending it loses nothing.
                    let ready =
                        session.as_ref().map(|s| (s.brain.clone(), s.account.clone())).or_else(|| waiting.clone());
                    match (ready, &workplace) {
                        (Some((brain, account)), Some(place)) => {
                            tracing::info!("resuming a stored session");
                            link.generation.advance();
                            if let Some(old) = session.take() {
                                end_session(old, write_back_entry(&app, &workspace));
                            }
                            waiting = None;
                            continue_latest = false;
                            app.start_over();
                            app.note(place_note(place, &workspace));
                            if let Some(services) =
                                session_services(models.as_deref(), &workspace, &config, &mut app, &place.sandbox).await
                            {
                                session = Some(start_session(
                                    (brain, account),
                                    workspace.clone(),
                                    place,
                                    store.clone(),
                                    &link,
                                    Some(id),
                                    services,
                                ));
                            }
                        }
                        _ => app.note("Set up a model first (ctrl-a); then the session can be resumed."),
                    }
                }
                Effect::SetNetwork(policy) => match &workplace {
                    Some(place) => {
                        let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                        tokio::spawn(async move {
                            let result =
                                sandbox.set_network(policy.clone()).await.map(|()| policy).map_err(|e| e.to_string());
                            let _ = ui_tx.send(UiEvent::NetworkSet(result));
                        });
                    }
                    None => produced_now(&mut app, UiEvent::NetworkSet(Err("choose where to work first".into()))),
                },
                Effect::UndoDiff(checkpoint) => match &workplace {
                    Some(place) => {
                        let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                        tokio::spawn(async move {
                            let result = sandbox.diff(&checkpoint, None).await.map_err(|err| err.to_string());
                            let _ = ui_tx.send(UiEvent::UndoDiff { checkpoint, result });
                        });
                    }
                    None => produced_now(
                        &mut app,
                        UiEvent::UndoDiff { checkpoint, result: Err("choose where to work first".into()) },
                    ),
                },
                Effect::OpenTerminal(size) => match &workplace {
                    Some(place) => {
                        if let Some(old) = shell.take() {
                            old.task.abort();
                        }
                        opened += 1;
                        let (ops, rx) = mpsc::unbounded_channel();
                        let task = tokio::spawn(run_terminal(place.sandbox.clone(), size, opened, term_tx.clone(), rx));
                        shell = Some(TermLink { number: opened, ops, task });
                    }
                    None => {
                        let _ = app.terminal_opened(Err("choose where to work first".into()));
                    }
                },
                Effect::TerminalInput(bytes) => {
                    if let Some(link) = &shell {
                        let _ = link.ops.send(TermOp::Write(bytes));
                    }
                }
                Effect::ReadPolicy => {
                    if let Some(place) = &workplace {
                        read_policy(place, &workspace, &ui_tx);
                    }
                }
                Effect::ConfirmChecks => {
                    if let Some((checks, false)) = &app.checks {
                        let result = crate::checks::Confirmed::user().add(&workspace.root, checks);
                        effects.extend(app.checks_confirmed(result));
                    }
                }
                Effect::AcceptPolicy { pending, remount } => {
                    if let Some(place) = &workplace {
                        place.set_policy(pending.policy.clone());
                        if let Some(running) = &session {
                            let _ = running.commands.send(Command::Policy(Box::new(pending.policy.clone()))).await;
                        }
                        let protect: Vec<String> = pending.policy.protect.iter().map(|r| r.pattern.clone()).collect();
                        if remount {
                            let (sandbox, ui_tx) = (place.sandbox.clone(), ui_tx.clone());
                            let restarted = place.place.sandboxed() && !place.is_fake();
                            tokio::spawn(async move {
                                let result = sandbox.protect(protect).await.map_err(|err| err.to_string());
                                let _ = ui_tx.send(UiEvent::Protected { result, restarted });
                            });
                        } else {
                            app.note("The new policy is in force.");
                        }
                        // Its checks may differ: found again, and confirmed again if so.
                        read_policy(place, &workspace, &ui_tx);
                    }
                }
                Effect::Index(source) => {
                    if let Some(running) = &session {
                        let _ = running.commands.send(Command::Index(source)).await;
                    }
                }
                Effect::Quit => quit = true,
            }
        }
        if quit {
            break Ok(());
        }
    };

    // The terminal ends with Nixxa.
    if let Some(link) = shell.take() {
        link.task.abort();
        let _ = link.task.await;
    }
    let mut personal = Vec::new();
    if let Some(session) = session {
        personal = session.personal.clone();
        let _ = session.commands.send(Command::Shutdown).await;
        if tokio::time::timeout(SHUTDOWN_GRACE, session.task).await.is_err() {
            tracing::warn!("the controller did not end the session in time");
        }
    }
    // Log what the controller said while shutting down (session ended).
    while let Ok(event) = ui_rx.try_recv() {
        if let UiEvent::Controller(event) = event {
            logging::event(&event);
        }
    }
    let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();
    if !personal.is_empty() {
        if let Some(sources) = &app.knowledge_sources {
            leave(write_back_entry(&app, &workspace), &personal, sources).await;
        }
    }
    if let Some(copy) = workplace.as_ref().and_then(|w| w.copy.as_ref()) {
        println!("nixxa: the copy the agent worked on is at {}", copy.display());
    }
    match &result {
        Ok(()) => tracing::info!("nixxa quit"),
        Err(err) => tracing::error!(%err, "terminal error"),
    }
    result
}

/// The project's checks for `workplace` (from the policy in force, or detected where the agent
/// works), and whether the user confirmed them for this launch directory (D-085).
pub(crate) fn find_checks(workplace: &Workplace, workspace: &WorkspaceInfo) -> (Option<crate::checks::Checks>, bool) {
    let found = crate::checks::find(&workplace.policy(), workplace.policy_root(workspace).as_deref());
    let confirmed = found.as_ref().is_some_and(|checks| crate::checks::Confirmed::user().has(&workspace.root, checks));
    (found, confirmed)
}

/// Reads the policy files and finds the checks again, on a blocking thread: after a turn, when
/// the view opens, after a change is accepted.
fn read_policy(workplace: &Workplace, workspace: &WorkspaceInfo, ui_tx: &mpsc::UnboundedSender<UiEvent>) {
    let (place, workspace, ui_tx) = (workplace.clone(), workspace.clone(), ui_tx.clone());
    tokio::task::spawn_blocking(move || {
        let root = place.policy_root(&workspace);
        let sources = policy::Sources::read(root.as_deref(), policy::user_file().as_deref());
        let checks = find_checks(&place, &workspace);
        let _ = ui_tx.send(UiEvent::PolicyRead { sources, checks });
    });
}

/// Forwards the sandbox's events (network requests) to the UI loop for as long as it runs.
fn watch_sandbox(place: &Workplace, ui_tx: &mpsc::UnboundedSender<UiEvent>) {
    let mut events = place.sandbox.subscribe();
    let ui_tx = ui_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = events.next().await {
            if ui_tx.send(UiEvent::Sandbox(event)).is_err() {
                return;
            }
        }
    });
}

/// Applies an event at once, outside the event branch (its effects are only notes here).
fn produced_now(app: &mut App, event: UiEvent) {
    let _ = receive(app, event);
}

/// Applies an event from the controller side; returns what it asks for in turn.
fn receive(app: &mut App, event: UiEvent) -> Vec<Effect> {
    match event {
        UiEvent::Controller(event) => {
            logging::event(&event);
            // A turn may have changed a policy file: read them again (#5).
            let read = matches!(event, nixxa_contracts::Event::TurnDone { .. });
            app.apply(event);
            if read {
                return vec![Effect::ReadPolicy];
            }
        }
        UiEvent::Approval(prompt) => app.ask(prompt),
        UiEvent::PlanApproval(prompt) => app.ask_plan(prompt),
        UiEvent::AutoApproved(id) => app.auto_approved(&id),
        UiEvent::AccountSaved(result) => app.account_saved(&result),
        // Handled in the loop, which owns the session.
        UiEvent::VaultOpened(_) => {}
        UiEvent::ModelsListed(result) => app.models_listed(result),
        UiEvent::AccountsListed(result) => app.accounts_listed(result),
        UiEvent::ProfileLoaded(result) => app.profile_loaded(result),
        UiEvent::ProfileSaved(result) => return app.profile_saved(result),
        UiEvent::AccountsChanged(result) => return app.accounts_changed(result),
        UiEvent::Switched(result) => return app.switched(result.map(|switch| switch.account)),
        UiEvent::SessionsListed(result) => app.sessions_listed(result),
        UiEvent::SessionsFound { query, result } => app.sessions_found(&query, result),
        UiEvent::NetworkSet(result) => return app.network_set(result),
        UiEvent::Sandbox(event) => app.sandbox_event(event),
        UiEvent::UndoDiff { checkpoint, result } => app.undo_diff(&checkpoint, result),
        UiEvent::PolicyRead { sources, checks: (found, confirmed) } => {
            app.policy_read(sources);
            return app.checks_found(found, confirmed);
        }
        UiEvent::Protected { result, restarted } => app.protected(result, restarted),
        // Handled in the loop, which holds the sign-in state.
        UiEvent::SignInStarted(_) | UiEvent::SignedIn(_) | UiEvent::AnthropicSignedIn(_) => {}
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use nixxa_brain::Replay;
    use nixxa_contracts::{Credential, Credentials, Secret};

    use super::*;

    /// A directory pinned to an account starts with it, whatever the default (D-105); a pin to
    /// an account that is gone is said, and the default is used.
    #[tokio::test]
    async fn the_pinned_account_starts_here_and_a_dead_pin_is_said() {
        let dir = std::env::temp_dir().join(format!("nixxa-tui-pin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut found = crate::wiring::tests::replaying(&Replay::new());
        found.pins = Some(crate::pins::Pins::at(dir.join("pins.json")));
        let (home, work) = (AccountRef::new("openai", "home"), AccountRef::new("openai", "work"));
        for account in [&home, &work] {
            found.credentials.add(account.clone(), Credential::ApiKey(Secret::new("sk-test-0000"))).await.unwrap();
            found.credentials.set_setting(&format!("model.{account}"), Some("gpt-5.4")).await.unwrap();
        }
        found.make_default(&home).await.unwrap();
        let mut app = App::new(false);
        found.pin(&app.root, Some(work.clone())).await.unwrap();
        let (_, started) = choose_start(&found, &mut app).await.expect("a brain");
        assert_eq!(started, work, "the pin wins over the default");

        found.credentials.remove(&work).await.unwrap();
        let mut app = App::new(false);
        let (_, started) = choose_start(&found, &mut app).await.expect("a brain");
        assert_eq!(started, home);
        assert!(app.conversation.iter().any(|e| e.text.contains("which no longer exists")), "said, not skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A session started before any cloud session exists: the step that gets one teaches the
    /// session's scrubber its token, so a tool output holding the bare token is scrubbed
    /// (D-114). Through the app's own path: `save_cloud`, `session_scrubber`, the real wiring.
    #[tokio::test]
    async fn a_cloud_session_fetched_mid_session_is_scrubbed_from_what_reaches_the_brain() {
        use futures::StreamExt;
        use nixxa_accounts::cloud::CloudSource;
        use nixxa_contracts::{CloudSession, ProviderId};

        const TOKEN: &str = "ya29.a0AfB_gcloud-token-only-in-memory-9c2e";
        struct Gcloud;
        #[async_trait::async_trait]
        impl CloudSource for Gcloud {
            fn provider(&self) -> ProviderId {
                ProviderId::new("vertex")
            }
            async fn session(&self, _profile: &str) -> Result<CloudSession, String> {
                Ok(CloudSession::Bearer { token: Secret::new(TOKEN), expires_at: None })
            }
        }

        let replay = Replay::new();
        replay.push(200, "{}").push_fixture("gemini/fixtures/text.sse");
        let found = crate::wiring::tests::replaying_with_clouds(&replay, vec![Arc::new(Gcloud)]);
        let place = crate::cloud::CloudPlace::Vertex { project: "p".into(), location: "global".into() };
        found.save_cloud("prod", place, "gemini-3.8-flash").await.unwrap();
        let mut app = App::new(false);
        let sandbox: Arc<dyn Sandbox> = Arc::new(nixxa_sandbox::fake::FakeSandbox::default());
        let scrubber =
            session_services(Some(&found), &workspace(), &crate::config::Config::default(), &mut app, &sandbox)
                .await
                .expect("a scrubber")
                .scrubber;
        let output = format!("ran it: {TOKEN}");
        assert!(scrubber.scrub(&output).text.contains(TOKEN), "no cloud session yet: nothing to know");

        let account = AccountRef::new("vertex", "default");
        let brain = found.brain_for(&account).await.unwrap();
        let context = nixxa_contracts::Context {
            session: nixxa_contracts::SessionId::new("s"),
            account,
            model: None,
            instructions: "x".into(),
            primer: nixxa_contracts::Primer::default(),
            messages: vec![nixxa_contracts::Message::text(
                nixxa_contracts::Role::User,
                "hello",
                nixxa_contracts::Timestamp(0),
            )],
            sandbox_actions: vec![],
            knowledge_tools: vec![],
            planning: false,
            limits: nixxa_contracts::Limits::default(),
        };
        let _: Vec<_> = brain.think(context).await.unwrap().collect().await;
        let scrubbed = scrubber.scrub(&output).text;
        assert!(!scrubbed.contains(TOKEN), "the session's scrubber learnt the token the step got: {scrubbed}");
    }

    fn workspace() -> WorkspaceInfo {
        WorkspaceInfo { name: "w".into(), root: std::path::PathBuf::from("/nowhere") }
    }

    /// One entry per session, with the first request as its title, the last answer as the
    /// summary and the actions as a list; nothing is written for an empty session.
    #[test]
    fn a_session_leaves_a_note_with_its_summary_and_actions() {
        let mut app = App::new(false);
        assert_eq!(session_entry(&app, &workspace()), None, "no session, nothing to write");
        app.session = Some(SessionId::new("s1"));
        assert_eq!(session_entry(&app, &workspace()), None, "nothing said, nothing to write");
        app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "fix the parser\nplease".into() });
        app.conversation.push(crate::app::Entry { speaker: Speaker::Agent, text: "Fixed it.".into() });
        app.activity.push(crate::app::Activity {
            request: nixxa_contracts::ActionRequest {
                id: ActionId::new("a1"),
                action: nixxa_contracts::Action::Sandbox {
                    action: nixxa_contracts::SandboxAction::Exec {
                        command: "cargo test".into(),
                        cwd: None,
                        timeout_ms: None,
                        background: false,
                    },
                },
                reason: None,
            },
            state: ActivityState::Done,
            observation: None,
            auto_approved: false,
        });
        let entry = session_entry(&app, &workspace()).expect("a note");
        assert_eq!(entry.title, "fix the parser");
        assert_eq!(entry.tags, ["nixxa", "session"]);
        assert!(entry.body.contains("Fixed it."), "{}", entry.body);
        assert!(entry.body.contains("exec: cargo test (done)"), "{}", entry.body);
        assert!(entry.body.contains("s1"), "{}", entry.body);
    }

    /// Write-back goes to every ready source, never to a missing one, and one source's failure
    /// doesn't stop the others.
    #[tokio::test]
    async fn write_back_reaches_every_ready_source() {
        use std::sync::Mutex;

        use async_trait::async_trait;
        use nixxa_contracts::{
            Knowledge, KnowledgeError, Observation, Outcome, Primer, SourceId, SourceInfo, SourceStatus, ToolSpec,
        };

        struct Recorder {
            id: &'static str,
            status: SourceStatus,
            fails: bool,
            written: Mutex<usize>,
        }

        impl Recorder {
            fn new(id: &'static str, status: SourceStatus, fails: bool) -> Arc<Self> {
                Arc::new(Self { id, status, fails, written: Mutex::new(0) })
            }
        }

        #[async_trait]
        impl Knowledge for Recorder {
            async fn sources(&self) -> Vec<SourceInfo> {
                vec![SourceInfo { id: SourceId::new(self.id), name: self.id.into(), status: self.status.clone() }]
            }
            async fn tools(&self) -> Vec<ToolSpec> {
                Vec::new()
            }
            async fn primer(&self, _workspace: &WorkspaceInfo) -> Result<Primer, KnowledgeError> {
                Ok(Primer::default())
            }
            async fn call(
                &self,
                _id: ActionId,
                source: &SourceId,
                _tool: &str,
                _args: serde_json::Value,
            ) -> Result<Observation, KnowledgeError> {
                Err(KnowledgeError::SourceUnavailable(source.clone()))
            }
            async fn record(
                &self,
                id: ActionId,
                _source: &SourceId,
                _entry: KnowledgeEntry,
            ) -> Result<Observation, KnowledgeError> {
                if self.fails {
                    return Err(KnowledgeError::Other("no room".into()));
                }
                *self.written.lock().unwrap() += 1;
                Ok(Observation::new(id, Outcome::Recorded { location: None }))
            }
        }

        let ready = Recorder::new("ready", SourceStatus::Ready, false);
        let missing = Recorder::new("missing", SourceStatus::Missing, false);
        let broken = Recorder::new("broken", SourceStatus::Ready, true);
        let after = Recorder::new("after", SourceStatus::Ready, false);
        let mut app = App::new(false);
        app.session = Some(SessionId::new("s2"));
        app.conversation.push(crate::app::Entry { speaker: Speaker::User, text: "hello".into() });
        let personal: Vec<Arc<dyn Knowledge>> = vec![ready.clone(), missing.clone(), broken.clone(), after.clone()];
        let sources = Arc::new(nixxa_knowledge::Sources::new(vec![]));
        sources.set_enabled(&SourceId::new("after"), false);
        leave(write_back_entry(&app, &workspace()), &personal, &sources).await;
        assert_eq!(*ready.written.lock().unwrap(), 1);
        assert_eq!(*missing.written.lock().unwrap(), 0, "missing sources are left alone");
        assert_eq!(*broken.written.lock().unwrap(), 0, "a failing source writes nothing");
        assert_eq!(*after.written.lock().unwrap(), 0, "a source turned off gets no write-back");
    }
}
