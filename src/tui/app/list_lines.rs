//! The lines under the lexical results on screen, and the selected
//! result's count of stops by origin.

use super::search_worker::{FoundLine, ResultLines, SearchPass};
use super::stop_counts::StopCountsWorker;
use super::{App, ListSearchMode, spinner_glyph};
use crate::clock::Moment;
use crate::search::ListLine;
use crate::search::list_line::OriginStopCounts;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// The line under each result's row, of the results of one search.
#[derive(Default)]
pub(super) struct RowLines {
    /// The pass of the search whose results show these lines.
    pass: Option<SearchPass>,
    /// The query the lines are of.
    query: String,
    lines: HashMap<usize, ListLine>,
    /// The results whose rows wait for their lines.
    awaited: HashSet<usize>,
    /// When the results showed, for the spinner of a row waiting for its
    /// line.
    shown: Option<Moment>,
    /// True while the search worker finds the lines of more results.
    is_finding: bool,
    counts: SelectedCounts,
}

/// A lexical result's line under its row, or the row's wait for it.
#[derive(Clone, Copy, Debug)]
pub enum RowLine<'a> {
    Found(&'a ListLine),
    /// The row waits for its line: the spinner's glyph once the results
    /// have shown for `SPINNER_DELAY`.
    Awaited(Option<char>),
}

/// The selected result's counts, each found on the counts' thread.
#[derive(Default)]
struct SelectedCounts {
    worker: Option<StopCountsWorker>,
    counting: Option<Counting>,
    /// The counts of the results counted, by conversation index.
    counted: HashMap<usize, OriginStopCounts>,
}

/// The count running on the counts' thread.
#[derive(Clone, Copy)]
struct Counting {
    conversation: usize,
    started: Moment,
}

/// The selected row's counts, or the spinner in their place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowCounts<'a> {
    Counted(&'a OriginStopCounts),
    /// The spinner's glyph, while the count has run past `SPINNER_DELAY`.
    Counting(char),
}

impl RowLines {
    /// Shows `lines`, the lines of a search for `query` whose results showed
    /// at `shown`.
    fn show(&mut self, query: String, lines: ResultLines, shown: Moment) {
        self.counts.clear();
        self.pass = Some(lines.pass);
        self.query = query;
        self.lines = lines.found;
        self.awaited = lines.awaited;
        self.shown = Some(shown);
        self.is_finding = lines.finds_more;
    }

    /// Shows `found` when it is of the search pass whose results show, and
    /// drops it when it is of an earlier pass. Returns true when a row's
    /// line or wait changed.
    fn receive(&mut self, found: FoundLine) -> bool {
        match found {
            FoundLine::Line {
                pass,
                conversation,
                line,
            } if Some(pass) == self.pass => {
                self.lines.insert(conversation, line);
                self.awaited.remove(&conversation);
                true
            }
            FoundLine::Ended { pass } if Some(pass) == self.pass => {
                self.is_finding = false;
                let changed = !self.awaited.is_empty();
                self.awaited.clear();
                changed
            }
            FoundLine::Line { .. } | FoundLine::Ended { .. } => false,
        }
    }
}

impl SelectedCounts {
    fn clear(&mut self) {
        if let Some(worker) = &self.worker {
            worker.stop();
        }
        self.counting = None;
        self.counted.clear();
    }
}

impl App {
    /// Shows `lines`, the lines of a search for `query`.
    pub(super) fn show_list_lines(&mut self, query: String, lines: ResultLines) {
        let shown = self.clock().now();
        self.row_lines.show(query, lines, shown);
    }

    pub(super) fn clear_list_lines(&mut self) {
        self.row_lines.counts.clear();
        self.row_lines.pass = None;
        self.row_lines.lines.clear();
        self.row_lines.awaited.clear();
        self.row_lines.is_finding = false;
    }

    /// Shows the lines found since the results showed. Returns true when one
    /// was shown.
    pub(super) fn receive_found_lines(&mut self) -> bool {
        let mut shown = false;
        while let Ok(found) = self.search_lines_rx.try_recv() {
            shown |= self.row_lines.receive(found);
        }
        shown
    }

