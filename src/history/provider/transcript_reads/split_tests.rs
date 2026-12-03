//! The check every [`TranscriptReader`] passes at each split of a
//! transcript: the transcript read whole up to the split, then resumed over
//! the whole transcript, derives what one read of the whole transcript
//! derives.

use super::{ResumedWindow, Resumption, TranscriptRead, TranscriptReader, resume};
use crate::history::MalformedLine;
use crate::history::format::{RecordLine, SessionProjection, record_splits};
use crate::log_entry::LogEntry;
use std::path::{Path, PathBuf};

/// A transcript a test writes up to each of its splits, and whole.
pub(crate) trait SplitTranscript {
    /// The transcript's source, as its reader reads it.
    fn source(&self) -> &Path;

    fn split_count(&self) -> usize;

    /// Where split `split` falls in the transcript, for a failure's message.
    fn split_place(&self, split: usize) -> String;

    /// Writes the transcript as its agent had written it up to split `split`.
    fn write_split(&self, split: usize);

    fn write_whole(&self);
}

/// A transcript of lines, split at [`record_splits`].
pub(crate) struct LineSplits {
    path: PathBuf,
    bytes: Vec<u8>,
    splits: Vec<usize>,
}

impl LineSplits {
    /// The transcript at `path` as it is now.
    pub(crate) fn of(path: &Path) -> Self {
        Self::with_bytes(path, std::fs::read(path).unwrap())
    }

    /// The transcript at `path`, whole as `bytes`.
    pub(crate) fn with_bytes(path: &Path, bytes: Vec<u8>) -> Self {
        Self {
            path: path.to_path_buf(),
            splits: record_splits(&bytes),
            bytes,
        }
    }
}

impl SplitTranscript for LineSplits {
    fn source(&self) -> &Path {
        &self.path
    }

    fn split_count(&self) -> usize {
        self.splits.len()
    }

    fn split_place(&self, split: usize) -> String {
        format!("byte {}", self.splits[split])
    }

    fn write_split(&self, split: usize) {
        std::fs::write(&self.path, &self.bytes[..self.splits[split]]).unwrap();
    }

    fn write_whole(&self) {
        std::fs::write(&self.path, &self.bytes).unwrap();
    }
}

/// A malformed line as a split test compares it.
pub(crate) trait ComparedMalformedLine: Clone + std::fmt::Debug + PartialEq {
    fn of_window(line: &MalformedLine) -> Self;

    fn line_number(&self) -> usize;
}

/// A [`SessionProjection`] keeps only a malformed line's number.
impl ComparedMalformedLine for usize {
    fn of_window(line: &MalformedLine) -> Self {
        line.line_number
    }

    fn line_number(&self) -> usize {
        *self
    }
}

impl ComparedMalformedLine for MalformedLine {
    fn of_window(line: &MalformedLine) -> Self {
        line.clone()
    }

    fn line_number(&self) -> usize {
        self.line_number
    }
}

/// A transcript read whole.
pub(crate) struct WholeTranscript<Line> {
    pub(crate) entries: Vec<(RecordLine, LogEntry)>,
    pub(crate) malformed_lines: Vec<Line>,
    pub(crate) read: TranscriptRead,
}

impl From<SessionProjection> for WholeTranscript<usize> {
    fn from(projection: SessionProjection) -> Self {
        Self {
            entries: projection.entries,
            malformed_lines: projection.malformed_lines,
            read: projection.transcript_read,
        }
    }
}

/// The count of each outcome of the resumed reads at a transcript's splits.
#[derive(Debug, Default)]
pub(crate) struct SplitOutcomes {
    pub(crate) windows: usize,
    pub(crate) full_reads: usize,
    pub(crate) changes_earlier_entry: usize,
}

impl std::ops::AddAssign for SplitOutcomes {
    fn add_assign(&mut self, other: Self) {
        self.windows += other.windows;
        self.full_reads += other.full_reads;
        self.changes_earlier_entry += other.changes_earlier_entry;
    }
}

