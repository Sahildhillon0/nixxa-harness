//! The verify loop (#7, D-085, D-086): the confirmed checks run after a turn whose checkpoint
//! diff shows a change (a plan's included), through the gate, with output scrubbed and cut; a
//! failure gives the agent a fix turn, within a budget shared with wake-ups; the user writing
//! cancels a pending fix turn; the last result is always reported.

mod common;

use common::*;
use nixxa_contracts::{
    ApprovalMode, ChecksOutcome, Content, Event, Outcome, ProjectPolicy, Rule, RuleOrigin, RuleSource, SandboxAction,
};
use nixxa_controller::{CheckBudget, ControllerConfig, StillConfirmed};
use tokio::time::Duration;

fn checks(commands: &[&str]) -> Box<dyn FnOnce(&mut ControllerConfig)> {
    let commands: Vec<String> = commands.iter().map(|c| c.to_string()).collect();
    Box::new(move |config| config.checks = commands)
}

fn outcomes(rig: &Rig) -> Vec<ChecksOutcome> {
    rig.sink
        .all()
        .into_iter()
        .filter_map(|e| match e {
            Event::ChecksEnded { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect()
}

async fn until_ended(rig: &Rig, n: usize) {
    rig.sink
        .wait(&format!("{n} ends of the checks"), |events| {
            events.iter().filter(|e| matches!(e, Event::ChecksEnded { outcome, .. } if !matches!(outcome, ChecksOutcome::Fixing { .. }))).count() >= n
        })
        .await;
}

#[tokio::test]
async fn nothing_runs_without_confirmed_checks_or_without_a_change() {
    // No checks confirmed: a turn that writes runs none.
    let rig = Rig::start(Setup { steps: vec![vec![act("w1", write("a.rs", "x"))]], ..Setup::default() }).await;
    rig.turn("edit", 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.sink.count(|e| matches!(e, Event::CheckRun { .. })), 0);
    // Confirmed, but the turn only read, and ran a command that changed nothing: the checkpoint
    // diff decides, not the kinds of action taken.
    let rig = Rig::start(Setup {
        steps: vec![vec![act("r1", read("a.rs")), act("x1", exec("ls"))]],
        configure: checks(&["cargo test"]),
        ..Setup::default()
    })
    .await;
    rig.turn("look", 1).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.sink.count(|e| matches!(e, Event::CheckRun { .. })), 0, "{:#?}", rig.sink.all());
}

#[tokio::test]
async fn a_change_by_a_command_counts_and_green_is_reported_to_the_user_and_the_agent() {
    // Not a write action: a command that changed a file (the checkpoint diff decides).
    let rig = Rig::start(Setup {
        steps: vec![vec![act("x1", exec("touch a.rs"))]],
        configure: checks(&["cargo test", "cargo clippy"]),
        ..Setup::default()
    })
    .await;
    rig.say("format it").await;
    until_ended(&rig, 1).await;
    assert_eq!(outcomes(&rig), [ChecksOutcome::Green]);
    assert_eq!(rig.sandbox.execs(), ["touch a.rs", "cargo test", "cargo clippy"]);
    let record = rig.store.record();
    assert!(record.messages.iter().any(
        |m| matches!(&m.content, Content::Text { text } if text.contains("all passed: cargo test, cargo clippy"))
    ));
}

#[tokio::test]
async fn an_approved_plan_that_changed_files_is_checked_too() {
    let rig = Rig::start(Setup {
        steps: vec![vec![plan(vec![patch_step("s1", "a.rs", "h1")])]],
        configure: checks(&["cargo test"]),
        mode: Some(ApprovalMode::Plan),
        ..Setup::default()
    })
    .await;
    rig.say("fix").await;
    until_ended(&rig, 1).await;
    assert_eq!(outcomes(&rig), [ChecksOutcome::Green]);
}

#[tokio::test]
async fn a_failure_gets_a_fix_turn_with_the_output_and_green_ends_the_loop() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[101, 0], "test parse ... FAILED\nassertion failed: left == right");
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![vec![act("w1", write("a.rs", "x"))], vec![], vec![act("w2", write("a.rs", "y"))]],
        configure: checks(&["cargo test"]),
        ..Setup::default()
    })
    .await;
    rig.say("change it").await;
    until_ended(&rig, 1).await;
    assert_eq!(
        outcomes(&rig),
        [ChecksOutcome::Fixing { failing: vec!["cargo test".into()], left: 5 }, ChecksOutcome::Green]
    );
    // The fix turn opened with the failure, its exit and its output.
    let fix = rig.brain.contexts.lock().unwrap()[2].clone();
    let note = fix.messages.iter().rev().find_map(|m| match &m.content {
        Content::Text { text } if text.contains("these failed") => Some(text.clone()),
        _ => None,
    });
    let note = note.expect("the failure note");
    assert!(
        note.contains("`cargo test` (exit 101):\ntest parse ... FAILED") && note.contains("fix turn 1 of at most 5"),
        "{note}"
    );
}

