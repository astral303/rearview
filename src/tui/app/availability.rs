//! One answer for each action the user takes, from the session the keys act
//! on and the background work: its key, its menu row and its hint all ask
//! [`App::availability`]. [`App::is_hint_lit`] answers for each hint on the
//! bar.

use super::input_controller::is_typed_character;
use super::list_state::SESSION_BEING_DELETED;
use super::{App, AppMode, DialogMode, HELP_KEY, ViewSearchMode};
use crate::history::{OtherRearview, Source};
use crate::tui::actions_menu::SessionAction;
use crossterm::event::KeyEvent;
use std::path::Path;

/// An action the user takes with a key, a click or a menu row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UserAction {
    /// Open the selected session in the viewer.
    Open,
    /// Select the selected session and exit.
    Select,
    /// Open the `Ctrl+X` actions menu.
    ActionsMenu,
    /// Refresh the list (`Ctrl+R` in the list).
    RefreshList,
    /// Refresh the open session (`Ctrl+R` in the viewer).
    RefreshSession,
    /// Move to the next or the previous stop of the viewer's search (`n`,
    /// `N`).
    StepBetweenStops,
    /// A session action, on the session the open menu acts on, or else the
    /// session the keys act on.
    OnSession(SessionAction),
}

/// An action's availability, as its key, its menu row and its hint answer
/// it. The menu draws an action that is not available in the disabled grey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionAvailability {
    Available,
    Unavailable,
    /// Available once this rearview's work ends; the menu shows the reason
    /// beside the action.
    Waiting(Wait),
    /// A press is accepted and runs once this rearview's work ends.
    Queued,
    /// The provider's declaration is still being read; the menu shows
    /// [`LOADING_LABEL`](crate::tui::actions_menu::LOADING_LABEL).
    Loading,
}

impl ActionAvailability {
    /// True when a press runs the action now or requests it.
    pub fn accepts_press(self) -> bool {
        matches!(self, Self::Available | Self::Queued)
    }
}

/// This rearview's work on the list that an action waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wait {
    ListLoading,
    ListRefreshing,
    /// The running refresh of the session the action acts on.
    SessionRefreshing,
    /// The delete of the session the action acts on.
    BeingDeleted,
}

impl Wait {
    /// The reason the menu shows beside an action that waits, short enough
    /// to fit beside `Resume` in the menu's width.
    pub fn menu_reason(self) -> &'static str {
        match self {
            Self::ListLoading => "list loading",
            Self::ListRefreshing => "list refreshing",
            Self::SessionRefreshing => "refreshing",
            Self::BeingDeleted => "being deleted",
        }
    }
}

impl App {
    /// The availability of `action` now. The open actions menu answers for
    /// its actions as it read them on opening.
    pub fn availability(&self, action: UserAction) -> ActionAvailability {
        match action {
            UserAction::Open => self.open_availability(),
            UserAction::Select | UserAction::ActionsMenu => {
                available_if(self.has_session_to_act_on())
            }
            UserAction::RefreshList => self.list_refresh_availability(),
            UserAction::RefreshSession => self.session_refresh_availability(),
            UserAction::StepBetweenStops => available_if(self.has_search_stops()),
            UserAction::OnSession(action) => match &self.dialog_mode {
                DialogMode::ActionsMenu { availability, .. } => availability.of(action),
                _ => self.session_action_availability(self.session_to_act_on().as_deref(), action),
            },
        }
    }

    /// Open waits for the list's load until the launch has sent `Listed`:
    /// the listed rows are the cache's copies and the viewer reads them from
    /// the cache. While another rearview rebuilds the cache, open waits.
    /// Otherwise it needs a selected row.
    fn open_availability(&self) -> ActionAvailability {
        let opens_listed_rows =
            self.is_launch_listed && self.cache_wait != Some(OtherRearview::Rebuilding);
        if self.is_loading() && !opens_listed_rows {
            ActionAvailability::Waiting(Wait::ListLoading)
        } else {
            available_if(self.has_session_to_act_on())
        }
    }

