//! The accounts screen (`ctrl-a`, D-106): every account with its model, what it has used and
//! whether sessions start with it; from here the user switches the session to another account,
//! makes one the default, pins one to this directory, renames or removes one, or adds one
//! (the setup screen). No I/O here: the TUI loop reads and changes the accounts, and feeds the
//! answers back.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use nixxa_contracts::AccountRef;

use crate::app::types_text;
use crate::wiring::{AccountRow, Overview};

/// What a key on the screen asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AccountsKey {
    Nothing,
    Close,
    /// Open the setup screen to add an account.
    Add,
    /// Think with this account in this session, from the next turn on.
    Switch(AccountRef),
    /// Start sessions with this account.
    MakeDefault(AccountRef),
    /// Pin this account to the directory Nixxa runs in; `None` unpins.
    Pin(Option<AccountRef>),
    Rename {
        account: AccountRef,
        label: String,
    },
    Remove(AccountRef),
    /// Open a local account's model profile (#13).
    EditProfile(AccountRef),
}

/// What the keys are doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Mode {
    List,
    /// Typing a new label for the selected account.
    Renaming(String),
    /// Asking before removing the selected account.
    ConfirmRemove,
}

/// The screen's state.
#[derive(Debug)]
pub(crate) struct AccountsView {
    /// `None` while loading; `Err` when the accounts couldn't be read.
    overview: Option<Result<Overview, String>>,
    pub(crate) selected: usize,
    /// The account the open session thinks with.
    pub(crate) in_use: Option<AccountRef>,
    /// The account a switch was sent for, until the session confirms it (D-104): it is about to
    /// be in use, so it can't be renamed or removed either.
    pub(crate) pending: Option<AccountRef>,
    pub(crate) mode: Mode,
    /// What the last change did, or why it failed (`false`).
    pub(crate) message: Option<(String, bool)>,
}

impl AccountsView {
    pub(crate) fn new(in_use: Option<AccountRef>) -> Self {
        Self { overview: None, selected: 0, in_use, pending: None, mode: Mode::List, message: None }
    }

    /// The accounts arrived, or why not. The selection stays on the same account if it can.
    pub(crate) fn listed(&mut self, result: Result<Overview, String>) {
        // The first time, the account in use; after a change, the one that was selected.
        let was = if self.overview.is_none() { self.in_use.clone() } else { self.selected_account() };
        self.overview = Some(result);
        if let Some(was) = was {
            if let Some(i) = self.rows().iter().position(|r| r.info.account == was) {
                self.selected = i;
            }
        }
        self.selected = self.selected.min(self.rows().len().saturating_sub(1));
    }

    pub(crate) fn loading(&self) -> bool {
        self.overview.is_none()
    }

    pub(crate) fn error(&self) -> Option<&str> {
        match &self.overview {
            Some(Err(why)) => Some(why),
            _ => None,
        }
    }

    pub(crate) fn rows(&self) -> &[AccountRow] {
        match &self.overview {
            Some(Ok(overview)) => &overview.rows,
            _ => &[],
        }
    }

    pub(crate) fn overview(&self) -> Option<&Overview> {
        self.overview.as_ref().and_then(|o| o.as_ref().ok())
    }

    fn selected_row(&self) -> Option<&AccountRow> {
        self.rows().get(self.selected)
    }

    fn selected_account(&self) -> Option<AccountRef> {
        self.selected_row().map(|r| r.info.account.clone())
    }