    /// The line under the result `conversation_index` once found, or its
    /// wait for it; `None` for a result without a line to show.
    pub fn list_line(&self, conversation_index: usize) -> Option<RowLine<'_>> {
        if let Some(line) = self.row_lines.lines.get(&conversation_index) {
            return Some(RowLine::Found(line));
        }
        if !self.row_lines.awaited.contains(&conversation_index) {
            return None;
        }
        let waited = self
            .row_lines
            .shown
            .map(|shown| self.clock().elapsed_since(shown));
        Some(RowLine::Awaited(waited.and_then(spinner_glyph)))
    }

    /// The counts of the selected result's stops by origin once counted, or
    /// the spinner's glyph while they are counted; `None` for any other
    /// result, and before the count has run `SPINNER_DELAY`.
    pub fn selected_row_counts(&self, conversation_index: usize) -> Option<RowCounts<'_>> {
        if self.selected_conversation() != Some(conversation_index) {
            return None;
        }
        let counts = &self.row_lines.counts;
        if let Some(counted) = counts.counted.get(&conversation_index) {
            return Some(RowCounts::Counted(counted));
        }
        let counting = counts
            .counting
            .filter(|counting| counting.conversation == conversation_index)?;
        spinner_glyph(self.clock().elapsed_since(counting.started)).map(RowCounts::Counting)
    }

    fn selected_conversation(&self) -> Option<usize> {
        if self.list_search_mode != ListSearchMode::Lexical {
            return None;
        }
        self.filtered.get(self.selected?).copied()
    }

    /// Counts the selected result's stops on the counts' thread, stopping
    /// the count of a result no longer selected, and shows the counts that
    /// arrived. A panic on the counts' thread resumes here.
    pub fn update_selected_counts(&mut self) {
        let selected = self
            .selected_conversation()
            .filter(|index| self.row_lines.lines.contains_key(index));
        let now = self.clock().now();
        let counts = &mut self.row_lines.counts;
        if let (Some(worker), Some(counting)) = (&mut counts.worker, counts.counting)
            && let Some(counted) = worker.newest_counted()
        {
            counts.counted.insert(counting.conversation, counted);
            counts.counting = None;
        }
        let Some(selected) = selected else {
            if counts.counting.take().is_some()
                && let Some(worker) = &counts.worker
            {
                worker.stop();
            }
            return;
        };
        let is_counted = counts.counted.contains_key(&selected)
            || counts
                .counting
                .is_some_and(|counting| counting.conversation == selected);
        if !is_counted {
            let texts = Arc::clone(self.row_lines.lines[&selected].texts());
            let worker = counts.worker.get_or_insert_with(StopCountsWorker::spawn);
            worker.count(texts, self.row_lines.query.clone());
            counts.counting = Some(Counting {
                conversation: selected,
                started: now,
            });
        }
    }

    /// Stops the running count at its next check; its counts aren't shown.
    pub(super) fn stop_selected_count(&self) {
        if let Some(worker) = &self.row_lines.counts.worker {
            worker.stop();
        }
    }

    /// Counts the selected result's stops on `worker` from now on. Test-only:
    /// a test of the counts' thread runs a count of its own.
    #[cfg(test)]
    pub(super) fn count_stops_with(&mut self, worker: StopCountsWorker) {
        self.row_lines.counts.worker = Some(worker);
    }

    /// True while lines or the selected result's counts are being found.
    pub fn is_finding_list_lines(&self) -> bool {
        self.row_lines.is_finding || self.row_lines.counts.counting.is_some()
    }

    /// Keeps the lines the search worker finds after its results, and the
    /// counts the counts' thread finds, from the app until the returned
    /// [`HeldFinds`] hands them on. Test-only: the tests of the waiting
    /// states draw rows before and after the spinner's delay, while the
    /// worker's finds would otherwise end before the first draw.
    #[cfg(test)]
    pub(super) fn hold_list_finds(&mut self) -> HeldFinds {
        let (lines_to_app, app_lines) = std::sync::mpsc::channel();
        let lines = std::mem::replace(&mut self.search_lines_rx, app_lines);
        let counts = self
            .row_lines
            .counts
            .worker
            .get_or_insert_with(StopCountsWorker::spawn)
            .hold_counts();
        HeldFinds {
            lines,
            lines_to_app,
            counts,
        }
    }
}

