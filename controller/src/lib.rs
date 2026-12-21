//! `nixxa-controller` — runs the agent loop: asks the brain, gates every action through policy,
//! routes it to the sandbox or knowledge, records to the db and emits events.
//!
//! Stage 2: the loop from ARCHITECTURE.md §4 with routing; the policy asks the human before
//! every action. Budgets beyond the per-turn step cap, retries and write-back come later.
//!
//! Stage 6 (D-068): the loop also hears the sandbox. The end of a background job the agent
//! started is noted for the agent once, at its next think step; if the agent is idle and was
//! waiting on the job, the controller starts a turn for it (a wake-up), a few at most in a row.
//!
//! Stage 7 (D-072): before every action that can change files (a patch, a write, a command) and
//! at the start of every turn, the controller asks the sandbox for a checkpoint, and records it
//! with the action. [`Command::Undo`] puts the workspace back as it was at one of them, between
//! turns only, and tells the agent which files went back.
//!
//! Stage 7 (D-074 to D-077): everything entering the agent's context passes the
//! [`scrub::Scrubber`] first, and is stored in its scrubbed form: the user's message, every
//! observation (file reads, command and job output, network URLs, knowledge results), Nixxa's
//! notes, the primer, and a resumed session's history. Each secret found is an
//! [`Event::SecretRedacted`]. Reading a file that usually holds secrets asks even in Auto.

#![warn(missing_docs)]

mod budget;
mod checks;
mod diagnostics;
mod jobs;
mod network;
mod plan;
mod policy;
mod project;
mod repomap;
pub mod scrub;
mod sensitive;

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use tokio::sync::{mpsc, watch};

use nixxa_contracts::{
    AccountRef, Action, ActionId, ActionRecord, ActionRequest, ApprovalMode, ApprovalPort, ApprovedBy, Asking, Brain,
    BrainEvent, CheckpointId, ChecksOutcome, Content, Context, Event, EventSink, Intent, JobId, Knowledge,
    KnowledgeAction, Limits, Message, NewSession, Observation, Outcome, Plan, PlanOutcome, PlanVerdict, Primer,
    ProjectPolicy, RedactionSource, Role, Sandbox, SandboxAction, SandboxError, SandboxEvent, SessionId, SessionInfo,
    SourceId, Store, StoreError, Timestamp, TurnId, Usage, UsageRecord, Verdict, Workers, WorkspaceDiff, WorkspaceInfo,
};

pub use checks::CheckBudget;
use scrub::Scrubber;

/// Why LOCKED refused an action (Stage 14).
const LOCKED: &str = "LOCKED mode: only talking and reading are allowed; press m to change mode";
/// The default cap on turns the controller starts in a row without a user message.
pub const DEFAULT_MAX_WAKES: u32 = 3;
/// How long the controller waits, once a job it should wake the agent for has ended, for others
/// ending close behind it: they all go into one turn.
pub const DEFAULT_WAKE_DELAY: Duration = Duration::from_secs(1);
/// How long the controller waits for the language server to report on a file the agent edited
/// before it goes on without (#8).
pub const DEFAULT_DIAGNOSTICS_WAIT: Duration = Duration::from_secs(10);
/// The most workers one step runs at once (D-200); the rest wait in order.
const WORKERS_AT_ONCE: usize = 4;
/// A worker's turn is capped at this many steps when the lead's turn has no cap.
const WORKER_STEPS: u32 = 40;
/// What a spawn is told when this Nixxa has no [`Workers`]: nowhere to put a worker.
const NO_WORKERS: &str = "this Nixxa has no subagent runner wired: there is no place to give a worker";

/// What opens a turn the controller starts itself (D-068). The job notes follow it.
const WAKE: &str = "This turn started without a message from the user: background jobs you started have ended \
     (below). The user may be away. Carry on with what you were doing, or say what you found.";

/// What the agent is told when a turn is interrupted.
const INTERRUPTED: &str = "interrupted by the user";
/// What an action that never ran is told when the turn stopped before it.
const NOT_RUN: &str = "not run: the turn stopped before this action";

/// The result of an action proposed in the same step as a plan (D-084).
const BESIDE_A_PLAN: &str = "not run: it was proposed in the same step as a plan. Read first, then propose the \
     plan in a step of its own; put changes in the plan";

/// Told when a plan comes outside plan mode, or a second one in a step.
const PLAN_IGNORED: &str = "A plan was ignored: plans are proposed only in plan mode, one per step.";

/// Told when a message can't be checked for secrets: it isn't kept rather than kept unchecked.
const UNCHECKED: &str = "a message was not kept: Nixxa could not check it for secrets";
/// What an action left without a result in a stored session (Nixxa quit or crashed while it
/// was waiting for approval or running) is told on resume (D-057).
const QUIT_MID_ACTION: &str =
    "not finished: Nixxa quit before this action finished, so it may not have run, or may have run only in part";
/// What the agent (and the user) are told when a stored session is resumed (D-057). The place
/// the agent works isn't stored: it is chosen again at every launch.
const RESUMED: &str = "This session was resumed. The workspace may have changed since it was recorded (files \
     edited, another place to work in, or a fresh copy), so check it again before relying on what the history says \
     about it.";

/// A message from the human.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserMessage {
    /// What they wrote.
    pub text: String,
    /// Placeholders of secrets in it that the user chose, one by one, to send as they are
    /// (D-077). The agent gets those values; the session's record keeps the placeholders.
    pub send_anyway: Vec<String>,
    /// Whether it holds lines the user shared from the terminal (the redaction warnings say so).
    pub from_terminal: bool,
}

impl From<&str> for UserMessage {
    fn from(text: &str) -> Self {
        Self { text: text.to_string(), ..Self::default() }
    }
}

impl From<String> for UserMessage {
    fn from(text: String) -> Self {
        Self { text, ..Self::default() }
    }
}

/// A command the harness sends to the controller's loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// The human submitted a message. Runs a turn now, or after the in-flight turn ends.
    UserMessage(UserMessage),
    /// Cancel the in-flight turn (brain stream, approval prompt, action). No-op when idle.
    Interrupt,
    /// Cancel the in-flight turn and end the session.
    Shutdown,
    /// Record a notice from Nixxa in the session, as a system message the agent sees (e.g. the
    /// user changed the network policy). Kept until the in-flight turn ends, so it never lands
    /// between an action and its result.
    Note(String),
    /// The user's undo: put the workspace back as it was at checkpoint `to`. Runs between turns
    /// only (kept until the in-flight turn ends). `seen` is the newest checkpoint the user had
    /// heard of when they chose: if one was taken since, the agent changed things the user
    /// hasn't looked at, so nothing is restored and an error says so. The agent's running
    /// background jobs are stopped first, a checkpoint is taken (so the undo can be undone), and
    /// the agent is told which files went back.
    Undo {
        /// The checkpoint to go back to.
        to: CheckpointId,
        /// The newest checkpoint the user had seen.
        seen: Option<CheckpointId>,
    },
    /// The user accepted a new project policy (#5, D-079): it replaces the one in force, and
    /// the agent is told what changed. Between turns only, like [`Command::Note`].
    Policy(Box<ProjectPolicy>),
    /// The approval mode changed (shift-tab). Takes effect at once, from the running turn's next
    /// step: Plan offers the agent only reading and a plan (D-083).
    Mode(ApprovalMode),
    /// The project's checks the user confirmed (D-085), as command lines: they run after a turn
    /// that changed files. Empty: none run. Only confirmed checks are ever sent.
    Checks(Vec<String>),
    /// Think with another account, maybe of another provider, from the next turn on (D-104).
    /// Between turns only, like [`Command::Note`]; the agent is told the model changed.
    Switch(Switch),
    /// The user asked a source to build or refresh its index of the workspace (`/index`). Between
    /// turns only, like [`Command::Note`]: the source says what it did, every source's status is
    /// reported again, and the agent is told, because its tools may have changed. Never the
    /// agent's call: whether to index is the user's decision.
    Index(SourceId),
}

/// Whether the user's confirmation still covers these checks, as the project's files say now
/// (D-085). Given by the harness, which keeps the confirmations.
#[derive(Clone)]
pub struct StillConfirmed(pub Arc<ConfirmationCheck>);

/// The check behind [`StillConfirmed`]: given the commands about to run, whether they are
/// still confirmed.
pub type ConfirmationCheck = dyn Fn(&[String]) -> bool + Send + Sync;

impl std::fmt::Debug for StillConfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StillConfirmed")
    }
}

/// The account and brain a session switches to ([`Command::Switch`]).
#[derive(Clone)]
pub struct Switch {
    /// The account that pays from now on.
    pub account: AccountRef,
    /// Its brain.
    pub brain: Arc<dyn Brain>,
}

impl std::fmt::Debug for Switch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Switch").field("account", &self.account).field("brain", &self.brain.describe()).finish()
    }
}

/// The same account and the very same brain.
impl PartialEq for Switch {
    fn eq(&self, other: &Self) -> bool {
        self.account == other.account && Arc::ptr_eq(&self.brain, &other.brain)
    }
}

impl Eq for Switch {}

/// Tunables for the agent loop.
#[derive(Debug, Clone)]
pub struct ControllerConfig {
    /// The project being worked on.
    pub workspace: WorkspaceInfo,
    /// The account the session runs with.
    pub account: AccountRef,
    /// The system instructions.
    pub instructions: String,
    /// A hard cap on brain steps per turn, for the embedder (none by default: Stage 14's
    /// budgets come from the policy, and there is no built-in cap).
    pub max_steps: Option<u32>,
    /// Source of timestamps for messages and records.
    pub clock: fn() -> Timestamp,
    /// The most turns the controller starts in a row, for ended jobs, without a user message.
    pub max_wakes: u32,
    /// How long it waits for other jobs ending close behind one before it starts that turn.
    pub wake_delay: Duration,
    /// The session's secret scrubber (D-074). The harness keeps the same one to show the user,
    /// before they send, what their message will have replaced.
    pub scrubber: Arc<Scrubber>,
    /// The project policy in force (#5): the user's and the project's rules, layered by the
    /// harness. Enforced at the gate; its prose goes into the instructions, scrubbed.
    pub policy: ProjectPolicy,
    /// The project's checks the user confirmed (D-085); none until they do.
    pub checks: Vec<String>,
    /// Asked right before the checks run: whether the user's confirmation still covers them.
    /// The commands can stay the same while what they run changes (the agent rewrote the
    /// `package.json` script behind `npm test` in the turn that just ended), and the harness
    /// only finds that out after the turn, too late. `None`: no such check (tests, `--fake`).
    pub checks_still_confirmed: Option<StillConfirmed>,
    /// How much a loop of checks and fix turns may take (D-086).
    pub check_budget: CheckBudget,
    /// How long to wait for the language server's diagnostics of an edited file: past it, Nixxa
    /// says so and goes on (#8).
    pub diagnostics_wait: Duration,
    /// Sources that keep Nixxa's own data, the agent memory layers (D-166): a mutating tool of
    /// theirs doesn't ask in Ask mode (D-132, not D-145: nothing outside Nixxa changes), and the
    /// call's arguments are scrubbed before the source sees them, so a secret is never written.
    /// LOCKED, Plan mode and the project policy apply to them as to any source.
    pub own_sources: Vec<SourceId>,
    /// Where subagents work (D-199, D-201), when this embedder has places to give them: the
    /// harness does. None: the `spawn_agent` tool is not offered, and a call is refused.
    pub workers: Option<Arc<dyn Workers>>,
}

impl ControllerConfig {
    /// A config with the system clock. There is no default step cap: only a configured
    /// budget limits a turn (Stage 14).
    pub fn new(
        workspace: WorkspaceInfo,
        account: AccountRef,
        instructions: impl Into<String>,
        scrubber: Arc<Scrubber>,
    ) -> Self {
        Self {
            workspace,
            account,
            instructions: instructions.into(),
            max_steps: None,
            clock: system_clock,
            max_wakes: DEFAULT_MAX_WAKES,
            wake_delay: DEFAULT_WAKE_DELAY,
            scrubber,
            policy: ProjectPolicy::default(),
            checks: Vec::new(),
            check_budget: CheckBudget::default(),
            checks_still_confirmed: None,
            diagnostics_wait: DEFAULT_DIAGNOSTICS_WAIT,
            own_sources: Vec::new(),
            workers: None,
        }
    }
}

/// Wall-clock time in milliseconds since the Unix epoch.
fn system_clock() -> Timestamp {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or_default();
    Timestamp(u64::try_from(millis).unwrap_or(u64::MAX))
}

/// Errors the controller can run into while starting a session.
#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    /// The store refused.
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

/// The live state of the started session.
struct Session {
    id: SessionId,
    primer: Primer,
    /// The conversation the brain sees, across turns.
    conversation: Vec<Message>,
}

/// What opens a turn.
enum Opening {
    /// The user's message.
    User(UserMessage),
    /// Jobs the agent was waiting on ended; these woke it.
    Wake(Vec<JobId>),
    /// The project's checks failed after the last turn: the note for the agent (D-086).
    Fix(String),
}

/// What the idle loop hands back.
enum Next {
    Command(Command),
    Wake,
}

/// Whether the loop keeps going after an intent or a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Finish,
    /// The turn was interrupted at a cancellation point.
    Cancelled,
}

/// Awaits `future` unless the turn is cancelled first (`None`).
///
/// Only the brain stream, the approval prompt and the action itself are wrapped in this; store
/// writes and conversation updates always run to completion, so a cancelled turn never leaves
/// the history or the db half-written.
async fn cancellable<F: Future>(cancel: &watch::Receiver<bool>, future: F) -> Option<F::Output> {
    let mut cancel = cancel.clone();
    let cancelled = async move {
        if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
            // No sender: nothing can cancel this turn.
            std::future::pending::<()>().await;
        }
    };
    tokio::select! {
        biased;
        () = cancelled => None,
        output = future => Some(output),
    }
}

