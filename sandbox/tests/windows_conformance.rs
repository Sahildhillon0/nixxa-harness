//! The contract's conformance suite, and the isolation claims of D-172, against the Windows
//! sandbox. They run only on Windows (the `windows-latest` CI job); nowhere else is there an
//! AppContainer to test.

#![cfg(windows)]

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use nixxa_contracts::{ActionId, Outcome, Sandbox, SandboxAction};
use nixxa_sandbox::JobLimits;
use nixxa_sandbox::windows::{WindowsConfig, WindowsSandbox};

/// A fresh folder under the temp directory, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nixxa-win-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create scratch");
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sandbox(root: &std::path::Path, hidden_env: Vec<String>) -> WindowsSandbox {
    WindowsSandbox::new(WindowsConfig {
        root: root.to_path_buf(),
        hidden_env,
        jobs: JobLimits::default(),
        checkpoints: None,
    })
    .expect("the Windows sandbox starts")
}

async fn exec(sandbox: &WindowsSandbox, command: &str) -> (Option<i32>, String) {
    let action =
        SandboxAction::Exec { command: command.into(), cwd: None, timeout_ms: Some(30_000), background: false };
    match sandbox.execute(ActionId::new("t"), action).await.expect("execute").outcome {
        Outcome::Exec { exit_code, stdout, stderr } => (exit_code, format!("{stdout}{stderr}")),
        other => panic!("expected an exec outcome, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_sandbox_conforms() {
    let scratches = Mutex::new(Vec::new());
    nixxa_contracts::conformance::sandbox::run(|| -> WindowsSandbox {
        let scratch = Scratch::new("conformance");
        let sandbox = sandbox(&scratch.0, Vec::new());
        scratches.lock().unwrap().push(scratch);
        sandbox
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_cannot_read_or_write_outside_the_workspace() {
    let workspace = Scratch::new("inside");
    let outside = Scratch::new("outside");
    let secret = outside.0.join("secret.txt");
    std::fs::write(&secret, "outside-secret").expect("write outside");
    let sandbox = sandbox(&workspace.0, Vec::new());

    let (_, read) = exec(&sandbox, &format!("type \"{}\"", secret.display())).await;
    assert!(!read.contains("outside-secret"), "a command read a file outside the workspace: {read}");
    let planted = outside.0.join("planted.txt");
    exec(&sandbox, &format!("echo x> \"{}\"", planted.display())).await;
    assert!(!planted.exists(), "a command wrote outside the workspace");

    let (code, inside) = exec(&sandbox, "echo inside> made.txt && type made.txt").await;
    assert_eq!((code, inside.trim()), (Some(0), "inside"), "the workspace itself must be writable");
}
