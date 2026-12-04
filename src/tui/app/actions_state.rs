use super::{Action, ActionAvailability, App, AppMode, DialogMode, ForkRead, UserAction};
use crate::history::Source;
use crate::tui::actions_menu::{self, MenuAvailability, SessionAction};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::layout::Rect;
use std::path::PathBuf;
use std::sync::mpsc;

impl App {
    /// The session the actions menu, the delete prompt and the name box open
    /// for: the open session in the viewer, the selected row's in the list.
    pub(super) fn session_to_act_on(&self) -> Option<PathBuf> {
        match &self.app_mode {
            AppMode::View(state) => Some(state.conversation_path.clone()),
            AppMode::List => self.get_selected_path(),
        }
    }

    /// True when [`Self::session_to_act_on`] has a session.
    pub(super) fn has_session_to_act_on(&self) -> bool {
        matches!(self.app_mode, AppMode::View(_))
            || self
                .selected
                .is_some_and(|selected| selected < self.filtered.len())
    }

    /// True while the actions menu waits for a `fork` declaration read on a
    /// background thread.
    pub fn is_reading_fork(&self) -> bool {
        self.fork_read.is_some()
    }

    /// Show the `fork` declaration read on a background thread in the open
    /// menu, once it arrives. A read that ended without an answer greys Fork
    /// out.
    pub fn receive_fork_read(&mut self) {
        let Some(read) = self.fork_read.as_ref() else {
            return;
        };
        let is_capable = match read.is_capable.try_recv() {
            Ok(is_capable) => is_capable,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => false,
        };
        let source = read.source;
        self.fork_read = None;
        let menu_source = self
            .dialog_mode
            .session()
            .and_then(|session| self.listed_source(session));
        if menu_source != Some(source) {
            return;
        }
        if let DialogMode::ActionsMenu {
            selected,
            availability,
            ..
        } = &mut self.dialog_mode
        {
            availability.set(
                SessionAction::Fork,
                if is_capable {
                    ActionAvailability::Available
                } else {
                    ActionAvailability::Unavailable
                },
            );
            if selected.is_none() {
                *selected = availability.first_available();
            }
        }
    }

    pub fn is_actions_menu_open(&self) -> bool {
        matches!(self.dialog_mode, DialogMode::ActionsMenu { .. })
    }

    /// The keys that act on the session in the list and the viewer alike:
    /// `Ctrl+X` opens the actions menu and the rename key renames. The outer
    /// `None` means `code` is neither.
    pub(super) fn handle_session_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<Option<Action>> {
        if modifiers.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('x') {
            if self.accept_or_report_wait(UserAction::ActionsMenu) {
                self.open_actions_menu();
            }
            return Some(None);
        }
        if self.keys.rename.matches(code, modifiers) {
            if self.accept_or_report_wait(UserAction::OnSession(SessionAction::Rename)) {
                self.start_rename();
            }
            return Some(None);
        }
        None
    }

    /// Open the menu on the session the keys act on, with its first
    /// available action selected. Draws, keys and clicks read the
    /// availability it reads here. A `fork` declaration that has yet to be
    /// read is read on a background thread, so the menu opens without
    /// waiting.
    pub(super) fn open_actions_menu(&mut self) {
        let session = self.session_to_act_on();
        let availability = MenuAvailability::read(|action| {
            self.session_action_availability(session.as_deref(), action)
        });
        if availability.of(SessionAction::Fork) == ActionAvailability::Loading
            && let Some(source) = session
                .as_deref()
                .and_then(|session| self.listed_source(session))
        {
            self.start_fork_read(source);
        }
        self.dialog_mode = DialogMode::ActionsMenu {
            session,
            selected: availability.first_available(),
            availability,
        };
    }

    /// Read `source`'s `fork` declaration on a background thread, unless a
    /// read of it is running already.
    fn start_fork_read(&mut self, source: Source) {
        if self
            .fork_read
            .as_ref()
            .is_some_and(|read| read.source == source)
        {
            return;
        }
        let (send, is_capable) = mpsc::channel();
        std::thread::Builder::new()
            .name("fork-check".into())
            .spawn(move || {
                let _ = send.send(source.provider().fork().is_capable());
            })
            .expect("failed to spawn the fork check thread");
        self.fork_read = Some(ForkRead { source, is_capable });
    }

    pub(super) fn handle_actions_menu_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<Action> {
        let DialogMode::ActionsMenu { selected, .. } = self.dialog_mode else {
            return None;
        };
        match code {
            KeyCode::Esc => {
                self.dialog_mode = DialogMode::None;
                None
            }
            KeyCode::Up | KeyCode::Char('k') if !modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(from) = selected {
                    self.move_actions_selection(from, -1);
                }
                None
            }
            KeyCode::Down | KeyCode::Char('j') if !modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(from) = selected {
                    self.move_actions_selection(from, 1);
                }
                None
            }
            KeyCode::Enter => selected.and_then(|action| self.run_session_action(action)),
            KeyCode::Char(key) => SessionAction::for_key(key)
                .filter(|action| self.is_action_available(*action))
                .and_then(|action| self.run_session_action(action)),
            _ => None,
        }
    }

    /// A click on an action runs it; a click outside the menu closes it.
    pub fn handle_actions_menu_click(
        &mut self,
        column: u16,
        row: u16,
        frame_area: Rect,
    ) -> Option<Action> {
        if !self.is_actions_menu_open() {
            return None;
        }
        match actions_menu::action_at(frame_area, column, row) {
            Some(action) if self.is_action_available(action) => self.run_session_action(action),
            Some(_) => None,
            None => {
                if !actions_menu::contains(frame_area, column, row) {
                    self.dialog_mode = DialogMode::None;
                }
                None
            }
        }
    }

    /// Step to the next available action in `direction`, staying put at
    /// either end.
    fn move_actions_selection(&mut self, from: SessionAction, direction: isize) {
        let actions = SessionAction::ALL;
        let Some(start) = actions.iter().position(|action| *action == from) else {
            return;
        };
        let mut index = start as isize;
        loop {
            index += direction;
            let Some(action) = usize::try_from(index)
                .ok()
                .and_then(|index| actions.get(index))
            else {
                return;
            };
            if self.is_action_available(*action) {
                if let DialogMode::ActionsMenu { selected, .. } = &mut self.dialog_mode {
                    *selected = Some(*action);
                }
                return;
            }
        }
    }

    /// Run `action` on the session the menu was opened for.
    fn run_session_action(&mut self, action: SessionAction) -> Option<Action> {
        let DialogMode::ActionsMenu {
            session: Some(session),
            ..
        } = std::mem::replace(&mut self.dialog_mode, DialogMode::None)
        else {
            return None;
        };
        match action {
            SessionAction::Resume => Some(Action::Resume(session)),
            SessionAction::Fork => Some(Action::ForkResume(session)),
            SessionAction::Delete => {
                self.dialog_mode = DialogMode::ConfirmDelete { session };
                None
            }
            SessionAction::Rename => {
                self.open_rename(session);
                None
            }
        }
    }
}