/// Runs the agent loop: policy gate, routing, recording, events.
pub struct Controller {
    brain: Arc<dyn Brain>,
    sandbox: Arc<dyn Sandbox>,
    store: Arc<dyn Store>,
    knowledge: Arc<dyn Knowledge>,
    approvals: Arc<dyn ApprovalPort>,
    events: Arc<dyn EventSink>,
    config: ControllerConfig,
    session: Option<Session>,
    next_turn: u64,
    /// Set to `true` by [`Controller::run`] to cancel the in-flight turn.
    cancel: watch::Receiver<bool>,
    /// The agent's background jobs (D-068).
    jobs: jobs::Shared,
    /// Notices for the agent at its next think step (an action that can't be undone).
    notes: Vec<String>,
    /// The newest checkpoint taken (D-072).
    newest: Option<CheckpointId>,
    /// The policy's section of the instructions, its prose scrubbed (#5).
    project_rules: String,
    /// The approval mode, shared with [`Controller::run`] so a change reaches a running turn.
    mode: Arc<std::sync::Mutex<ApprovalMode>>,
    /// Whether a plan was approved and ran in this turn: anything after it asks (D-084).
    plan_ran: bool,
    /// Whether an action that changes files ran in this turn: what decides the checks when the
    /// sandbox keeps no checkpoints (D-086).
    files_changed: bool,
    /// The checkpoint at the start of this turn: its diff to now decides the checks.
    turn_start: Option<CheckpointId>,
    /// The loop of checks and fix turns so far (D-086).
    spend: checks::Spend,
    /// Whether this turn is a fix turn.
    fixing: bool,
    /// The failing checks the last fix turn was for.
    failing: Vec<String>,
    /// Plans proposed so far in the session: each plan's steps get ids of their own.
    plans: u64,
    /// What the language server said about the files the agent edited (#8).
    watch: diagnostics::Watch,
    /// The files a patch or a write changed in this turn.
    edited: Vec<String>,
    /// Whether the agent's repo map is current.
    map: repomap::Freshness,
    /// What this session has spent, for the budgets (Stage 14).
    spent: budget::Spent,
    /// The limits of its requests: a worker gets more room for an answer than a provider's
    /// small default, since it writes its whole report in one turn (D-203).
    limits: Limits,
}

impl Controller {
    /// Wires the controller to the modules it orchestrates.
    pub fn new(
        brain: Arc<dyn Brain>,
        sandbox: Arc<dyn Sandbox>,
        store: Arc<dyn Store>,
        knowledge: Arc<dyn Knowledge>,
        approvals: Arc<dyn ApprovalPort>,
        events: Arc<dyn EventSink>,
        config: ControllerConfig,
    ) -> Self {
        Self {
            brain,
            sandbox,
            store,
            knowledge,
            approvals,
            events,
            config,
            session: None,
            next_turn: 0,
            cancel: watch::channel(false).1,
            jobs: jobs::Shared::default(),
            notes: Vec::new(),
            newest: None,
            project_rules: String::new(),
            mode: Arc::new(std::sync::Mutex::new(ApprovalMode::Ask)),
            plan_ran: false,
            files_changed: false,
            turn_start: None,
            spend: checks::Spend::default(),
            fixing: false,
            failing: Vec::new(),
            plans: 0,
            watch: diagnostics::Watch::default(),
            edited: Vec::new(),
            map: repomap::Freshness::default(),
            spent: budget::Spent::default(),
            limits: Limits::default(),
        }
    }

    /// Creates a session, gathers the primer and emits the session start events.
    ///
    /// A failing primer is reported as an [`Event::Error`] and the session starts unprimed.
    pub async fn start_session(&mut self) -> Result<SessionInfo, ControllerError> {
        let info = self
            .store
            .create_session(NewSession {
                workspace: self.config.workspace.clone(),
                account: self.config.account.clone(),
                started_at: self.now(),
            })
            .await?;
        let primer = self.begin(&info.id).await;
        self.session = Some(Session { id: info.id.clone(), primer, conversation: Vec::new() });
        self.spent = budget::Spent::start();
        self.report_budget(self.policy_steps()).await;
        Ok(info)
    }

    /// Continues a stored session: new messages are appended to it (D-057).
    ///
    /// * The UI is told the history again: [`Event::Message`] for every shown message,
    ///   [`Event::ActionProposed`] and [`Event::ActionFinished`] for every past action, with the
    ///   turn ids the session had. No turn starts.
    /// * The brain gets the stored conversation back, minus `Done` summaries (D-029).
    /// * A proposal stored without a result (Nixxa quit mid-approval or mid-action) is closed
    ///   with [`QUIT_MID_ACTION`] first, because providers reject a tool call with no result.
    /// * A system message ([`RESUMED`]) tells the agent the workspace may have changed and, when
    ///   the session was recorded with another account, that it continues with this one.
    pub async fn resume_session(&mut self, id: &SessionId) -> Result<SessionInfo, ControllerError> {
        let record = self.store.load_session(id).await?;
        let primer = self.begin(&record.info.id).await;
        let mut turns = 0u64;
        let mut turn = TurnId::new("turn-0");
        let mut unanswered: Vec<ActionRequest> = Vec::new();
        let mut conversation = Vec::with_capacity(record.messages.len());
        // Background jobs it started, with their commands, and the job notes it was given, in order.
        let mut history: Vec<jobs::Seen> = Vec::new();
        let mut commands: Vec<(ActionId, String)> = Vec::new();
        // Stored sessions from before Stage 7 were never scrubbed, and a session's own record
        // was scrubbed with another session's key: all of it is scrubbed again on the way back
        // to the agent (D-074). Each secret is told once.
        let mut found: Vec<scrub::Found> = Vec::new();
        for message in record.messages {
            let Some(message) = self.scrub_resumed(message, &mut found) else { continue };
            match &message.content {
                Content::Action { request } => {
                    if let Action::Sandbox { action: SandboxAction::Exec { command, background: true, .. } } =
                        &request.action
                    {
                        commands.push((request.id.clone(), command.clone()));
                    }
                }
                Content::Observation { observation } => {
                    if let Outcome::Started { job } = &observation.outcome {
                        let command = commands.iter().find(|(id, _)| *id == observation.action_id);
                        let command = command.map(|(_, c)| c.clone()).unwrap_or_default();
                        history.push(jobs::Seen::Started(job.clone(), command));
                    }
                }
                Content::Text { text } if message.role == Role::System && text.contains(jobs::NOTE) => {
                    history.push(jobs::Seen::Note(text.clone()));
                }
                _ => {}
            }
            match &message.content {
                // Stored for the record, never shown or replayed (D-029).
                Content::Summary { .. } => continue,
                Content::Text { .. } => {
                    if message.role == Role::User {
                        turn = TurnId::new(format!("turn-{turns}"));
                        turns += 1;
                    }
                    self.emit(Event::Message { turn: turn.clone(), message: message.clone() });
                }
                Content::Plan { .. } => {
                    self.emit(Event::Message { turn: turn.clone(), message: message.clone() });
                }
                Content::Action { request } => {
                    unanswered.push(request.clone());
                    self.emit(Event::ActionProposed { turn: turn.clone(), request: request.clone() });
                }
                Content::Observation { observation } => {
                    unanswered.retain(|request| request.id != observation.action_id);
                    self.emit(Event::ActionFinished { turn: turn.clone(), observation: observation.clone() });
                }
                Content::Reasoning { .. } => {}
            }
            conversation.push(message);
        }
        self.warn(None, &found, &RedactionSource::ResumedHistory, &[]);
        self.next_turn = turns;
        self.session = Some(Session { id: record.info.id.clone(), primer, conversation });
        // Tokens and cost go on from what the session had spent (resuming never resets them);
        // the time counts from the resume.
        let used = match self.store.usage_of_session(&record.info.id).await {
            Ok(rows) => Some(rows),
            Err(err) => {
                self.emit(Event::Error {
                    turn: None,
                    message: format!("could not read what this session had spent: {err}"),
                });
                None
            }
        };
        self.spent = budget::Spent::resume(used.as_deref());
        for request in unanswered {
            let observation = Observation::failed(request.id.clone(), QUIT_MID_ACTION);
            self.finish_action(&turn, request, Verdict::Deny(QUIT_MID_ACTION.into()), None, observation, None).await;
        }
        let mut notice = RESUMED.to_string();
        if record.info.account != self.config.account {
            notice.push_str(&format!(
                " It was recorded with the account {}; it continues with {}.",
                record.info.account, self.config.account
            ));
        }
        if let Some(lost) = jobs::lost_on_resume(&history) {
            notice.push('\n');
            notice.push_str(&lost);
        }
        let message = Message::text(Role::System, notice, self.now());
        self.record_message(&turn, message, true).await;
        Ok(record.info)
    }

    /// A stored message, scrubbed for the agent and the UI; what was found is added to `found`.
    /// `None` drops it: reasoning that holds a secret (stored before reasoning was checked, see
    /// [`Self::for_record`]), or a message that can't be checked.
    fn scrub_resumed(&self, message: Message, found: &mut Vec<scrub::Found>) -> Option<Message> {
        let scrubber = &self.config.scrubber;
        let mut clean = |text: &str| {
            let scrubbed = scrubber.scrub(text);
            found.extend(scrubbed.found);
            scrubbed.text
        };
        let content = match message.content {
            Content::Text { text } => Content::Text { text: clean(&text) },
            Content::Summary { text } => Content::Summary { text: clean(&text) },
            Content::Plan { plan } => Content::Plan { plan: self.checked(scrub_strings(&plan, &mut clean))? },
            Content::Action { request } => {
                Content::Action { request: self.checked(scrub_strings(&request, &mut clean))? }
            }
            Content::Observation { observation } => {
                Content::Observation { observation: self.checked(scrub_strings(&observation, &mut clean))? }
            }
            Content::Reasoning { data, .. } if holds_secret(scrubber, &data) => return None,
            reasoning @ Content::Reasoning { .. } => reasoning,
        };
        Some(Message { content, ..message })
    }

    /// The policy's section of the instructions. Its prose comes from the repository and goes
    /// into every request, so it is scrubbed like any way in (D-074).
    fn project_rules(&self) -> String {
        let prose: Vec<(String, String, String)> = self
            .config
            .policy
            .prose
            .iter()
            .map(|prose| {
                let source = RedactionSource::ProjectRules { file: prose.file.clone() };
                (prose.file.clone(), prose.dir.clone(), self.scrubbed(None, &prose.text, &source))
            })
            .collect();
        project::instructions(&self.config.policy, &prose)
    }

    /// The user accepted a new policy: it is in force from the next action, and the agent is
    /// told what changed.
    async fn set_policy(&mut self, policy: ProjectPolicy) {
        let changes = project::changes(&self.config.policy, &policy);
        self.config.policy = policy;
        self.project_rules = self.project_rules();
        if changes.is_empty() {
            return;
        }
        let text = format!(
            "The user accepted a change to the project policy; it is in force from now on: {}. The policy in force is \
             in your instructions.",
            changes.join("; ")
        );
        self.note(text).await;
    }

