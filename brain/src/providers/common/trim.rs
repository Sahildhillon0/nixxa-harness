//! Keeping a request inside the context window, without a network call.
//!
//! The estimate is deliberately pessimistic: one token per three bytes of the JSON that is sent
//! (real tokenisers average closer to four).
//!
//! What goes, in order (the ladder OpenCode's compaction uses for a transcript that doesn't fit):
//! 1. the oldest exchanges' tool outputs are clipped to their start and end - the bulk of a
//!    context is what tools printed, while the task and the shape of the work stay;
//! 2. whole exchanges (a user message and everything up to the next one) are dropped oldest
//!    first, so a `tool_use` is never separated from its `tool_result`;
//! 3. if the newest exchange alone is too large (one agent turn can run for a long time with no
//!    new user message), it is cut inside itself at points where no call is left without its
//!    result.
//!
//! Only a newest message that can't fit even alone is an error.

use std::borrow::Cow;
use std::collections::HashSet;

use nixxa_contracts::{BrainError, Content, Message, Outcome, Role};
use serde_json::Value;

/// Bytes per token in the estimate.
const BYTES_PER_TOKEN: u64 = 3;

/// Characters kept of an old output's start and end: file names, symbols and errors usually
/// sit at one end, not in the middle.
const CLIP_HEAD: usize = 1_000;
const CLIP_TAIL: usize = 500;
/// The note a clipped output gets, and the room kept for it: an output shorter than both ends
/// and the note together would grow when clipped, so it isn't.
const CLIP_NOTE: usize = 64;

/// A conservative token estimate for anything that will be sent as JSON.
pub(crate) fn estimate(value: &Value) -> u64 {
    (value.to_string().len() as u64).div_ceil(BYTES_PER_TOKEN)
}

fn estimate_message(message: &Message) -> u64 {
    serde_json::to_string(&message.content).map_or(0, |json| json.len() as u64).div_ceil(BYTES_PER_TOKEN) + 4
}

fn total(conversation: &[Message]) -> u64 {
    conversation.iter().map(estimate_message).sum()
}

/// The messages to send (the conversation itself when nothing had to go), and whether anything
/// was left out or clipped, for the note the model gets about it.
#[derive(Debug)]
pub(crate) struct Fitted<'a> {
    pub(crate) messages: Cow<'a, [Message]>,
    pub(crate) trimmed: bool,
}

/// The conversation fitted into `budget` tokens (see the module's ladder), for a request sized
/// against a `window`-token context. `Err` only when the newest message can't fit, which no
/// trimming can fix; the error carries the window it was sized for.
pub(crate) fn fit<'a>(conversation: &'a [Message], budget: u64, window: u64) -> Result<Fitted<'a>, BrainError> {
    let mut left = total(conversation);
    if left <= budget {
        return Ok(Fitted { messages: Cow::Borrowed(conversation), trimmed: false });
    }
    let mut messages = conversation.to_vec();
    let mut clipped = false;

    // 1. The oldest exchanges' outputs, clipped: everything before the newest exchange stays
    // as it is, since the model is working with it now. Stops as soon as the estimate fits.
    let newest = starts(&messages).last().copied().unwrap_or(0);
    for message in messages.iter_mut().take(newest) {
        if left <= budget {
            break;
        }
        if let Some(shorter) = clip(message) {
            left -= estimate_message(message) - estimate_message(&shorter);
            *message = shorter;
            clipped = true;
        }
    }

    // 2. Whole exchanges, the oldest first.
    let starts = starts(&messages);
    let costs: Vec<u64> = messages.iter().map(estimate_message).collect();
    let mut left: u64 = costs.iter().sum();
    let mut kept = 0;
    while left > budget && kept + 1 < starts.len() {
        let end = starts[kept + 1];
        left -= costs[starts[kept]..end].iter().sum::<u64>();
        kept += 1;
    }
    if left <= budget {
        messages.drain(..starts[kept]);
        return Ok(Fitted { messages: Cow::Owned(messages), trimmed: clipped || kept > 0 });
    }

    // 3. The newest exchange is still too large: keep its longest tail that fits, beginning
    // only where the messages before it are self-contained.
    let base = starts[kept];
    let mut suffix = vec![0u64; messages.len() + 1];
    for i in (base..messages.len()).rev() {
        suffix[i] = suffix[i + 1] + costs[i];
    }
    // Calls before the cut that the kept part still has to answer.
    let mut open: HashSet<&str> = HashSet::new();
    for (i, message) in messages.iter().enumerate().skip(base) {
        if i > base
            && open.is_empty()
            && !matches!(message.content, Content::Observation { .. } | Content::Reasoning { .. })
            && suffix[i] <= budget
        {
            messages.drain(..i);
            return Ok(Fitted { messages: Cow::Owned(messages), trimmed: true });
        }
        match &message.content {
            Content::Action { request } => {
                open.insert(request.id.as_str());
            }
            Content::Observation { observation } => {
                open.remove(observation.action_id.as_str());
            }
            _ => {}
        }
    }
    Err(BrainError::ContextTooLarge { window: Some(window) })
}

