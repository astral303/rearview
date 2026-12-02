//! Codex's truncation of a script's output over its token limit. Codex joins
//! the text items after the header with `\n` and replaces them with one
//! item:
//!
//! ```text
//! Warning: truncated output (original token count: <N>)
//! Total output lines: <L>
//!
//! <first half>…<R> tokens truncated…<second half>
//! ```
//!
//! The halves have the same number of bytes, each rounded to a character
//! boundary, so the marker can split a word, a JSON escape sequence or a
//! `\r\n` pair.

use super::{
    CommandResult, OrderedJson, Reading, command_results_text, input_text, line_text, output_lines,
};
use crate::tool_format::with_thousands_separators;
use serde_json::Value;
use std::ops::Range;

const WARNING_PREFIX: &str = "Warning: truncated output (original token count: ";
const LINE_COUNT_PREFIX: &str = ")\nTotal output lines: ";
const BODY_PREFIX: &str = "\n\n";
const MARKER_START: &str = "…";
const MARKER_END: &str = " tokens truncated…";
/// The most bytes Codex's rounding to a character boundary removes from a
/// half: it moves the first half's end back and the second half's start
/// forward.
const HALF_ROUNDING_BYTES: usize = 3;

/// A script's output that Codex truncated.
pub(super) struct TruncatedOutput<'a> {
    original_tokens: u64,
    removed_tokens: u64,
    /// True when Codex also removed a line break: `Total output lines`
    /// counts more lines than the truncated text has.
    removed_line_breaks: bool,
    before_marker: &'a str,
    marker: &'a str,
    after_marker: &'a str,
}

impl<'a> TruncatedOutput<'a> {
    /// `items` as Codex's truncation of a script's output: one `input_text`
    /// item of the form above. `None` for any other items.
    pub(super) fn parse(items: &'a [Value]) -> Option<Self> {
        let [item] = items else {
            return None;
        };
        let text = input_text(item)?;
        let (original_tokens, rest) = leading_number(text.strip_prefix(WARNING_PREFIX)?)?;
        let (line_count, rest) = leading_number(rest.strip_prefix(LINE_COUNT_PREFIX)?)?;
        let body = rest.strip_prefix(BODY_PREFIX)?;
        let (marker, removed_tokens) = codex_marker(body)?;
        let body_line_count = u64::try_from(body.lines().count()).ok()?;
        if line_count < body_line_count {
            return None;
        }
        Some(Self {
            original_tokens,
            removed_tokens,
            removed_line_breaks: line_count > body_line_count,
            before_marker: &body[..marker.start],
            marker: &body[marker.clone()],
            after_marker: &body[marker.end..],
        })
    }

    /// The header line's note: `Codex truncated <R> of <N> tokens`.
    pub(super) fn header_note(&self) -> String {
        format!(
            "Codex truncated {} of {} tokens",
            with_thousands_separators(self.removed_tokens),
            with_thousands_separators(self.original_tokens)
        )
    }

