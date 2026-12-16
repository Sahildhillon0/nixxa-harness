//! Session replay (#4, Stage 14): a read-only timeline of a stored session, opened from the
//! `ctrl-s` list with `v`. It shows the messages, every action with its verdict and who or what
//! approved it, the diffs and outputs, the network requests and the checkpoints, each with its
//! timestamp. It never resumes or changes the session: the store is only read, and nothing here
//! sends anything back.
//!
//! Keys: `j`/`k` or `↑`/`↓` step through the timeline, `pgdn`/`pgup` ten steps, `home`/`end` the
//! ends, `esc` (or `q`) close.

use crossterm::event::{KeyCode, KeyEvent};
use nixxa_contracts::{
    ActionRecord, ApprovedBy, Content, Message, NetRequest, Outcome, PlanStep, Role, SessionRecord, Verdict,
};

use crate::policy_view::Tone;

/// How many steps a page moves.
const PAGE: usize = 10;

/// One step of the timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    tone: Tone,
    title: String,
    body: Vec<String>,
}

/// What a key in the replay asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplayKey {
    Nothing,
    Close,
}

/// The replay view: a stored session as a list of steps, one chosen.
#[derive(Debug, Clone)]
pub(crate) struct ReplayView {
    items: Vec<Item>,
    /// The line each item starts on, for keeping the chosen one in view.
    starts: Vec<usize>,
    /// The step chosen.
    pub(crate) selected: usize,
}

impl ReplayView {
    /// The timeline of a stored session.
    pub(crate) fn new(record: SessionRecord) -> Self {
        // Everything in time order; at the same time a message comes before the action it
        // proposed or answered (messages are numbered first).
        let mut timed: Vec<(u64, u8, Item)> = Vec::new();
        for message in &record.messages {
            if let Some(item) = message_item(message) {
                timed.push((message.at.0, 0, item));
            }
        }
        for action in &record.actions {
            timed.push((action.at.0, 1, action_item(action)));
        }
        timed.sort_by_key(|(at, kind, _)| (*at, *kind));
        let items: Vec<Item> = timed.into_iter().map(|(_, _, item)| item).collect();
        let mut starts = Vec::with_capacity(items.len());
        let mut line = 0;
        for item in &items {
            starts.push(line);
            line += 1 + item.body.len();
        }
        Self { items, starts, selected: 0 }
    }

    /// How many steps the timeline has.
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }

    /// Handles one key.
    pub(crate) fn key(&mut self, key: KeyEvent) -> ReplayKey {
        let last = self.items.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return ReplayKey::Close,
            KeyCode::Down | KeyCode::Char('j') => self.selected = (self.selected + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => self.selected = self.selected.saturating_sub(1),
            KeyCode::PageDown => self.selected = (self.selected + PAGE).min(last),
            KeyCode::PageUp => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = last,
            _ => {}
        }
        ReplayKey::Nothing
    }

    /// What the view shows in `height` lines: the timeline around the chosen step, every string
    /// through `safe::line` by the caller.
    pub(crate) fn lines(&self, height: usize) -> Vec<(Tone, String)> {
        let mut all: Vec<(Tone, String)> = Vec::new();
        for (index, item) in self.items.iter().enumerate() {
            let chosen = index == self.selected;
            let marker = if chosen { "▸ " } else { "  " };
            let tone = if chosen { Tone::Heading } else { item.tone };
            all.push((tone, format!("{marker}{}", item.title)));
            for line in &item.body {
                all.push((item.tone, format!("    {line}")));
            }
        }
        let page = height.max(1);
        let first = self.starts.get(self.selected).copied().unwrap_or(0);
        let offset = first.saturating_sub(page / 3).min(all.len().saturating_sub(page));
        all.into_iter().skip(offset).take(page).collect()
    }
}