#[tokio::test]
async fn a_spent_budget_stops_the_loop_and_says_so() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[1], "still broken");
    let writes = (0..5).map(|n| vec![act(&format!("w{n}"), write("a.rs", "x"))]).collect::<Vec<_>>();
    let mut steps = Vec::new();
    for write in writes {
        steps.push(write);
        steps.push(vec![]);
    }
    let rig = Rig::start(Setup {
        sandbox,
        steps,
        configure: Box::new(|config| {
            config.checks = vec!["cargo test".into()];
            config.check_budget = CheckBudget { fix_turns: 2, ..CheckBudget::default() };
        }),
        ..Setup::default()
    })
    .await;
    rig.say("change it").await;
    until_ended(&rig, 1).await;
    let last = outcomes(&rig).pop().unwrap();
    assert!(
        matches!(&last, ChecksOutcome::StillFailing { why, .. } if why.contains("budget of 2 fix turns")),
        "{last:?}"
    );
    assert_eq!(rig.sink.count(|e| matches!(e, Event::TurnDone { .. })), 3, "the user's turn and two fix turns");
    let record = rig.store.record();
    assert!(
        record
            .messages
            .iter()
            .any(|m| matches!(&m.content, Content::Text { text } if text.contains("No fix turn follows")))
    );
}

#[tokio::test]
async fn the_agent_giving_up_ends_the_loop() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[1], "broken");
    let rig = Rig::start(Setup {
        sandbox,
        // The fix turn changes nothing.
        steps: vec![vec![act("w1", write("a.rs", "x"))], vec![], vec![act("r1", read("a.rs"))]],
        configure: checks(&["cargo test"]),
        ..Setup::default()
    })
    .await;
    rig.say("change it").await;
    until_ended(&rig, 1).await;
    let last = outcomes(&rig).pop().unwrap();
    assert!(
        matches!(&last, ChecksOutcome::StillFailing { why, .. } if why.contains("without changing a file")),
        "{last:?}"
    );
}

#[tokio::test]
async fn the_user_writing_cancels_a_pending_fix_turn_and_the_agent_still_gets_the_failures() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[1], "broken");
    sandbox.slow.lock().unwrap().push("slow write".into());
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![vec![act("w1", write("a.rs", "x"))]],
        configure: checks(&["cargo test"]),
        ..Setup::default()
    })
    .await;
    // Both messages are in before the first turn ends, so the second is waiting when the checks fail.
    rig.say("change it").await;
    rig.say("actually, stop").await;
    rig.sink.wait_turns(2).await;
    let outcomes = outcomes(&rig);
    assert!(
        matches!(outcomes.last(), Some(ChecksOutcome::StillFailing { why, .. }) if why.contains("you wrote")),
        "{outcomes:?}"
    );
    let record = rig.store.record();
    let texts: Vec<&str> = record
        .messages
        .iter()
        .filter_map(|m| match &m.content {
            Content::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let note = texts.iter().position(|t| t.contains("No fix turn started")).expect("the failures, kept");
    let user = texts.iter().position(|t| *t == "actually, stop").unwrap();
    assert!(note < user, "the failures come before the user's message: {texts:#?}");
}

#[tokio::test]
async fn the_gate_applies_to_checks_and_their_output_is_scrubbed_and_cut() {
    let sandbox = FakeSandbox::new();
    let long: String = (0..400).map(|n| format!("line {n}\n")).collect();
    sandbox.script("cargo test", &[1], &format!("AKIAIOSFODNN7EXAMPLE leaked\n{long}"));
    let mut policy = ProjectPolicy::default();
    policy.deny_commands.push(Rule {
        pattern: "npm publish".into(),
        source: RuleSource { file: "AGENTS.md".into(), line: 2, origin: RuleOrigin::Project },
    });
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![vec![act("w1", write("a.rs", "x"))], vec![], vec![act("r1", read("a.rs"))]],
        configure: Box::new(move |config| {
            config.checks = vec!["npm publish".into(), "cargo test".into()];
            config.policy = policy;
        }),
        ..Setup::default()
    })
    .await;
    rig.say("change it").await;
    until_ended(&rig, 1).await;
    assert!(!rig.sandbox.execs().contains(&"npm publish".to_string()), "refused by the policy, never run");
    let runs: Vec<(Option<i32>, String)> = rig
        .sink
        .all()
        .into_iter()
        .filter_map(|e| match e {
            Event::CheckRun { exit_code, output, .. } => Some((exit_code, output)),
            _ => None,
        })
        .collect();
    assert!(runs[0].0.is_none() && runs[0].1.contains("refused by the project policy"), "{runs:?}");
    assert!(!runs[1].1.contains("IOSFODNN7") && runs[1].1.contains("‹secret:aws-access-key#"), "{}", runs[1].1);
    assert!(runs[1].1.contains("lines left out"), "cut");
    assert!(!rig.brain.seen().contains("IOSFODNN7"), "nor in the fix note");
}