    /// The approval mode now.
    fn mode(&self) -> ApprovalMode {
        *self.mode.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn set_mode(&self, mode: ApprovalMode) {
        *self.mode.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = mode;
    }

    /// A plan the agent proposed (D-084): checked before the user sees it, then approved,
    /// changed or turned down by the user, then run step by step through the ordinary action
    /// path, so each step is recorded, scrubbed and answered like any action.
    async fn run_plan(&mut self, turn: &TurnId, proposed: Plan) -> Flow {
        self.plans += 1;
        let ids = format!("plan{}", self.plans);
        let reasons = self.plan_problems(&ids, &proposed).await;
        if !reasons.is_empty() {
            // Back to the agent, never shown to the user.
            let text = format!(
                "Your plan wasn't shown to the user: it can't run as it is.\n- {}\nFix it and propose it again.",
                reasons.join("\n- ")
            );
            self.notes.push(text);
            self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Invalid { reasons } });
            return Flow::Continue;
        }
        self.emit(Event::PlanProposed { turn: turn.clone(), plan: proposed.clone() });
        let verdict = match cancellable(&self.cancel, self.approvals.ask_plan(&proposed)).await {
            Some(verdict) => verdict,
            None => {
                self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Interrupted });
                return Flow::Cancelled;
            }
        };
        let approved = match verdict {
            PlanVerdict::Approved(approved) => approved,
            PlanVerdict::Rejected => {
                self.notes.push("The user rejected your plan; nothing in it ran.".into());
                self.give_notes(turn).await;
                self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Rejected });
                return Flow::Finish;
            }
            PlanVerdict::Feedback(text) => {
                self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Feedback });
                // The user's own words, so scrubbed and recorded like any message.
                let text = format!("About your plan: {text}");
                self.record_user(turn, UserMessage::from(text)).await;
                return Flow::Continue;
            }
        };
        // What the user approved may differ from what was shown only by removed steps and edited
        // commands; an edited command is gated again.
        let changes = match plan::approved_changes(&proposed, &approved) {
            Ok(changes) => changes,
            Err(why) => return self.plan_refused(turn, format!("the approved plan can't run: {why}")),
        };
        for step in &approved.steps {
            let request = plan::request(&ids, step);
            if let (Verdict::Deny(why), _) = policy::gate(&request, &self.config.policy, &self.config.workspace.root) {
                return self.plan_refused(turn, format!("step `{}` as approved is refused: {why}", step.id()));
            }
        }
        let note = changes.note();
        if !note.is_empty() {
            self.notes.push(note);
            self.give_notes(turn).await;
        }
        // "Undo the plan" goes back to here, in one step.
        let cancel = self.cancel.clone();
        if cancellable(&cancel, self.checkpoint(turn, None)).await.is_none() {
            self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Interrupted });
            return Flow::Cancelled;
        }
        self.plan_ran = true;
        for step in &approved.steps {
            if *self.cancel.borrow() {
                self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Interrupted });
                return Flow::Cancelled;
            }
            self.emit(Event::PlanStepStarted { turn: turn.clone(), step: step.id().to_string() });
            let request = plan::request(&ids, step);
            self.propose(turn, &request).await;
            let (flow, outcome) = self.run_action(turn, request, true).await;
            match flow {
                Flow::Continue => {}
                Flow::Cancelled => {
                    self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Interrupted });
                    return Flow::Cancelled;
                }
                Flow::Finish => {
                    let why = "the sandbox failed".to_string();
                    let outcome = PlanOutcome::Stopped { step: step.id().to_string(), why };
                    self.emit(Event::PlanEnded { turn: turn.clone(), outcome });
                    return Flow::Finish;
                }
            }
            if let Some(why) = plan::stops(step, &outcome) {
                self.notes.push(format!(
                    "Your plan stopped at step {}: {why}. The steps after it didn't run. Read what changed and \
                     propose a new plan.",
                    step.id()
                ));
                let outcome = PlanOutcome::Stopped { step: step.id().to_string(), why };
                self.emit(Event::PlanEnded { turn: turn.clone(), outcome });
                return Flow::Continue;
            }
        }
        self.notes.push("Your plan ran: every step as expected.".into());
        self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Finished });
        Flow::Continue
    }

    /// Why `plan` can't be shown: its shape, a step the gate refuses, a patch whose file can't be
    /// read or has changed since the agent read it.
    async fn plan_problems(&self, ids: &str, plan: &Plan) -> Vec<String> {
        let mut reasons = plan::shape(plan, self.max_steps().unwrap_or(u32::MAX));
        for step in &plan.steps {
            let request = plan::request(ids, step);
            if let (Verdict::Deny(why), _) = policy::gate(&request, &self.config.policy, &self.config.workspace.root) {
                reasons.push(format!("step `{}`: {why}", step.id()));
                continue;
            }
            if let nixxa_contracts::PlanStep::Patch { path, expected_hash, .. } = step {
                let id = ActionId::new(format!("{}-hash", request.id));
                let read = SandboxAction::ReadFile { path: path.clone() };
                match self.sandbox.execute(id, read).await.map(|observation| observation.outcome) {
                    Ok(Outcome::File { hash, .. }) if hash == *expected_hash => {}
                    Ok(Outcome::File { hash, .. }) => reasons.push(format!(
                        "step `{}`: `{path}` has changed since you read it (its hash is now {hash}): read it again",
                        step.id()
                    )),
                    Ok(other) => {
                        reasons.push(format!("step `{}`: `{path}` can't be read: {}", step.id(), words(&other)))
                    }
                    Err(err) => reasons.push(format!("step `{}`: `{path}` can't be read: {err}", step.id())),
                }
            }
        }
        reasons
    }

    /// An approved plan that can't run as approved: nothing runs, and the user and the agent are
    /// told.
    fn plan_refused(&mut self, turn: &TurnId, why: String) -> Flow {
        self.emit(Event::Error { turn: Some(turn.clone()), message: format!("the plan didn't run: {why}") });
        self.notes.push(format!("Your plan didn't run: {why}."));
        self.emit(Event::PlanEnded { turn: turn.clone(), outcome: PlanOutcome::Invalid { reasons: vec![why] } });
        Flow::Continue
    }

    /// After a turn (D-086): when the project has confirmed checks and the turn changed files,
    /// runs them; returns the note for a fix turn when they fail and the budget allows one.
    async fn after_turn(&mut self, turn: &TurnId) -> Option<String> {
        let fixing = std::mem::take(&mut self.fixing);
        if (self.config.checks.is_empty() && !self.lsp_available()) || self.session.is_none() {
            return None;
        }
        if !self.changed().await {
            if fixing {
                // The agent gave up, or found nothing to change.
                let why = "the agent ended its fix turn without changing a file".to_string();
                let failing = std::mem::take(&mut self.failing);
                self.emit(Event::ChecksEnded {
                    turn: turn.clone(),
                    outcome: ChecksOutcome::StillFailing { failing, why },
                });
                self.spend = checks::Spend::default();
            }
            return None;
        }
        if let Some(still) = self.config.checks_still_confirmed.as_ref().filter(|_| !self.config.checks.is_empty()) {
            if !(still.0)(&self.config.checks) {
                // Off until the user confirms them again; the harness finds the change after
                // this turn and asks.
                self.config.checks.clear();
                self.spend = checks::Spend::default();
                self.failing.clear();
                self.emit(Event::Error {
                    turn: Some(turn.clone()),
                    message: "The checks didn't run: they, or the scripts they run, changed since you confirmed them. \
                              Confirm them again in ctrl+p."
                        .into(),
                });
                return None;
            }
        }
        let now = std::time::Instant::now();
        self.spend.started.get_or_insert(now);
        let mut ran = self.run_checks(turn).await;
        ran.extend(self.lsp_check(turn).await);
        if ran.is_empty() {
            self.spend = checks::Spend::default();
            self.failing.clear();
            return None;
        }
        let failing = checks::failing(&ran);
        if failing.is_empty() {
            let commands: Vec<&str> = ran.iter().map(|check| check.command.as_str()).collect();
            self.note(format!(
                "Nixxa ran the project's checks after the changes, and all passed: {}.",
                commands.join(", ")
            ))
            .await;
            self.emit(Event::ChecksEnded { turn: turn.clone(), outcome: ChecksOutcome::Green });
            self.spend = checks::Spend::default();
            self.failing.clear();
            return None;
        }
        let failures = checks::failures(&ran);
        if let Some(why) = self.spend.spent(&self.config.check_budget, now) {
            self.note(format!(
                "Nixxa ran the project's checks after the changes, and some still fail:{failures}\n\nNo fix turn \
                 follows: {why}."
            ))
            .await;
            self.emit(Event::ChecksEnded { turn: turn.clone(), outcome: ChecksOutcome::StillFailing { failing, why } });
            self.spend = checks::Spend::default();
            self.failing.clear();
            return None;
        }
        self.spend.fix_turns += 1;
        let (n, max) = (self.spend.fix_turns, self.config.check_budget.fix_turns);
        self.emit(Event::ChecksEnded {
            turn: turn.clone(),
            outcome: ChecksOutcome::Fixing { failing: failing.clone(), left: max - n + 1 },
        });
        self.failing = failing;
        Some(format!(
            "Nixxa ran the project's checks after the changes, and these failed:{failures}\n\nFix them; the checks \
             run again after your changes. This is fix turn {n} of at most {max}. If you can't fix them, say why and \
             stop without changing files."
        ))
    }

    /// Whether this turn changed files: its start checkpoint's diff to now, or, without
    /// checkpoints, whether an action that changes files ran (D-086).
    async fn changed(&self) -> bool {
        match &self.turn_start {
            Some(start) => match self.sandbox.diff(start, None).await {
                Ok(diff) => !diff.is_empty(),
                Err(_) => self.files_changed,
            },
            None => self.files_changed,
        }
    }

    /// Runs the confirmed checks, each through the gate (D-085): a refused one doesn't run, one
    /// the policy asks about asks, the rest run without asking because the user confirmed them.
    async fn run_checks(&mut self, turn: &TurnId) -> Vec<checks::Ran> {
        let mut ran = Vec::new();
        for (n, command) in self.config.checks.clone().into_iter().enumerate() {
            let action =
                SandboxAction::Exec { command: command.clone(), cwd: None, timeout_ms: None, background: false };
            let request = ActionRequest {
                id: ActionId::new(format!("check-{turn}-{}", n + 1)),
                action: Action::Sandbox { action: action.clone() },
                reason: Some("one of the project's checks".into()),
            };
            let refused = match policy::gate(&request, &self.config.policy, &self.config.workspace.root) {
                (Verdict::Deny(why), _) => Some(why),
                (Verdict::Ask(reason), Asking::Always) => {
                    self.emit(Event::ApprovalNeeded {
                        turn: turn.clone(),
                        request: request.clone(),
                        reason: reason.clone(),
                    });
                    match self.approvals.ask(&request, &reason, Asking::Always).await {
                        Verdict::Allow => None,
                        Verdict::Deny(why) | Verdict::Ask(why) => Some(why),
                    }
                }
                _ => None,
            };
            let started = std::time::Instant::now();
            let source = RedactionSource::CheckOutput { command: command.clone() };
            let (exit_code, output) = match refused {
                Some(why) => (None, format!("not run: {why}")),
                None => match self.sandbox.execute(request.id.clone(), action).await {
                    Ok(observation) => match observation.outcome {
                        Outcome::Exec { exit_code, stdout, stderr } => {
                            let both = [stdout, stderr].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>();
                            (exit_code, self.scrubbed(Some(turn), &both.join("\n"), &source))
                        }
                        other => (None, self.scrubbed(Some(turn), &words(&other), &source)),
                    },
                    Err(err) => (None, format!("it couldn't run: {err}")),
                },
            };
            let output = checks::cut(&output);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.emit(Event::CheckRun {
                turn: turn.clone(),
                command: command.clone(),
                exit_code,
                duration_ms,
                output: output.clone(),
            });
            ran.push(checks::Ran { command, exit_code, output, passed: exit_code == Some(0) });
        }
        ran
    }

    /// The user wrote before a fix turn started: none starts, and the agent gets the failures
    /// before the user's message (D-086).
    async fn fix_cancelled(&mut self, note: String) {
        let turn = TurnId::new(format!("note-{}", self.next_turn));
        let failing = std::mem::take(&mut self.failing);
        self.note(format!("{note}\n\n(No fix turn started: the user wrote first.)")).await;
        let why = "you wrote before the fix turn started".to_string();
        self.emit(Event::ChecksEnded { turn, outcome: ChecksOutcome::StillFailing { failing, why } });
        self.spend = checks::Spend::default();
    }

    /// The most steps a turn may take, if anything sets one: the policy's budget or the
    /// embedder's cap, whichever is lower. There is no default (Stage 14): with neither, a turn
    /// runs until the agent is done, and the user can still interrupt it.
    fn max_steps(&self) -> Option<u32> {
        let policy = self.policy_steps();
        match (policy, self.config.max_steps) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// The steps a turn may take from the policy alone: what the status bar shows (the
    /// embedder's own cap isn't a user budget).
    fn policy_steps(&self) -> Option<u32> {
        self.config.policy.budgets.steps_per_turn.map(|limit| limit.value)
    }

    /// The account's cost over all its sessions, from the store, when a per-account cost budget
    /// is configured; `None` when it isn't, or can't be told.
    async fn account_cost(&self) -> Option<u64> {
        self.config.policy.budgets.cost_per_account?;
        match self.store.usage_by_account().await {
            Ok(rows) => {
                Some(rows.iter().filter(|row| row.account == self.config.account).map(|row| row.cost_micro_usd).sum())
            }
            Err(err) => {
                self.emit(Event::Error {
                    turn: None,
                    message: format!("could not read what this account has spent: {err}"),
                });
                None
            }
        }
    }

    /// Tells the UI what is left of the budgets (the status bar), if any is configured.
    async fn report_budget(&mut self, steps: Option<u32>) {
        let budgets = self.config.policy.budgets;
        let account = self.account_cost().await;
        let left = self.spent.left(&budgets, steps, account);
        if left.any() {
            self.emit(Event::Budget { left });
        }
    }

    /// What is left of the budgets, told, and the first one used up, if one is. Checked between
    /// steps only, so a turn always finishes the action it is in.
    async fn budget_stop(&mut self, steps: Option<u32>) -> Option<budget::Stop> {
        let budgets = self.config.policy.budgets;
        let account = self.account_cost().await;
        let left = self.spent.left(&budgets, steps, account);
        if left.any() {
            self.emit(Event::Budget { left });
        }
        self.spent.stop(&budgets, account)
    }

    /// Ends the turn at a budget, with a message saying so: nothing was cut mid-action.
    async fn stopped(&mut self, turn: &TurnId, why: &str) {
        let message = Message::text(Role::System, format!("stopped: {why}"), self.now());
        self.record_message(turn, message, true).await;
    }

    /// Emits the session start events and gathers the primer. A failing primer is reported as
    /// an [`Event::Error`] and the session starts unprimed.
    async fn begin(&mut self, session: &SessionId) -> Primer {
        self.emit(Event::SessionStarted {
            session: session.clone(),
            account: self.config.account.clone(),
            brain: self.brain.describe(),
        });
        self.emit(Event::SandboxStatus { capabilities: self.sandbox.capabilities() });
        self.project_rules = self.project_rules();
        for source in self.knowledge.sources().await {
            self.emit(Event::SourceStatus { source });
        }
        match self.knowledge.primer(&self.config.workspace).await {
            Ok(mut primer) => {
                // A source set to never be sent contributes nothing to the model's context.
                primer.sections.retain(|section| self.config.policy.never_sending(&section.source).is_none());
                // It goes into every request's instructions (D-074).
                for section in &mut primer.sections {
                    let source = RedactionSource::Knowledge { source: section.source.clone() };
                    section.title = self.scrubbed(None, &section.title, &source);
                    section.body = self.scrubbed(None, &section.body, &source);
                }
                primer
            }
            Err(err) => {
                self.emit(Event::Error { turn: None, message: format!("could not load the session primer: {err}") });
                Primer::default()
            }
        }
    }

    /// The command loop. Returns when the session ends ([`Command::Shutdown`] or the sender is
    /// dropped).
    ///
    /// Turns run one at a time. While a turn is in flight the loop keeps listening: an interrupt
    /// or shutdown signals the turn to cancel at its next cancellation point (brain stream,
    /// approval prompt or action), and messages that arrive meanwhile are queued. It also hears
    /// the sandbox throughout: the end of a job the agent started is noted for the agent, and
    /// while idle may start a turn (D-068).
    pub async fn run(&mut self, mut commands: mpsc::Receiver<Command>) {
        let (cancel_tx, cancel_rx) = watch::channel(false);
        self.cancel = cancel_rx;
        let mut sandbox = Some(self.sandbox.subscribe());
        let mut queued: VecDeque<Command> = VecDeque::new();
        let mut shutting_down = false;
        // Turns started for ended jobs since the user last wrote.
        let mut wakes = 0u32;
        // A fix turn waiting to start after failed checks (D-086).
        let mut fix: Option<String> = None;
        while !shutting_down {
            // A message the user sent meanwhile goes first, and cancels the fix turn.
            if fix.is_some() {
                while let Ok(command) = commands.try_recv() {
                    queued.push_back(command);
                }
                if queued.iter().any(|command| matches!(command, Command::UserMessage(_))) {
                    if let Some(note) = fix.take() {
                        self.fix_cancelled(note).await;
                    }
                }
            }
            let opening = if let Some(note) = fix.take() {
                // A fix turn starts without the user, like a wake-up: it counts toward the same cap.
                wakes += 1;
                Opening::Fix(note)
            } else {
                let next = match queued.pop_front() {
                    Some(command) => Next::Command(command),
                    None => self.idle(&mut commands, &mut sandbox, wakes).await,
                };
                match next {
                    Next::Command(Command::UserMessage(message)) => {
                        jobs::lock(&self.jobs).user_spoke();
                        wakes = 0;
                        // The user leads again: a new loop of checks starts from scratch.
                        self.spend = checks::Spend::default();
                        Opening::User(message)
                    }
                    Next::Command(Command::Note(text)) => {
                        self.note(text).await;
                        continue;
                    }
                    Next::Command(Command::Undo { to, seen }) => {
                        self.undo(to, seen).await;
                        continue;
                    }
                    Next::Command(Command::Policy(policy)) => {
                        self.set_policy(*policy).await;
                        continue;
                    }
                    Next::Command(Command::Mode(mode)) => {
                        self.set_mode(mode);
                        continue;
                    }
                    Next::Command(Command::Checks(checks)) => {
                        self.config.checks = checks;
                        continue;
                    }
                    Next::Command(Command::Switch(switch)) => {
                        self.switch(switch).await;
                        continue;
                    }
                    Next::Command(Command::Index(source)) => {
                        self.index(&source).await;
                        continue;
                    }
                    Next::Command(Command::Interrupt) => continue,
                    Next::Command(Command::Shutdown) => break,
                    Next::Wake => {
                        wakes += 1;
                        Opening::Wake(jobs::lock(&self.jobs).waking())
                    }
                }
            };
            if self.session.is_none() {
                self.emit(Event::Error { turn: None, message: "no session: start one before sending messages".into() });
                continue;
            }
            let turn = TurnId::new(format!("turn-{}", self.next_turn));
            self.next_turn += 1;
            cancel_tx.send_replace(false);
            let (watch, sink, scrubber) = (self.jobs.clone(), self.events.clone(), self.config.scrubber.clone());
            let mode = self.mode.clone();
            {
                let turn_future = self.run_turn(opening, &turn);
                tokio::pin!(turn_future);
                let mut listening = true;
                loop {
                    tokio::select! {
                        () = &mut turn_future => break,
                        command = commands.recv(), if listening => match command {
                            // From the running turn's next step.
                            Some(Command::Mode(new)) => {
                                *mode.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = new;
                            }
                            Some(
                                command @ (Command::UserMessage(_)
                                | Command::Note(_)
                                | Command::Undo { .. }
                                | Command::Policy(_)
                                | Command::Checks(_)
                                | Command::Switch(_)
                                | Command::Index(_)),
                            ) => {
                                queued.push_back(command)
                            }
                            Some(Command::Interrupt) => {
                                cancel_tx.send_replace(true);
                            }
                            Some(Command::Shutdown) | None => {
                                cancel_tx.send_replace(true);
                                shutting_down = true;
                                listening = false;
                            }
                        },
                        event = next_event(&mut sandbox) => observe(&watch, &*sink, &scrubber, event),
                    }
                }
            }
            self.emit(Event::TurnDone { turn: turn.clone() });
            if !shutting_down {
                fix = self.after_turn(&turn).await;
            }
        }
        if let Some(session) = self.session.take() {
            self.emit(Event::SessionEnded { session: session.id });
        }
    }

    /// Waits, between turns, for the next command or for a turn to start for ended jobs. Ends
    /// that won't wake the agent (the user spoke since, the agent stopped the job, or the cap of
    /// turns in a row is reached) are recorded at once, between turns.
    async fn idle(
        &mut self,
        commands: &mut mpsc::Receiver<Command>,
        sandbox: &mut Option<futures::stream::BoxStream<'static, SandboxEvent>>,
        wakes: u32,
    ) -> Next {
        let mut wake_at: Option<tokio::time::Instant> = None;
        loop {
            let due = jobs::lock(&self.jobs).wake_due();
            // Planning is the user's to start: a job's end never starts a planning turn (D-084).
            let planning = self.mode() == ApprovalMode::Plan;
            if due && !planning && wakes < self.config.max_wakes {
                // Wait a moment for others ending close behind: one turn for all of them.
                wake_at.get_or_insert_with(|| tokio::time::Instant::now() + self.config.wake_delay);
            } else {
                let why = due.then(|| {
                    if planning {
                        "No turn was started for this: in plan mode the user starts every turn.".to_string()
                    } else {
                        format!(
                            "No turn was started for this: {} already were in a row without a message from the user.",
                            self.config.max_wakes
                        )
                    }
                });
                self.give_ended(None, why).await;
            }
            let timer = async {
                match wake_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                command = commands.recv() => return Next::Command(command.unwrap_or(Command::Shutdown)),
                event = next_event(sandbox) => observe(&self.jobs, &*self.events, &self.config.scrubber, event),
                () = timer => return Next::Wake,
            }
        }
    }

    /// Gives the agent the job ends it hasn't been told about, as one system message: within a
    /// turn at a step, or between turns (`turn` is `None`). `unwoken` says why no turn was
    /// started for them.
    async fn give_ended(&mut self, turn: Option<&TurnId>, unwoken: Option<String>) {
        let ended = jobs::lock(&self.jobs).take_ended();
        if ended.is_empty() {
            return;
        }
        let mut text = ended.iter().map(|ended| ended.note.as_str()).collect::<Vec<_>>().join("\n");
        if let Some(why) = unwoken {
            text.push('\n');
            text.push_str(&why);
        }
        let turn = turn.cloned().unwrap_or_else(|| TurnId::new(format!("note-{}", self.next_turn)));
        let message = Message::text(Role::System, text, self.now());
        self.record_message(&turn, message, true).await;
    }

    /// Takes a checkpoint before `before` (an action that can change files) or, without one, at
    /// the start of a turn, when the sandbox keeps checkpoints (D-072). When none can be taken
    /// (the store's cap, or a failure) the action still runs: the user is told it can't be
    /// undone, and the agent at its next step.
    async fn checkpoint(&mut self, turn: &TurnId, before: Option<&ActionRequest>) -> Option<CheckpointId> {
        if !self.sandbox.capabilities().checkpoints {
            return None;
        }
        let action = before.map(|request| request.id.clone());
        match self.sandbox.checkpoint().await {
            Ok(checkpoint) => {
                self.newest = Some(checkpoint.clone());
                self.emit(Event::Checkpoint { turn: turn.clone(), checkpoint: checkpoint.clone(), before: action });
                Some(checkpoint)
            }
            Err(err) => {
                let reason = match err {
                    SandboxError::LimitExceeded(why) => why,
                    other => other.to_string(),
                };
                let what = before.map_or_else(|| "this turn".to_string(), |request| format!("action `{}`", request.id));
                self.notes.push(format!(
                    "Nixxa couldn't take a checkpoint before {what} ({reason}), so the user can't undo it."
                ));
                self.emit(Event::NotUndoable { turn: turn.clone(), before: action, reason });
                None
            }
        }
    }

    /// The user's undo (D-072): between turns, back to `to`.
    async fn undo(&mut self, to: CheckpointId, seen: Option<CheckpointId>) {
        if self.session.is_none() {
            return;
        }
        if self.newest != seen {
            self.emit(Event::Error {
                turn: None,
                message:
                    "nothing was undone: the workspace has changed since the undo was shown. Open it again to see \
                          what it would do now"
                        .into(),
            });
            return;
        }
        // The user leads now: nothing ended so far wakes the agent.
        jobs::lock(&self.jobs).user_spoke();
        // Running jobs would go on changing files: they are stopped first.
        let running = jobs::lock(&self.jobs).running();
        let mut stopped = Vec::new();
        for (job, command) in running {
            jobs::lock(&self.jobs).stopping(&job);
            let id = ActionId::new(format!("undo-stop-{job}"));
            match self.sandbox.execute(id, SandboxAction::JobStop { job: job.clone() }).await {
                Ok(_) => stopped.push(format!("{job} (`{command}`)")),
                Err(err) => self.emit(Event::Error { turn: None, message: format!("could not stop job {job}: {err}") }),
            }
        }
        let turn = TurnId::new(format!("undo-{}", self.next_turn));
        // So the undo can itself be undone.
        self.checkpoint(&turn, None).await;
        let text = match self.sandbox.restore(&to).await {
            Ok(undone) => {
                let text = undo_note(&undone, &stopped);
                self.emit(Event::Restored { checkpoint: to, undone });
                text
            }
            Err(err) => {
                self.emit(Event::Error { turn: None, message: format!("the undo failed: {err}") });
                format!(
                    "The user tried to undo changes in the workspace, but it failed ({err}). Files may be partly \
                     restored: read them again before relying on what you read before."
                )
            }
        };
        self.note(text).await;
    }

    /// Gives the agent the notices it hasn't been told about, at a step.
    async fn give_notes(&mut self, turn: &TurnId) {
        if self.notes.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.notes).join("\n");
        let message = Message::text(Role::System, text, self.now());
        self.record_message(turn, message, true).await;
    }

    /// Records a notice between turns. Without a session there is nothing to record it in.
    /// Thinks with another account from now on, and tells the agent its model changed (the
    /// account's label isn't the model's business) (D-104).
    async fn switch(&mut self, switch: Switch) {
        let before = self.brain.describe();
        let after = switch.brain.describe();
        self.brain = switch.brain;
        self.config.account = switch.account.clone();
        self.emit(Event::AccountChanged { account: switch.account, brain: after.clone() });
        if before != after {
            self.note(format!(
                "The user switched this session to the model `{}` ({}). Earlier replies in this conversation may \
                 be from another model.",
                after.model, after.provider
            ))
            .await;
        }
    }

    async fn index(&mut self, source: &SourceId) {
        match self.knowledge.index(source, &self.config.workspace).await {
            Ok(done) => {
                for source in self.knowledge.sources().await {
                    self.emit(Event::SourceStatus { source });
                }
                self.note(format!("The user indexed this workspace with {source}: {done}. Its tools can be used now."))
                    .await;
            }
            Err(err) => {
                self.emit(Event::Error { turn: None, message: format!("could not index with {source}: {err}") })
            }
        }
    }

    async fn note(&mut self, text: String) {
        if self.session.is_none() {
            return;
        }
        let turn = TurnId::new(format!("note-{}", self.next_turn));
        let message = Message::text(Role::System, text, self.now());
        self.record_message(&turn, message, true).await;
    }

    /// Runs one turn until the brain is done, something fails, the step budget runs out or the
    /// turn is cancelled. The caller emits [`Event::TurnDone`]. A wake-up turn opens with a
    /// system message saying so (recorded, so a resumed session reads naturally); the job notes
    /// follow at its first step.
    async fn run_turn(&mut self, opening: Opening, turn: &TurnId) {
        self.note_map_changes().await;
        self.files_changed = false;
        self.edited.clear();
        self.plan_ran = false;
        self.fixing = matches!(opening, Opening::Fix(_));
        self.turn_start = None;
        match opening {
            Opening::User(message) => {
                self.emit(Event::TurnStarted { turn: turn.clone() });
                self.record_user(turn, message).await;
            }
            Opening::Wake(jobs) => {
                self.emit(Event::WakeUp { turn: turn.clone(), jobs });
                self.emit(Event::TurnStarted { turn: turn.clone() });
                let message = Message::text(Role::System, WAKE, self.now());
                self.record_message(turn, message, true).await;
            }
            Opening::Fix(note) => {
                self.emit(Event::TurnStarted { turn: turn.clone() });
                let message = Message::text(Role::System, note, self.now());
                self.record_message(turn, message, true).await;
            }
        }
        self.give_map(turn).await;
        // "Undo this turn" goes back to here, and the checks compare against it.
        let cancel = self.cancel.clone();
        match cancellable(&cancel, self.checkpoint(turn, None)).await {
            Some(start) => self.turn_start = start,
            None => {
                let message = Message::text(Role::System, INTERRUPTED, self.now());
                self.record_message(turn, message, true).await;
                return;
            }
        }
        // No configured step budget: no cap (the turn is still interruptible). Session
        // budgets are checked between steps, so an action is never cut.
        let mut steps = 0u32;
        loop {
            let policy_left = self.policy_steps().map(|max| max.saturating_sub(steps));
            if let Some(stop) = self.budget_stop(policy_left).await {
                self.stopped(turn, &stop.said()).await;
                return;
            }
            if self.max_steps().is_some_and(|max| steps >= max) {
                let why = format!("the step budget of {} for this turn ran out", self.max_steps().unwrap_or(0));
                self.stopped(turn, &why).await;
                return;
            }
            steps += 1;
            match self.step(turn).await {
                Flow::Continue => {}
                Flow::Finish => return,
                Flow::Cancelled => {
                    let message = Message::text(Role::System, INTERRUPTED, self.now());
                    self.record_message(turn, message, true).await;
                    return;
                }
            }
        }
    }

    /// One think step: build the context, stream the brain, then run its actions.
    ///
    /// The brain's output for the step (reasoning, text, every proposed action) is recorded in
    /// stream order first, and only then are the actions gated and run, so their observations
    /// follow together. That keeps the model's message whole in the history, which providers
    /// that sign their reasoning require (D-028).
    async fn step(&mut self, turn: &TurnId) -> Flow {
        // Between steps, never between an action and its result: notices, and jobs that ended
        // meanwhile.
        self.give_notes(turn).await;
        self.give_ended(Some(turn), None).await;
        let context = self.build_context().await;
        let mut stream = match cancellable(&self.cancel, self.brain.think(context)).await {
            None => return Flow::Cancelled,
            Some(Ok(stream)) => stream,
            Some(Err(err)) => {
                self.emit(Event::Error { turn: Some(turn.clone()), message: err.to_string() });
                return Flow::Finish;
            }
        };
        let mut pending: VecDeque<ActionRequest> = VecDeque::new();
        let mut proposed: Option<Plan> = None;
        let mut done = false;
        let mut saw_intent = false;
        // Whether the provider said what this step used: a step cut before it did is recorded
        // as unknown, never as free (D-103).
        let mut usage_seen = false;
        loop {
            let Some(next) = cancellable(&self.cancel, stream.next()).await else {
                if !usage_seen {
                    self.record_usage(turn, None).await;
                }
                self.close_unrun(turn, pending, INTERRUPTED).await;
                return Flow::Cancelled;
            };
            let Some(item) = next else { break };
            match item {
                // Usage is always reported, even after the turn has finished, so it is never lost.
                Ok(BrainEvent::Usage { usage }) => {
                    usage_seen = true;
                    self.spent.add(&usage);
                    if self.fixing {
                        self.spend.tokens += usage.input_tokens + usage.output_tokens;
                    }
                    self.record_usage(turn, Some(usage)).await;
                }
                Ok(_) if done => {}
                Ok(BrainEvent::TextDelta { text }) => self.emit(Event::TextDelta { turn: turn.clone(), text }),
                // Shown while the model thinks; the provider-owned form is recorded below.
                Ok(BrainEvent::ReasoningDelta { text }) => {
                    self.emit(Event::ReasoningDelta { turn: turn.clone(), text })
                }
                Ok(BrainEvent::Reasoning { provider, data }) => {
                    // Kept for the brain, in stream order; never shown.
                    let content = Content::Reasoning { provider, data };
                    let message = Message { role: Role::Agent, content, at: self.now() };
                    self.record_message(turn, message, false).await;
                }
                Ok(BrainEvent::Intent { intent }) => {
                    saw_intent = true;
                    match intent {
                        Intent::Say { text } => {
                            let message = Message::text(Role::Agent, text, self.now());
                            self.record_message(turn, message, true).await;
                        }
                        Intent::Act { request } => {
                            self.propose(turn, &request).await;
                            pending.push_back(request);
                        }
                        Intent::Done { summary } => {
                            // Stored, marked as a summary, and kept out of what the brain sees: it
                            // isn't part of the model's own message (D-029).
                            let content = Content::Summary { text: summary };
                            let message = Message { role: Role::Agent, content, at: self.now() };
                            self.store_message(turn, &message).await;
                            done = true;
                        }
                        // One plan a step, and only while planning: the brain offers it only
                        // then, but the mode can change while the model answers.
                        Intent::Plan { plan } if proposed.is_none() && self.mode() == ApprovalMode::Plan => {
                            let content = Content::Plan { plan: plan.clone() };
                            let message = Message { role: Role::Agent, content, at: self.now() };
                            self.record_message(turn, message, false).await;
                            proposed = Some(plan);
                        }
                        Intent::Plan { .. } => self.notes.push(PLAN_IGNORED.into()),
                        // The agent can fix it: told why, at its next step (D-084).
                        Intent::InvalidPlan { why } if self.mode() == ApprovalMode::Plan => {
                            self.notes.push(format!("Your plan couldn't be read: {why}. Fix it and propose it again."));
                            let outcome = PlanOutcome::Invalid { reasons: vec![why] };
                            self.emit(Event::PlanEnded { turn: turn.clone(), outcome });
                        }
                        Intent::InvalidPlan { .. } => self.notes.push(PLAN_IGNORED.into()),
                    }
                }
                Err(err) => {
                    if !usage_seen {
                        self.record_usage(turn, None).await;
                    }
                    self.emit(Event::Error { turn: Some(turn.clone()), message: err.to_string() });
                    self.close_unrun(turn, pending, NOT_RUN).await;
                    return Flow::Finish;
                }
            }
        }
        if !usage_seen {
            self.record_usage(turn, None).await;
        }
        if !saw_intent {
            self.emit(Event::Error {
                turn: Some(turn.clone()),
                message: "the brain ended its step without an intent".into(),
            });
            return Flow::Finish;
        }
        // A plan stands for the whole step: actions proposed beside it don't run (the model can't
        // have seen their results), and each gets a result saying so.
        if let Some(plan) = proposed {
            self.close_unrun(turn, pending, BESIDE_A_PLAN).await;
            return self.run_plan(turn, plan).await;
        }
        while let Some(request) = pending.pop_front() {
            // Consecutive workers are one group (D-200): never the lead's sandbox, and their
            // futures run together. A non-worker stops the group.
            if matches!(&request.action, Action::Subagent { .. }) {
                let mut group = vec![request];
                while matches!(pending.front().map(|request| &request.action), Some(Action::Subagent { .. })) {
                    if let Some(next) = pending.pop_front() {
                        group.push(next);
                    }
                }
                match self.run_workers(turn, group).await {
                    Flow::Continue => {}
                    Flow::Finish => {
                        self.close_unrun(turn, pending, NOT_RUN).await;
                        return Flow::Finish;
                    }
                    Flow::Cancelled => {
                        self.close_unrun(turn, pending, INTERRUPTED).await;
                        return Flow::Cancelled;
                    }
                }
                continue;
            }
            match self.act(turn, request).await {
                Flow::Continue => {}
                Flow::Finish => {
                    self.close_unrun(turn, pending, NOT_RUN).await;
                    return Flow::Finish;
                }
                Flow::Cancelled => {
                    self.close_unrun(turn, pending, INTERRUPTED).await;
                    return Flow::Cancelled;
                }
            }
        }
        if done { Flow::Finish } else { Flow::Continue }
    }

    /// Records a proposed action in the conversation and announces it.
    async fn propose(&mut self, turn: &TurnId, request: &ActionRequest) {
        let proposal =
            Message { role: Role::Agent, content: Content::Action { request: request.clone() }, at: self.now() };
        self.record_message(turn, proposal, false).await;
        self.emit(Event::ActionProposed { turn: turn.clone(), request: request.clone() });
    }

    /// Closes proposals that will never run with a denial, so every proposal has a result.
    async fn close_unrun(&mut self, turn: &TurnId, unrun: VecDeque<ActionRequest>, reason: &str) {
        for request in unrun {
            let observation = Observation::denied(request.id.clone(), reason);
            self.finish_action(turn, request, Verdict::Deny(reason.into()), None, observation, None).await;
        }
    }

    /// Gates, routes and records one already-proposed action. An infrastructure failure ends the
    /// turn; denials and action-level failures go back to the brain as observations. An
    /// interrupt while asking or running still closes the action with an observation, so the
    /// history never holds a proposal without its result.
    async fn act(&mut self, turn: &TurnId, request: ActionRequest) -> Flow {
        self.run_action(turn, request, false).await.0
    }

    /// [`Self::act`], and the action's outcome. `approved`: a step of a plan the user approved
    /// as a whole (D-084), so nothing asks; the gate's refusals still stand.
    async fn run_action(&mut self, turn: &TurnId, request: ActionRequest, approved: bool) -> (Flow, Outcome) {
        let (verdict, asking) = policy::gate(&request, &self.config.policy, &self.config.workspace.root);
        let (verdict, asking) = if approved {
            match verdict {
                // LOCKED is entered at any time, a running plan included: a step that writes or
                // runs is refused then, which stops the plan (Stage 14).
                Verdict::Ask(_) | Verdict::Allow
                    if self.mode() == ApprovalMode::Locked
                        && !plan::reads_only(&request.action, &self.knowledge.tools().await) =>
                {
                    (Verdict::Deny(LOCKED.into()), Asking::ByMode)
                }
                Verdict::Ask(_) => (Verdict::Allow, asking),
                verdict => (verdict, asking),
            }
        } else {
            self.mode_rule(&request, verdict, asking).await
        };
        // Whether the human was asked: then their answer is the approval. The mode is taken
        // as the question is put, so a switch while the prompt is open doesn't change who
        // answered; a switch into Auto answers the open prompts, so that is Auto's too.
        let mut asked = false;
        let mode_asked = self.mode();
        let verdict = match verdict {
            Verdict::Ask(reason) => {
                asked = true;
                self.emit(Event::ApprovalNeeded {
                    turn: turn.clone(),
                    request: request.clone(),
                    reason: reason.clone(),
                });
                match cancellable(&self.cancel, self.approvals.ask(&request, &reason, asking)).await {
                    Some(Verdict::Allow) => Verdict::Allow,
                    // The port must answer Allow or Deny; anything else counts as a denial.
                    Some(Verdict::Deny(reason) | Verdict::Ask(reason)) => Verdict::Deny(reason),
                    None => {
                        let observation = Observation::denied(request.id.clone(), INTERRUPTED);
                        let outcome = observation.outcome.clone();
                        self.finish_action(turn, request, Verdict::Deny(INTERRUPTED.into()), None, observation, None)
                            .await;
                        return (Flow::Cancelled, outcome);
                    }
                }
            }
            verdict => verdict,
        };
        // Who or what approved it, for the audit (Stage 14): the plan the user approved as a
        // whole, the human, Auto mode, or the policy that allowed it without asking.
        let approved_by = match &verdict {
            Verdict::Allow if approved => Some(ApprovedBy::Plan),
            Verdict::Allow if asked => Some(
                if asking == Asking::ByMode && (mode_asked == ApprovalMode::Auto || self.mode() == ApprovalMode::Auto) {
                    ApprovedBy::Auto
                } else {
                    ApprovedBy::User
                },
            ),
            Verdict::Allow => Some(ApprovedBy::Policy(free_rule(&request, self.mode()))),
            _ => None,
        };

        // A checkpoint before anything that can change files, once it may run (D-072).
        let mut checkpoint = None;
        if verdict == Verdict::Allow {
            if let Action::Sandbox { action } = &request.action {
                if action.changes_files() {
                    self.files_changed = true;
                    if let Some(path) = diagnostics::edit_path(action) {
                        let path = path.to_string();
                        self.lsp_baseline(turn, &path).await;
                    }
                    let cancel = self.cancel.clone();
                    match cancellable(&cancel, self.checkpoint(turn, Some(&request))).await {
                        Some(taken) => checkpoint = taken,
                        None => {
                            let observation = Observation::denied(request.id.clone(), INTERRUPTED);
                            let outcome = observation.outcome.clone();
                            let verdict = Verdict::Deny(INTERRUPTED.into());
                            self.finish_action(turn, request, verdict, None, observation, None).await;
                            return (Flow::Cancelled, outcome);
                        }
                    }
                }
            }
        }

        let (observation, flow) = match &verdict {
            Verdict::Allow => {
                self.emit(Event::ActionStarted { turn: turn.clone(), action_id: request.id.clone() });
                if let Action::Sandbox { action: SandboxAction::JobStop { job } } = &request.action {
                    jobs::lock(&self.jobs).stopping(job);
                }
                match cancellable(&self.cancel, self.route(&request)).await {
                    None => (Observation::failed(request.id.clone(), INTERRUPTED), Flow::Cancelled),
                    Some(Ok(mut observation)) => {
                        self.watch_started(&request, &observation);
                        if let Some(warning) = placeholder_warning(&request, &observation) {
                            observation.warnings.push(warning);
                        }
                        (observation, Flow::Continue)
                    }
                    Some(Err(message)) => {
                        self.emit(Event::Error { turn: Some(turn.clone()), message: message.clone() });
                        (Observation::failed(request.id.clone(), message), Flow::Finish)
                    }
                }
            }
            Verdict::Deny(reason) | Verdict::Ask(reason) => {
                (Observation::denied(request.id.clone(), reason.clone()), Flow::Continue)
            }
        };
        let outcome = observation.outcome.clone();
        let edited = match (&verdict, &outcome, &request.action) {
            (Verdict::Allow, Outcome::Written { .. } | Outcome::Patched { .. }, Action::Sandbox { action }) => {
                diagnostics::edit_path(action).map(str::to_string)
            }
            _ => None,
        };
        self.finish_action(turn, request, verdict, approved_by, observation, checkpoint).await;
        if let Some(path) = edited {
            if !self.edited.contains(&path) {
                self.edited.push(path.clone());
            }
            self.lsp_after_edit(turn, &path).await;
        }
        (flow, outcome)
    }

    /// Runs a group of consecutive subagent requests (D-199, D-200). Each is gated and
    /// announced in order first, then the workers that may run start together, at most
    /// [`WORKERS_AT_ONCE`] at a time, and every observation is finished in the original order.
    ///
    /// A worker never runs in the lead's sandbox: it gets a place from
    /// [`ControllerConfig::workers`], and no place (or none configured) is a failed observation,
    /// not an infrastructure error: the turn goes on. An interrupt closes every request of the
    /// group with a result and drops the workers with the turn.
    async fn run_workers(&mut self, turn: &TurnId, group: Vec<ActionRequest>) -> Flow {
        let mut items: Vec<GatedItem> = Vec::with_capacity(group.len());
        let mut interrupted = false;
        for request in group {
            if interrupted {
                items.push(GatedItem::interrupted(request));
                continue;
            }
            match self.gate_worker(turn, &request).await {
                Gated::Run { approved_by } => {
                    items.push(GatedItem { request, verdict: Verdict::Allow, approved_by, observation: None });
                }
                Gated::Denied { verdict } => {
                    let reason = match &verdict {
                        Verdict::Ask(reason) | Verdict::Deny(reason) => reason.clone(),
                        Verdict::Allow => String::new(),
                    };
                    let observation = Observation::denied(request.id.clone(), reason);
                    items.push(GatedItem { request, verdict, approved_by: None, observation: Some(observation) });
                }
                Gated::Interrupted => {
                    interrupted = true;
                    items.push(GatedItem::interrupted(request));
                }
            }
        }
        if !interrupted {
            interrupted = self.run_worker_group(&mut items).await;
        }
        for mut item in items {
            let observation = match item.observation {
                Some(observation) => observation,
                None => {
                    // Gated but never run: the turn was interrupted first.
                    item.verdict = Verdict::Deny(INTERRUPTED.into());
                    item.approved_by = None;
                    Observation::denied(item.request.id.clone(), INTERRUPTED)
                }
            };
            self.finish_action(turn, item.request, item.verdict, item.approved_by, observation, None).await;
        }
        if interrupted { Flow::Cancelled } else { Flow::Continue }
    }

    /// Runs the workers of a group that passed the gate: at most [`WORKERS_AT_ONCE`] futures
    /// together (inline, never spawned, so an interrupt drops them with the turn), filling in
    /// their observations. Returns whether the turn was interrupted, in which case the rest of
    /// the group is left for [`Self::run_workers`] to close.
    async fn run_worker_group(&mut self, items: &mut [GatedItem]) -> bool {
        let tools = WorkerTools {
            workers: self.config.workers.clone(),
            brain: self.brain.clone(),
            store: self.store.clone(),
            knowledge: self.knowledge.clone(),
            events: self.events.clone(),
            config: self.config.clone(),
            mode: self.mode(),
            steps: self.max_steps().unwrap_or(WORKER_STEPS),
        };
        let cancel = self.cancel.clone();
        let mut waiting: Vec<usize> =
            items.iter().enumerate().filter(|(_, item)| item.observation.is_none()).map(|(index, _)| index).collect();
        while !waiting.is_empty() {
            let indices: Vec<usize> = waiting.drain(..waiting.len().min(WORKERS_AT_ONCE)).collect();
            let chunk: Vec<(usize, ActionRequest)> =
                indices.iter().map(|&index| (index, items[index].request.clone())).collect();
            let futures = chunk.into_iter().map(|(index, request)| {
                let tools = tools.clone();
                async move { (index, tools.run(request).await) }
            });
            match cancellable(&cancel, futures::future::join_all(futures)).await {
                Some(done) => {
                    for (index, observation) in done {
                        items[index].observation = Some(observation);
                    }
                }
                None => {
                    for index in indices.into_iter().chain(waiting.drain(..)) {
                        items[index].verdict = Verdict::Deny(INTERRUPTED.into());
                        items[index].approved_by = None;
                        items[index].observation =
                            Some(Observation::denied(items[index].request.id.clone(), INTERRUPTED));
                    }
                    return true;
                }
            }
        }
        false
    }

    /// The gate and approval of one subagent request, as [`Self::run_action`] does before it
    /// routes an action, with its [`Event::ActionStarted`] once it may run.
    async fn gate_worker(&mut self, turn: &TurnId, request: &ActionRequest) -> Gated {
        let (verdict, asking) = policy::gate(request, &self.config.policy, &self.config.workspace.root);
        let (verdict, asking) = self.mode_rule(request, verdict, asking).await;
        let mode_asked = self.mode();
        let mut asked = false;
        let verdict = match verdict {
            Verdict::Ask(reason) => {
                asked = true;
                self.emit(Event::ApprovalNeeded {
                    turn: turn.clone(),
                    request: request.clone(),
                    reason: reason.clone(),
                });
                match cancellable(&self.cancel, self.approvals.ask(request, &reason, asking)).await {
                    Some(Verdict::Allow) => Verdict::Allow,
                    // The port must answer Allow or Deny; anything else counts as a denial.
                    Some(Verdict::Deny(reason) | Verdict::Ask(reason)) => Verdict::Deny(reason),
                    None => return Gated::Interrupted,
                }
            }
            verdict => verdict,
        };
        match verdict {
            Verdict::Allow => {
                let approved_by = if asked {
                    Some(
                        if asking == Asking::ByMode
                            && (mode_asked == ApprovalMode::Auto || self.mode() == ApprovalMode::Auto)
                        {
                            ApprovedBy::Auto
                        } else {
                            ApprovedBy::User
                        },
                    )
                } else {
                    Some(ApprovedBy::Policy(free_rule(request, self.mode())))
                };
                self.emit(Event::ActionStarted { turn: turn.clone(), action_id: request.id.clone() });
                Gated::Run { approved_by }
            }
            Verdict::Deny(reason) | Verdict::Ask(reason) => Gated::Denied { verdict: Verdict::Deny(reason) },
        }
    }

    /// The approval mode's say on an action the gate would ask about (D-083, D-084). While
    /// planning, reading needs no approval and anything else is refused, to be put in a plan; once
    /// a plan has run in this turn, anything else asks, even in Auto.
    async fn mode_rule(&self, request: &ActionRequest, verdict: Verdict, asking: Asking) -> (Verdict, Asking) {
        let planning = self.mode() == ApprovalMode::Plan;
        // A knowledge tool that may change something outside Nixxa asks in Ask mode (D-145):
        // D-132 keeps Nixxa's own sources free, but a user's MCP server can act on another
        // machine with the user's credentials, and /undo can't take that back.
        if matches!(verdict, Verdict::Allow) && self.mode() == ApprovalMode::Ask && !planning {
            if let Action::Knowledge { action: KnowledgeAction::Call { source, tool, .. } } = &request.action {
                // Nixxa's own sources (agent memory, D-166) change nothing outside it.
                let outside = !self.config.own_sources.contains(source);
                let tools = self.knowledge.tools().await;
                if outside && tools.iter().any(|spec| spec.source == *source && spec.name == *tool && spec.mutating) {
                    let reason = format!("`{tool}` on {source} may change something outside Nixxa");
                    return (Verdict::Ask(reason), Asking::ByMode);
                }
            }
        }
        // LOCKED (Stage 14): talk and read only; anything that writes or runs is denied, not
        // asked. Reads still go by the gate (a file that holds secrets asks).
        if self.mode() == ApprovalMode::Locked
            && !matches!(verdict, Verdict::Deny(_))
            && !plan::reads_only(&request.action, &self.knowledge.tools().await)
        {
            return (Verdict::Deny(LOCKED.into()), Asking::ByMode);
        }
        // An allowed action is let through unless it is Plan mode and it writes (a knowledge write
        // is free in the other modes, D-132).
        if matches!(verdict, Verdict::Deny(_)) || (matches!(verdict, Verdict::Allow) && !planning) {
            return (verdict, asking);
        }
        let reads = planning && plan::reads_only(&request.action, &self.knowledge.tools().await);
        match verdict {
            // A read the policy asks about (D-076, `ask_read`) still asks.
            Verdict::Ask(_) if reads && asking == Asking::ByMode => (Verdict::Allow, asking),
            Verdict::Ask(reason) if self.plan_ran => (
                Verdict::Ask(format!("{reason} (asked even in Auto: it isn't part of the plan approved in this turn)")),
                Asking::Always,
            ),
            _ if planning && !reads => (Verdict::Deny(plan::PLAN_IT.into()), Asking::ByMode),
            verdict => (verdict, asking),
        }
    }

    /// Watches a background job the agent just started (D-068); if it has already ended, its
    /// end is taken now.
    fn watch_started(&self, request: &ActionRequest, observation: &Observation) {
        if let (
            Action::Sandbox { action: SandboxAction::Exec { command, background: true, .. } },
            Outcome::Started { job },
        ) = (&request.action, &observation.outcome)
        {
            let early = jobs::lock(&self.jobs).started(job.clone(), command.clone());
            if let Some(event) = early {
                self.emit(event);
            }
        }
    }

    /// Sends an action to its executor. `Err` is an infrastructure failure, already in words.
    async fn route(&self, request: &ActionRequest) -> Result<Observation, String> {
        let id = request.id.clone();
        match &request.action {
            Action::Sandbox { action: SandboxAction::RepoMap { budget, .. } } => {
                let action = SandboxAction::RepoMap { budget: *budget, exclude: self.map_excludes() };
                self.sandbox.execute(id, action).await.map_err(|e| e.to_string())
            }
            Action::Sandbox { action } => self.sandbox.execute(id, action.clone()).await.map_err(|e| e.to_string()),
            Action::Knowledge { action: KnowledgeAction::Call { source, tool, args } } => {
                let mut args = args.clone();
                if self.config.own_sources.contains(source) {
                    scrub_json(&mut args, &mut |text| self.config.scrubber.scrub(text).text);
                }
                self.knowledge.call(id, source, tool, args).await.map_err(|e| e.to_string())
            }
            Action::Knowledge { action: KnowledgeAction::Record { source, entry } } => {
                self.knowledge.record(id, source, entry.clone()).await.map_err(|e| e.to_string())
            }
            // Workers run in their own place, before routing (D-199): one that reaches here
            // (a plan step can't hold one) is refused without ending the turn.
            Action::Subagent { .. } => Ok(Observation::failed(id, NO_WORKERS)),
            // The gate refuses these, so they never get here; if one did, it still doesn't run.
            Action::Unavailable { why, .. } => Ok(Observation::denied(id, why.clone())),
        }
    }

    /// Records the action and its observation, and feeds the observation back to the brain.
    /// `approved` says who or what let it run, for the audit (Stage 14).
    async fn finish_action(
        &mut self,
        turn: &TurnId,
        request: ActionRequest,
        verdict: Verdict,
        approved: Option<ApprovedBy>,
        observation: Observation,
        checkpoint: Option<CheckpointId>,
    ) {
        // Scrubbed before anyone sees it: the UI, the agent and the record (D-074).
        let observation = self.scrub_observation(Some(turn), &request, observation);
        self.emit(Event::ActionFinished { turn: turn.clone(), observation: observation.clone() });
        let record = self.request_for_record(&request).map(|request| ActionRecord {
            request,
            verdict,
            approved_by: approved,
            observation: Some(observation.clone()),
            checkpoint,
            at: self.now(),
        });
        let message =
            Message { role: Role::Observation, content: Content::Observation { observation }, at: self.now() };
        self.record_message(turn, message, false).await;
        if let (Some(id), Some(record)) = (self.session_id(), record) {
            if let Err(err) = self.store.append_action(&id, record).await {
                let message = format!("could not save the action: {err}");
                self.emit(Event::Error { turn: Some(turn.clone()), message });
            }
        }
    }

    /// Announces one step's usage (`None`: unknown) on the account in use, and keeps it with
    /// the session (D-103).
    async fn record_usage(&mut self, turn: &TurnId, usage: Option<Usage>) {
        let account = self.config.account.clone();
        match usage {
            Some(usage) => self.emit(Event::Usage { account: account.clone(), usage }),
            None => self.emit(Event::UsageUnknown { account: account.clone() }),
        }
        let Some(id) = self.session_id() else { return };
        let record = UsageRecord { account, model: self.brain.describe().model, usage, at: self.now() };
        if let Err(err) = self.store.record_usage(&id, record).await {
            self.emit(Event::Error { turn: Some(turn.clone()), message: format!("could not save the usage: {err}") });
        }
    }

    /// Saves a message to the store only: the brain never sees it.
    async fn store_message(&mut self, turn: &TurnId, message: &Message) {
        let Some(id) = self.session_id() else { return };
        let Some(message) = self.for_record(message) else { return };
        if let Err(err) = self.store.append_message(&id, message).await {
            self.emit(Event::Error { turn: Some(turn.clone()), message: format!("could not save the message: {err}") });
        }
    }

    /// Adds a message to the conversation and the store; optionally announces it.
    ///
    /// Nixxa's own notes are scrubbed here (they can quote a path or an error); observations
    /// were scrubbed in [`Self::finish_action`]. The agent's own output isn't scrubbed for the
    /// agent (it knows only what it was given), but its stored form is, in case it repeats a
    /// value the user chose to send as it is.
    async fn record_message(&mut self, turn: &TurnId, message: Message, announce: bool) {
        let message = match (&message.role, &message.content) {
            (Role::System | Role::User, Content::Text { text }) => {
                let source = if text.contains(jobs::NOTE) {
                    RedactionSource::JobNote
                } else if message.role == Role::User {
                    RedactionSource::UserMessage
                } else {
                    RedactionSource::Notice
                };
                let scrubbed = self.config.scrubber.scrub(text);
                self.warn(Some(turn), &scrubbed.found, &source, &[]);
                Message { content: Content::Text { text: scrubbed.text }, ..message }
            }
            _ => message,
        };
        let record = self.for_record(&message);
        self.keep(turn, message, record, announce).await;
    }

    /// The user's message: scrubbed for the agent but for the values they chose to send, and
    /// fully for the record (D-077).
    async fn record_user(&mut self, turn: &TurnId, message: UserMessage) {
        let source = if message.from_terminal { RedactionSource::TerminalShare } else { RedactionSource::UserMessage };
        let for_agent = self.config.scrubber.scrub_except(&message.text, &message.send_anyway);
        self.warn(Some(turn), &for_agent.found, &source, &message.send_anyway);
        let record = self.config.scrubber.scrub(&message.text).text;
        let now = self.now();
        let (for_agent, record) =
            (Message::text(Role::User, for_agent.text, now), Message::text(Role::User, record, now));
        self.keep(turn, for_agent, Some(record), true).await;
    }

    /// Adds `for_agent` to the conversation and `for_record` to the store; optionally announces
    /// the record's form.
    async fn keep(&mut self, turn: &TurnId, for_agent: Message, for_record: Option<Message>, announce: bool) {
        let Some(session) = self.session.as_mut() else { return };
        session.conversation.push(for_agent);
        let id = session.id.clone();
        let Some(for_record) = for_record else { return };
        if let Err(err) = self.store.append_message(&id, for_record.clone()).await {
            self.emit(Event::Error { turn: Some(turn.clone()), message: format!("could not save the message: {err}") });
        }
        if announce {
            self.emit(Event::Message { turn: turn.clone(), message: for_record });
        }
    }

    /// Tells the UI about each secret found, once per placeholder.
    fn warn(&self, turn: Option<&TurnId>, found: &[scrub::Found], source: &RedactionSource, sent: &[String]) {
        let mut told: Vec<&str> = Vec::new();
        for found in found {
            if told.contains(&found.placeholder.as_str()) {
                continue;
            }
            told.push(&found.placeholder);
            self.events.emit(Event::SecretRedacted {
                turn: turn.cloned(),
                kind: found.kind.clone(),
                source: source.clone(),
                placeholder: found.placeholder.clone(),
                sent: sent.contains(&found.placeholder),
            });
        }
    }

    /// `text` scrubbed, each secret told to the UI as coming from `source`.
    fn scrubbed(&self, turn: Option<&TurnId>, text: &str, source: &RedactionSource) -> String {
        let scrubbed = self.config.scrubber.scrub(text);
        self.warn(turn, &scrubbed.found, source, &[]);
        scrubbed.text
    }

    /// An observation with every text in it scrubbed: what the action returned, and the URLs
    /// its commands requested (D-074).
    fn scrub_observation(
        &self,
        turn: Option<&TurnId>,
        request: &ActionRequest,
        mut observation: Observation,
    ) -> Observation {
        let source = &observation_source(request);
        let clean = |text: &mut String| *text = self.scrubbed(turn, text, source);
        match &mut observation.outcome {
            Outcome::Exec { stdout, stderr, .. } => {
                clean(stdout);
                clean(stderr);
            }
            Outcome::Text { content } | Outcome::File { content, .. } => clean(content),
            Outcome::Patched { diff, .. } => clean(diff),
            Outcome::Listing { entries } => entries.iter_mut().for_each(|entry| clean(&mut entry.name)),
            Outcome::Recorded { location: Some(text) }
            | Outcome::Denied { reason: text }
            | Outcome::Failed { message: text } => clean(text),
            Outcome::Diagnostics { diagnostics, .. } => {
                for diagnostic in diagnostics {
                    clean(&mut diagnostic.path);
                    clean(&mut diagnostic.message);
                }
            }
            Outcome::Locations { locations } => locations.iter_mut().for_each(|location| clean(&mut location.path)),
            Outcome::Hover { text: Some(text) } | Outcome::NoLanguageServer { why: text } => clean(text),
            Outcome::Hover { text: None }
            | Outcome::Recorded { location: None }
            | Outcome::Written { .. }
            | Outcome::Started { .. } => {}
        }
        let network = RedactionSource::NetworkRequest { action: observation.action_id.clone() };
        for request in &mut observation.network {
            if let Some(url) = request.url.as_mut() {
                *url = self.scrubbed(turn, url, &network);
            }
        }
        observation
    }

    /// The stored form of a message: every text in it scrubbed, without telling the UI (what
    /// enters the agent's context was scrubbed, and told, on the way in). `None` when it isn't
    /// stored at all:
    ///
    /// * Reasoning is opaque provider data, signed by some providers, so it can't be scrubbed;
    ///   a block that holds a secret (the model repeating a value the user chose to send as it
    ///   is) is not stored (D-077), and a resumed session goes without it (D-024).
    /// * A message that can't be checked for secrets is not stored either, and the UI is told.
    fn for_record(&self, message: &Message) -> Option<Message> {
        let scrubber = &self.config.scrubber;
        let content = match &message.content {
            Content::Text { text } => Content::Text { text: scrubber.scrub(text).text },
            Content::Summary { text } => Content::Summary { text: scrubber.scrub(text).text },
            Content::Plan { plan } => {
                let plan = scrub_strings(plan, |text| scrubber.scrub(text).text);
                Content::Plan { plan: self.checked(plan)? }
            }
            Content::Action { request } => Content::Action { request: self.request_for_record(request)? },
            Content::Observation { observation } => {
                let observation = scrub_strings(observation, |text| scrubber.scrub(text).text);
                Content::Observation { observation: self.checked(observation)? }
            }
            Content::Reasoning { data, .. } => {
                if holds_secret(scrubber, data) {
                    return None;
                }
                message.content.clone()
            }
        };
        Some(Message { content, ..message.clone() })
    }

    /// The stored form of a request: the agent may repeat a value the user sent as it is.
    fn request_for_record(&self, request: &ActionRequest) -> Option<ActionRequest> {
        self.checked(scrub_strings(request, |text| self.config.scrubber.scrub(text).text))
    }

    /// `scrubbed`, or the UI told that something couldn't be checked for secrets and so was
    /// not kept.
    fn checked<T>(&self, scrubbed: Option<T>) -> Option<T> {
        if scrubbed.is_none() {
            self.emit(Event::Error { turn: None, message: UNCHECKED.into() });
        }
        scrubbed
    }

    /// Everything the brain needs for one think step.
    async fn build_context(&self) -> Context {
        let mut knowledge_tools = self.knowledge.tools().await;
        // A source set to never be sent offers no tools: the model can't call what it can't see.
        knowledge_tools.retain(|tool| self.config.policy.never_sending(&tool.source).is_none());
        let mut sandbox_actions = self.sandbox.capabilities().actions;
        // While planning, only what reads is offered, and a way to propose the plan (D-083).
        let planning = self.mode() == ApprovalMode::Plan;
        if planning {
            sandbox_actions.retain(|kind| plan::READ_ONLY.contains(kind));
            knowledge_tools.retain(|tool| !tool.mutating);
        }
        let (session, mut primer, messages) = match &self.session {
            Some(s) => (s.id.clone(), s.primer.clone(), s.conversation.clone()),
            None => (SessionId::new(""), Primer::default(), Vec::new()),
        };
        // A source set to never be sent contributes nothing, also after a policy change mid-session.
        primer.sections.retain(|section| self.config.policy.never_sending(&section.source).is_none());
        Context {
            session,
            account: self.config.account.clone(),
            model: None,
            instructions: [
                self.config.instructions.as_str(),
                self.project_rules.as_str(),
                &network::instructions(&self.sandbox.capabilities().network),
            ]
            .iter()
            .filter(|part| !part.is_empty())
            .copied()
            .collect::<Vec<_>>()
            .join("\n\n"),
            primer,
            messages,
            sandbox_actions,
            knowledge_tools,
            planning,
            limits: self.limits.clone(),
        }
    }

    fn session_id(&self) -> Option<SessionId> {
        self.session.as_ref().map(|s| s.id.clone())
    }

    fn now(&self) -> Timestamp {
        (self.config.clock)()
    }

    /// Sends `event` to the UI. Error words can quote what failed, so they are scrubbed.
    fn emit(&self, event: Event) {
        let event = match event {
            Event::Error { turn, message } => {
                let message = self.scrubbed(turn.as_ref(), &message, &RedactionSource::Notice);
                Event::Error { turn, message }
            }
            Event::NotUndoable { turn, before, reason } => {
                let reason = self.scrubbed(Some(&turn), &reason, &RedactionSource::Notice);
                Event::NotUndoable { turn, before, reason }
            }
            other => other,
        };
        self.events.emit(event);
    }
}

