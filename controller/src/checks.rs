//! The verify loop (#7, D-084, D-085) apart from running it: the budget, how a check's output is
//! cut for the agent, and what the agent is told.

use std::time::{Duration, Instant};

/// How much one loop of checks and fix turns may take, after the turn that started it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckBudget {
    /// Fix turns.
    pub fix_turns: u32,
    /// Wall time from the first run of the checks.
    pub wall: Duration,
    /// Tokens the fix turns may use (input and output), from `Usage`.
    pub tokens: u64,
}

impl Default for CheckBudget {
    /// Five fix turns, 15 minutes, 500,000 tokens.
    fn default() -> Self {
        Self { fix_turns: 5, wall: Duration::from_secs(15 * 60), tokens: 500_000 }
    }
}

/// One loop's spend so far: from a turn that changed files to green, the budget spent, or the
/// user writing.
#[derive(Debug, Default)]
pub(crate) struct Spend {
    /// Fix turns started.
    pub(crate) fix_turns: u32,
    /// When the checks first ran in this loop.
    pub(crate) started: Option<Instant>,
    /// Tokens the fix turns used.
    pub(crate) tokens: u64,
}

impl Spend {
    /// Why another fix turn can't start, if it can't.
    pub(crate) fn spent(&self, budget: &CheckBudget, now: Instant) -> Option<String> {
        if self.fix_turns >= budget.fix_turns {
            return Some(format!("the budget of {} fix turns is spent", budget.fix_turns));
        }
        if self.started.is_some_and(|started| now.duration_since(started) >= budget.wall) {
            return Some(format!("the loop's {} minutes are up", budget.wall.as_secs() / 60));
        }
        if self.tokens >= budget.tokens {
            return Some(format!("the fix turns used {} tokens, the budget is {}", self.tokens, budget.tokens));
        }
        None
    }
}

/// Lines of a check's output kept from its start (where the first errors are), and from its end
/// (the summary).
const HEAD_LINES: usize = 60;
const TAIL_LINES: usize = 30;
/// At most this many bytes of each part.
const PART_BYTES: usize = 6 * 1024;

/// `output` cut to its first and last lines, at line breaks, with what was left out counted.
pub(crate) fn cut(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let bounded = |part: &[&str]| -> String {
        let mut text = part.join("\n");
        if text.len() > PART_BYTES {
            let mut end = PART_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let end = text[..end].rfind('\n').unwrap_or(end);
            text.truncate(end);
            text.push_str("\n…");
        }
        text
    };
    if lines.len() <= HEAD_LINES + TAIL_LINES {
        return bounded(&lines);
    }
    let left = lines.len() - HEAD_LINES - TAIL_LINES;
    format!(
        "{}\n… {left} lines left out …\n{}",
        bounded(&lines[..HEAD_LINES]),
        bounded(&lines[lines.len() - TAIL_LINES..])
    )
}

/// One check's result, for the note to the agent.
#[derive(Debug, Clone)]
pub(crate) struct Ran {
    pub(crate) command: String,
    /// `None`: refused, or it never exited.
    pub(crate) exit_code: Option<i32>,
    /// Scrubbed and cut.
    pub(crate) output: String,
    pub(crate) passed: bool,
}

/// What the agent is told when checks fail: each failing one with its exit and output.
pub(crate) fn failures(ran: &[Ran]) -> String {
    let mut text = String::new();
    for check in ran.iter().filter(|check| !check.passed) {
        let exit = check.exit_code.map_or_else(|| "it didn't run to an exit".to_string(), |c| format!("exit {c}"));
        text.push_str(&format!("\n\n`{}` ({exit}):\n{}", check.command, check.output));
    }
    text
}

/// The commands of the failing checks.
pub(crate) fn failing(ran: &[Ran]) -> Vec<String> {
    ran.iter().filter(|check| !check.passed).map(|check| check.command.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_cut_to_its_start_and_end_at_line_breaks() {
        let short = "error: x\nwarning: y";
        assert_eq!(cut(short), short);
        let long: String = (0..500).map(|n| format!("line {n}\n")).collect();
        let shown = cut(&long);
        assert!(shown.starts_with("line 0\n"), "the first errors");
        assert!(shown.ends_with("line 499"), "the summary at the end");
        assert!(shown.contains("… 410 lines left out …"), "{shown}");
        let wide: String = (0..50).map(|_| "é".repeat(300) + "\n").collect();
        assert!(cut(&wide).len() < 2 * PART_BYTES + 100, "bounded in bytes, never splitting a character");
    }

    #[test]
    fn the_budget_counts_fix_turns_time_and_tokens() {
        let budget = CheckBudget { fix_turns: 2, wall: Duration::from_secs(60), tokens: 100 };
        let now = Instant::now();
        let mut spend = Spend { started: Some(now), ..Spend::default() };
        assert_eq!(spend.spent(&budget, now), None);
        spend.fix_turns = 2;
        assert!(spend.spent(&budget, now).unwrap().contains("2 fix turns"));
        spend.fix_turns = 0;
        assert!(spend.spent(&budget, now + Duration::from_secs(61)).unwrap().contains("minutes are up"));
        spend.tokens = 100;
        assert!(spend.spent(&budget, now).unwrap().contains("tokens"));
    }

    #[test]
    fn failures_name_each_failing_check_and_its_exit() {
        let ran = [
            Ran { command: "cargo test".into(), exit_code: Some(101), output: "boom".into(), passed: false },
            Ran { command: "cargo fmt".into(), exit_code: Some(0), output: String::new(), passed: true },
            Ran { command: "npm test".into(), exit_code: None, output: "refused".into(), passed: false },
        ];
        let text = failures(&ran);
        assert!(text.contains("`cargo test` (exit 101):\nboom"));
        assert!(text.contains("`npm test` (it didn't run to an exit)"));
        assert!(!text.contains("cargo fmt"));
        assert_eq!(failing(&ran), ["cargo test", "npm test"]);
    }
}