#[tokio::test]
async fn fix_turns_count_toward_the_wake_up_cap_so_they_never_chain() {
    // A job the agent waits on ends after a fix turn: with one unprompted turn already spent on
    // the fix, the job's end may not start another.
    let sandbox = FakeSandbox::with_job_delay(Duration::from_millis(300));
    sandbox.script("cargo test", &[1, 0], "broken");
    let rig = Rig::start(Setup {
        sandbox,
        steps: vec![
            vec![
                act(
                    "b1",
                    SandboxAction::Exec {
                        command: "cargo build".into(),
                        cwd: None,
                        timeout_ms: None,
                        background: true,
                    },
                ),
                act("w1", write("a.rs", "x")),
            ],
            vec![],
            vec![act("w2", write("a.rs", "y"))],
        ],
        configure: Box::new(|config| {
            config.checks = vec!["cargo test".into()];
            config.max_wakes = 1;
        }),
        ..Setup::default()
    })
    .await;
    rig.say("build and change").await;
    until_ended(&rig, 1).await;
    rig.sink.wait("the job's end", |events| events.iter().any(|e| matches!(e, Event::JobFinished { .. }))).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(rig.sink.count(|e| matches!(e, Event::WakeUp { .. })), 0, "{:#?}", rig.sink.all());
    let finished = rig.sink.finished();
    assert!(finished.iter().all(|o| !matches!(o.outcome, Outcome::Denied { .. })));
}

/// Stage 8's exit criterion, end to end: in Plan, the agent reads, proposes one plan, which is
/// approved once and run; the checks then run and fail; the fix turn (still planning) proposes a
/// fix, approved and run; the checks pass, and it ends green.
#[tokio::test]
async fn stage_eight_plan_approved_once_then_checks_fixed_within_the_budget_end_green() {
    let sandbox = FakeSandbox::new();
    sandbox.script("cargo test", &[101, 0], "test parse ... FAILED");
    let rig = Rig::start(Setup {
        sandbox,
        mode: Some(ApprovalMode::Plan),
        configure: checks(&["cargo test"]),
        steps: vec![
            vec![act("r1", read("a.rs"))],
            vec![plan(vec![patch_step("s1", "a.rs", "h1"), exec_step("s2", "cargo build", false)])],
            vec![],
            // The fix turn: read again (the hash changed), plan the fix.
            vec![act("r2", read("a.rs"))],
            vec![plan(vec![patch_step("f1", "a.rs", "h2")])],
        ],
        ..Setup::default()
    })
    .await;
    rig.say("make parse handle empty input").await;
    until_ended(&rig, 1).await;
    assert_eq!(rig.approvals.plans_asked.lock().unwrap().len(), 2, "each plan approved once");
    assert!(rig.approvals.asked.lock().unwrap().is_empty(), "no per-step prompt");
    assert_eq!(
        outcomes(&rig),
        [ChecksOutcome::Fixing { failing: vec!["cargo test".into()], left: 5 }, ChecksOutcome::Green]
    );
    let patched = rig.sandbox.ran().iter().filter(|a| matches!(a, SandboxAction::Patch { .. })).count();
    assert_eq!(patched, 2);
    assert!(rig.brain.contexts.lock().unwrap().iter().all(|c| c.planning), "the fix turn planned too");
}

/// What the agent's turn did to the scripts behind the checks is found only after the turn, by
/// the harness: the controller asks whether the confirmation still holds right before the checks
/// run. Here it doesn't (the agent rewrote `scripts.test` in the turn): nothing runs, the user is
/// told, and the checks stay off for later turns until confirmed again.
#[tokio::test]
async fn checks_whose_confirmation_no_longer_holds_never_run() {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
    let seen = asked.clone();
    let rig = Rig::start(Setup {
        steps: vec![vec![act("w1", write("package.json", "{}"))], vec![], vec![act("w2", write("a.js", "x"))], vec![]],
        configure: Box::new(move |config| {
            config.checks = vec!["npm test".into()];
            config.checks_still_confirmed = Some(StillConfirmed(std::sync::Arc::new(move |commands: &[String]| {
                seen.lock().unwrap().push(commands.to_vec());
                false
            })));
        }),
        ..Setup::default()
    })
    .await;
    rig.turn("change the scripts", 1).await;
    rig.sink
        .wait("the refusal", |events| {
            events.iter().any(|e| matches!(e, Event::Error { message, .. } if message.contains("Confirm them again")))
        })
        .await;
    rig.turn("again", 2).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(rig.sink.count(|e| matches!(e, Event::CheckRun { .. })), 0, "{:#?}", rig.sink.all());
    assert_eq!(rig.sandbox.execs(), Vec::<String>::new(), "npm test never ran");
    assert_eq!(*asked.lock().unwrap(), [vec!["npm test".to_string()]], "asked once; off after that");
}

#[tokio::test]
async fn checks_whose_confirmation_still_holds_run() {
    let rig = Rig::start(Setup {
        steps: vec![vec![act("w1", write("a.rs", "x"))]],
        configure: Box::new(|config| {
            config.checks = vec!["cargo test".into()];
            config.checks_still_confirmed = Some(StillConfirmed(std::sync::Arc::new(|_: &[String]| true)));
        }),
        ..Setup::default()
    })
    .await;
    rig.say("edit").await;
    until_ended(&rig, 1).await;
    assert_eq!(outcomes(&rig), [ChecksOutcome::Green]);
}