/// The index where each exchange starts: every message the user typed, and 0 when the first
/// message isn't one (a resumed conversation's first entry can be anything).
fn starts(conversation: &[Message]) -> Vec<usize> {
    let mut starts: Vec<usize> = conversation
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == Role::User && matches!(m.content, Content::Text { .. }))
        .map(|(i, _)| i)
        .collect();
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts
}

/// The message with its output clipped to [`CLIP_HEAD`] characters of its start and
/// [`CLIP_TAIL`] of its end, when it is an observation long enough to be worth it.
fn clip(message: &Message) -> Option<Message> {
    let Content::Observation { observation } = &message.content else { return None };
    let mut any = false;
    let mut cut = |text: &str| match cut_text(text) {
        Some(shorter) => {
            any = true;
            shorter
        }
        None => text.to_string(),
    };
    let outcome = match &observation.outcome {
        Outcome::Text { content } => Outcome::Text { content: cut(content) },
        Outcome::Exec { exit_code, stdout, stderr } => {
            Outcome::Exec { exit_code: *exit_code, stdout: cut(stdout), stderr: cut(stderr) }
        }
        Outcome::File { content, hash } => Outcome::File { content: cut(content), hash: hash.clone() },
        Outcome::Patched { diff, hash } => Outcome::Patched { diff: cut(diff), hash: hash.clone() },
        other => other.clone(),
    };
    if !any {
        return None;
    }
    let mut observation = observation.clone();
    observation.outcome = outcome;
    Some(Message { content: Content::Observation { observation }, ..message.clone() })
}

/// `text` shortened to its start and end, when that and the note are shorter than the whole;
/// the middle is a note saying how much went.
fn cut_text(text: &str) -> Option<String> {
    let length = text.chars().count();
    if length <= CLIP_HEAD + CLIP_TAIL + CLIP_NOTE {
        return None;
    }
    let head: String = text.chars().take(CLIP_HEAD).collect();
    let tail: String = text.chars().skip(length - CLIP_TAIL).collect();
    let left = length - CLIP_HEAD - CLIP_TAIL;
    Some(format!("{head}\n…[{left} characters left out]…\n{tail}"))
}

#[cfg(test)]
mod tests {
    use nixxa_contracts::{ActionId, Observation, Timestamp};

    use super::*;

    const WINDOW: u64 = 32_768;

    fn user(text: &str) -> Message {
        Message::text(Role::User, text, Timestamp(0))
    }

    fn agent(text: &str) -> Message {
        Message::text(Role::Agent, text, Timestamp(0))
    }

    fn call(id: &str) -> Message {
        let request = nixxa_contracts::ActionRequest {
            id: ActionId::new(id),
            action: nixxa_contracts::Action::Sandbox {
                action: nixxa_contracts::SandboxAction::ReadFile { path: "a.rs".into() },
            },
            reason: None,
        };
        Message { role: Role::Agent, content: Content::Action { request }, at: Timestamp(0) }
    }

    fn result(id: &str, size: usize) -> Message {
        let observation = Observation::new(ActionId::new(id), Outcome::Text { content: "x".repeat(size) });
        Message { role: Role::Observation, content: Content::Observation { observation }, at: Timestamp(0) }
    }