/// The gate's answer for one subagent request of a group.
enum Gated {
    /// It may run; this says who or what approved it.
    Run { approved_by: Option<ApprovedBy> },
    /// The gate, or the human, refused it.
    Denied { verdict: Verdict },
    /// The turn was interrupted while it was being gated.
    Interrupted,
}

/// One subagent request of a group, from its gate to its observation.
struct GatedItem {
    request: ActionRequest,
    verdict: Verdict,
    approved_by: Option<ApprovedBy>,
    /// Filled once it ran, or right away when it was denied.
    observation: Option<Observation>,
}

impl GatedItem {
    /// A request closed without running because the turn was interrupted.
    fn interrupted(request: ActionRequest) -> Self {
        let observation = Observation::denied(request.id.clone(), INTERRUPTED);
        Self { request, verdict: Verdict::Deny(INTERRUPTED.into()), approved_by: None, observation: Some(observation) }
    }
}

/// The most of a worker's answer the lead's conversation keeps, in characters (about two
/// thousand tokens): a worker can write up to its output limit, and four such answers in one
/// step would spend the session's budget on one message. The whole answer stays in the
/// worker's session, whose id the observation carries.
const WORKER_ANSWER_CAP: usize = 6_000;

/// What one group of workers shares: the lead's modules and config, cloned into each worker.
#[derive(Clone)]
struct WorkerTools {
    workers: Option<Arc<dyn Workers>>,
    brain: Arc<dyn Brain>,
    store: Arc<dyn Store>,
    knowledge: Arc<dyn Knowledge>,
    events: Arc<dyn EventSink>,
    config: ControllerConfig,
    /// The lead's approval mode when the group started.
    mode: ApprovalMode,
    /// The worker turn's step cap.
    steps: u32,
}