/// The lines and the counts found for the app, kept until a test hands them
/// on.
#[cfg(test)]
pub(super) struct HeldFinds {
    lines: std::sync::mpsc::Receiver<FoundLine>,
    lines_to_app: std::sync::mpsc::Sender<FoundLine>,
    counts: super::latest_request::HeldResponses<OriginStopCounts>,
}

#[cfg(test)]
impl HeldFinds {
    const ARRIVAL_LIMIT: std::time::Duration = std::time::Duration::from_secs(10);

    /// Hands on the lines found after the results `app` shows, up to the end
    /// of their search, with the lines of earlier searches before them.
    pub(super) fn hand_on_lines(&self, app: &App) {
        loop {
            let found = self
                .lines
                .recv_timeout(Self::ARRIVAL_LIMIT)
                .expect("the search worker finds the lines");
            let is_shown_end = matches!(
                found,
                FoundLine::Ended { pass } if Some(pass) == app.row_lines.pass
            );
            self.lines_to_app.send(found).expect("the app is listening");
            if is_shown_end {
                return;
            }
        }
    }

    /// Hands on the next counts found.
    pub(super) fn hand_on_counts(&self) {
        self.hand_on(self.take_counts());
    }

    /// The next counts found, kept from the app.
    pub(super) fn take_counts(&self) -> super::latest_request::HeldResponse<OriginStopCounts> {
        self.counts.take()
    }

    /// Hands `counted` on to the app.
    pub(super) fn hand_on(&self, counted: super::latest_request::HeldResponse<OriginStopCounts>) {
        self.counts.hand_on(counted);
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude_home::ClaudeHome;
    use super::super::search_texts_tests::{WorkerOverRows, cached_rows, caching_environment};
    use super::*;
    use crate::clock::{Clock, TestClock};

    #[test]
    fn lines_of_earlier_pass_are_dropped_once_later_pass_of_same_search_shows() {
        let home = ClaudeHome::new();
        home.write("a", 5, &["rename the granite seam", "survey the quarry"]);
        home.write("b", 10, &["granite quarry", "the seam"]);
        let (_cache, environment) = caching_environment(&home);
        let mut over_rows = WorkerOverRows::new(cached_rows(&home, &environment));
        over_rows.generation.advance();
        let query = "granite quarry seam";
        let run_pass = |over_rows: &mut WorkerOverRows| {
            let search = over_rows.search(query);
            let _ = over_rows
                .worker
                .run(search, crate::clock::TestClock::start_local(), &|| None);
            let results = over_rows
                .results
                .try_recv()
                .expect("the pass sends its results");
            (results, over_rows.found.try_iter().collect::<Vec<_>>())
        };
        // A pass run again with the generation it had, as texts read run it.
        let (_, earlier_found) = run_pass(&mut over_rows);
        let (later, later_found) = run_pass(&mut over_rows);
        let mut row_lines = RowLines::default();
        row_lines.show(query.to_owned(), later.lines, TestClock::default().now());

        let earlier_shown = earlier_found
            .into_iter()
            .map(|found| row_lines.receive(found))
            .collect::<Vec<_>>();
        let waiting_after_earlier = (row_lines.awaited.len(), row_lines.is_finding);
        for found in later_found {
            row_lines.receive(found);
        }

        assert_eq!(
            (earlier_shown, waiting_after_earlier),
            (vec![false, false, false], (2, true)),
            "the earlier pass's lines and end leave both rows waiting"
        );
        assert_eq!(
            (
                row_lines.lines.len(),
                row_lines.awaited.len(),
                row_lines.is_finding
            ),
            (2, 0, false),
            "the later pass's lines and end show"
        );
    }
}
