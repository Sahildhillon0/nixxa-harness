//! The background service and its attachable client (Stage 13, #9, D-151).
//!
//! `nixxa --serve` hosts the whole engine (every tab, session and controller) with a virtual
//! screen instead of a terminal, and a Unix socket at `<data dir>/nixxa/serve.sock` (in a 0700
//! directory, the socket 0600: the same user only). A TUI started while it runs (`nixxa`, or
//! `nixxa --attach`) connects to it, draws the screen it is sent and forwards its keys: the
//! engine keeps running when the client leaves, and the next client re-attaches to the same
//! sessions. Only one client is attached at a time (a second is refused).
//!
//! The wire format itself is in [`crate::wire`].

// Until Stage 16 the socket half is Unix only; on other systems the engine's frontend types
// stay for the run loop, and what only the socket path uses is unused.
#![cfg_attr(not(unix), allow(dead_code))]

use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU64;
#[cfg(unix)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

use crossterm::event::Event as TermEvent;
#[cfg(unix)]
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, EventStream,
};
#[cfg(unix)]
use futures::StreamExt;
use ratatui::backend::{Backend, WindowSize};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::{Rect, Size};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
#[cfg(unix)]
use tokio::net::unix::OwnedWriteHalf;
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};

#[cfg(unix)]
use crate::settings::Settings;
use crate::wire::ServerMessage;
#[cfg(unix)]
use crate::wire::WireFrame;
#[cfg(unix)]
use crate::wire::{self, ClientMessage, WireInput};

/// How long a connection gets to say what it wants before it is dropped.
#[cfg(unix)]
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an attach waits for a service it just started to listen.
#[cfg(unix)]
const START_WAIT: Duration = Duration::from_secs(10);
/// How often attaching retries the socket while the service starts.
#[cfg(unix)]
const START_POLL: Duration = Duration::from_millis(50);
/// The virtual screen's size before any client has said its own.
#[cfg(unix)]
const FIRST_SIZE: (u16, u16) = (120, 36);
/// The most a client's terminal size is taken as, each side: far past any real terminal.
const MAX_SIDE: u16 = 1_000;

/// The socket the service listens on: `<data dir>/nixxa/serve.sock`.
#[cfg(unix)]
pub(crate) fn socket_path() -> io::Result<PathBuf> {
    crate::paths::serve_socket().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "the background service needs a data directory (set XDG_DATA_HOME or HOME)",
        )
    })
}

/// Whether a service is listening for this user now.
#[cfg(unix)]
pub(crate) async fn is_running() -> bool {
    match socket_path() {
        Ok(socket) => UnixStream::connect(socket).await.is_ok(),
        Err(_) => false,
    }
}

#[cfg(not(unix))]
pub(crate) async fn is_running() -> bool {
    false
}

/// `nixxa --serve`: hosts the engine and the socket until stopped (`nixxa --stop`, or a
/// SIGINT/SIGTERM). Runs headless: it never takes a terminal.
#[cfg(unix)]
pub(crate) async fn run_service(settings: Settings) -> io::Result<()> {
    let socket = socket_path()?;
    let dir = socket.parent().expect("the socket has a directory");
    std::fs::create_dir_all(dir)?;
    set_mode(dir, 0o700)?;
    // One service per data directory, even when two start at once: an exclusive `flock` on
    // a lock file, held for the service's life. The kernel releases it when the service ends
    // however it ends, so there is no stale lock to take over (and no pid to reuse). The file
    // itself stays: removing it would let a waiting opener lock an unlinked file.
    let Some(_lock) = take_service_lock(dir)? else {
        eprintln!("nixxa: a Nixxa service is already running (or starting) for this data directory");
        return Ok(());
    };
    if UnixStream::connect(&socket).await.is_ok() {
        eprintln!("nixxa: a Nixxa service is already running for this data directory");
        return Ok(());
    }
    // Nothing answered: a socket a dead service left behind.
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    set_mode(&socket, 0o600)?;

    let (events, events_rx) = mpsc::unbounded_channel();
    let (stop, stop_rx) = mpsc::unbounded_channel();
    let (frame, _) = watch::channel(None);
    let state = Arc::new(ServiceState {
        size: Mutex::new(FIRST_SIZE),
        frame,
        client: Mutex::new(None),
        events,
        stop,
        next_client: AtomicU64::new(1),
        directory: std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default(),
    });
    let side =
        Side { screen: ServiceScreen::new(state.clone()), events: events_rx, stop: stop_rx, state: state.clone() };
    let accepting = tokio::spawn(accept_loop(listener, state.clone()));
    let signals = tokio::spawn(watch_signals(state.clone()));
    tracing::info!(socket = %socket.display(), "the Nixxa service is listening");
    let result = crate::tui::run_engine(settings, crate::tui::Frontend::service(side)?).await;
    accepting.abort();
    signals.abort();
    let _ = std::fs::remove_file(&socket);
    result
}