    fn refuse(&mut self, why: impl Into<String>) -> AccountsKey {
        self.message = Some((why.into(), false));
        AccountsKey::Nothing
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> AccountsKey {
        match &mut self.mode {
            Mode::Renaming(label) => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::List,
                    KeyCode::Backspace => {
                        label.pop();
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => label.clear(),
                    KeyCode::Enter => {
                        let label = label.trim().to_string();
                        self.mode = Mode::List;
                        let Some(account) = self.selected_account() else { return AccountsKey::Nothing };
                        if label.is_empty() || label == account.account {
                            return AccountsKey::Nothing;
                        }
                        return AccountsKey::Rename { account, label };
                    }
                    KeyCode::Char(c) if types_text(&key) && label.chars().count() < 64 => label.push(c),
                    _ => {}
                }
                return AccountsKey::Nothing;
            }
            Mode::ConfirmRemove => {
                self.mode = Mode::List;
                return match (key.code, self.selected_account()) {
                    (KeyCode::Char('y' | 'Y'), Some(account)) => AccountsKey::Remove(account),
                    _ => AccountsKey::Nothing,
                };
            }
            Mode::List => {}
        }
        self.message = None;
        let Some(row) = self.selected_row().cloned() else {
            return match key.code {
                KeyCode::Esc => AccountsKey::Close,
                KeyCode::Char('a') => AccountsKey::Add,
                _ => AccountsKey::Nothing,
            };
        };
        let account = row.info.account.clone();
        let in_use = self.in_use.as_ref() == Some(&account);
        let pending = self.pending.as_ref() == Some(&account);
        match key.code {
            KeyCode::Esc => AccountsKey::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.selected = self.selected.saturating_sub(1);
                AccountsKey::Nothing
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.selected = (self.selected + 1).min(self.rows().len().saturating_sub(1));
                AccountsKey::Nothing
            }
            KeyCode::Char('a') => AccountsKey::Add,
            KeyCode::Char('e') if account.provider.as_str() == "local" => AccountsKey::EditProfile(account),
            KeyCode::Char('e') => {
                self.refuse("Only local models have a profile; hosted ones run as their provider sets.")
            }
            KeyCode::Enter if in_use => self.refuse(format!("This session already uses {account}.")),
            KeyCode::Enter if pending => self.refuse(format!("The session switches to {account} when its turn ends.")),
            KeyCode::Char('r' | 'x') if pending => self.refuse(format!(
                "The session switches to {account} when its turn ends: it can't be renamed or removed until then."
            )),
            KeyCode::Enter => AccountsKey::Switch(account),
            KeyCode::Char('d') if row.default => self.refuse(format!("Sessions already start with {account}.")),
            KeyCode::Char('d') => AccountsKey::MakeDefault(account),
            KeyCode::Char('p') if row.pinned_here => AccountsKey::Pin(None),
            KeyCode::Char('p') => AccountsKey::Pin(Some(account)),
            KeyCode::Char('r') if row.env => {
                self.refuse(format!("{account} comes from an environment variable and can't be renamed."))
            }
            // The session asks for its account's key by name on every request.
            KeyCode::Char('r') if in_use => {
                self.refuse(format!("This session uses {account}: switch to another account to rename it."))
            }
            KeyCode::Char('r') => {
                self.mode = Mode::Renaming(account.account);
                AccountsKey::Nothing
            }
            KeyCode::Char('x') if row.env => {
                self.refuse(format!("{account} comes from an environment variable: unset the variable to remove it."))
            }
            KeyCode::Char('x') if in_use => {
                self.refuse(format!("This session uses {account}: switch to another account first."))
            }
            KeyCode::Char('x') => {
                self.mode = Mode::ConfirmRemove;
                AccountsKey::Nothing
            }
            _ => AccountsKey::Nothing,
        }
    }
}

#[cfg(test)]
mod tests {
    use nixxa_contracts::{AccountInfo, AuthMethod};

    use super::*;
    use crate::app::tests::key;

    fn row(provider: &str, label: &str) -> AccountRow {
        AccountRow {
            info: AccountInfo {
                account: AccountRef::new(provider, label),
                method: AuthMethod::ApiKey,
                is_default: false,
                hint: Some("1234".into()),
            },
            model: Some("m".into()),
            usage: None,
            default: false,
            pinned_here: false,
            env: label == "env",
        }
    }

    fn view(rows: Vec<AccountRow>, in_use: &AccountRef) -> AccountsView {
        let mut view = AccountsView::new(Some(in_use.clone()));
        view.listed(Ok(Overview { rows, gone: vec![], problems: vec![] }));
        view
    }