    /// Each line before and after the marker's line as [`line_text`] reads
    /// it, and the marker's line as [`Self::marker_line_text`] reads it.
    pub(super) fn text(&self) -> String {
        let (lines_before, opening) = match self.before_marker.rsplit_once('\n') {
            Some((lines, opening)) => (Some(lines), opening),
            None => (None, self.before_marker),
        };
        let (ending, lines_after) = match self.after_marker.split_once('\n') {
            Some((ending, lines)) => (ending, Some(lines)),
            None => (self.after_marker, None),
        };
        let whole_lines = |lines: Option<&'a str>| {
            lines
                .into_iter()
                .flat_map(|lines| lines.split('\n'))
                .filter_map(line_text)
        };
        whole_lines(lines_before)
            .chain([self.marker_line_text(opening, ending)])
            .chain(whole_lines(lines_after))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The line Codex placed the marker in, the marker on a line of its own.
    ///
    /// When Codex also removed a line break, or the truncated output is in
    /// an array, `opening` and `ending` belong to different results, and
    /// [`Self::sides_text`] reads each on its own.
    ///
    /// Otherwise:
    /// - A command result truncated inside its output, [`TruncatedResult`],
    ///   reads as its opening, the marker, the end of the output, then its
    ///   note.
    /// - Such a result whose `ending` doesn't close the output reads with its
    ///   escape sequences read, its keys and brackets as written.
    /// - Any other line reads as written.
    fn marker_line_text(&self, opening: &str, ending: &str) -> String {
        // The second half starts at the `\r` of a `\r\n` line end.
        let ending = if ending == "\r" { "" } else { ending };
        let result = TruncatedResult::parse(opening);
        if self.removed_line_breaks || result.as_ref().is_some_and(|result| result.in_array) {
            return self.sides_text(result, opening, ending);
        }
        let Some(result) = result else {
            return around_marker(opening, self.marker, ending);
        };
        match output_ending(ending) {
            Some(output_ending) => join_lines([
                Some(result.opening),
                Some(self.marker.to_owned()),
                Some(output_ending),
                result.note,
            ]),
            None => around_marker(&escapes_read(opening), self.marker, &escapes_read(ending)),
        }
    }

    /// `opening`, the marker and `ending`, each side read on its own:
    ///
    /// | `opening` | `ending` | Reads as |
    /// | --- | --- | --- |
    /// | a [`TruncatedResult`] | closes an output | its opening and note, the marker, the end of the output |
    /// | a [`TruncatedResult`] | anything else | its opening and note, the marker, `ending` with its escape sequences read |
    /// | anything else | closes an output | `opening` as [`line_text`] reads it, the marker, the end of the output |
    /// | anything else | anything else | each side as [`line_text`] reads it |
    fn sides_text(&self, result: Option<TruncatedResult>, opening: &str, ending: &str) -> String {
        let after_marker = output_ending(ending)
            .or_else(|| command_results_text(ending))
            .unwrap_or_else(|| match result {
                Some(_) => escapes_read(ending),
                None => ending.to_owned(),
            });
        let before_marker = match result {
            Some(result) => join_lines([Some(result.opening), result.note]),
            None => line_text(opening).unwrap_or_default(),
        };
        around_marker(&before_marker, self.marker, &after_marker)
    }
}

/// The lines that aren't empty, joined with `\n`.
fn join_lines<const N: usize>(lines: [Option<String>; N]) -> String {
    lines
        .into_iter()
        .flatten()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// `text` with its escape sequences read and `\r\n` line ends read as `\n`.
fn escapes_read(text: &str) -> String {
    read_escapes(text).replace("\r\n", "\n")
}

/// The number `text` opens with, and the text after it.
fn leading_number(text: &str) -> Option<(u64, &str)> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    Some((text[..digits].parse().ok()?, &text[digits..]))
}

/// The position of Codex's marker in `body`, and the tokens it counts. A
/// marker the script's own output contains has halves of unequal length
/// around it.
fn codex_marker(body: &str) -> Option<(Range<usize>, u64)> {
    body.match_indices(MARKER_START).find_map(|(start, _)| {
        let (removed_tokens, rest) = leading_number(&body[start + MARKER_START.len()..])?;
        let after_marker = rest.strip_prefix(MARKER_END)?;
        let end = body.len() - after_marker.len();
        (start.abs_diff(after_marker.len()) <= HALF_ROUNDING_BYTES)
            .then_some((start..end, removed_tokens))
    })
}

/// `before`, `marker` on a line of its own, then `after`.
fn around_marker(before: &str, marker: &str, after: &str) -> String {
    let mut text = before.to_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(marker);
    if !after.is_empty() && !after.starts_with('\n') {
        text.push('\n');
    }
    text.push_str(after);
    text
}

/// The start of a line that opens as a command result, or as a wrapper
/// [`Reading`] reads, and ends inside the result's `output`.
struct TruncatedResult {
    /// The label lines and the start of the output.
    opening: String,
    /// The result's [`CommandResult::note`].
    note: Option<String>,
    /// True when the result is an element of an array, at any level: the
    /// text after the marker can end another element's output.
    in_array: bool,
}