/// The service lock in `dir`, held while the returned file is open; `None` when another
/// process holds it.
#[cfg(unix)]
fn take_service_lock(dir: &Path) -> io::Result<Option<std::fs::File>> {
    let file = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("serve.lock"))?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(file)),
        Err(err) if err == rustix::io::Errno::WOULDBLOCK => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[cfg(not(unix))]
pub(crate) async fn run_service(_settings: crate::settings::Settings) -> io::Result<()> {
    Err(unsupported())
}

/// `nixxa --attach`: joins the running service, starting one with this launch's settings
/// when none is running.
#[cfg(unix)]
pub(crate) async fn attach(settings: &Settings) -> io::Result<()> {
    let socket = socket_path()?;
    let stream = match UnixStream::connect(&socket).await {
        Ok(stream) => stream,
        Err(_) => {
            spawn_service(settings)?;
            connect_waiting(&socket).await?
        }
    };
    run_client(stream, settings.attach).await
}

#[cfg(not(unix))]
pub(crate) async fn attach(_settings: &crate::settings::Settings) -> io::Result<()> {
    Err(unsupported())
}

/// `nixxa --stop`: asks the service to end, and with it the sessions it hosts.
#[cfg(unix)]
pub(crate) async fn stop() -> io::Result<()> {
    let socket = socket_path()?;
    match UnixStream::connect(&socket).await {
        Ok(mut stream) => stream.write_all(&wire::encode(&ClientMessage::Shutdown)).await,
        Err(_) => {
            println!("nixxa: no Nixxa service is running");
            Ok(())
        }
    }
}

#[cfg(not(unix))]
pub(crate) async fn stop() -> io::Result<()> {
    Err(unsupported())
}

#[cfg(not(unix))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "background sessions need Unix sockets, which this build doesn't have yet (Stage 16)",
    )
}

/// Starts the same binary as a service, detached from this terminal: null streams and its own
/// process group, so hanging up the terminal that started it doesn't end it.
#[cfg(unix)]
fn spawn_service(_settings: &Settings) -> io::Result<()> {
    let mut args: Vec<std::ffi::OsString> =
        std::env::args_os().skip(1).filter(|arg| arg != "--attach" && arg != "--serve" && arg != "--stop").collect();
    args.push("--serve".into());
    let mut command = Command::new(std::env::current_exe()?);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).process_group(0);
    command.spawn().map(|_child| ())
}

#[cfg(unix)]
async fn connect_waiting(socket: &Path) -> io::Result<UnixStream> {
    let mut last = None;
    for _ in 0..(START_WAIT.as_millis() / START_POLL.as_millis()) {
        match UnixStream::connect(socket).await {
            Ok(stream) => return Ok(stream),
            Err(err) => last = Some(err),
        }
        tokio::time::sleep(START_POLL).await;
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "the Nixxa service didn't start")))
}

/// The detach key: `ctrl-q`, outside the `ctrl+t` terminal (where every key is the shell's).
pub(crate) fn is_detach_key(key: crossterm::event::KeyEvent) -> bool {
    use crossterm::event::{KeyCode, KeyModifiers};
    key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('q')
}

/// What the engine needs from the service side: its virtual screen and its input.
pub(crate) struct Side {
    pub(crate) screen: ServiceScreen,
    pub(crate) events: mpsc::UnboundedReceiver<TermEvent>,
    pub(crate) stop: mpsc::UnboundedReceiver<()>,
    pub(crate) state: Arc<ServiceState>,
}

/// What the engine and the client connections share.
pub(crate) struct ServiceState {
    /// The size the screen is drawn at: the attached client's terminal.
    size: Mutex<(u16, u16)>,
    /// The latest whole screen, coalesced: a slow client never queues old frames. It is kept
    /// as the backend's buffer, so a client-less service doesn't turn every redraw into wire
    /// cells; the frame is made when it is sent.
    frame: watch::Sender<Option<Screen>>,
    /// The one attached client, if any.
    client: Mutex<Option<Client>>,
    /// Input for the engine.
    events: mpsc::UnboundedSender<TermEvent>,
    /// Ends the engine (and the service) gracefully.
    stop: mpsc::UnboundedSender<()>,
    next_client: AtomicU64,
    /// Where the service works, told to clients so one launched elsewhere doesn't join it
    /// by accident.
    directory: String,
}