/// One message as a step, if it is one worth stepping through (an action's proposal and result
/// are shown with its action record instead).
fn message_item(message: &Message) -> Option<Item> {
    let at = crate::sessions::stamp(message.at);
    match &message.content {
        Content::Text { text } => Some(Item {
            tone: match message.role {
                Role::User => Tone::Plain,
                Role::Agent => Tone::Ok,
                Role::System => Tone::Dim,
                Role::Observation => Tone::Dim,
            },
            title: format!("{} · {at}", role_words(message.role)),
            body: lines_of(text),
        }),
        Content::Summary { text } => {
            Some(Item { tone: Tone::Dim, title: format!("agent · summary · {at}"), body: lines_of(text) })
        }
        Content::Plan { plan } => {
            let mut body = vec![plan.summary.clone()];
            body.extend(plan.steps.iter().map(step_words));
            Some(Item { tone: Tone::Pending, title: format!("agent · plan · {at}"), body })
        }
        Content::Reasoning { provider, .. } => Some(Item {
            tone: Tone::Dim,
            title: format!("agent · reasoning from {provider} · {at}"),
            body: vec!["(kept for the model; not shown)".into()],
        }),
        Content::Action { .. } | Content::Observation { .. } => None,
    }
}

/// One action record as a step: what was asked, the verdict and who approved it, the result,
/// the network requests and the checkpoint.
fn action_item(action: &ActionRecord) -> Item {
    let at = crate::sessions::stamp(action.at);
    let approved = approval_words(action);
    let verdict = verdict_words(&action.verdict);
    let mut body: Vec<String> = Vec::new();
    if let Some(reason) = &action.request.reason {
        body.push(format!("why: {reason}"));
    }
    body.push(format!("{verdict}{approved}"));
    if let Some(checkpoint) = &action.checkpoint {
        body.push(format!("checkpoint before it: {checkpoint}"));
    }
    if let Some(observation) = &action.observation {
        body.extend(lines_of(&outcome_words(&observation.outcome)));
        for request in &observation.network {
            body.push(network_words(request));
        }
        for warning in &observation.warnings {
            body.push(format!("warning: {warning}"));
        }
    }
    Item {
        tone: match &action.verdict {
            Verdict::Allow => Tone::Ok,
            Verdict::Ask(_) => Tone::Pending,
            Verdict::Deny(_) => Tone::Bad,
        },
        title: format!("action {} · {} · {at}", action.request.id, describe(&action.request)),
        body,
    }
}

fn role_words(role: Role) -> &'static str {
    match role {
        Role::User => "user",
        Role::Agent => "agent",
        Role::System => "system",
        Role::Observation => "result",
    }
}

/// An action's description in one line: its kind and what it acts on.
fn describe(request: &nixxa_contracts::ActionRequest) -> String {
    let (kind, target) = crate::ui::describe(request);
    format!("{kind} {target}")
}

/// A plan step in words.
fn step_words(step: &PlanStep) -> String {
    match step {
        PlanStep::Patch { path, expect, .. } => {
            format!("edit {path}{}", expect.as_deref().map(|e| format!(": {e}")).unwrap_or_default())
        }
        PlanStep::Exec { command, expect, .. } => {
            format!("run `{command}`{}", expect.as_deref().map(|e| format!(": {e}")).unwrap_or_default())
        }
    }
}

