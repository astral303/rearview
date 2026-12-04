use super::{App, AppMode, ListSearchMode, LoadingState, OpenSessionStatus};
use crate::history::{LoadProgress, OtherRearview};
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

/// The label while a session is missing from the cache, until its refresh
/// finishes: the viewer's bottom bar for the open session, and the list's
/// row for the session a session-ID query names.
pub(crate) const LOADING_SESSION_LABEL: &str = "Loading…";
/// The bottom bar while the list or the open session waits for another
/// rearview's refresh of the session cache.
pub(crate) const ANOTHER_REFRESH_LABEL: &str = "Another rearview is refreshing…";
/// The bottom bar while the list or the open session waits for an exclusive
/// lock on the session cache, as another rearview's rebuild holds.
pub(crate) const ANOTHER_REBUILD_LABEL: &str = "Another rearview is rebuilding the session cache…";
/// The list search bar's count slot while a refresh runs.
const LIST_REFRESHING_LABEL: &str = "refreshing…";

impl App {
    /// The status a bottom bar shows in place of its keys: the first that
    /// applies.
    pub fn bar_status(&self) -> Option<BarStatus> {
        let activity = |text: Option<String>| text.map(BarStatus::Activity);
        let in_list =
            |text: Option<String>| text.filter(|_| matches!(self.app_mode, AppMode::List));
        activity(self.opening_status_text())
            .or_else(|| activity(self.held_exit_status_text()))
            .or_else(|| self.shown_status_message().map(BarStatus::Message))
            .or_else(|| activity(self.open_session_label()))
            .or_else(|| {
                let activity_label = self.another_rearview_activity().map(another_rearview_label);
                activity(activity_label.map(str::to_owned))
            })
            .or_else(|| activity(in_list(self.deleting_status_text())))
            .or_else(|| activity(in_list(self.semantic_activity_status_text())))
    }

    /// The list search bar's count slot: the load's progress, the search's
    /// spinner (`⠋ searching 1s`), `refreshing…`, or the selected row's
    /// number and the result count (`3/120`), the first that applies. In
    /// semantic mode the mode's label precedes it and `sem failed` or
    /// `sem no text` follows it.
    pub fn list_count_text(&self) -> String {
        let count = match self.loading_state() {
            LoadingState::Loading { loaded, progress } => {
                loading_status(*loaded, progress.as_ref())
            }
            LoadingState::Ready => self.search_status_text().unwrap_or_else(|| {
                if self.is_refreshing() {
                    LIST_REFRESHING_LABEL.to_owned()
                } else {
                    format!(
                        "{}/{}{}",
                        self.selected().map_or(0, |selected| selected + 1),
                        self.filtered().len(),
                        self.search_reads_label()
                    )
                }
            }),
        };
        if self.list_search_mode() != ListSearchMode::Semantic {
            return count;
        }
        let mode = self.list_search_mode().label();
        match self.semantic_status_text() {
            Some(status) => format!("{mode} {count} {status}"),
            None => format!("{mode} {count}"),
        }
    }

    /// The viewer's label for the open session while it waits for its
    /// refresh; `None` for an update: the mode cell shows it
    /// ([`Self::view_mode_cell_status_text`]).
    fn open_session_label(&self) -> Option<String> {
        let label = match self.open_session_status()? {
            OpenSessionStatus::AnotherRearview(activity) => another_rearview_label(activity),
            OpenSessionStatus::Loading => LOADING_SESSION_LABEL,
            OpenSessionStatus::Updating => return None,
        };
        Some(label.to_owned())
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

/// The bottom bar's label while the list or the open session waits for
/// `activity`.
fn another_rearview_label(activity: OtherRearview) -> &'static str {
    match activity {
        OtherRearview::Refreshing => ANOTHER_REFRESH_LABEL,
        OtherRearview::Rebuilding => ANOTHER_REBUILD_LABEL,
    }
}

/// The count slot while the list loads, `loaded` sessions so far.
fn loading_status(loaded: usize, progress: Option<&LoadProgress>) -> String {
    match progress {
        Some(progress) => format!(
            "Loading {} {}/{} transcripts · {loaded} sessions loaded",
            progress.source.display_label(),
            progress.done,
            progress.total
        ),
        None => format!("Loading... {loaded}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::Source;

    #[test]
    fn loading_status_names_source_being_loaded_and_sessions_so_far() {
        let codex = LoadProgress {
            source: Source::Codex,
            done: 120,
            total: 3994,
        };
        let claude = LoadProgress {
            source: Source::Claude,
            done: 12,
            total: 80,
        };

        assert_eq!(
            loading_status(1240, Some(&codex)),
            "Loading Codex 120/3994 transcripts · 1240 sessions loaded"
        );
        assert_eq!(
            loading_status(0, Some(&claude)),
            "Loading Claude 12/80 transcripts · 0 sessions loaded"
        );
        assert_eq!(loading_status(0, None), "Loading... 0");
    }
}