impl WorkerTools {
    /// One worker: a place from the [`Workers`] (or a failed observation), its own session and
    /// exactly one turn for the request's task.
    async fn run(&self, request: ActionRequest) -> Observation {
        let id = request.id.clone();
        let Action::Subagent { task } = request.action else {
            return Observation::failed(id, "not a subagent");
        };
        let Some(workers) = &self.workers else {
            return Observation::failed(id, NO_WORKERS);
        };
        let place = match workers.worker().await {
            Ok(place) => place,
            Err(err) => return Observation::failed(id, format!("no place for the worker: {err}")),
        };
        let mut config = self.config.clone();
        config.workspace = place.workspace;
        // Workers don't spawn workers.
        config.workers = None;
        config.max_steps = Some(self.steps);
        // A worker's answer is all the lead sees, and the lead's conversation cuts it: it is
        // told to be brief. Its task message stays exactly what the lead asked.
        config.instructions.push_str(&format!(
            "\n\nYou are a worker subagent: the lead sees only your final answer, cut at {WORKER_ANSWER_CAP} \
             characters. Answer briefly: what you did, what you found, and what is left."
        ));
        let answer: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let error: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
        let events = Arc::new(WorkerEvents { lead: self.events.clone(), answer: answer.clone(), error: error.clone() });
        let mut worker = Controller::new(
            self.brain.clone(),
            place.sandbox,
            self.store.clone(),
            self.knowledge.clone(),
            Arc::new(WorkerApprovals),
            events,
            config,
        );
        // A worker never asks, so Ask would leave it unable to do anything (every write and
        // command refused): inside its own place it works as Auto does. LOCKED and Plan keep it
        // read-only - Plan's proposed plan would wait for an approval a worker never gets.
        // Whatever it would ask, `WorkerApprovals` refuses: the user is never interrupted.
        worker.set_mode(worker_mode(self.mode));
        // Room for a whole report: half the window (the most the brain leaves for an answer
        // anyway), up to 64k, instead of a provider's small default. It is only this worker's
        // request: the lead's stays the provider's.
        let window = self.brain.describe().context_window;
        let room = window.map_or(65_536, |window| u32::try_from(window / 2).unwrap_or(u32::MAX).min(65_536));
        worker.limits = Limits { max_output_tokens: Some(room) };
        let info = match worker.start_session().await {
            Ok(info) => info,
            Err(err) => return Observation::failed(id, format!("the worker's session couldn't start: {err}")),
        };
        // As `run` does: the turn reads a cancel watch. The lead's interrupt drops this whole
        // future instead of signalling it, so a worker never outlives the turn.
        let (_cancel, cancel) = watch::channel(false);
        worker.cancel = cancel;
        worker.run_turn(Opening::User(UserMessage::from(task)), &TurnId::new("turn-0")).await;
        let answer = answer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some(answer) = answer.filter(|answer| !answer.trim().is_empty()) {
            return Observation::new(id, Outcome::Text { content: format!("Worker {}: {}", info.id, capped(&answer)) });
        }
        // Why the turn ended without an answer: the provider's stop (the output limit is the
        // common one) is a summary in the worker's own conversation, and the controller's own
        // stops (a budget, the step cap) are system lines there.
        let stopped = worker.session.as_ref().and_then(|session| stopped_reason(&session.conversation));
        let error = error.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        Observation::failed(
            id,
            error.map_or_else(
                || match stopped {
                    Some(stopped) => format!("the worker stopped before answering: {}", capped(&stopped)),
                    None => "the worker answered nothing".to_string(),
                },
                |error| format!("the worker failed: {}", capped(&error)),
            ),
        )
    }
}

