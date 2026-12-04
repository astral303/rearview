use super::{
    Action, App, AppMode, DialogMode, Focus, ListSearchMode, UserAction, ViewSearchMode, ViewState,
};
use crate::search;
use crate::search::query::QueryKind;
use crossterm::event::{KeyCode, KeyModifiers};

/// A Ctrl key combination's character is not typed. On Windows, Ctrl with
/// Alt is AltGr, and its character is typed.
fn is_ctrl_combination(modifiers: KeyModifiers) -> bool {
    let is_altgr = cfg!(windows) && modifiers.contains(KeyModifiers::ALT);
    modifiers.contains(KeyModifiers::CONTROL) && !is_altgr
}

/// The key that opens and closes help, in the list and the viewer.
pub(crate) const HELP_KEY: KeyCode = KeyCode::Char('?');

/// True for a character key without Ctrl.
pub(super) fn is_typed_character(code: KeyCode, modifiers: KeyModifiers) -> bool {
    matches!(code, KeyCode::Char(_)) && !is_ctrl_combination(modifiers)
}

/// True for the key that switches a query between words and exact text:
/// `Shift+Tab`, or `Ctrl+/` in each form crossterm reports it. crossterm
/// reports `Ctrl+/` from a Windows console, and `Ctrl+7` where a terminal
/// sends the control byte `0x1F`. `Ctrl+_` is bound for a terminal reporting
/// that byte by its character; no terminal was seen doing so.
fn is_exact_toggle_key(code: KeyCode, modifiers: KeyModifiers) -> bool {
    code == KeyCode::BackTab
        || (is_ctrl_combination(modifiers) && matches!(code, KeyCode::Char('/' | '7' | '_')))
}

impl App {
    /// Add or remove the `"` in front of the list's query (`Shift+Tab`),
    /// switching between words and exact text, and search it.
    pub(super) fn toggle_list_query_exact(&mut self) {
        let was_exact = QueryKind::of(&self.query) == QueryKind::Exact;
        QueryKind::toggle(&mut self.query);
        self.cursor_pos = if was_exact {
            self.cursor_pos.saturating_sub(1)
        } else {
            self.cursor_pos + 1
        };
        self.search_edited_query();
    }

    fn cursor_left(&mut self) {
        if self.cursor_pos > 0 {
            self.cursor_pos -= 1;
        }
    }

    fn cursor_right(&mut self) {
        let len = self.query.chars().count();
        if self.cursor_pos < len {
            self.cursor_pos += 1;
        }
    }

    fn cursor_home(&mut self) {
        self.cursor_pos = 0;
    }

    fn cursor_end(&mut self) {
        self.cursor_pos = self.query.chars().count();
    }

    fn cursor_word_left(&mut self) {
        let chars: Vec<char> = self.query.chars().collect();
        let mut pos = self.cursor_pos.min(chars.len());
        while pos > 0 && search::is_word_separator(chars[pos - 1]) {
            pos -= 1;
        }
        while pos > 0 && !search::is_word_separator(chars[pos - 1]) {
            pos -= 1;
        }
        self.cursor_pos = pos;
    }

    fn cursor_word_right(&mut self) {
        let chars: Vec<char> = self.query.chars().collect();
        let len = chars.len();
        let mut pos = self.cursor_pos.min(len);
        while pos < len && !search::is_word_separator(chars[pos]) {
            pos += 1;
        }
        while pos < len && search::is_word_separator(chars[pos]) {
            pos += 1;
        }
        self.cursor_pos = pos;
    }