impl TruncatedResult {
    fn parse(line: &str) -> Option<Self> {
        let (string_start, closing_brackets) = open_string(line)?;
        let in_array = closing_brackets.contains(']');
        let output = read_escapes(&line[string_start + 1..]);
        let completed = format!(
            "{}{}{closing_brackets}",
            &line[..string_start],
            Value::String(output)
        );
        let value: OrderedJson = serde_json::from_str(&completed).ok()?;
        if !ends_with_command_result_output(&value) {
            return None;
        }
        let (opening, note) = Reading::of(&value, &[])?.lines_and_note();
        Some(Self {
            opening,
            note,
            in_array,
        })
    }
}

/// The position of the opening quote of the string `text` ends inside, and
/// the brackets that close the arrays and objects open around that string.
/// `None` when `text` doesn't end inside a string, or closes a bracket it
/// didn't open.
fn open_string(text: &str) -> Option<(usize, String)> {
    let mut closing_brackets = Vec::new();
    let mut string_start = None;
    for (index, byte) in unescaped_bytes(text) {
        match (string_start, byte) {
            (Some(_), b'"') => string_start = None,
            (Some(_), _) => {}
            (None, b'"') => string_start = Some(index),
            (None, b'{') => closing_brackets.push('}'),
            (None, b'[') => closing_brackets.push(']'),
            (None, b'}' | b']') => {
                closing_brackets.pop()?;
            }
            (None, _) => {}
        }
    }
    Some((string_start?, closing_brackets.iter().rev().collect()))
}

/// Each byte of `text` and its position, without the backslashes that open
/// an escape sequence and the bytes they escape.
fn unescaped_bytes(text: &str) -> impl Iterator<Item = (usize, u8)> + '_ {
    let mut escaped = false;
    text.bytes().enumerate().filter(move |&(_, byte)| {
        let opens_escape = !escaped && byte == b'\\';
        let is_unescaped = !escaped && !opens_escape;
        escaped = opens_escape;
        is_unescaped
    })
}

/// True when the last field or element of `value`, at every level, is the
/// `output` of a command result.
fn ends_with_command_result_output(value: &OrderedJson) -> bool {
    match value {
        OrderedJson::Scalar(_) => false,
        OrderedJson::Array(elements) => {
            elements.last().is_some_and(ends_with_command_result_output)
        }
        OrderedJson::Object(fields) => match fields.last() {
            Some((key, OrderedJson::Scalar(_))) => {
                key == "output" && CommandResult::of(fields).is_some()
            }
            Some((_, nested)) => ends_with_command_result_output(nested),
            None => false,
        },
    }
}

/// The end of a command's output that `ending` closes, read as
/// [`output_lines`] reads an output: the text up to the string's closing
/// quote. `None` unless only closing brackets follow that quote.
///
/// A quote that opens `ending` reads as a quote of the output when the
/// string closes after it: it is the second half of an escaped quote whose
/// backslash Codex removed.
fn output_ending(ending: &str) -> Option<String> {
    let closes_output = |quote: usize| {
        let brackets = &ending[quote + 1..];
        !brackets.is_empty() && brackets.bytes().all(|byte| matches!(byte, b'}' | b']'))
    };
    let quote = closing_quote(ending)
        .filter(|&quote| closes_output(quote))
        .or_else(|| {
            let quote = 1 + closing_quote(ending.strip_prefix('"')?)?;
            closes_output(quote).then_some(quote)
        })?;
    Some(output_lines(&read_escapes(&ending[..quote])))
}

/// The position of the first quote in `text` that a backslash doesn't
/// escape.
fn closing_quote(text: &str) -> Option<usize> {
    unescaped_bytes(text)
        .find(|&(_, byte)| byte == b'"')
        .map(|(index, _)| index)
}