/// The mode a worker runs in: Auto, so it can do the work it was given inside its own place -
/// a worker can't ask, and in Ask or Plan every write and command would otherwise be refused.
/// A LOCKED lead still gets a locked worker (LOCKED says the agent may only read, whatever it
/// starts).
fn worker_mode(lead: ApprovalMode) -> ApprovalMode {
    match lead {
        ApprovalMode::Locked => ApprovalMode::Locked,
        ApprovalMode::Ask | ApprovalMode::Auto | ApprovalMode::Plan => ApprovalMode::Auto,
    }
}

/// Why a worker's turn ended without an answer, from its own conversation: the provider's stop
/// summary (`stopped: output limit`, `stopped`) or the controller's own stop line
/// (`stopped: …`, for a budget or the step cap). A summary that isn't a stop (`done`) says
/// nothing, so a turn that finished with no text still reads as "answered nothing".
fn stopped_reason(conversation: &[Message]) -> Option<String> {
    conversation.iter().rev().find_map(|message| match (&message.content, &message.role) {
        (Content::Summary { text }, _) if text.starts_with("stopped") => Some(text.clone()),
        (Content::Text { text }, Role::System) if text.starts_with("stopped: ") => Some(text.clone()),
        _ => None,
    })
}

/// `text`, cut to [`WORKER_ANSWER_CAP`] characters when it is longer: at the last line break of
/// the kept part when there is one, with an open code fence closed, and a note saying where the
/// rest is. The failure messages are cut too - a provider's error body can be long.
fn capped(text: &str) -> String {
    if text.chars().count() <= WORKER_ANSWER_CAP {
        return text.to_string();
    }
    let head: String = text.chars().take(WORKER_ANSWER_CAP).collect();
    // Half a line reads worse than none: end on a line break when one is not near the start.
    let head = match head.rfind('\n') {
        Some(at) if at > WORKER_ANSWER_CAP / 2 => head[..at].to_string(),
        _ => head,
    };
    let fence = if head.matches("```").count() % 2 == 1 { "\n```" } else { "" };
    format!("{head}{fence}\n…[answer cut: the whole of it is in the worker's session]")
}

