//! The background service end to end (Stage 13, #9, D-151): a real `nixxa --serve` on a scratch
//! data directory and socket, a client that attaches, reads frames, sends a key, detaches and
//! re-attaches, and the engine still running with no client at all.
//!
//! The wire types are the harness's own source, compiled into this test: the binary has no
//! library to import them from, and the test speaks exactly what the service speaks.
#![cfg(unix)]

#[path = "../src/wire.rs"]
#[allow(dead_code)]
mod wire;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use wire::{ClientMessage, ServerMessage, WireFrame, WireInput, WireKeyCode};

/// How long one message may take: generous, since the service starts a whole engine.
const WAIT: Duration = Duration::from_secs(20);

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A service process on its own data directory, killed and cleaned up when the test ends.
struct Service {
    child: Child,
    data: PathBuf,
}

impl Service {
    fn start() -> Self {
        // A short base on macOS: its temporary directory is long, the data directory adds
        // `Library/Application Support`, and a socket's path can't pass 104 bytes there.
        let base = if cfg!(target_os = "macos") { PathBuf::from("/tmp") } else { std::env::temp_dir() };
        let data =
            base.join(format!("nixxa-serve-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
        std::fs::create_dir_all(&data).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_nixxa"))
            .args(["--serve", "--fake"])
            .env("XDG_DATA_HOME", &data)
            .env("HOME", &data)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("GEMINI_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove("MISTRAL_API_KEY")
            .env_remove("GROQ_API_KEY")
            .env_remove("CONTEXT7_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("the nixxa binary runs");
        let service = Self { child, data };
        service.wait_ready();
        service
    }

    fn socket(&self) -> PathBuf {
        // Where Nixxa keeps its data with HOME (and XDG_DATA_HOME) set to `data`.
        let dir = if cfg!(target_os = "macos") {
            self.data.join("Library").join("Application Support")
        } else {
            self.data.clone()
        };
        dir.join("nixxa").join("serve.sock")
    }

    fn wait_ready(&self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if UnixStream::connect(self.socket()).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the service didn't listen at {}", self.socket().display());
    }

    fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits for the service to end by itself, as it does on Shutdown.
    fn wait_exit(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "the service ended with {status}");
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the service didn't stop");
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

/// An attached client: writes the wire to the service, reads its messages on a thread.
struct Client {
    stream: UnixStream,
    incoming: Receiver<ServerMessage>,
}

impl Client {
    fn attach(socket: &Path) -> Self {
        let stream = UnixStream::connect(socket).expect("the service listens");
        let reader = stream.try_clone().unwrap();
        let (tx, incoming) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(message) = serde_json::from_str::<ServerMessage>(&line) else { continue };
                if tx.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self { stream, incoming };
        client.send(&ClientMessage::Hello { protocol: wire::PROTOCOL });
        client.send(&ClientMessage::Input(WireInput::Resize { columns: 100, rows: 30 }));
        client
    }

    /// Attaches once the previous client's connection has been let go of.
    fn attach_when_free(socket: &Path) -> Self {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut client = Self::attach(socket);
            match client.next(WAIT) {
                Some(ServerMessage::Hello { protocol, directory }) => {
                    assert_eq!(protocol, wire::PROTOCOL);
                    assert!(!directory.is_empty(), "the service says where it works");
                    return client;
                }
                Some(ServerMessage::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                other => panic!("couldn't attach: {other:?}"),
            }
        }
    }

    fn send(&mut self, message: &ClientMessage) {
        let mut bytes = serde_json::to_vec(message).unwrap();
        bytes.push(b'\n');
        self.stream.write_all(&bytes).unwrap();
    }

    fn next(&mut self, within: Duration) -> Option<ServerMessage> {
        self.incoming.recv_timeout(within).ok()
    }

    /// The next frame, skipping anything else.
    fn frame(&mut self, within: Duration) -> WireFrame {
        let deadline = Instant::now() + within;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next(left) {
                Some(ServerMessage::Frame(frame)) => return frame,
                Some(_) => {}
                None => panic!("no frame arrived in time"),
            }
        }
    }

    /// Reads frames until one's screen matches, and returns it.
    fn wait_frame(&mut self, within: Duration, matches: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + within;
        loop {
            let frame = self.frame(deadline.saturating_duration_since(Instant::now()));
            let screen = screen(&frame);
            if matches(&screen) {
                return screen;
            }
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // The reader thread holds a clone of the stream: shutting the connection down ends
        // both, and the service sees the client go.
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
    }
}

fn screen(frame: &WireFrame) -> String {
    frame
        .rows
        .iter()
        .map(|row| row.iter().map(|cell| cell.symbol.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn key(code: WireKeyCode) -> ClientMessage {
    ClientMessage::Input(WireInput::Key { code, modifiers: vec![] })
}

/// The engine outlives its client: after a detach it is still running, and a new client
/// re-attaches to the same screen and conversation.
#[test]
fn the_engine_keeps_running_after_the_client_leaves_and_reattaches() {
    let mut service = Service::start();
    let mut client = Client::attach_when_free(&service.socket());
    let first = screen(&client.frame(WAIT));
    assert!(first.contains("Where should the agent work?"), "{first}");

    // Answer the place question: the fake session starts.
    client.send(&key(WireKeyCode::Enter));
    client.wait_frame(WAIT, |screen| screen.contains("demo's in-memory sandbox"));

    // Type into the message input.
    for ch in ['h', 'i'] {
        client.send(&key(WireKeyCode::Char(ch)));
    }
    client.wait_frame(WAIT, |screen| screen.contains("> hi"));

    // Only one client at a time: a second attach is refused.
    let mut second = Client::attach(&service.socket());
    assert_eq!(second.next(WAIT), Some(ServerMessage::Busy));

    // Detach; the engine goes on.
    drop(client);
    std::thread::sleep(Duration::from_millis(300));
    assert!(service.running(), "the engine keeps running with no client attached");

    // Re-attach: the same screen, with what was typed, still there.
    let mut again = Client::attach_when_free(&service.socket());
    let restored = screen(&again.frame(WAIT));
    assert!(restored.contains("> hi"), "{restored}");
    assert!(restored.contains("demo's in-memory sandbox"), "{restored}");

    // Stopping the service ends it, and the process.
    again.send(&ClientMessage::Shutdown);
    drop(again);
    service.wait_exit();
}

/// The service runs with nobody attached at all, and a client that comes later gets the
/// current screen.
#[test]
fn the_engine_runs_with_no_client_attached() {
    let mut service = Service::start();
    let client = Client::attach_when_free(&service.socket());
    drop(client);
    std::thread::sleep(Duration::from_millis(500));
    assert!(service.running(), "the service outlives its only client");

    let mut again = Client::attach_when_free(&service.socket());
    let frame = screen(&again.frame(WAIT));
    assert!(frame.contains("Where should the agent work?"), "{frame}");
    again.send(&ClientMessage::Shutdown);
    drop(again);
    service.wait_exit();
}

/// The socket is the same user's only: a 0700 directory and a 0600 socket.
#[test]
fn the_socket_is_private_to_this_user() {
    use std::os::unix::fs::PermissionsExt;
    let service = Service::start();
    let socket = service.socket();
    let dir = socket.parent().unwrap();
    assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o777, 0o700, "the directory");
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o600, "the socket");
}
