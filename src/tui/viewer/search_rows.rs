//! The viewer's search over its rendered rows: the terms coloured on the
//! rows on screen, and the rows of a stop's line.

use super::RenderedLine;
use super::output::RowContinuation;
use crate::search::lexical::stops::StopFinder;
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

/// The bytes of one row's text that a term covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowRange {
    pub row: usize,
    pub bytes: Range<usize>,
}

/// Each term `finder` matches in the content area of the wrapped lines of
/// `lines` that cover `rows`, by row, in row order. The content area starts
/// at column `content_column` of a line's first row, and at the continued
/// text of its later rows. A term broken across two rows covers a part of
/// each.
pub fn term_highlights(
    lines: &[RenderedLine],
    rows: Range<usize>,
    content_column: usize,
    finder: &StopFinder<'_>,
) -> Vec<RowRange> {
    let mut highlights = Vec::new();
    let mut line = WrappedLine::default();
    let mut start = wrapped_line_start(lines, rows.start);
    while start < rows.end.min(lines.len()) {
        let end = wrapped_line_end(lines, start);
        line.join(lines, start..end, content_column);
        for range in finder.term_ranges(&line.text) {
            highlights.extend(
                line.row_ranges(range)
                    .into_iter()
                    .filter(|covered| rows.contains(&covered.row)),
            );
        }
        start = end;
    }
    highlights
}

/// The rows of the wrapped line of `rows` that a stop of rank `rank` is on:
/// the wrapped line after `rank` earlier lines that `is_stop_line` accepts,
/// its text read from the content area as [`term_highlights`] reads it.
/// `None` when fewer lines are accepted.
pub fn stop_line_rows(
    lines: &[RenderedLine],
    rows: Range<usize>,
    content_column: usize,
    rank: usize,
    mut is_stop_line: impl FnMut(&str) -> bool,
) -> Option<Range<usize>> {
    let mut line = WrappedLine::default();
    let mut start = rows.start;
    let mut earlier = 0;
    while start < rows.end.min(lines.len()) {
        let end = wrapped_line_end(lines, start).min(rows.end);
        line.join(lines, start..end, content_column);
        if is_stop_line(&line.text) {
            if earlier == rank {
                return Some(start..end);
            }
            earlier += 1;
        }
        start = end;
    }
    None
}

/// The first row of the wrapped line containing `row`.
fn wrapped_line_start(lines: &[RenderedLine], row: usize) -> usize {
    (0..=row.min(lines.len().saturating_sub(1)))
        .rev()
        .find(|&row| lines[row].continuation == RowContinuation::None)
        .unwrap_or(0)
}

/// The row after the wrapped line that starts at row `start`.
fn wrapped_line_end(lines: &[RenderedLine], start: usize) -> usize {
    (start + 1..lines.len())
        .find(|&row| lines[row].continuation == RowContinuation::None)
        .unwrap_or(lines.len())
}

/// The rows of one wrapped line joined back into its text.
#[derive(Default)]
struct WrappedLine {
    text: String,
    pieces: Vec<Piece>,
}

/// A row's part of a wrapped line: `len` bytes of the line's text from
/// `start`, which are the row's text from `row_start`.
struct Piece {
    row: usize,
    start: usize,
    row_start: usize,
    len: usize,
}

impl WrappedLine {
    /// Replaces the line with `rows` of `lines` joined: the first row from
    /// column `content_column`, then each later row's continued text, after
    /// a space where the line broke at one.
    fn join(&mut self, lines: &[RenderedLine], rows: Range<usize>, content_column: usize) {
        self.text.clear();
        self.pieces.clear();
        for row in rows.clone() {
            let line = &lines[row];
            let continued_from = if row == rows.start {
                byte_at_column(line, content_column)
            } else {
                if line.continuation == RowContinuation::AfterSpace {
                    self.text.push(' ');
                }
                line.text_len().saturating_sub(line.continued_text_len)
            };
            let start = self.text.len();
            let row_start = push_row_text_from(&mut self.text, line, continued_from);
            self.pieces.push(Piece {
                row,
                start,
                row_start,
                len: self.text.len() - start,
            });
        }
    }