/// A worker's events: only its usage reaches the lead's sink (the cost is real); the rest is
/// swallowed, its last answer and last error kept for the observation.
struct WorkerEvents {
    lead: Arc<dyn EventSink>,
    answer: Arc<std::sync::Mutex<Option<String>>>,
    error: Arc<std::sync::Mutex<Option<String>>>,
}

impl EventSink for WorkerEvents {
    fn emit(&self, event: Event) {
        match event {
            Event::Usage { .. } | Event::UsageUnknown { .. } => self.lead.emit(event),
            Event::Message { message, .. } => {
                if let (Role::Agent, Content::Text { text }) = (message.role, message.content) {
                    *self.answer.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
                }
            }
            Event::Error { message, .. } => {
                *self.error.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
            }
            _ => {}
        }
    }
}

/// A worker's approvals: it can't ask the user, so every prompt is refused with the reason.
struct WorkerApprovals;

impl ApprovalPort for WorkerApprovals {
    fn ask<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _request: &'life1 ActionRequest,
        reason: &'life2 str,
        _asking: Asking,
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        let reason = reason.to_string();
        Box::pin(async move {
            Verdict::Deny(format!(
                "a worker can't ask the user for approval, so this was refused: {reason}. Do what you can without \
                 it, or answer with what you couldn't do"
            ))
        })
    }

    fn ask_plan<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _plan: &'life1 Plan,
    ) -> Pin<Box<dyn Future<Output = PlanVerdict> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { PlanVerdict::Rejected })
    }
}

