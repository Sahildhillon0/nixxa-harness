//! The worktree review (`ctrl-r`, Stage 13, D-150): each worktree an agent worked in, what
//! changed there, the checks of the tab working there, and the whole diff on request. Merging
//! or removing one is the user's decision, asked once more before it runs.
//!
//! No I/O here: reading and merging are effects the TUI loop carries out with
//! [`crate::worktree`], and their results come back as UI events.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::policy_view::Tone;
use crate::worktree::Worktree;

/// One worktree as the review shows it.
#[derive(Debug, Clone)]
pub(crate) struct WorktreeRow {
    pub worktree: Worktree,
    /// What changed there, one line.
    pub stat: String,
    /// The checks of the tab working there, if one is.
    pub checks: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    Merge,
    Remove,
}

/// What a key in the review asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorktreeKey {
    Nothing,
    Close,
    ReadDiff(Worktree),
    Merge(Worktree),
    Remove(Worktree),
}

/// The review's state.
#[derive(Debug, Default)]
pub(crate) struct WorktreeView {
    pub(crate) rows: Vec<WorktreeRow>,
    pub(crate) selected: usize,
    /// What the last action said, and whether it worked.
    pub(crate) message: Option<(String, bool)>,
    /// A merge or remove waiting for `y`.
    pub(crate) confirm: Option<Action>,
    /// A diff being read: its lines, and how far down it is scrolled.
    pub(crate) diff: Option<(Vec<String>, usize)>,
}

impl WorktreeView {
    /// The rows arrived (or why they couldn't).
    pub(crate) fn loaded(&mut self, result: Result<Vec<WorktreeRow>, String>) {
        match result {
            Ok(rows) => {
                self.rows = rows;
                self.selected = self.selected.min(self.rows.len().saturating_sub(1));
            }
            Err(why) => self.message = Some((why, false)),
        }
    }

    /// A diff arrived for the worktree at `path`.
    pub(crate) fn diff_loaded(&mut self, path: &std::path::Path, result: Result<String, String>) {
        match result {
            Ok(text) => self.diff = Some((text.lines().map(str::to_string).collect(), 0)),
            Err(why) => {
                let _ = path;
                self.message = Some((why, false));
            }
        }
    }

    /// A merge or remove ended (or why it didn't); the rows are listed again after one that did.
    pub(crate) fn changed(&mut self, result: Result<String, String>) {
        self.message = Some(match result {
            Ok(said) => (said, true),
            Err(why) => (why, false),
        });
    }

    fn selected_row(&self) -> Option<&WorktreeRow> {
        self.rows.get(self.selected)
    }

    /// A key while the review is open.
    pub(crate) fn key(&mut self, key: KeyEvent) -> WorktreeKey {
        if let Some((lines, scroll)) = &mut self.diff {
            match key.code {
                KeyCode::Esc | KeyCode::Char('d') => self.diff = None,
                KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => *scroll = (*scroll + 1).min(lines.len().saturating_sub(1)),
                KeyCode::PageUp => *scroll = scroll.saturating_sub(20),
                KeyCode::PageDown => *scroll = (*scroll + 20).min(lines.len().saturating_sub(1)),
                _ => {}
            }
            return WorktreeKey::Nothing;
        }
        if self.confirm.is_some() {
            match key.code {
                KeyCode::Char('y') => {
                    let Some(action) = self.confirm.take() else { return WorktreeKey::Nothing };
                    let Some(row) = self.selected_row() else { return WorktreeKey::Nothing };
                    let worktree = row.worktree.clone();
                    return match action {
                        Action::Merge => WorktreeKey::Merge(worktree),
                        Action::Remove => WorktreeKey::Remove(worktree),
                    };
                }
                KeyCode::Char('n') | KeyCode::Esc => {
                    self.confirm = None;
                    return WorktreeKey::Nothing;
                }
                _ => return WorktreeKey::Nothing,
            }
        }
        let ctrl_r = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r');
        match key.code {
            KeyCode::Esc => WorktreeKey::Close,
            _ if ctrl_r => WorktreeKey::Close,
            KeyCode::Up | KeyCode::Char('k') if !self.rows.is_empty() => {
                self.selected = (self.selected + self.rows.len() - 1) % self.rows.len();
                WorktreeKey::Nothing
            }
            KeyCode::Down | KeyCode::Char('j') if !self.rows.is_empty() => {
                self.selected = (self.selected + 1) % self.rows.len();
                WorktreeKey::Nothing
            }
            KeyCode::Char('d') => match self.selected_row() {
                Some(row) => WorktreeKey::ReadDiff(row.worktree.clone()),
                None => WorktreeKey::Nothing,
            },
            KeyCode::Char('m') if self.selected_row().is_some() => {
                self.confirm = Some(Action::Merge);
                WorktreeKey::Nothing
            }
            KeyCode::Char('x') if self.selected_row().is_some() => {
                self.confirm = Some(Action::Remove);
                WorktreeKey::Nothing
            }
            _ => WorktreeKey::Nothing,
        }
    }