    /// The parts of each row that `bytes` of the line's text cover.
    fn row_ranges(&self, bytes: Range<usize>) -> Vec<RowRange> {
        self.pieces
            .iter()
            .filter_map(|piece| {
                let start = bytes.start.max(piece.start);
                let end = bytes.end.min(piece.start + piece.len);
                (start < end).then(|| RowRange {
                    row: piece.row,
                    bytes: piece.row_start + start - piece.start
                        ..piece.row_start + end - piece.start,
                })
            })
            .collect()
    }
}

/// The byte of `row`'s text at display column `column`, or its end.
fn byte_at_column(row: &RenderedLine, column: usize) -> usize {
    let mut width = 0;
    let mut byte = 0;
    for (span, _) in &row.spans {
        for (offset, ch) in span.char_indices() {
            if width >= column {
                return byte + offset;
            }
            width += ch.width().unwrap_or(0);
        }
        byte += span.len();
    }
    byte
}

/// Appends `row`'s text to `text` from byte `from`, or from the start of
/// the character `from` falls inside. Returns the byte offset in the row's
/// text that the appended text starts at.
fn push_row_text_from(text: &mut String, row: &RenderedLine, from: usize) -> usize {
    let mut span_start = 0;
    let mut row_start = None;
    for (span, _) in &row.spans {
        let span_end = span_start + span.len();
        if span_end > from {
            let skipped = span.floor_char_boundary(from.saturating_sub(span_start));
            row_start.get_or_insert(span_start + skipped);
            text.push_str(&span[skipped..]);
        }
        span_start = span_end;
    }
    row_start.unwrap_or(span_start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::lexical::stops::{StopQuery, StopRule};
    use crate::tui::viewer::LineStyle;

    fn row(text: &str) -> RenderedLine {
        RenderedLine::new(vec![(text.to_string(), LineStyle::default())])
    }

    /// A row continuing the one above: `columns` stand in for the ledger
    /// columns and indent, which the joined line leaves out.
    fn continued(columns: &str, text: &str, continuation: RowContinuation) -> RenderedLine {
        let mut line = RenderedLine::new(vec![
            (columns.to_string(), LineStyle::default()),
            (text.to_string(), LineStyle::default()),
        ]);
        line.continuation = continuation;
        line.continued_text_len = text.len();
        line
    }

    fn highlighted(lines: &[RenderedLine], query: &str, column: usize) -> Vec<(usize, String)> {
        let query = StopQuery::parse(query);
        term_highlights(lines, 0..lines.len(), column, &query.finder())
            .into_iter()
            .map(|range| (range.row, lines[range.row].text()[range.bytes].to_string()))
            .collect()
    }

    #[test]
    fn term_broken_across_rows_covers_part_of_each() {
        let lines = [
            row(" You │ run the cache rebu"),
            continued("     │ ", "ild now", RowContinuation::Unbroken),
        ];
        assert_eq!(
            highlighted(&lines, "rebuild", 7),
            [(0, "rebu".to_string()), (1, "ild".to_string())]
        );
    }

    #[test]
    fn ledger_columns_are_not_searched() {
        let lines = [
            row(" Claude │ the reply"),
            continued(
                " Claude │ ",
                "claude continues",
                RowContinuation::AfterSpace,
            ),
        ];
        assert_eq!(
            highlighted(&lines, "claude", 10),
            [(1, "claude".to_string())],
            "the label of the first row and the columns of the second aren't searched"
        );
    }

    #[test]
    fn rows_above_screen_complete_line_on_screen() {
        let lines = [
            row("fix the ver"),
            continued("", "sion", RowContinuation::Unbroken),
        ];
        let query = StopQuery::parse("version");
        let found: Vec<usize> = term_highlights(&lines, 1..2, 0, &query.finder())
            .into_iter()
            .map(|range| range.row)
            .collect();
        assert_eq!(found, [1], "only the rows asked for are highlighted");
    }

    #[test]
    fn stop_line_is_ranked_among_accepted_lines() {
        let lines = [row("alpha beta"), row("alpha"), row("beta alpha")];
        let query = StopQuery::parse("alpha beta");
        let finder = query.finder();
        let accepts = || finder.stop_line_test(StopRule::EveryTerm);
        assert_eq!(stop_line_rows(&lines, 0..3, 0, 1, accepts()), Some(2..3));
        assert_eq!(stop_line_rows(&lines, 0..3, 0, 2, accepts()), None);
    }
}