/// The next sandbox event, or never once the stream has ended.
async fn next_event(sandbox: &mut Option<futures::stream::BoxStream<'static, SandboxEvent>>) -> Option<SandboxEvent> {
    match sandbox.as_mut() {
        Some(stream) => match stream.next().await {
            Some(event) => Some(event),
            None => {
                *sandbox = None;
                None
            }
        },
        None => std::future::pending().await,
    }
}

/// Notes the end of a job the agent started, and tells the UI.
/// The UI's event is scrubbed (the sandbox's words can quote the job's output); the note the
/// agent gets is scrubbed, and its redactions told, when it is given.
fn observe(watch: &jobs::Shared, sink: &dyn EventSink, scrubber: &Scrubber, event: Option<SandboxEvent>) {
    let Some(event) = event else { return };
    if let Some(mut event) = jobs::lock(watch).observe(event) {
        if let Event::JobFinished { command, status, .. } = &mut event {
            *command = scrubber.scrub(command).text;
            *status = scrubber.scrub(status).text;
        }
        sink.emit(event);
    }
}

/// When the agent wrote a secret's placeholder into a file: the file holds the placeholder, not
/// the secret, and the agent is told so (D-074).
fn placeholder_warning(request: &ActionRequest, observation: &Observation) -> Option<String> {
    let (path, count) = match (&request.action, &observation.outcome) {
        (Action::Sandbox { action: SandboxAction::WriteFile { path, content } }, Outcome::Written { .. }) => {
            (path, scrub::placeholders_in(content))
        }
        (Action::Sandbox { action: SandboxAction::Patch { path, edits, .. } }, Outcome::Patched { .. }) => {
            (path, edits.iter().map(|edit| scrub::placeholders_in(&edit.replace)).sum())
        }
        _ => return None,
    };
    (count > 0).then(|| {
        format!(
            "`{path}` now contains {count} secret placeholder{} (‹secret:…›), not the secret{}: Nixxa replaced the \
             value before you saw it, so you never had it. If the file needs the real value, tell the user, who can put \
             it in themselves",
            if count == 1 { "" } else { "s" },
            if count == 1 { "" } else { "s" },
        )
    })
}

/// Where an action's result comes from, for the redaction warnings.
fn observation_source(request: &ActionRequest) -> RedactionSource {
    let action = request.id.clone();
    match &request.action {
        Action::Sandbox { action: SandboxAction::ReadFile { path } } => {
            RedactionSource::FileRead { path: path.clone() }
        }
        Action::Sandbox { action: SandboxAction::Patch { path, .. } } => {
            RedactionSource::FileEdit { path: path.clone() }
        }
        Action::Sandbox { action: SandboxAction::Exec { .. } } => RedactionSource::CommandOutput { action },
        Action::Sandbox { action: SandboxAction::JobOutput { job, .. } | SandboxAction::JobStatus { job } } => {
            RedactionSource::JobOutput { job: job.clone() }
        }
        Action::Knowledge { action: KnowledgeAction::Call { source, .. } | KnowledgeAction::Record { source, .. } } => {
            RedactionSource::Knowledge { source: source.clone() }
        }
        Action::Sandbox { .. } | Action::Unavailable { .. } | Action::Subagent { .. } => {
            RedactionSource::ActionResult { action }
        }
    }
}

/// An outcome that isn't the one expected, in a few words.
fn words(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Failed { message } => message.clone(),
        Outcome::Denied { reason } => format!("refused: {reason}"),
        Outcome::Exec { exit_code, .. } => format!("it exited with {exit_code:?}"),
        _ => "an unexpected result".into(),
    }
}

/// `value` with `scrub` applied to every string inside it (through its JSON form), keys aside.
/// `None` when it doesn't round-trip through JSON: the caller then keeps nothing rather than the
/// value unscrubbed. Contract types always do (they are stored that way).
fn scrub_strings<T: serde::Serialize + serde::de::DeserializeOwned>(
    value: &T,
    mut scrub: impl FnMut(&str) -> String,
) -> Option<T> {
    let mut json = serde_json::to_value(value).ok()?;
    scrub_json(&mut json, &mut scrub);
    serde_json::from_value(json).ok()
}

fn scrub_json(value: &mut serde_json::Value, scrub: &mut dyn FnMut(&str) -> String) {
    match value {
        serde_json::Value::String(text) => *text = scrub(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(|item| scrub_json(item, scrub)),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(|field| scrub_json(field, scrub)),
        _ => {}
    }
}

/// Why an action the gate allowed without asking was let through, for the audit (Stage 14).
fn free_rule(request: &ActionRequest, mode: ApprovalMode) -> String {
    match &request.action {
        Action::Knowledge { action: KnowledgeAction::Call { .. } } => "knowledge calls need no approval".into(),
        Action::Knowledge { action: KnowledgeAction::Record { .. } } => "knowledge writes need no approval".into(),
        Action::Sandbox { action: SandboxAction::RepoMap { .. } } => "the repo map is read-only".into(),
        _ if mode == ApprovalMode::Plan => "plan mode: reading needs no approval".into(),
        _ => "the policy allowed it".into(),
    }
}

/// Whether any string inside `value` holds a secret.
fn holds_secret(scrubber: &scrub::Scrubber, value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(text) => !scrubber.find(text).is_empty(),
        serde_json::Value::Array(items) => items.iter().any(|item| holds_secret(scrubber, item)),
        serde_json::Value::Object(fields) => fields.values().any(|field| holds_secret(scrubber, field)),
        _ => false,
    }
}

/// The paths an undo note lists; the rest are counted.
const NOTE_PATHS: usize = 40;

/// What the agent is told after the user's undo: which paths went back, and that what it read
/// before may be stale.
fn undo_note(undone: &WorkspaceDiff, stopped: &[String]) -> String {
    let mut text = String::from("The user undid changes: the workspace is back as it was at an earlier checkpoint.");
    if undone.changes.is_empty() {
        text.push_str(" Nothing had changed since, so no file changed.");
    } else {
        text.push_str(" These paths went back:");
        for change in undone.changes.iter().take(NOTE_PATHS) {
            let how = match (&change.before, &change.after) {
                (None, _) => "removed: it was created after the checkpoint",
                (_, None) => "restored: it had been deleted",
                _ => "changed back",
            };
            text.push_str(&format!("\n- {} ({how})", change.path));
        }
        if undone.changes.len() > NOTE_PATHS {
            text.push_str(&format!("\n- … and {} more", undone.changes.len() - NOTE_PATHS));
        }
        text.push_str(
            "\nWhat you read before may be stale: read files again before you edit them (an edit with an old hash fails).",
        );
    }
    if !stopped.is_empty() {
        text.push_str(&format!("\nYour background jobs were stopped first: {}.", stopped.join(", ")));
    }
    if !undone.not_covered.is_empty() {
        text.push_str(&format!(
            "\nCheckpoints leave these out, so they were left as they are: {}.",
            undone.not_covered.join(", ")
        ));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_worker_never_runs_in_ask_or_plan() {
        assert_eq!(
            worker_mode(ApprovalMode::Ask),
            ApprovalMode::Auto,
            "it can't ask, so it works as Auto in its own place"
        );
        assert_eq!(worker_mode(ApprovalMode::Auto), ApprovalMode::Auto);
        assert_eq!(worker_mode(ApprovalMode::Plan), ApprovalMode::Auto, "a plan would wait forever");
        assert_eq!(worker_mode(ApprovalMode::Locked), ApprovalMode::Locked, "a locked lead stays locked");
    }

    #[test]
    fn a_worker_stop_reason_is_the_providers_or_the_controllers() {
        let summary = |text: &str| Message {
            role: Role::Agent,
            content: Content::Summary { text: text.into() },
            at: Timestamp(0),
        };
        let system = |text: &str| Message::text(Role::System, text, Timestamp(0));
        assert_eq!(stopped_reason(&[]), None);
        assert_eq!(stopped_reason(&[system("a note from the harness")]), None);
        assert_eq!(stopped_reason(&[summary("done")]), None, "a finished turn is not a stop");
        assert_eq!(stopped_reason(&[summary("stopped: output limit")]).as_deref(), Some("stopped: output limit"));
        assert_eq!(stopped_reason(&[summary("stopped")]).as_deref(), Some("stopped"));
        // The controller's own stop is a system line, after the last summary.
        assert_eq!(
            stopped_reason(&[summary("done"), system("stopped: the token budget ran out")]).as_deref(),
            Some("stopped: the token budget ran out")
        );
    }

    #[test]
    fn a_long_answer_is_capped_at_a_line_break_with_its_fence_closed() {
        assert_eq!(capped("one line"), "one line", "short text is untouched");
        let exact = "x".repeat(WORKER_ANSWER_CAP);
        assert_eq!(capped(&exact), exact, "at the cap nothing is cut");
        let long = "x".repeat(WORKER_ANSWER_CAP + 10);
        let cut = capped(&long);
        assert!(cut.starts_with(&"x".repeat(WORKER_ANSWER_CAP)), "the whole cap is kept");
        assert!(cut.ends_with("…[answer cut: the whole of it is in the worker's session]"), "{cut}");
        // A line break near the end of the kept part is where the cut lands.
        let at = format!("{}\n{}", "x".repeat(WORKER_ANSWER_CAP - 10), "the rest ".repeat(10));
        let cut = capped(&at);
        assert!(cut.starts_with(&"x".repeat(WORKER_ANSWER_CAP - 10)) && !cut.contains("the rest"), "{cut}");
        // An open code fence is closed, so what follows doesn't read as code.
        let fenced = format!("```rust\n{}", "z".repeat(WORKER_ANSWER_CAP));
        assert!(capped(&fenced).contains("\n```\n…[answer cut"), "{}", capped(&fenced));
    }
}