/// Asserts at each split of `transcript` that its read through `read_whole`,
/// resumed through `reader` once the transcript is whole, completes the
/// whole read of the transcript. The split's entries before the window and
/// the window's entries equal the whole read's entries after line 0; the
/// same holds for malformed lines. The window leaves the whole read's
/// [`TranscriptRead`], and the leading entries `reader` derives from it equal
/// the whole read's entries at line 0. A split `read_whole` doesn't read as a
/// transcript is skipped.
///
/// A split reads whole only when its read doesn't have an identity, or when
/// the whole read doesn't show an entry the split's read shows after line 0
/// and before its stable line.
pub(crate) fn assert_resumes_at_every_split<Line: ComparedMalformedLine>(
    transcript: &dyn SplitTranscript,
    reader: &dyn TranscriptReader,
    read_whole: &dyn Fn(&Path) -> Option<WholeTranscript<Line>>,
) -> SplitOutcomes {
    let source = transcript.source();
    transcript.write_whole();
    let whole =
        read_whole(source).unwrap_or_else(|| panic!("{} reads as a transcript", source.display()));
    let mut outcomes = SplitOutcomes::default();
    for split in 0..transcript.split_count() {
        let name = format!(
            "{} at split {split} ({})",
            source.display(),
            transcript.split_place(split)
        );
        transcript.write_split(split);
        let prefix = read_whole(source);
        transcript.write_whole();
        let Some(prefix) = prefix else {
            continue;
        };

        match resume(reader, crate::history::FOR_FIXTURES, source, &prefix.read).unwrap() {
            Resumption::Window(window) => {
                assert_window_completes(
                    &format!("{name} from line {}", window.start_line),
                    reader,
                    source,
                    &prefix,
                    &window,
                    &whole,
                );
                outcomes.windows += 1;
            }
            Resumption::FullRead => {
                assert!(
                    prefix.read.identity.is_empty(),
                    "{name}: only a read without an identity reads whole"
                );
                outcomes.full_reads += 1;
            }
            Resumption::ChangesEarlierEntry => {
                let stable_line = prefix
                    .read
                    .stable_line
                    .unwrap_or_else(|| panic!("{name}: a read with an identity has a stable line"));
                let shown = listed(&whole.entries);
                let before_stable_line = prefix
                    .entries
                    .iter()
                    .filter(|(record, _)| record.line > 0 && record.line < stable_line)
                    .cloned()
                    .collect::<Vec<_>>();
                assert!(
                    listed(&before_stable_line)
                        .iter()
                        .any(|entry| !shown.contains(entry)),
                    "{name}: only a transcript whose later records change or hide an entry \
                     before the split's stable line reads whole"
                );
                outcomes.changes_earlier_entry += 1;
            }
        }
    }
    outcomes
}

/// `entries` as text a test compares.
pub(crate) fn listed(entries: &[(RecordLine, LogEntry)]) -> Vec<String> {
    entries
        .iter()
        .map(|(record, entry)| format!("{} {entry:?}", record.line))
        .collect()
}

/// Asserts that `prefix`, a read of the beginning of the transcript at
/// `source`, up to the window's first line, and then `window`, the read
/// resumed from it over the whole transcript, contain the entries and
/// malformed lines of `whole`, one read of the whole transcript. The window
/// leaves `whole`'s [`TranscriptRead`], and the leading entries `reader`
/// derives from it equal `whole`'s entries at line 0.
pub(crate) fn assert_window_completes<Line: ComparedMalformedLine>(
    name: &str,
    reader: &dyn TranscriptReader,
    source: &Path,
    prefix: &WholeTranscript<Line>,
    window: &ResumedWindow,
    whole: &WholeTranscript<Line>,
) {
    let (whole_leading, whole_after_leading): (Vec<_>, Vec<_>) = whole
        .entries
        .iter()
        .cloned()
        .partition(|(record, _)| record.line == 0);
    let kept = prefix
        .entries
        .iter()
        .filter(|(record, _)| record.line > 0 && record.line < window.start_line)
        .chain(&window.entries)
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        listed(&kept),
        listed(&whole_after_leading),
        "{name}: the prefix and the window contain the whole read's entries"
    );
    let malformed = prefix
        .malformed_lines
        .iter()
        .filter(|line| line.line_number() < window.start_line)
        .cloned()
        .chain(window.malformed_lines.iter().map(Line::of_window))
        .collect::<Vec<_>>();
    assert_eq!(
        malformed, whole.malformed_lines,
        "{name}: the prefix and the window contain the whole read's malformed lines"
    );
    assert_eq!(
        window.read, whole.read,
        "{name}: the window leaves the whole read's `TranscriptRead`"
    );
    let leading = reader.leading_entries(source, &window.read).unwrap();
    assert_eq!(
        listed(&leading),
        listed(&whole_leading),
        "{name}: the leading entries after the window are the whole read's"
    );
}