/// An outcome in a few words, or all of what it returned.
fn outcome_words(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Exec { exit_code, stdout, stderr } => {
            format!("exit {exit_code:?}\n{stdout}{stderr}")
        }
        Outcome::Started { job } => format!("started {job}"),
        Outcome::Text { content } | Outcome::File { content, .. } => content.clone(),
        Outcome::Patched { diff, .. } => diff.clone(),
        Outcome::Listing { entries } => entries.iter().map(|entry| entry.name.as_str()).collect::<Vec<_>>().join("\n"),
        Outcome::Written { bytes } => format!("wrote {bytes} bytes"),
        Outcome::Recorded { location } => {
            format!("recorded{}", location.as_deref().map(|l| format!(" at {l}")).unwrap_or_default())
        }
        Outcome::Diagnostics { diagnostics, settled } => {
            let mut lines: Vec<String> = diagnostics
                .iter()
                .map(|d| format!("{}:{}:{} {}", d.path, d.range.start.line, d.range.start.column, d.message))
                .collect();
            if !settled {
                lines.push("(the server had not settled)".into());
            }
            lines.join("\n")
        }
        Outcome::Locations { locations } => locations
            .iter()
            .map(|l| format!("{}:{}:{}", l.path, l.range.start.line, l.range.start.column))
            .collect::<Vec<_>>()
            .join("\n"),
        Outcome::Hover { text } => text.clone().unwrap_or_default(),
        Outcome::NoLanguageServer { why } => format!("no language server: {why}"),
        Outcome::Denied { reason } => format!("refused: {reason}"),
        Outcome::Failed { message } => format!("failed: {message}"),
    }
}

/// Who or what approved an action, in words (empty for a refusal).
fn approval_words(action: &ActionRecord) -> String {
    let Some(approved) = &action.approved_by else { return String::new() };
    let words = match approved {
        ApprovedBy::User => "the user".to_string(),
        ApprovedBy::Auto => "Auto".to_string(),
        ApprovedBy::Plan => "the approved plan".to_string(),
        ApprovedBy::Policy(rule) => format!("the policy ({rule})"),
        ApprovedBy::Ci => "CI".to_string(),
    };
    format!(" · approved by {words}")
}

/// The verdict in words.
fn verdict_words(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Allow => "allowed".into(),
        Verdict::Ask(reason) => format!("asked: {reason}"),
        Verdict::Deny(reason) => format!("refused: {reason}"),
    }
}

/// A network request in words.
fn network_words(request: &NetRequest) -> String {
    let result = match &request.result {
        nixxa_contracts::NetResult::Allowed => "allowed".to_string(),
        nixxa_contracts::NetResult::Blocked { reason } => format!("blocked: {reason}"),
    };
    format!(
        "net {}:{}{} · {result} · {} up / {} down",
        request.host,
        request.port,
        request.url.as_deref().map(|url| format!(" {url}")).unwrap_or_default(),
        request.bytes_up,
        request.bytes_down
    )
}

/// Text as lines, each one on its own.
fn lines_of(text: &str) -> Vec<String> {
    text.lines().map(str::to_string).collect()
}

#[cfg(test)]
mod tests {
    use nixxa_contracts::{
        AccountRef, Action, ActionId, ActionRequest, KnowledgeEntry, NetRequest, NetResult, Observation, Outcome,
        SandboxAction, SessionId, SessionInfo, Timestamp, WorkspaceInfo,
    };

    use super::*;
    use crate::app::tests::key;

    fn record() -> SessionRecord {
        let request = ActionRequest {
            id: ActionId::new("a1"),
            action: Action::Sandbox {
                action: SandboxAction::Exec {
                    command: "cargo test".into(),
                    cwd: None,
                    timeout_ms: None,
                    background: false,
                },
            },
            reason: Some("check it".into()),
        };
        let mut observation =
            Observation::new(ActionId::new("a1"), Outcome::Patched { diff: "-old\n+new\n".into(), hash: "h".into() });
        observation.network = vec![NetRequest {
            time: Timestamp(3),
            job: None,
            host: "crates.io".into(),
            port: 443,
            method: None,
            url: None,
            bytes_up: 1,
            bytes_down: 2,
            duration_ms: 3,
            result: NetResult::Allowed,
        }];
        SessionRecord {
            info: SessionInfo {
                id: SessionId::new("s1"),
                workspace: WorkspaceInfo { name: "demo".into(), root: std::env::temp_dir() },
                account: AccountRef::new("anthropic", "default"),
                started_at: Timestamp(0),
                first_message: None,
            },
            messages: vec![
                Message::text(Role::User, "fix it", Timestamp(1)),
                Message::text(Role::System, "a note", Timestamp(2)),
                Message {
                    role: Role::Agent,
                    content: Content::Plan {
                        plan: nixxa_contracts::Plan {
                            summary: "the fix".into(),
                            steps: vec![PlanStep::Exec {
                                id: "s1".into(),
                                command: "cargo test".into(),
                                cwd: None,
                                timeout_ms: None,
                                expect: None,
                                expect_failure: false,
                            }],
                        },
                    },
                    at: Timestamp(2),
                },
            ],
            actions: vec![ActionRecord {
                request,
                verdict: Verdict::Allow,
                approved_by: Some(ApprovedBy::Auto),
                observation: Some(observation),
                checkpoint: Some(nixxa_contracts::CheckpointId::new("run-1.2")),
                at: Timestamp(3),
            }],
        }
    }

