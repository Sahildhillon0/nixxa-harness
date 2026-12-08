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
    AccountRef, Brain, OpenTerminal, Sandbox, SessionId, Store, TerminalEvent, TerminalSize, WorkspaceInfo,
};
use nixxa_controller::Command;
use nixxa_controller::scrub::Scrubber;
use nixxa_knowledge::Context7;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::app::{App, Effect};
use crate::place::Place;
use crate::ports::{UiEvent, UiLink};
use crate::settings::Settings;
use crate::setup::Setup;
use crate::wiring::{self, Models, Services};
use crate::workplace::{self, Workplace};
use crate::{browser, logging, paths, policy, ui};
use nixxa_accounts::StorageStatus;
use nixxa_accounts::methods::SignInError;
use nixxa_accounts::methods::openrouter::{OpenRouterConfig, OpenRouterSignIn};
use nixxa_contracts::{Credential, Secret};

/// How long quitting waits for the controller to end the session.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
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
            if let Some(services) = session_services(Some(found), app).await {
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
    Session { commands, task, brain, account }
}

/// A new session's scrubber (D-074) and library documentation (D-135), knowing every secret Nixxa holds (D-075), shared with the
/// app to show what a message will have replaced. Without one no session starts: nothing would
/// stand between a key and the provider.
async fn session_services(models: Option<&Models>, app: &mut App) -> Option<Services> {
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
    Some(Services { scrubber, docs })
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

/// Ends a session in the background (the controller emits `SessionEnded`).
fn end_session(session: Session) {
    tokio::spawn(async move {
        let _ = session.commands.send(Command::Shutdown).await;
        let _ = tokio::time::timeout(SHUTDOWN_GRACE, session.task).await;
    });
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
    let mut app = App::new(color);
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
                                let fixed = Fixed { workspace: &workspace, store: &store, link: &link };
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
                                            if let Some(services) = session_services(models.as_deref(), &mut app).await {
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
                        let fixed = Fixed { workspace: &workspace, store: &store, link: &link };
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
                Effect::StartSignIn => {
                    if let Some(old) = sign_in.take() {
                        old.abort();
                    }
                    signed_in_key = None;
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
                Effect::CancelSignIn => {
                    if let Some(task) = sign_in.take() {
                        task.abort();
                        tracing::info!("OpenRouter sign-in cancelled");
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
                                if let Some(services) = session_services(models.as_deref(), &mut app).await {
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
                                end_session(old);
                            }
                            waiting = None;
                            continue_latest = false;
                            app.start_over();
                            app.note(place_note(place, &workspace));
                            if let Some(services) = session_services(models.as_deref(), &mut app).await {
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
    if let Some(session) = session {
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
        UiEvent::SignInStarted(_) | UiEvent::SignedIn(_) => {}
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
        let scrubber = session_services(Some(&found), &mut app).await.expect("a scrubber").scrubber;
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
}