/// The screen as the engine last drew it, ready to become a [`WireFrame`] for a client.
#[derive(Clone)]
struct Screen {
    buffer: Buffer,
    cursor: Option<(u16, u16)>,
}

/// An attached client, as the engine can reach it.
struct Client {
    id: u64,
    /// The messages to this client; dropped to end its connection.
    control: mpsc::UnboundedSender<ServerMessage>,
}

impl ServiceState {
    /// The attached client's terminal is this size now. A terminal that doesn't know its
    /// size (0 columns or rows: a pty with no window size) changes nothing.
    pub(crate) fn resize(&self, columns: u16, rows: u16) {
        if columns == 0 || rows == 0 {
            return;
        }
        // Bounded: a client asking for 65535×65535 would want a 4-billion-cell buffer.
        *self.size.lock().unwrap() = (columns.min(MAX_SIDE), rows.min(MAX_SIDE));
    }

    fn size(&self) -> (u16, u16) {
        *self.size.lock().unwrap()
    }

    /// Ends the attached client's connection; the engine goes on without one.
    pub(crate) fn detach(&self) {
        let client = self.client.lock().unwrap().take();
        if let Some(client) = client {
            let _ = client.control.send(ServerMessage::Detached);
        }
        // Nobody is looking: notifications should treat the user as away.
        let _ = self.events.send(TermEvent::FocusLost);
    }

    /// Clears `id` if it is still the attached client; whether it was. Tells the engine the
    /// client is gone when the connection ended without a detach.
    fn clear_client(&self, id: u64) -> bool {
        let mut slot = self.client.lock().unwrap();
        if slot.as_ref().is_some_and(|client| client.id == id) {
            slot.take();
            drop(slot);
            let _ = self.events.send(TermEvent::FocusLost);
            return true;
        }
        false
    }
}

/// The engine's screen in the service: a ratatui backend that keeps the whole screen and
/// publishes it for whichever client is attached, instead of writing a terminal.
pub(crate) struct ServiceScreen {
    state: Arc<ServiceState>,
    buffer: Buffer,
    cursor: (u16, u16),
    cursor_visible: bool,
}

impl ServiceScreen {
    fn new(state: Arc<ServiceState>) -> Self {
        let (width, height) = state.size();
        Self { state, buffer: Buffer::empty(Rect::new(0, 0, width, height)), cursor: (0, 0), cursor_visible: false }
    }
}

impl Backend for ServiceScreen {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let (width, height) = self.state.size();
        if self.buffer.area.width != width || self.buffer.area.height != height {
            self.buffer = Buffer::empty(Rect::new(0, 0, width, height));
        }
        for (x, y, cell) in content {
            if let Some(target) = self.buffer.cell_mut((x, y)) {
                *target = cell.clone();
            }
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = false;
        Ok(())
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.cursor_visible = true;
        Ok(())
    }

    fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
        let (x, y) = self.cursor;
        Ok(ratatui::layout::Position { x, y })
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.cursor = (position.x, position.y);
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        let (width, height) = self.state.size();
        self.buffer = Buffer::empty(Rect::new(0, 0, width, height));
        Ok(())
    }

    fn size(&self) -> io::Result<Size> {
        let (width, height) = self.state.size();
        Ok(Size { width, height })
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize { columns_rows: self.size()?, pixels: Size { width: 0, height: 0 } })
    }

    fn flush(&mut self) -> io::Result<()> {
        let cursor = self.cursor_visible.then_some(self.cursor);
        self.state.frame.send_replace(Some(Screen { buffer: self.buffer.clone(), cursor }));
        Ok(())
    }
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Takes connections for as long as the service runs.
#[cfg(unix)]
async fn accept_loop(listener: UnixListener, state: Arc<ServiceState>) {
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                tokio::spawn(handle_client(stream, state.clone()));
            }
            Err(err) => {
                tracing::warn!(%err, "a client connection failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

/// One client connection: say Hello, then bring its input to the engine and the engine's
/// screen back, until it goes.
#[cfg(unix)]
async fn handle_client(stream: UnixStream, state: Arc<ServiceState>) {
    let (read, mut write) = stream.into_split();
    let mut lines = TokioBufReader::new(read).lines();
    let first = match tokio::time::timeout(HELLO_TIMEOUT, lines.next_line()).await {
        Ok(Ok(Some(line))) => line,
        _ => return,
    };
    match serde_json::from_str::<ClientMessage>(&first) {
        // A stop works whatever else is attached.
        Ok(ClientMessage::Shutdown) => {
            let _ = state.stop.send(());
            return;
        }
        Ok(ClientMessage::Hello { protocol }) if protocol == wire::PROTOCOL => {}
        Ok(ClientMessage::Hello { protocol }) => {
            let _ = write_message(&mut write, &ServerMessage::Incompatible { protocol }).await;
            return;
        }
        _ => return,
    }
    let id = state.next_client.fetch_add(1, Ordering::SeqCst);
    let (control, control_rx) = mpsc::unbounded_channel();
    let refused = {
        let mut slot = state.client.lock().unwrap();
        if slot.is_some() {
            true
        } else {
            *slot = Some(Client { id, control });
            false
        }
    };
    if refused {
        let _ = write_message(&mut write, &ServerMessage::Busy).await;
        return;
    }
    // Hello first; the writer then sends the screen as it is at attach, and the latest after.
    let hello = ServerMessage::Hello { protocol: wire::PROTOCOL, directory: state.directory.clone() };
    if write_message(&mut write, &hello).await.is_err() {
        state.clear_client(id);
        return;
    }
    let frames = state.frame.subscribe();
    let writer = tokio::spawn(write_client(write, control_rx, frames));
    let _ = state.events.send(TermEvent::FocusGained);
    while let Ok(Some(line)) = lines.next_line().await {
        match serde_json::from_str::<ClientMessage>(&line) {
            Ok(ClientMessage::Input(input)) => {
                if let WireInput::Resize { columns, rows } = &input {
                    state.resize(*columns, *rows);
                }
                if let Some(event) = input.to_event() {
                    if state.events.send(event).is_err() {
                        break;
                    }
                }
            }
            Ok(ClientMessage::Shutdown) => {
                let _ = state.stop.send(());
                break;
            }
            _ => {}
        }
    }
    state.clear_client(id);
    writer.abort();
}

/// Sends one client its control messages and the latest screen.
#[cfg(unix)]
async fn write_client(
    mut write: OwnedWriteHalf,
    mut control: mpsc::UnboundedReceiver<ServerMessage>,
    mut frames: watch::Receiver<Option<Screen>>,
) {
    // The frame as it was at attach: the client shows it while the engine redraws.
    let current = frames.borrow_and_update().clone();
    if let Some(screen) = current {
        let frame = WireFrame::of(&screen.buffer, screen.cursor);
        if write_message(&mut write, &ServerMessage::Frame(frame)).await.is_err() {
            return;
        }
    }
    loop {
        tokio::select! {
            message = control.recv() => match message {
                Some(message) => {
                    if write_message(&mut write, &message).await.is_err() {
                        return;
                    }
                }
                None => return,
            },
            changed = frames.changed() => {
                if changed.is_err() {
                    return;
                }
                let screen = frames.borrow_and_update().clone();
                if let Some(screen) = screen {
                    let frame = WireFrame::of(&screen.buffer, screen.cursor);
                    if write_message(&mut write, &ServerMessage::Frame(frame)).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
async fn write_message(write: &mut OwnedWriteHalf, message: &ServerMessage) -> io::Result<()> {
    write.write_all(&wire::encode(message)).await
}

/// Keeps the service alive with no terminal to return to, and ends it cleanly on SIGINT or
/// SIGTERM (a stop request, so the sessions are written back).
#[cfg(unix)]
async fn watch_signals(state: Arc<ServiceState>) {
    use tokio::signal::unix::{SignalKind, signal};
    let Ok(mut terminate) = signal(SignalKind::terminate()) else { return };
    let Ok(mut interrupt) = signal(SignalKind::interrupt()) else { return };
    // A hangup must not end the service: the terminal it was started from is gone.
    let hangup = signal(SignalKind::hangup());
    let mut hangup = match hangup {
        Ok(hangup) => hangup,
        Err(_) => return,
    };
    loop {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
            _ = hangup.recv() => continue,
        }
        let _ = state.stop.send(());
        return;
    }
}

/// The client: draws the service's screen in this terminal and sends it this terminal's input.
///
/// Unless the user asked for it (`--attach`), it refuses a service working in another
/// directory: joining it would show another project's sessions, and a place picked there
/// would be that project's, not this directory's (D-151).
#[cfg(unix)]
async fn run_client(stream: UnixStream, explicit: bool) -> io::Result<()> {
    let (read, write) = stream.into_split();
    let (outgoing, outgoing_rx) = mpsc::unbounded_channel::<ClientMessage>();
    let writer = tokio::spawn(write_inputs(write, outgoing_rx));
    let mut incoming = read_messages(read);
    let mut terminal = ratatui::init();
    let _ = crossterm::execute!(io::stdout(), EnableBracketedPaste, EnableFocusChange);
    let (columns, rows) = match crossterm::terminal::size() {
        Ok((columns, rows)) if columns > 0 && rows > 0 => (columns, rows),
        _ => (80, 24),
    };
    let _ = outgoing.send(ClientMessage::Hello { protocol: wire::PROTOCOL });
    let _ = outgoing.send(ClientMessage::Input(WireInput::Resize { columns, rows }));
    let mut keys = EventStream::new();
    // Said once the terminal is restored, never over the screen.
    let mut note: Option<String> = None;
    let result = loop {
        tokio::select! {
            message = incoming.recv() => match message {
                Some(ServerMessage::Hello { protocol, .. }) if protocol != wire::PROTOCOL => {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the Nixxa service speaks version {protocol}, this Nixxa version {}", wire::PROTOCOL),
                    ));
                }
                Some(ServerMessage::Hello { directory, .. }) => {
                    let here = std::env::current_dir().map(|dir| dir.display().to_string()).unwrap_or_default();
                    if directory != here {
                        if !explicit {
                            // An error, so the launch exits non-zero; printed once the terminal is restored.
                            break Err(io::Error::other(format!(
                                "a Nixxa service is running for {directory}, not for this directory: not joining it (nixxa --attach joins it on purpose)"
                            )));
                        }
                        note = Some(format!("joining the Nixxa service for {directory}"));
                    }
                }
                Some(ServerMessage::Incompatible { protocol }) => {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("the Nixxa service speaks version {protocol}, this Nixxa version {}; stop it with `nixxa --stop`", wire::PROTOCOL),
                    ));
                }
                Some(ServerMessage::Busy) => {
                    break Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "another Nixxa client is attached to the service; detach it first",
                    ));
                }
                Some(ServerMessage::Detached) | None => break Ok(()),
                Some(ServerMessage::Frame(frame)) => {
                    if let Err(err) = draw_frame(&mut terminal, &frame) {
                        break Err(err);
                    }
                }

            },
            event = keys.next() => match event {
                Some(Ok(event)) => {
                    if let Some(input) = WireInput::of(event) {
                        let _ = outgoing.send(ClientMessage::Input(input));
                    }
                }
                Some(Err(err)) => break Err(err),
                None => break Ok(()),
            },
        }
    };
    let _ = crossterm::execute!(io::stdout(), DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();
    writer.abort();
    if let Some(note) = note {
        eprintln!("nixxa: {note}");
    }
    result
}

/// Draws one whole frame in the real terminal (ratatui diffs it against the last).
#[cfg(unix)]
fn draw_frame(
    terminal: &mut ratatui::Terminal<ratatui::backend::CrosstermBackend<io::Stdout>>,
    frame: &WireFrame,
) -> io::Result<()> {
    terminal.draw(|screen| frame.draw_into(screen.buffer_mut()))?;
    match frame.cursor {
        Some((x, y)) => {
            terminal.set_cursor_position((x, y))?;
            terminal.show_cursor()?;
        }
        None => terminal.hide_cursor()?,
    }
    Ok(())
}

/// Sends the client's messages to the service, in order.
#[cfg(unix)]
async fn write_inputs(mut write: OwnedWriteHalf, mut outgoing: mpsc::UnboundedReceiver<ClientMessage>) {
    while let Some(message) = outgoing.recv().await {
        if write.write_all(&wire::encode(&message)).await.is_err() {
            return;
        }
    }
    let _ = write.shutdown().await;
}

/// Reads the service's messages, in order.
#[cfg(unix)]
fn read_messages(read: tokio::net::unix::OwnedReadHalf) -> mpsc::UnboundedReceiver<ServerMessage> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut lines = TokioBufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(message) = serde_json::from_str::<ServerMessage>(&line) {
                if tx.send(message).is_err() {
                    return;
                }
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use ratatui::style::Color;

    use super::*;
    #[cfg(not(unix))]
    use crate::wire::WireFrame;

    fn state() -> (Arc<ServiceState>, mpsc::UnboundedReceiver<TermEvent>, mpsc::UnboundedReceiver<()>) {
        let (events, events_rx) = mpsc::unbounded_channel();
        let (stop, stop_rx) = mpsc::unbounded_channel();
        let (frame, _) = watch::channel(None);
        let state = Arc::new(ServiceState {
            size: Mutex::new((10, 3)),
            frame,
            client: Mutex::new(None),
            events,
            stop,
            next_client: AtomicU64::new(1),
            directory: "/somewhere".into(),
        });
        (state, events_rx, stop_rx)
    }

    /// The virtual screen publishes the whole buffer on flush, cursor and all, and follows
    /// the attached client's size.
    #[cfg(unix)]
    #[test]
    fn one_service_holds_the_lock_until_it_ends() {
        let dir = std::env::temp_dir().join(format!("nixxa-serve-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let first = take_service_lock(&dir).unwrap().expect("the first start takes it");
        assert!(take_service_lock(&dir).unwrap().is_none(), "a second start at once is refused");
        drop(first);
        // Briefly retried: a process another test is starting holds a copy of every descriptor
        // between its fork and exec (close-on-exec closes it only then).
        let free = (0..100).any(|_| {
            let taken = take_service_lock(&dir).unwrap().is_some();
            if !taken {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            taken
        });
        assert!(free, "free again once the first has ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_service_screen_publishes_whole_frames() {
        let (state, _, _) = state();
        let mut frame_rx = state.frame.subscribe();
        let mut screen = ServiceScreen::new(state.clone());
        assert_eq!(screen.size().unwrap(), Size { width: 10, height: 3 });
        let mut cell = Cell::default();
        cell.set_symbol("$").set_fg(Color::Red);
        screen.draw([(1u16, 1u16, &cell)].into_iter()).unwrap();
        screen.set_cursor_position((4u16, 2u16)).unwrap();
        screen.show_cursor().unwrap();
        screen.flush().unwrap();
        let shown = frame_rx.borrow_and_update().clone().expect("a screen");
        let frame = WireFrame::of(&shown.buffer, shown.cursor);
        assert_eq!((frame.width, frame.height, frame.cursor), (10, 3, Some((4, 2))));
        assert_eq!(frame.rows[1][1].symbol, "$");
        assert_eq!(frame.rows[1][1].fg, crate::wire::WireColor::Red);

        // Resizing empties the screen at the new size; a hidden cursor is not sent.
        state.resize(4, 2);
        screen.hide_cursor().unwrap();
        screen.clear().unwrap();
        screen.flush().unwrap();
        let shown = frame_rx.borrow_and_update().clone().expect("a screen");
        let frame = WireFrame::of(&shown.buffer, shown.cursor);
        assert_eq!((frame.width, frame.height, frame.cursor), (4, 2, None));
        assert_eq!(frame.rows[1][1].symbol, " ");
    }

    /// One client at a time: a second is refused, detaching frees the place and tells the
    /// engine the user is away.
    #[test]
    fn one_client_at_a_time_and_detach_frees_it() {
        let (state, mut events, _) = state();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        *state.client.lock().unwrap() = Some(Client { id: 1, control });
        assert!(!state.clear_client(2), "another client's end changes nothing");
        assert!(state.client.lock().unwrap().is_some());

        state.detach();
        assert_eq!(control_rx.try_recv(), Ok(ServerMessage::Detached));
        assert!(control_rx.try_recv().is_err(), "the connection is closed after");
        assert!(state.client.lock().unwrap().is_none());
        assert!(matches!(events.try_recv(), Ok(TermEvent::FocusLost)));
        assert!(!state.clear_client(1), "already detached: no second FocusLost");

        // A client that goes without detaching is cleared, and the engine told.
        let (control, _) = mpsc::unbounded_channel();
        *state.client.lock().unwrap() = Some(Client { id: 3, control });
        assert!(state.clear_client(3));
        assert!(matches!(events.try_recv(), Ok(TermEvent::FocusLost)));
    }

    #[test]
    fn the_detach_key_is_ctrl_q() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        assert!(is_detach_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL)));
        assert!(!is_detach_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)));
        assert!(!is_detach_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL)));
    }
}