    fn kill_to_end(&mut self) -> bool {
        let len = self.query.chars().count();
        if self.cursor_pos >= len {
            return false;
        }
        let byte_pos = self
            .query
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.query.len());
        self.query.truncate(byte_pos);
        true
    }

    fn kill_to_start(&mut self) -> bool {
        if self.cursor_pos == 0 {
            return false;
        }
        let byte_pos = self
            .query
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.query.len());
        self.query.replace_range(..byte_pos, "");
        self.cursor_pos = 0;
        true
    }

    fn delete_word_backwards(&mut self) -> bool {
        let chars: Vec<char> = self.query.chars().collect();
        let cursor = self.cursor_pos.min(chars.len());
        if cursor == 0 {
            return false;
        }

        let mut new_pos = cursor;
        while new_pos > 0 && search::is_word_separator(chars[new_pos - 1]) {
            new_pos -= 1;
        }
        while new_pos > 0 && !search::is_word_separator(chars[new_pos - 1]) {
            new_pos -= 1;
        }
        if new_pos == cursor {
            return false;
        }

        let start_byte = self
            .query
            .char_indices()
            .nth(new_pos)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let end_byte = self
            .query
            .char_indices()
            .nth(cursor)
            .map(|(i, _)| i)
            .unwrap_or(self.query.len());

        self.query.replace_range(start_byte..end_byte, "");
        self.cursor_pos = new_pos;
        true
    }

    pub fn handle_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        viewport_height: usize,
    ) -> Option<Action> {
        self.clear_selection_anchor_on_loaded_list();
        match self.dialog_mode {
            DialogMode::ConfirmDelete { .. } => return self.handle_confirm_key(code),
            DialogMode::ActionsMenu { .. } => {
                return self.handle_actions_menu_key(code, modifiers);
            }
            DialogMode::ExportMenu { .. } | DialogMode::YankMenu { .. } => {
                return self.handle_menu_key(code);
            }
            DialogMode::Help { .. } => return self.handle_help_key(code, viewport_height),
            DialogMode::SemanticDebug | DialogMode::ActiveFilters => {
                self.dialog_mode = DialogMode::None;
                return None;
            }
            DialogMode::Rename { .. } => return self.handle_rename_key(code, modifiers),
            DialogMode::None => {}
        }

        if self.list_search_mode == ListSearchMode::Semantic
            && self.semantic_result_metadata_for_selection().is_some()
            && matches!(code, KeyCode::Char('s'))
            && modifiers.contains(KeyModifiers::CONTROL)
        {
            self.dialog_mode = DialogMode::SemanticDebug;
            return None;
        }

        // Only in the list: the filters narrowed the list, and the help
        // overlay offers the key only there.
        if matches!(code, KeyCode::Char('l'))
            && modifiers.contains(KeyModifiers::CONTROL)
            && matches!(self.app_mode, AppMode::List)
            && self.has_active_filters()
        {
            self.dialog_mode = DialogMode::ActiveFilters;
            return None;
        }

        match &self.app_mode {
            AppMode::View(_) => self.handle_view_key(code, modifiers, viewport_height),
            AppMode::List => self.handle_list_key(code, modifiers, viewport_height),
        }
    }

    /// True for a key that quits rearview from the screen on show once the
    /// screen doesn't take it first: `Esc` and `Ctrl+C` in the list, `Ctrl+C`
    /// in the viewer, and `Esc`, `q` and `Ctrl+C` in the viewer of a file
    /// opened directly. A query in the list takes `Esc` first, as message
    /// navigation and a search in the viewer do.
    pub(crate) fn is_quit_key(&self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let is_ctrl_c = code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL);
        is_ctrl_c
            || match self.app_mode {
                AppMode::List => code == KeyCode::Esc,
                AppMode::View(_) => {
                    self.single_file_mode && matches!(code, KeyCode::Esc | KeyCode::Char('q'))
                }
            }
    }

    fn handle_view_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        viewport_height: usize,
    ) -> Option<Action> {
        if let AppMode::View(ref state) = self.app_mode
            && state.search_mode == ViewSearchMode::Typing
        {
            return self.handle_search_typing_key(code, modifiers);
        }

        if let Some(action) = self.handle_session_key(code, modifiers) {
            return action;
        }

        if code == KeyCode::Char('r') && modifiers.contains(KeyModifiers::CONTROL) {
            if self.accept_or_report_wait(UserAction::RefreshSession) {
                self.request_open_session_refresh();
            }
            return None;
        }

        let quits = self.is_quit_key(code, modifiers);
        let state = match &mut self.app_mode {
            AppMode::View(s) => s,
            _ => return None,
        };

        let max_scroll = state.total_lines.saturating_sub(viewport_height);

        match code {
            KeyCode::Esc => {
                // The search's bar shows `Esc clear`: the search clears
                // before message navigation ends.
                if let AppMode::View(ref state) = self.app_mode
                    && state.search_mode == ViewSearchMode::Active
                {
                    self.clear_view_search();
                    return None;
                }
                if let AppMode::View(ref mut state) = self.app_mode
                    && state.message_nav_active
                {
                    state.message_nav_active = false;
                    if let Some(focus) = &mut state.focus {
                        *focus = Focus::message(focus.message_index);
                    }
                    return None;
                }
                if quits {
                    return Some(Action::Quit);
                }
                self.exit_view_mode();
                None
            }
            KeyCode::Char('q') => {
                if quits {
                    return Some(Action::Quit);
                }
                self.exit_view_mode();
                None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                state.scroll_offset = (state.scroll_offset + 1).min(max_scroll);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                state.scroll_offset = state.scroll_offset.saturating_sub(1);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Char('J') | KeyCode::Char(']') => {
                self.focus_next(viewport_height);
                None
            }
            KeyCode::Char('K') | KeyCode::Char('[') => {
                self.focus_prev(viewport_height);
                None
            }
            KeyCode::Enter => {
                self.toggle_focused();
                None
            }
            KeyCode::Right => {
                self.expand_focused(viewport_height);
                None
            }
            KeyCode::Left => {
                self.collapse_focused();
                None
            }
            KeyCode::Char('d') if !modifiers.contains(KeyModifiers::CONTROL) => {
                state.scroll_offset = (state.scroll_offset + viewport_height / 2).min(max_scroll);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Char('u') if !modifiers.contains(KeyModifiers::CONTROL) => {
                let half_page = viewport_height / 2;
                state.scroll_offset = state.scroll_offset.saturating_sub(half_page);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::PageDown => {
                state.scroll_offset = (state.scroll_offset + viewport_height).min(max_scroll);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::PageUp => {
                state.scroll_offset = state.scroll_offset.saturating_sub(viewport_height);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Char('g') | KeyCode::Home => {
                state.scroll_offset = 0;
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Char('G') | KeyCode::End => {
                state.scroll_offset = max_scroll;
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            _ if is_exact_toggle_key(code, modifiers) => {
                self.toggle_view_search_exact();
                None
            }
            KeyCode::Char('/') => {
                self.start_view_search();
                None
            }
            KeyCode::Char('n') if !modifiers.contains(KeyModifiers::CONTROL) => {
                if let AppMode::View(ref state) = self.app_mode
                    && state.search_mode == ViewSearchMode::Active
                {
                    self.next_search_stop(viewport_height);
                }
                None
            }
            KeyCode::Char('N') => {
                if let AppMode::View(ref state) = self.app_mode
                    && state.search_mode == ViewSearchMode::Active
                {
                    self.prev_search_stop(viewport_height);
                }
                None
            }
            KeyCode::Char('t') => {
                self.toggle_view_tools();
                None
            }
            KeyCode::Char('T') => {
                self.toggle_view_thinking();
                None
            }
            KeyCode::Char('i') => {
                self.toggle_view_timing();
                None
            }
            KeyCode::Char('p') => {
                if let Some(path) = self.open_session_path_text() {
                    self.set_status(path);
                }
                None
            }
            KeyCode::Char('Y') => {
                if let Some(path) = self.open_session_path_text() {
                    self.copy_to_clipboard("Path", &path);
                }
                None
            }
            KeyCode::Char('I') => {
                match state.session_id.clone() {
                    Some(session_id) => self.copy_to_clipboard("Session ID", &session_id),
                    None => self.set_status("Unable to determine session ID".to_string()),
                }
                None
            }
            KeyCode::Char('e') => {
                self.dialog_mode = DialogMode::ExportMenu { selected: 0 };
                None
            }
            KeyCode::Char('y') => {
                let nav_active = matches!(
                    self.app_mode,
                    AppMode::View(ViewState {
                        message_nav_active: true,
                        ..
                    })
                );
                if nav_active {
                    self.copy_focused(viewport_height);
                } else {
                    self.dialog_mode = DialogMode::YankMenu { selected: 0 };
                }
                None
            }
            HELP_KEY => {
                self.dialog_mode = DialogMode::Help { scroll: 0 };
                None
            }
            KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                state.scroll_offset = (state.scroll_offset + viewport_height / 2).min(max_scroll);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                let half_page = viewport_height / 2;
                state.scroll_offset = state.scroll_offset.saturating_sub(half_page);
                self.sync_focus_after_scroll(viewport_height);
                None
            }
            _ if quits => Some(Action::Quit),
            _ => None,
        }
    }

    fn handle_search_typing_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) -> Option<Action> {
        match code {
            _ if is_exact_toggle_key(code, modifiers) => {
                self.toggle_view_search_exact();
                None
            }
            KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.clear_view_search();
                None
            }
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.clear_view_search_query();
                None
            }
            KeyCode::Char('w') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_view_search_word_backwards();
                None
            }
            KeyCode::Char(c) if is_typed_character(code, modifiers) => {
                self.push_view_search_char(c);
                None
            }
            KeyCode::Backspace => {
                self.backspace_view_search();
                None
            }
            KeyCode::Enter => {
                self.commit_view_search();
                None
            }
            KeyCode::Esc => {
                self.clear_view_search();
                None
            }
            _ => None,
        }
    }

    fn handle_list_key(
        &mut self,
        code: KeyCode,
        modifiers: KeyModifiers,
        viewport_height: usize,
    ) -> Option<Action> {
        if code == KeyCode::Char('r') && modifiers.contains(KeyModifiers::CONTROL) {
            return self
                .accept_or_report_wait(UserAction::RefreshList)
                .then_some(Action::Refresh);
        }
        if let Some(action) = self.handle_session_key(code, modifiers) {
            return action;
        }
        match code {
            KeyCode::Enter => {
                self.request_open();
                None
            }
            KeyCode::Char('o') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.request_select()
            }
            KeyCode::Esc if !self.query.is_empty() => {
                self.query.clear();
                self.cursor_pos = 0;
                self.dispatch_search();
                None
            }
            _ if self.is_quit_key(code, modifiers) => Some(Action::Quit),
            KeyCode::Char('t') if modifiers.contains(KeyModifiers::CONTROL) => {
                if self.semantic_toggle_available() {
                    self.toggle_list_search_mode();
                }
                None
            }
            KeyCode::Left if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_word_left();
                None
            }
            KeyCode::Right if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_word_right();
                None
            }
            KeyCode::Left => {
                self.cursor_left();
                None
            }
            KeyCode::Right => {
                self.cursor_right();
                None
            }
            KeyCode::Up => {
                self.select_prev();
                None
            }
            KeyCode::Down => {
                self.select_next();
                None
            }
            KeyCode::Char('n') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.select_next();
                None
            }
            KeyCode::Char('p') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.select_prev();
                None
            }
            KeyCode::PageUp => {
                self.select_page_up();
                None
            }
            KeyCode::PageDown => {
                self.select_page_down();
                None
            }
            KeyCode::Home => {
                self.select_first();
                None
            }
            KeyCode::End => {
                self.select_last();
                None
            }
            KeyCode::Char('d') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.select_half_page_down(viewport_height);
                None
            }
            KeyCode::Tab => {
                self.toggle_workspace_filter();
                None
            }
            _ if is_exact_toggle_key(code, modifiers) => {
                if self.list_search_mode == ListSearchMode::Lexical {
                    self.toggle_list_query_exact();
                }
                None
            }
            HELP_KEY => {
                self.dialog_mode = DialogMode::Help { scroll: 0 };
                None
            }
            _ if self.handle_list_query_edit_key(code, modifiers) => None,
            _ => None,
        }
    }

    /// Search the query the user edited. A query edited while the list loads
    /// is searched when the load ends.
    fn search_edited_query(&mut self) {
        if !self.is_loading() {
            self.dispatch_search();
        }
    }

    fn handle_list_query_edit_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> bool {
        let changed = match code {
            HELP_KEY => return false,
            KeyCode::Char('a') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_home();
                false
            }
            KeyCode::Char('e') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_end();
                false
            }
            KeyCode::Char('b') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_left();
                false
            }
            KeyCode::Char('f') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.cursor_right();
                false
            }
            KeyCode::Char('b') if modifiers.contains(KeyModifiers::ALT) => {
                self.cursor_word_left();
                false
            }
            KeyCode::Char('f') if modifiers.contains(KeyModifiers::ALT) => {
                self.cursor_word_right();
                false
            }
            KeyCode::Char('k') if modifiers.contains(KeyModifiers::CONTROL) => self.kill_to_end(),
            KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => self.kill_to_start(),
            KeyCode::Char('w') if modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_word_backwards()
            }
            KeyCode::Char(c) if is_typed_character(code, modifiers) => {
                self.insert_query_char(c);
                true
            }
            KeyCode::Backspace => self.backspace_query(),
            KeyCode::Delete => self.delete_query_char(),
            _ => return false,
        };

        if changed {
            self.search_edited_query();
        }

        true
    }

    fn insert_query_char(&mut self, c: char) {
        let byte_pos = self
            .query
            .char_indices()
            .nth(self.cursor_pos)
            .map(|(i, _)| i)
            .unwrap_or(self.query.len());
        self.query.insert(byte_pos, c);
        self.cursor_pos += 1;
    }

    fn backspace_query(&mut self) -> bool {
        if self.cursor_pos > 0
            && let Some((byte_pos, _)) = self.query.char_indices().nth(self.cursor_pos - 1)
        {
            self.query.remove(byte_pos);
            self.cursor_pos -= 1;
            return true;
        }
        false
    }

    fn delete_query_char(&mut self) -> bool {
        let len = self.query.chars().count();
        if self.cursor_pos < len
            && let Some((byte_pos, _)) = self.query.char_indices().nth(self.cursor_pos)
        {
            self.query.remove(byte_pos);
            return true;
        }
        false
    }
}