    /// What the review shows, line by line.
    pub(crate) fn lines(&self) -> Vec<(Tone, String)> {
        if let Some((lines, scroll)) = &self.diff {
            let mut out = vec![(Tone::Heading, "The worktree's whole diff".into())];
            out.extend(lines.iter().skip(*scroll).map(|line| (Tone::Plain, line.clone())));
            out.push((Tone::Dim, String::new()));
            out.push((Tone::Dim, "j/k scroll · d or esc back".into()));
            return out;
        }
        let mut out = vec![(Tone::Heading, "Worktrees (each an agent's own directory and branch)".into())];
        if self.rows.is_empty() {
            out.push((Tone::Dim, "None (yet): they start when you pick \"Sandbox in a new worktree\".".into()));
        }
        for (index, row) in self.rows.iter().enumerate() {
            let marker = if index == self.selected { "▸" } else { " " };
            let checks = row.checks.as_ref().map(|checks| format!(" · {checks}")).unwrap_or_default();
            out.push((Tone::Plain, format!("{marker} {}: {}{checks}", row.worktree.branch, row.stat)));
            out.push((Tone::Dim, format!("    {}", row.worktree.path.display())));
        }
        if let Some((said, ok)) = &self.message {
            out.push((Tone::Plain, String::new()));
            out.push((if *ok { Tone::Ok } else { Tone::Bad }, said.clone()));
        }
        out.push((Tone::Plain, String::new()));
        match self.confirm {
            Some(Action::Merge) => {
                out.push((Tone::Pending, "Merge it into the checked-out branch? y yes · n no".into()))
            }
            Some(Action::Remove) => out.push((
                Tone::Pending,
                "Remove the worktree and its branch (unmerged changes are lost)? y yes · n no".into(),
            )),
            None => out.push((Tone::Dim, "↑/↓ choose · d the whole diff · m merge · x remove · esc close".into())),
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::key;

    fn row(branch: &str) -> WorktreeRow {
        WorktreeRow {
            worktree: Worktree { branch: branch.into(), path: std::path::PathBuf::from(format!("/w/{branch}")) },
            stat: "1 file changed".into(),
            checks: None,
        }
    }

    #[test]
    fn the_list_moves_and_offers_the_diff_merge_and_remove() {
        let mut view = WorktreeView::default();
        view.loaded(Ok(vec![row("work-1"), row("work-2")]));
        assert_eq!(view.key(key(KeyCode::Down)), WorktreeKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('d'))), WorktreeKey::ReadDiff(row("work-2").worktree));
        // Merge asks first.
        assert_eq!(view.key(key(KeyCode::Char('m'))), WorktreeKey::Nothing);
        assert_eq!(view.confirm, Some(Action::Merge));
        assert_eq!(view.key(key(KeyCode::Char('y'))), WorktreeKey::Merge(row("work-2").worktree));
        // Remove too, and it can be turned down.
        assert_eq!(view.key(key(KeyCode::Char('x'))), WorktreeKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('n'))), WorktreeKey::Nothing);
        assert_eq!(view.confirm, None);
        assert_eq!(view.key(key(KeyCode::Esc)), WorktreeKey::Close);
    }

    #[test]
    fn a_diff_opens_and_scrolls() {
        let mut view = WorktreeView::default();
        view.diff_loaded(std::path::Path::new("/w"), Ok("a\nb\nc".into()));
        assert!(view.lines().iter().any(|(_, line)| line == "a"));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Down));
        assert_eq!(view.diff.as_ref().unwrap().1, 2);
        assert_eq!(view.lines().iter().filter(|(_, l)| l == "c").count(), 1);
        view.key(key(KeyCode::Esc));
        assert!(view.diff.is_none());
    }

    #[test]
    fn a_failed_action_is_shown_and_an_empty_list_says_so() {
        let mut view = WorktreeView::default();
        view.changed(Err("can't merge: conflict".into()));
        assert_eq!(view.message, Some(("can't merge: conflict".into(), false)));
        assert!(view.lines().iter().any(|(_, line)| line.contains("None (yet)")));
    }
}