    fn lines(view: &ReplayView) -> Vec<String> {
        view.lines(1000).into_iter().map(|(_, line)| line).collect()
    }

    #[test]
    fn the_timeline_has_messages_the_plan_and_the_action_with_its_approval_diff_and_network() {
        let view = ReplayView::new(record());
        // user, system, plan, action: four steps in time order.
        assert_eq!(view.len(), 4);
        let shown = lines(&view).join("\n");
        assert!(shown.contains("user ·"), "{shown}");
        assert!(shown.contains("fix it"));
        assert!(shown.contains("agent · plan"));
        assert!(shown.contains("run `cargo test`"), "the plan's step: {shown}");
        assert!(shown.contains("action a1"), "{shown}");
        assert!(shown.contains("approved by Auto"), "{shown}");
        assert!(shown.contains("checkpoint before it: run-1.2"), "{shown}");
        assert!(shown.contains("-old"), "the diff: {shown}");
        assert!(shown.contains("+new"));
        assert!(shown.contains("net crates.io:443"), "{shown}");
        assert!(shown.contains("why: check it"), "{shown}");
    }

    #[test]
    fn steps_move_and_stop_at_the_ends() {
        let mut view = ReplayView::new(record());
        assert_eq!(view.key(key(KeyCode::Char('j'))), ReplayKey::Nothing);
        assert_eq!(view.selected, 1);
        view.key(key(KeyCode::PageDown));
        assert_eq!(view.selected, 3, "stops at the last");
        view.key(key(KeyCode::Char('k')));
        assert_eq!(view.selected, 2);
        view.key(key(KeyCode::Home));
        assert_eq!(view.selected, 0);
        view.key(key(KeyCode::End));
        assert_eq!(view.selected, 3);
        assert_eq!(view.key(key(KeyCode::Esc)), ReplayKey::Close);
        assert_eq!(view.key(key(KeyCode::Char('q'))), ReplayKey::Close);
    }

    #[test]
    fn a_tall_timeline_keeps_the_chosen_step_in_view() {
        let mut view = ReplayView::new(record());
        for _ in 0..3 {
            view.key(key(KeyCode::Char('j')));
        }
        let window = view.lines(2);
        assert_eq!(window.len(), 2);
        let shown = window.iter().map(|(_, line)| line.as_str()).collect::<Vec<_>>().join("\n");
        assert!(shown.contains("action a1"), "{shown}");
        // A short timeline shows what there is.
        assert_eq!(ReplayView::new(record()).lines(0).len(), 1);
    }

    #[test]
    fn a_knowledge_record_shows_as_a_message_but_an_action_proposal_does_not() {
        let mut record = record();
        record.messages.push(Message {
            role: Role::Agent,
            content: Content::Action {
                request: ActionRequest {
                    id: ActionId::new("a2"),
                    action: Action::Knowledge {
                        action: nixxa_contracts::KnowledgeAction::Record {
                            source: nixxa_contracts::SourceId::new("mem"),
                            entry: KnowledgeEntry { title: "t".into(), body: "b".into(), tags: vec![] },
                        },
                    },
                    reason: None,
                },
            },
            at: Timestamp(4),
        });
        assert_eq!(ReplayView::new(record).len(), 4, "the proposal is shown with its action record");
    }
}