    /// True when the viewer's search is open with one stop or more.
    fn has_search_stops(&self) -> bool {
        matches!(
            &self.app_mode,
            AppMode::View(state)
                if state.search_mode == ViewSearchMode::Active && !state.search_stops.stops.is_empty()
        )
    }

    /// A list refresh runs at once unless the list loads or a refresh runs
    /// or waits to be applied; a press then requests it. A press while one
    /// is requested does nothing.
    fn list_refresh_availability(&self) -> ActionAvailability {
        if self.single_file_mode || self.store.is_list_refresh_requested() {
            ActionAvailability::Unavailable
        } else if self.is_loading() || self.is_refreshing() {
            ActionAvailability::Queued
        } else {
            ActionAvailability::Available
        }
    }

    /// A refresh of the open session runs at once unless the list loads or a
    /// refresh runs; a press then requests it. A press while one is
    /// requested, or while the background worker reads a file opened
    /// directly, does nothing.
    fn session_refresh_availability(&self) -> ActionAvailability {
        let AppMode::View(state) = &self.app_mode else {
            return ActionAvailability::Unavailable;
        };
        let path = &state.conversation_path;
        if self.store.refuses_session_refreshes() {
            if self.direct_file_read.is_some() {
                ActionAvailability::Unavailable
            } else {
                ActionAvailability::Available
            }
        } else if self.store.is_session_refresh_requested_for(path) {
            ActionAvailability::Unavailable
        } else if self.is_loading() || self.store.is_running() {
            ActionAvailability::Queued
        } else {
            ActionAvailability::Available
        }
    }

    /// True when a press of `key`, the key of a hint on the bar, does what
    /// the hint's label names. An open dialog reads every key before the
    /// screen under it:
    /// - under help, the help key alone is lit; it closes help;
    /// - under any other dialog, every hint is dimmed.
    ///
    /// Without a dialog, the search line reads a typed character as part of
    /// the query, and the hint of `action` is lit while a press is accepted.
    pub fn is_hint_lit(&self, key: KeyEvent, action: Option<UserAction>) -> bool {
        match &self.dialog_mode {
            DialogMode::None => {
                !self.is_typing_view_search(key)
                    && action.is_none_or(|action| self.availability(action).accepts_press())
            }
            DialogMode::Help { .. } => key.code == HELP_KEY,
            DialogMode::ConfirmDelete { .. }
            | DialogMode::ExportMenu { .. }
            | DialogMode::YankMenu { .. }
            | DialogMode::SemanticDebug
            | DialogMode::ActiveFilters
            | DialogMode::Rename { .. }
            | DialogMode::ActionsMenu { .. } => false,
        }
    }

    /// True when the viewer's search line reads `key` as a character of its
    /// query.
    fn is_typing_view_search(&self, key: KeyEvent) -> bool {
        matches!(&self.app_mode, AppMode::View(state) if state.search_mode == ViewSearchMode::Typing)
            && is_typed_character(key.code, key.modifiers)
    }

    /// True when `action` is available on the session the open menu acts on,
    /// or on the session the keys act on while no menu is open.
    pub fn is_action_available(&self, action: SessionAction) -> bool {
        self.availability(UserAction::OnSession(action)) == ActionAvailability::Available
    }

    /// True when a press of `action` runs it now or requests it. A press of
    /// an action that waits shows, as a status, the work it waits for, when
    /// that work has a status for it.
    pub(super) fn accept_or_report_wait(&mut self, action: UserAction) -> bool {
        let availability = self.availability(action);
        if let ActionAvailability::Waiting(wait) = availability {
            self.report_wait(action, wait);
        }
        availability.accepts_press()
    }

