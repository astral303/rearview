//! Message navigation inside a focused tool call: `→` on a call with nothing
//! left to expand focuses its invocation, `J` and `K` step between the
//! invocation and the result, and `y` copies the focused part.

use super::view_state::NO_TEXT_TO_COPY;
use super::{App, AppMode, Focus, ViewState};
use crate::tui::export::{extract_call_text, extract_invocation_text, extract_result_text};
use crate::tui::viewer::{CallArea, CallPart};

/// The text `y` copies from the focused call, and its name in the status
/// line.
struct CallCopy {
    name: &'static str,
    text: String,
}

impl ViewState {
    /// `None` while the whole call, or no call, is focused, and when the
    /// shown rows don't have the focused part.
    pub(crate) fn focused_call_part(&self) -> Option<(CallPart, &CallArea)> {
        self.focus.and_then(|focus| self.call_part_of(focus))
    }

    /// The part `focus` is on and its rows; `None` as for
    /// [`Self::focused_call_part`].
    pub(super) fn call_part_of(&self, focus: Focus) -> Option<(CallPart, &CallArea)> {
        let part = focus.call_part?;
        let call = self.call_ranges.get(focus.call_index?)?;
        Some((part, call.area(part)?))
    }

    /// The part `J` focuses from the part `focus` is on: the result, from the
    /// invocation of a call that has one. `None` otherwise: `J` leaves the
    /// call.
    pub(super) fn call_part_after(&self, focus: Focus) -> Option<CallPart> {
        match self.call_part_of(focus)? {
            (CallPart::Invocation, _) => {
                let call = self.call_ranges.get(focus.call_index?)?;
                call.result.is_some().then_some(CallPart::Result)
            }
            (CallPart::Result, _) => None,
        }
    }

    /// The part `K` focuses from the part `focus` is on: the invocation, from
    /// the result. `None` otherwise: `K` leaves the call.
    pub(super) fn call_part_before(&self, focus: Focus) -> Option<CallPart> {
        match self.call_part_of(focus)? {
            (CallPart::Result, _) => Some(CallPart::Invocation),
            (CallPart::Invocation, _) => None,
        }
    }
}

impl App {
    /// Copy the focused call, or its focused part alone.
    pub(super) fn copy_focused_call(&mut self) {
        match self.focused_call_copy() {
            Ok(copy) if copy.text.is_empty() => self.set_status(NO_TEXT_TO_COPY.to_owned()),
            Ok(copy) => self.copy_to_clipboard(copy.name, &copy.text),
            Err(error) => self.set_status(error),
        }
    }

    /// The whole call: its header, full input and full result. An
    /// invocation: the text the call carried, without the tool's label. A
    /// result: its full text.
    fn focused_call_copy(&self) -> Result<CallCopy, String> {
        let AppMode::View(state) = &self.app_mode else {
            return Err("Not viewing a conversation".to_string());
        };
        let call = Self::focused_call_range(state).ok_or_else(|| "No call focused".to_string())?;
        let conversation = &state.parsed_conversation;
        let entry_at = |entry_index| conversation.entry(entry_index);
        let copy = match state.focused_call_part() {
            None => CallCopy {
                name: "Call",
                text: extract_call_text(
                    entry_at,
                    call.input.location,
                    call.result.as_ref().map(|result| result.location),
                )?,
            },
            Some((CallPart::Invocation, area)) => CallCopy {
                name: "Invocation",
                text: extract_invocation_text(entry_at, area.location)?,
            },
            Some((CallPart::Result, area)) => CallCopy {
                name: "Result",
                text: extract_result_text(entry_at, area.location)?,
            },
        };
        Ok(copy)
    }
}