/// `text` with each JSON escape sequence read as the character it stands
/// for. An escape sequence that `text` ends inside is left out; any other
/// backslash stays as written.
fn read_escapes(text: &str) -> String {
    let mut read = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(backslash) = rest.find('\\') {
        read.push_str(&rest[..backslash]);
        let sequence = &rest[backslash..];
        match Escape::at_start_of(sequence) {
            Escape::Read { character, length } => {
                read.push(character);
                rest = &sequence[length..];
            }
            Escape::Unfinished => return read,
            Escape::Invalid => {
                read.push('\\');
                rest = &sequence[1..];
            }
        }
    }
    read.push_str(rest);
    read
}

/// A JSON escape sequence at the start of a text that opens with a
/// backslash.
enum Escape {
    Read {
        character: char,
        length: usize,
    },
    /// The text ends inside the sequence.
    Unfinished,
    Invalid,
}

impl Escape {
    const UNICODE_PREFIX: &str = "\\u";
    const UNICODE_DIGITS: usize = 4;
    /// `\uXXXX`.
    const UNICODE_LENGTH: usize = 6;
    const HIGH_SURROGATES: Range<u32> = 0xD800..0xDC00;
    const LOW_SURROGATES: Range<u32> = 0xDC00..0xE000;

    fn at_start_of(sequence: &str) -> Self {
        let Some(letter) = sequence[1..].chars().next() else {
            return Self::Unfinished;
        };
        let character = match letter {
            '"' | '\\' | '/' => letter,
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => return Self::unicode(sequence),
            _ => return Self::Invalid,
        };
        Self::Read {
            character,
            length: 2,
        }
    }