    /// Show that `action` waits for `wait`. A status about the load clears
    /// when the load ends.
    fn report_wait(&mut self, action: UserAction, wait: Wait) {
        let Some(status) = wait_status_message(action, wait) else {
            return;
        };
        match wait {
            Wait::ListLoading => self.set_status_until_loaded(status),
            _ => self.set_status(status.to_owned()),
        }
    }

    /// The availability of `action` on `session`, without waiting for a
    /// `fork` declaration that has yet to be read. No action is available on
    /// a session being deleted. A file opened directly offers Rename alone,
    /// and only when its agent stores it: renaming writes to the file, and a
    /// copy elsewhere must stay unchanged. Rename and delete wait for this
    /// rearview's work on the list (see [`Self::rename_and_delete_wait`]).
    pub(super) fn session_action_availability(
        &self,
        session: Option<&Path>,
        action: SessionAction,
    ) -> ActionAvailability {
        if session.is_some_and(|session| self.is_deleting(session)) {
            return ActionAvailability::Waiting(Wait::BeingDeleted);
        }
        if matches!(action, SessionAction::Delete | SessionAction::Rename)
            && let Some(wait) = self.rename_and_delete_wait(session)
        {
            return ActionAvailability::Waiting(wait);
        }
        let Some(source) = session.and_then(|session| self.listed_source(session)) else {
            return ActionAvailability::Unavailable;
        };
        if self.single_file_mode
            && (action != SessionAction::Rename || self.store.refuses_session_refreshes())
        {
            return ActionAvailability::Unavailable;
        }
        let provider = source.provider();
        let is_capable = match action {
            SessionAction::Resume => provider.resume().is_capable(),
            SessionAction::Fork => match (self.fork_if_known)(source) {
                Some(is_capable) => is_capable,
                None => return ActionAvailability::Loading,
            },
            SessionAction::Delete => provider.delete().is_capable(),
            SessionAction::Rename => provider.rename().is_capable(),
        };
        available_if(is_capable)
    }

    /// This rearview's work on the list that rename and delete of `session`
    /// wait for: the launch, a list refresh, or the running refresh of that
    /// session, while it reads or writes the cache. `None` while that work
    /// waits for another rearview. A finished refresh is applied before they
    /// act.
    fn rename_and_delete_wait(&self, session: Option<&Path>) -> Option<Wait> {
        if self.cache_wait.is_some() {
            return None;
        }
        if self.is_loading() {
            return Some(Wait::ListLoading);
        }
        if self.store.is_list_refresh_running() {
            return Some(Wait::ListRefreshing);
        }
        self.store
            .is_in_running_session_refresh(session?)
            .then_some(Wait::SessionRefreshing)
    }

    /// The agent of the listed session at `session`.
    pub(super) fn listed_source(&self, session: &Path) -> Option<Source> {
        self.listed_row(session).map(|row| row.source)
    }
}

fn available_if(is_available: bool) -> ActionAvailability {
    if is_available {
        ActionAvailability::Available
    } else {
        ActionAvailability::Unavailable
    }
}

/// The status a press of `action` shows while it waits for `wait`; `None`
/// when the press doesn't show a status.
fn wait_status_message(action: UserAction, wait: Wait) -> Option<&'static str> {
    match (action, wait) {
        (UserAction::Open, Wait::ListLoading) => Some("Open is unavailable while the list loads"),
        (UserAction::OnSession(SessionAction::Rename), Wait::ListLoading) => {
            Some("Rename is unavailable while the list loads")
        }
        (UserAction::OnSession(SessionAction::Rename), Wait::ListRefreshing) => {
            Some("Rename is unavailable while the list refreshes")
        }
        (UserAction::OnSession(SessionAction::Rename), Wait::SessionRefreshing) => {
            Some("Rename waits for this session's refresh")
        }
        (UserAction::OnSession(SessionAction::Rename), Wait::BeingDeleted) => {
            Some(SESSION_BEING_DELETED)
        }
        _ => None,
    }
}