    #[test]
    fn enter_switches_d_makes_default_p_pins_and_a_adds() {
        let (home, work) = (AccountRef::new("gemini", "home"), AccountRef::new("gemini", "work"));
        let mut rows = vec![row("gemini", "home"), row("gemini", "work")];
        rows[1].pinned_here = true;
        let mut view = view(rows, &home);
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Nothing, "the one in use");
        assert!(view.message.as_ref().is_some_and(|(m, ok)| m.contains("already uses") && !ok));
        view.key(key(KeyCode::Down));
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Switch(work.clone()));
        assert_eq!(view.key(key(KeyCode::Char('d'))), AccountsKey::MakeDefault(work.clone()));
        assert_eq!(view.key(key(KeyCode::Char('p'))), AccountsKey::Pin(None), "pinned here: p unpins");
        view.key(key(KeyCode::Up));
        assert_eq!(view.key(key(KeyCode::Char('p'))), AccountsKey::Pin(Some(home)));
        assert_eq!(view.key(key(KeyCode::Char('a'))), AccountsKey::Add);
        assert_eq!(view.key(key(KeyCode::Esc)), AccountsKey::Close);
    }

    #[test]
    fn rename_takes_a_label_and_remove_asks_first() {
        let home = AccountRef::new("gemini", "home");
        let mut view = view(vec![row("gemini", "home"), row("openai", "default")], &home);
        view.key(key(KeyCode::Char('r')));
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("to rename it")), "not the one in use");
        let mut view = self::view(vec![row("gemini", "home"), row("openai", "default")], &AccountRef::new("x", "y"));
        view.key(key(KeyCode::Char('r')));
        assert_eq!(view.mode, Mode::Renaming("home".into()));
        view.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for c in "job".chars() {
            view.key(key(KeyCode::Char(c)));
        }
        assert_eq!(view.key(key(KeyCode::Enter)), AccountsKey::Rename { account: home.clone(), label: "job".into() });

        let mut view = self::view(vec![row("gemini", "home"), row("openai", "default")], &home);
        assert_eq!(view.key(key(KeyCode::Char('x'))), AccountsKey::Nothing);
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("switch to another account first")));
        view.key(key(KeyCode::Down));
        view.key(key(KeyCode::Char('x')));
        assert_eq!(view.mode, Mode::ConfirmRemove);
        assert_eq!(view.key(key(KeyCode::Char('n'))), AccountsKey::Nothing, "anything but y keeps it");
        view.key(key(KeyCode::Char('x')));
        assert_eq!(view.key(key(KeyCode::Char('y'))), AccountsKey::Remove(AccountRef::new("openai", "default")));
    }

    #[test]
    fn an_environment_account_is_neither_renamed_nor_removed_here() {
        let home = AccountRef::new("anthropic", "default");
        let mut view = view(vec![row("gemini", "env")], &home);
        assert_eq!(view.key(key(KeyCode::Char('r'))), AccountsKey::Nothing);
        assert_eq!(view.key(key(KeyCode::Char('x'))), AccountsKey::Nothing);
        assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("unset the variable")));
        assert_eq!(view.mode, Mode::List);
    }

    #[test]
    fn an_account_being_switched_to_can_be_neither_renamed_nor_removed() {
        let mut view = view(vec![row("gemini", "home"), row("gemini", "work")], &AccountRef::new("gemini", "home"));
        view.pending = Some(AccountRef::new("gemini", "work"));
        view.key(key(KeyCode::Down));
        for c in ['x', 'r'] {
            assert_eq!(view.key(key(KeyCode::Char(c))), AccountsKey::Nothing);
            assert!(view.message.as_ref().is_some_and(|(m, _)| m.contains("when its turn ends")), "{c}");
            assert_eq!(view.mode, Mode::List);
        }
    }

    #[test]
    fn the_screen_opens_on_the_account_in_use() {
        let view =
            view(vec![row("anthropic", "default"), row("gemini", "default")], &AccountRef::new("gemini", "default"));
        assert_eq!(view.selected, 1);
    }

    #[test]
    fn the_selection_stays_on_its_account_when_the_list_changes() {
        let home = AccountRef::new("anthropic", "default");
        let mut view = view(vec![row("gemini", "a"), row("gemini", "b")], &home);
        view.key(key(KeyCode::Down));
        view.listed(Ok(Overview {
            rows: vec![row("gemini", "0"), row("gemini", "a"), row("gemini", "b")],
            gone: vec![],
            problems: vec![],
        }));
        assert_eq!(view.selected, 2);
    }
}
