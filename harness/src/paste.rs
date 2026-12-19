//! Pastes on Windows (D-185): the console has no bracketed paste, so a paste reaches crossterm
//! as one key press per character, each line break as `Enter`, and every pasted line would be
//! sent as a message of its own. [`Keys`] wraps the terminal's events: a burst of text keys
//! arriving faster than anyone types (each within [`BURST_GAP`] of the last) that holds a line
//! break is turned back into one [`Event::Paste`]. A burst without a line break goes through as
//! the keys it was, so nothing about typing changes. Elsewhere the terminal marks pastes itself
//! (bracketed paste) and the events pass through untouched.

use std::collections::VecDeque;
use std::io;
#[cfg(windows)]
use std::time::Duration;

use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;

/// The longest gap between two keys of one paste. A pasted burst comes in microseconds apart;
/// typing, even key repeat, is tens of milliseconds apart.
#[cfg(windows)]
const BURST_GAP: Duration = Duration::from_millis(10);

/// The terminal's events, with Windows pastes put back together.
pub(crate) struct Keys {
    stream: EventStream,
    pending: VecDeque<io::Result<Event>>,
}

impl Keys {
    pub(crate) fn new() -> Self {
        Self { stream: EventStream::new(), pending: VecDeque::new() }
    }

    /// The next event; `None` when the terminal's events end.
    pub(crate) async fn next(&mut self) -> Option<io::Result<Event>> {
        if let Some(event) = self.pending.pop_front() {
            return Some(event);
        }
        let first = self.stream.next().await?;
        #[cfg(windows)]
        if let Ok(Event::Key(key)) = &first {
            if is_text(key) {
                let mut burst = vec![*key];
                loop {
                    match tokio::time::timeout(BURST_GAP, self.stream.next()).await {
                        Ok(Some(Ok(Event::Key(key)))) if is_text(&key) => burst.push(key),
                        Ok(Some(other)) => {
                            self.pending.push_back(other);
                            break;
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
                let mut events = coalesce(burst).into_iter().map(Ok).collect::<VecDeque<_>>();
                events.append(&mut self.pending);
                self.pending = events;
                return self.pending.pop_front();
            }
        }
        Some(first)
    }
}

/// A key that types text: a character (shifted or not), `Enter` or `Tab`, pressed or released.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_text(key: &KeyEvent) -> bool {
    let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
    plain && matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Tab)
}

/// A burst of text keys as events: one paste when it holds a line break and more than one key
/// press, else the keys themselves.
#[cfg_attr(not(windows), allow(dead_code))]
fn coalesce(burst: Vec<KeyEvent>) -> Vec<Event> {
    let pressed: Vec<&KeyEvent> = burst.iter().filter(|key| key.kind != KeyEventKind::Release).collect();
    let breaks = pressed.iter().any(|key| key.code == KeyCode::Enter);
    if !breaks || pressed.len() < 2 {
        return burst.into_iter().map(Event::Key).collect();
    }
    let text = pressed
        .iter()
        .filter_map(|key| match key.code {
            KeyCode::Char(c) => Some(c),
            KeyCode::Enter => Some('\n'),
            KeyCode::Tab => Some('\t'),
            _ => None,
        })
        .collect();
    vec![Event::Paste(text)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn release(code: KeyCode) -> KeyEvent {
        KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release)
    }

    fn typed(text: &str) -> Vec<KeyEvent> {
        text.chars()
            .flat_map(|c| {
                let code = if c == '\n' { KeyCode::Enter } else { KeyCode::Char(c) };
                [press(code), release(code)]
            })
            .collect()
    }

    #[test]
    fn a_burst_with_line_breaks_is_one_paste() {
        assert_eq!(
            coalesce(typed("first line\nsecond\n\tthird")),
            vec![Event::Paste("first line\nsecond\n\tthird".into())]
        );
        let mut shifted = typed("a");
        shifted.push(KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT));
        shifted.extend(typed("\n"));
        assert_eq!(coalesce(shifted), vec![Event::Paste("aB\n".into())]);
    }

    #[test]
    fn keys_without_a_line_break_stay_keys() {
        let keys = typed("abc");
        assert_eq!(coalesce(keys.clone()), keys.into_iter().map(Event::Key).collect::<Vec<_>>());
    }

    #[test]
    fn a_lone_enter_is_still_enter() {
        let keys = typed("\n");
        assert_eq!(coalesce(keys.clone()), keys.into_iter().map(Event::Key).collect::<Vec<_>>());
    }

    #[test]
    fn only_plain_typing_keys_make_a_burst() {
        assert!(is_text(&press(KeyCode::Char('x'))));
        assert!(is_text(&KeyEvent::new(KeyCode::Char('X'), KeyModifiers::SHIFT)));
        assert!(is_text(&press(KeyCode::Enter)));
        assert!(!is_text(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)));
        assert!(!is_text(&KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT)));
        assert!(!is_text(&press(KeyCode::Up)));
    }
}