    /// `\uXXXX`, or a surrogate pair of two, as `serde_json` reads them. A
    /// half of a pair without the other half reads as U+FFFD; a high half
    /// that the text ends after, or inside the low half of, is unfinished.
    fn unicode(sequence: &str) -> Self {
        let unit = match Self::code_unit(sequence) {
            Ok(unit) => unit,
            Err(escape) => return escape,
        };
        let after = &sequence[Self::UNICODE_LENGTH..];
        if Self::HIGH_SURROGATES.contains(&unit) {
            if Self::UNICODE_PREFIX.starts_with(after) {
                return Self::Unfinished;
            }
            if after.starts_with(Self::UNICODE_PREFIX) {
                match Self::code_unit(after) {
                    Err(Self::Unfinished) => return Self::Unfinished,
                    Ok(low) if Self::LOW_SURROGATES.contains(&low) => {
                        let pair = 0x10000 + ((unit - 0xD800) << 10) + (low - 0xDC00);
                        return Self::Read {
                            character: char::from_u32(pair).unwrap_or(char::REPLACEMENT_CHARACTER),
                            length: 2 * Self::UNICODE_LENGTH,
                        };
                    }
                    _ => {}
                }
            }
        }
        Self::Read {
            character: char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER),
            length: Self::UNICODE_LENGTH,
        }
    }

    /// The UTF-16 code unit of the `\uXXXX` that opens `sequence`.
    fn code_unit(sequence: &str) -> Result<u32, Self> {
        let digits = &sequence[Self::UNICODE_PREFIX.len()..];
        let hex_digits = digits
            .bytes()
            .take(Self::UNICODE_DIGITS)
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if hex_digits < Self::UNICODE_DIGITS {
            return Err(if hex_digits == digits.len() {
                Self::Unfinished
            } else {
                Self::Invalid
            });
        }
        u32::from_str_radix(&digits[..Self::UNICODE_DIGITS], 16).map_err(|_| Self::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use crate::history::format::codex::output_text;
    use serde_json::{Value, json};

    const HEADER: &str = "Script completed\nWall time 0.3 seconds\nOutput:\n";
    /// The header line of a script whose output Codex truncated with
    /// [`truncated_item`].
    const TRUNCATED_HEADER_LINE: &str =
        "Script completed · Wall time 0.3 seconds · Codex truncated 1,862 of 11,862 tokens";
    const MARKER: &str = "…1862 tokens truncated…";
    /// Codex's fields of a failed command's result, before its `output`.
    const FAILED_FIELDS: &str =
        r#""chunk_id":"aa7720","wall_time_seconds":0.5,"exit_code":2,"original_token_count":9"#;

    /// The output of a tool result of `items`, each an `input_text` item.
    fn output_of(items: &[&str]) -> String {
        let items: Vec<Value> = items
            .iter()
            .map(|text| json!({"type": "input_text", "text": text}))
            .collect();
        output_text(json!({"output": items}).as_object().unwrap())
    }

    /// The item Codex writes in place of a script's text items when it
    /// removes 1,862 of their 11,862 tokens, and `removed_line_breaks` line
    /// breaks, between `before` and `after`.
    fn truncated_item(before: &str, after: &str, removed_line_breaks: usize) -> String {
        assert!(
            before.len().abs_diff(after.len()) <= super::HALF_ROUNDING_BYTES,
            "Codex keeps as many bytes before the marker as after it: {} and {}",
            before.len(),
            after.len()
        );
        let body = format!("{before}{MARKER}{after}");
        let line_count = body.lines().count() + removed_line_breaks;
        format!(
            "Warning: truncated output (original token count: 11862)\nTotal output lines: {line_count}\n\n{body}"
        )
    }

    /// The lines below the header line that `item` reads as, after a
    /// completed script's header.
    fn reads_as(item: &str) -> String {
        let output = output_of(&[HEADER, item]);
        output
            .strip_prefix(TRUNCATED_HEADER_LINE)
            .and_then(|lines| lines.strip_prefix('\n'))
            .unwrap_or_else(|| {
                panic!("the output opens with the truncated header line: {output:?}")
            })
            .to_owned()
    }

    fn assert_reads_as_written(items: &[&str]) {
        let mut expected = "Script completed · Wall time 0.3 seconds".to_owned();
        for item in items {
            expected.push('\n');
            expected.push_str(item);
        }
        let mut all_items = vec![HEADER];
        all_items.extend_from_slice(items);

        assert_eq!(
            output_of(&all_items),
            expected,
            "the items read as the script passed them"
        );
    }

    #[test]
    fn header_line_shows_tokens_codex_truncated_for_each_status() {
        let item = truncated_item("alpha\nbravo", "charlie\ndel", 0);
        for status in [
            "Script completed",
            "Script failed",
            "Script terminated",
            "Script running with cell ID 3",
        ] {
            let output = output_of(&[
                &format!("{status}\nWall time 0.3 seconds\nOutput:\n"),
                &item,
            ]);

            assert_eq!(
                output.lines().next(),
                Some(
                    format!(
                        "{status} · Wall time 0.3 seconds · Codex truncated 1,862 of 11,862 tokens"
                    )
                    .as_str()
                ),
                "the header line ends with Codex's token counts in place of the warning lines"
            );
        }
    }

    #[test]
    fn marker_in_plain_text_reads_on_line_of_its_own() {
        let item = truncated_item(
            "Use `--tests RECEIPT` for existing test artifa",
            " including sibling study directories.\nDone.",
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "Use `--tests RECEIPT` for existing test artifa\n{MARKER}\n including sibling study directories.\nDone."
            )
        );
    }

    #[test]
    fn result_truncated_inside_output_reads_as_label_output_and_exit_code_below_end() {
        let item = truncated_item(
            &format!(
                r#"{{"i":0,"status":"fulfilled","value":{{{FAILED_FIELDS},"output":"\r\nfirst line\r\nThe dispatcher excerpt ide"#
            ),
            r#"ntifies the result\r\nanother line of the output\r\nsecond to last line of the output\r\nlast line of the output\r\nlast line of the output, written once more again\r\n\r\n"}}"#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "i: 0 · fulfilled\nfirst line\nThe dispatcher excerpt ide\n{MARKER}\nntifies the result\nanother line of the output\nsecond to last line of the output\nlast line of the output\nlast line of the output, written once more again\nExit code: 2"
            )
        );
    }

    #[test]
    fn running_result_truncated_inside_output_shows_its_process_below_end() {
        let item = truncated_item(
            r#"{"chunk_id":"aa7720","wall_time_seconds":10.0,"session_id":24279,"original_token_count":3,"output":"Compiling rearview\r\nCompil"#,
            r#"ing tests\r\nCompiling the benchmarks of the crate\r\nCompiling the examples of the crate\r\nCompiling the docs\r\nLinking\r\n"}"#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "Compiling rearview\nCompil\n{MARKER}\ning tests\nCompiling the benchmarks of the crate\nCompiling the examples of the crate\nCompiling the docs\nLinking\nProcess running with session ID 24279"
            )
        );
    }

    #[test]
    fn escape_sequence_marker_splits_isnt_shown_before_marker() {
        for split_escape in [r"\", r"\u00"] {
            let item = truncated_item(
                &format!(r#"{{{FAILED_FIELDS},"output":"tab\tseparated\r\nline{split_escape}"#),
                &format!(
                    r#"{}\r\nlast line of the output of the failed command\r\n"}}"#,
                    "end of the line ".repeat(4)
                ),
                0,
            );

            assert_eq!(
                reads_as(&item).lines().take(3).collect::<Vec<_>>(),
                ["tab\tseparated", "line", MARKER],
                "the part of {split_escape:?} before the marker isn't shown"
            );
        }
    }

    #[test]
    fn escaped_quote_marker_splits_reads_as_quote_after_marker() {
        let item = truncated_item(
            &format!(
                r#"{{{FAILED_FIELDS},"output":"{{\r\n  \"name\": \"alpha\",\r\n  \"value\": \"#
            ),
            r#""bravo, the value that the script printed in the last field of the output and that the test reads from its end, after a quote\"\r\n}\r\n"}"#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "{{\n  \"name\": \"alpha\",\n  \"value\": \n{MARKER}\n\"bravo, the value that the script printed in the last field of the output and that the test reads from its end, after a quote\"\n}}\nExit code: 2"
            )
        );
    }

    #[test]
    fn result_truncated_across_results_shows_exit_code_above_marker_and_end_without_label() {
        let item = truncated_item(
            &format!(
                r#"{{"label":"build",{FAILED_FIELDS},"output":"compile start of the crate rearview\r\nerror: build fai"#
            ),
            r#"led to link\r\nend of a later result\r\n"}}
---RESULT_2---
{"chunk_id":"bb8831","wall_time_seconds":0.2,"exit_code":0,"original_token_count":3,"output":"clean\r\n"}"#,
            2,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "label: build\ncompile start of the crate rearview\nerror: build fai\nExit code: 2\n{MARKER}\nled to link\nend of a later result\n---RESULT_2---\nclean"
            )
        );
    }

    #[test]
    fn result_with_fields_after_output_reads_with_escape_sequences_read() {
        let item = truncated_item(
            &format!(
                r#"{{"item":"src/lib.rs","result":{{{FAILED_FIELDS},"output":"alpha\r\nbravo cha"#
            ),
            r#"rlie\r\ndelta \"quoted\" and a path, C:\\src\\lib.rs\r\nlast line of the output of the command that the script ran first\r\n"},"attempt":1}"#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                r#"{{"item":"src/lib.rs","result":{{{FAILED_FIELDS},"output":"alpha
bravo cha
{MARKER}
rlie
delta "quoted" and a path, C:\src\lib.rs
last line of the output of the command that the script ran first
"}},"attempt":1}}"#
            )
        );
    }

    #[test]
    fn lines_beside_marker_line_read_as_items_of_their_own() {
        let result = r#"{"chunk_id":"bb8831","wall_time_seconds":0.2,"exit_code":0,"original_token_count":3,"output":"\r\nclean\r\n"}"#;
        let empty_result = r#"{"chunk_id":"cc9942","wall_time_seconds":0.1,"exit_code":0,"original_token_count":0,"output":""}"#;
        let mcp_result = r#"{"content":[{"type":"text","text":"found"}],"isError":false}"#;
        let item = truncated_item(
            &format!("{result}\n---RESULT_2---\n{empty_result}\nplain te"),
            &format!(
                "xt continues\n{mcp_result}\n---RESULT_3---\n{result}\nthe last line of the output, too"
            ),
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "clean\n---RESULT_2---\nplain te\n{MARKER}\nxt continues\n{mcp_result}\n---RESULT_3---\nclean\nthe last line of the output, too"
            )
        );
    }

    #[test]
    fn json_of_another_kind_truncated_by_codex_stays_as_written() {
        let item = truncated_item(
            r#"{"content":[{"type":"text","text":"{\n  \"hits\": [\n    {\"url\": \"https://example.com/a\"}"#,
            r#"{\"url\": \"https://example.com/last-page\"}\n  ],\n  \"nbHits\": 6\n}"}],"isError":false}"#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                r#"{{"content":[{{"type":"text","text":"{{\n  \"hits\": [\n    {{\"url\": \"https://example.com/a\"}}
{MARKER}
{{\"url\": \"https://example.com/last-page\"}}\n  ],\n  \"nbHits\": 6\n}}"}}],"isError":false}}"#
            )
        );
    }

    #[test]
    fn marker_in_commands_own_output_stays_in_its_line() {
        let own_marker = "…20 tokens truncated…";
        let item = truncated_item(
            &format!("head of the log{own_marker}tail of the log\nfirst half"),
            " second half\nthe last lines of the output, padded to its length",
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "head of the log{own_marker}tail of the log\nfirst half\n{MARKER}\n second half\nthe last lines of the output, padded to its length"
            )
        );
    }

    #[test]
    fn item_unlike_codex_truncation_reads_as_written() {
        let warning = "Warning: truncated output (original token count: 11862)";
        let body = format!("alpha\nbravo{MARKER}charlie\ndel");
        let without_line_count = format!("{warning}\n\n{body}");
        let halves_four_bytes_apart =
            format!("{warning}\nTotal output lines: 3\n\nalpha\nbravo{MARKER}charlie\ndelta e");
        let fewer_lines_than_body = format!("{warning}\nTotal output lines: 1\n\n{body}");

        assert_reads_as_written(&[&without_line_count]);
        assert_reads_as_written(&[&halves_four_bytes_apart]);
        assert_reads_as_written(&[&fewer_lines_than_body]);
        assert_reads_as_written(&[&truncated_item("alpha\nbravo", "charlie\ndel", 0), "done"]);
    }

    #[test]
    fn halves_three_bytes_apart_read_as_codex_truncation() {
        let item = truncated_item("alpha\nbravo", "charlie\ndelta ", 0);

        assert_eq!(
            reads_as(&item),
            format!("alpha\nbravo\n{MARKER}\ncharlie\ndelta ")
        );
    }

    #[test]
    fn marker_at_start_or_end_of_line_reads_on_line_of_its_own() {
        let at_start = truncated_item("first line\n", "rest of line", 0);
        let at_end = truncated_item("the first li", "\nsecond line", 0);

        assert_eq!(
            reads_as(&at_start),
            format!("first line\n{MARKER}\nrest of line")
        );
        assert_eq!(
            reads_as(&at_end),
            format!("the first li\n{MARKER}\nsecond line")
        );
    }

    #[test]
    fn second_half_opening_at_carriage_return_doesnt_show_it() {
        let item = truncated_item("line one\r\nline tw", "\r\nline three\r\nline f", 0);

        assert_eq!(
            reads_as(&item),
            format!("line one\r\nline tw\n{MARKER}\nline three\r\nline f")
        );
    }

    #[test]
    fn result_truncated_in_array_shows_exit_code_above_marker_and_later_element_end() {
        let item = truncated_item(
            &format!(
                r#"[{{"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":"lint clean\r\n","label":"lint"}},{{{FAILED_FIELDS},"output":"build start\r\nerror: link fai"#
            ),
            &format!(
                r#"ed\r\n{}test result: ok\r\n"}}]"#,
                r"test passes ... ok\r\n".repeat(10)
            ),
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "label: lint\nlint clean\n[1]\nbuild start\nerror: link fai\nExit code: 2\n{MARKER}\ned\n{}test result: ok",
                "test passes ... ok\n".repeat(10)
            )
        );
    }

    #[test]
    fn whole_result_line_beside_marker_reads_as_item_of_its_own() {
        let result = r#"{"chunk_id":"bb8831","wall_time_seconds":0.2,"exit_code":0,"original_token_count":3,"output":"clean\r\n"}"#;
        let before_marker = truncated_item(
            result,
            "ter line of plain text after the result\nthe last line of the output, padded to the length of the result",
            1,
        );
        let after_marker = truncated_item(
            "plain text before the result\nthe line before the marker, padded to the length of the whole result line.",
            result,
            1,
        );

        assert_eq!(
            reads_as(&before_marker),
            format!(
                "clean\n{MARKER}\nter line of plain text after the result\nthe last line of the output, padded to the length of the result"
            )
        );
        assert_eq!(
            reads_as(&after_marker),
            format!(
                "plain text before the result\nthe line before the marker, padded to the length of the whole result line.\n{MARKER}\nclean"
            )
        );
    }

    #[test]
    fn result_truncated_before_other_text_reads_as_opening_and_text_with_escape_sequences_read() {
        let item = truncated_item(
            &format!(
                r#"{{"label":"build",{FAILED_FIELDS},"output":"compile start\r\nerror: build fai"#
            ),
            r#"ter text that \"quotes\" a path, C:\\src\\lib.rs, on a later line
the last line of the output, which the later command printed at its end too"#,
            1,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                r#"label: build
compile start
error: build fai
Exit code: 2
{MARKER}
ter text that "quotes" a path, C:\src\lib.rs, on a later line
the last line of the output, which the later command printed at its end too"#
            )
        );
    }

    #[test]
    fn other_text_before_output_end_reads_as_written_then_end_of_output() {
        let item = truncated_item(
            "plain text of an earlier line, then the li",
            r#"ne end of a later command's output\r\n"}"#,
            1,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "plain text of an earlier line, then the li\n{MARKER}\nne end of a later command's output"
            )
        );
    }

    #[test]
    fn script_field_after_output_truncated_reads_as_written() {
        let opening = r#"{"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":"done","label":"li"#;
        let ending = r#"nt of the files in the crate that the script checked first and reported to the user at the very end of its run"}"#;
        let item = truncated_item(opening, ending, 0);

        assert_eq!(reads_as(&item), format!("{opening}\n{MARKER}\n{ending}"));
    }

    #[test]
    fn ending_whose_quote_no_bracket_follows_reads_with_escape_sequences_read() {
        let item = truncated_item(
            &format!(r#"{{{FAILED_FIELDS},"output":"alpha\r\nbra"#),
            r#"vo\r\nthe end of the output of the command that the script ran, and more lines that it printed at its end""#,
            0,
        );

        assert_eq!(
            reads_as(&item),
            format!(
                r#"{{{FAILED_FIELDS},"output":"alpha
bra
{MARKER}
vo
the end of the output of the command that the script ran, and more lines that it printed at its end""#
            )
        );
    }

    #[test]
    fn escape_sequences_read_as_characters_and_invalid_ones_as_written() {
        let cases = [
            (r"\u001b[0m", "\u{1b}[0m"),
            (r"\x", r"\x"),
            (r"\b\f\/", "\u{8}\u{c}/"),
            (r"\uD83D\uDE00", "😀"),
            (r"\uD83D and \uDE00", "\u{FFFD} and \u{FFFD}"),
            (r"tab\", "tab"),
            (r"tab\u00", "tab"),
            (r"tab\uD83D", "tab"),
            (r"tab\uD83D\uDE", "tab"),
        ];
        for (text, read) in cases {
            assert_eq!(super::read_escapes(text), read, "the reading of {text:?}");
        }
    }
}
