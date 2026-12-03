use super::{App, AppMode};
use crate::history::OtherRearview;
use std::time::Duration;

/// What the bottom bar shows in place of its keys for one frame.
#[derive(Debug)]
pub enum BarStatus {
    /// Work in progress, such as `⠋ Opening… 3s`.
    Activity(String),
    /// The status message, for [`STATUS_MESSAGE_DURATION`].
    Message(String),
}

/// How long a status message shows.
pub(super) const STATUS_MESSAGE_DURATION: Duration = Duration::from_secs(3);

/// The bottom bar while the list waits for another rearview's refresh of the
/// session cache.
pub(crate) const ANOTHER_REFRESH_LABEL: &str = "Another rearview is refreshing…";
/// The bottom bar while the list waits for an exclusive lock on the session
/// cache, as another rearview's rebuild holds.
pub(crate) const ANOTHER_REBUILD_LABEL: &str = "Another rearview is rebuilding the session cache…";

impl App {
    /// The status the bottom bar of the screen shown takes in place of its
    /// keys: the first in this order that applies. The list's delete prompt
    /// is a dialog, drawn over any of these except `Opening…`.
    pub fn bar_status(&self) -> Option<BarStatus> {
        let activity = |text: Option<String>| text.map(BarStatus::Activity);
        let in_list =
            |text: Option<String>| text.filter(|_| matches!(self.app_mode, AppMode::List));
        activity(self.opening_status_text())
            .or_else(|| activity(self.held_exit_status_text()))
            .or_else(|| self.shown_status_message().map(BarStatus::Message))
            .or_else(|| {
                let activity_label = self.another_rearview_activity().map(another_rearview_label);
                activity(activity_label.map(str::to_owned))
            })
            .or_else(|| activity(in_list(self.deleting_status_text())))
            .or_else(|| activity(in_list(self.semantic_activity_status_text())))
    }

    /// The status message, until it has shown for [`STATUS_MESSAGE_DURATION`].
    fn shown_status_message(&self) -> Option<String> {
        self.status_message_remaining()?;
        self.status_message
            .as_ref()
            .map(|(message, _)| message.clone())
    }

    /// The time the status message has left to show; `None` once it has
    /// shown for [`STATUS_MESSAGE_DURATION`], or while there is none.
    pub(crate) fn status_message_remaining(&self) -> Option<Duration> {
        let (_, shown) = self.status_message.as_ref()?;
        STATUS_MESSAGE_DURATION
            .checked_sub(self.clock().elapsed_since(*shown))
            .filter(|remaining| !remaining.is_zero())
    }
}

/// The bottom bar's label while the list waits for `activity`.
pub(crate) fn another_rearview_label(activity: OtherRearview) -> &'static str {
    match activity {
        OtherRearview::Refreshing => ANOTHER_REFRESH_LABEL,
        OtherRearview::Rebuilding => ANOTHER_REBUILD_LABEL,
    }
}