    fn sent<'a>(fitted: &'a Fitted) -> &'a [Message] {
        fitted.messages.as_ref()
    }

    #[test]
    fn nothing_is_trimmed_when_it_fits() {
        let conversation = vec![user("a"), agent("b"), user("c")];
        let fitted = fit(&conversation, total(&conversation), WINDOW).unwrap();
        assert_eq!(sent(&fitted), conversation.as_slice());
        assert!(!fitted.trimmed);
        assert!(matches!(fitted.messages, Cow::Borrowed(_)), "fits: nothing is copied");
    }

    #[test]
    fn the_oldest_whole_exchanges_go_first() {
        let conversation = vec![
            user("first"),
            agent("x".repeat(3000).as_str()),
            user("second"),
            result("t1", 3000),
            user("third"),
            agent("short"),
        ];
        let newest = total(&conversation[4..]);
        let fitted = fit(&conversation, newest, WINDOW).unwrap();
        assert_eq!(sent(&fitted), &conversation[4..]);
        assert!(fitted.trimmed);
        let fitted = fit(&conversation, newest + total(&conversation[2..4]), WINDOW).unwrap();
        // The second exchange is kept (its output clipped, since clipping comes first), and
        // the first is gone.
        assert_eq!(fitted.messages[0], conversation[2]);
        assert_eq!(fitted.messages.len(), 4);
        assert_eq!(&fitted.messages[2..], &conversation[4..]);
    }

    #[test]
    fn an_old_output_is_clipped_before_its_exchange_is_dropped() {
        let conversation = vec![user("first"), agent("reading"), result("t1", 30_000), user("second"), agent("done")];
        let newest = total(&conversation[3..]);
        // Far too small for the first exchange whole, but enough for it clipped.
        let fitted = fit(&conversation, newest + 800, WINDOW).unwrap();
        assert_eq!(fitted.messages.len(), conversation.len(), "the exchange stays");
        assert!(fitted.trimmed);
        let Content::Observation { observation } = &fitted.messages[2].content else { panic!("still a result") };
        let Outcome::Text { content } = &observation.outcome else { panic!("still text") };
        assert!(content.contains("characters left out") && content.len() < 30_000, "{} bytes", content.len());
        // The newest exchange is never clipped: it is what the model is working with.
        assert_eq!(&fitted.messages[3..], &conversation[3..]);
    }

    #[test]
    fn a_tool_result_is_never_kept_without_its_exchange() {
        let conversation = vec![user("go"), agent("calling"), result("t1", 9000), user("next")];
        let fitted = fit(&conversation, total(&conversation[3..]), WINDOW).unwrap();
        assert_eq!(sent(&fitted), &conversation[3..], "the call and its result go together");
    }

    #[test]
    fn the_newest_exchange_is_cut_at_a_whole_step() {
        // One turn with two steps; only the second step fits.
        let conversation = vec![user("go"), agent("first"), result("t1", 9000), agent("second"), result("t2", 300)];
        let only_the_second = total(&conversation[3..]);
        assert_eq!(sent(&fit(&conversation, only_the_second, WINDOW).unwrap()), &conversation[3..]);
        // A cut before the first result would leave it without its call.
        assert_eq!(sent(&fit(&conversation, total(&conversation[2..]), WINDOW).unwrap()), &conversation[3..]);
    }

    #[test]
    fn a_cut_waits_for_every_parallel_call() {
        let conversation =
            vec![user("go"), call("c1"), call("c2"), result("c1", 50), result("c2", 50), call("c3"), result("c3", 100)];
        let from_c3 = total(&conversation[5..]);
        assert_eq!(
            sent(&fit(&conversation, from_c3, WINDOW).unwrap()),
            &conversation[5..],
            "c2's result is before c3's call"
        );
        // Between the parallel calls nothing fits a cut: c1 would lose its result.
        assert_eq!(sent(&fit(&conversation, total(&conversation[4..]), WINDOW).unwrap()), &conversation[5..]);
    }

    #[test]
    fn too_large_even_alone_is_an_error_that_says_the_window() {
        let conversation = vec![user("hi"), result("t1", 100_000)];
        let err = fit(&conversation, 100, WINDOW).unwrap_err();
        assert_eq!(err, BrainError::ContextTooLarge { window: Some(WINDOW) });
        assert!(err.to_string().contains("32768") && err.to_string().contains("raise"), "{err}");
    }

    #[test]
    fn the_estimate_is_pessimistic() {
        let value = serde_json::json!({ "text": "x".repeat(400) });
        assert!(estimate(&value) >= 400 / 3);
    }
}
