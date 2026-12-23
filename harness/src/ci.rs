//! One unattended turn. No TUI, personal knowledge, setup, history or host sandbox.

mod output;
mod policy;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use nixxa_contracts::{
    ApprovalMode, Content, Event, EventSink, Message, ProjectPolicy, Role, Secret, Store, WorkspaceInfo,
};
use nixxa_controller::scrub::Scrubber;
use nixxa_controller::{Command, Controller, ControllerConfig};
use nixxa_db::memory::MemoryStore;
use tokio::sync::mpsc;

use crate::place::Place;
use crate::providers::{Hosted, HostedFactory};
use crate::settings::Settings;
use crate::wiring;
use crate::workplace::{self, Workplace};

pub(crate) use policy::parse;

#[derive(Debug)]
pub(crate) struct Run {
    pub(crate) fake: bool,
    pub(crate) provider: Option<String>,
    task: Secret,
    events: Option<PathBuf>,
    output: PathBuf,
    edits: bool,
    budgets: String,
}

struct Task {
    text: String,
    workspace: WorkspaceInfo,
    policy: ProjectPolicy,
}

pub(crate) async fn run(args: &Run, settings: &Settings) -> ExitCode {
    let task = match args.prepare() {
        Ok(prepared) => prepared,
        Err(why) => {
            eprintln!("nixxa run: {why}");
            return ExitCode::from(2);
        }
    };
    match args.session(settings, task, &Hosted::real).await {
        Ok(status) => status,
        Err(why) => {
            eprintln!("nixxa run: {why}");
            ExitCode::FAILURE
        }
    }
}

/// The channel keeps filesystem I/O out of EventSink. Text and reasoning deltas aren't complete
/// enough to scrub; the controller sends the complete, stored message too.
struct Events(mpsc::UnboundedSender<Event>);

impl EventSink for Events {
    fn emit(&self, event: Event) {
        if !matches!(event, Event::TextDelta { .. } | Event::ReasoningDelta { .. }) && self.0.send(event).is_err() {
            tracing::error!("CI event receiver closed");
        }
    }
}

impl Run {
    fn prepare(&self) -> Result<Task, String> {
        let root = std::env::current_dir().map_err(|e| e.to_string())?;
        let policy = self.policy(&root)?;
        let path = Path::new(self.task.expose());
        let task = match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => std::fs::read_to_string(path).map_err(|_| "can't read task as UTF-8")?,
            Ok(_) => return Err("--task must be text or a regular file, not a link or directory".into()),
            Err(e)
                if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory)
                    || self.task.expose().len() > 255 =>
            {
                self.task.expose().to_owned()
            }
            Err(_) => return Err("can't inspect --task file".into()),
        };
        if task.trim().is_empty() {
            return Err("empty --task".into());
        }
        Ok(Task { text: task, workspace: wiring::workspace(&root), policy })
    }

    async fn session(&self, settings: &Settings, task: Task, hosted: &HostedFactory) -> Result<ExitCode, String> {
        let Task { text, workspace, policy } = task;
        let scrubber = Arc::new(Scrubber::new().map_err(|e| e.to_string())?);
        let (brain, account) = wiring::Models::for_ci(settings, &scrubber, hosted).await?;
        let place = if self.fake {
            Workplace::fake()
        } else {
            if let Some((_, why)) =
                workplace::blocked(&workspace.root, false).into_iter().find(|(place, _)| *place == Place::SandboxHere)
            {
                return Err(why);
            }
            Workplace::new(Place::SandboxHere, &workspace)?
        };
        let rules = policy.protect.iter().map(|rule| rule.pattern.clone()).collect();
        let protection = place.sandbox.protect(rules).await.map_err(|e| e.to_string())?;
        if !protection.gaps.is_empty() {
            return Err("sandbox cannot fully protect CI policy paths".into());
        }
        tokio::time::timeout(std::time::Duration::from_secs(30), place.sandbox.health())
            .await
            .map_err(|_| "sandbox startup timed out")?
            .map_err(|e| e.to_string())?;
        let mut out = output::Files::open(self, scrubber.clone()).map_err(|e| format!("opening CI outputs: {e}"))?;
        let instructions = format!("{}\nCI: use file tools only. Shell commands are denied.", place.instructions());
        let mut config = ControllerConfig::new(workspace, account, instructions, scrubber);
        config.policy = policy;
        let store = Arc::new(MemoryStore::default());
        let (events, mut rx) = mpsc::unbounded_channel();
        let mut controller = Controller::new(
            brain,
            place.sandbox,
            store.clone(),
            Arc::new(nixxa_knowledge::Sources::new(Vec::new())),
            Arc::new(policy::Approvals { edits: self.edits }),
            Arc::new(Events(events)),
            config,
        );
        let session = controller.start_session().await.map_err(|e| e.to_string())?;
        let (commands, incoming) = mpsc::channel(2);
        if self.edits {
            commands.send(Command::Mode(ApprovalMode::Auto)).await.map_err(|_| "cannot set CI mode")?;
        }
        commands.send(Command::UserMessage(text.into())).await.map_err(|_| "cannot start CI turn")?;
        let drive = async {
            controller.run(incoming).await;
            drop(controller);
        };
        let collect = async {
            let mut status = ExitCode::SUCCESS;
            let mut write_error = None;
            while let Some(event) = rx.recv().await {
                match &event {
                    Event::Error { .. } => status = ExitCode::FAILURE,
                    Event::Message {
                        message: Message { role: Role::System, content: Content::Text { text }, .. },
                        ..
                    } if text.starts_with("stopped: ") => status = ExitCode::from(3),
                    Event::TurnDone { .. } => {
                        commands.send(Command::Shutdown).await.map_err(|_| "cannot end CI session")?;
                    }
                    _ => {}
                }
                if write_error.is_none() {
                    write_error = out.event(&event).err();
                }
            }
            let record = store.load_session(&session.id).await.map_err(|e| e.to_string())?;
            out.finish(&record, status)?;
            match write_error {
                Some(err) => Err(format!("writing CI events: {err}")),
                None => Ok(status),
            }
        };
        let ((), result) = tokio::join!(drive, collect);
        result
    }
}
