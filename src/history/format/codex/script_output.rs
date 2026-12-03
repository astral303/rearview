//! The output of a Codex code-mode script (`exec`, and a later `wait`).
//!
//! - Codex opens the output with a header item: the script's status, its
//!   wall time and `Output:`, each on a line of its own. The header reads
//!   here as one line.
//! - Codex stores a command's result that the script passes to `text()` as
//!   one JSON line. The result reads here as the command's output.
//! - Over the script's token limit, Codex replaces the items after the
//!   header with one item, [`TruncatedOutput`].

mod truncation;

use super::output_item_text;
use crate::history::format::{append_exit_code, append_output_note, trim_blank_lines};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;
use truncation::TruncatedOutput;

/// A tool result's output items that open with a script header.
pub(super) struct ScriptOutput<'a> {
    header: ScriptHeader<'a>,
    body: ScriptBody<'a>,
}

/// The items after a script's header.
enum ScriptBody<'a> {
    Items(&'a [Value]),
    Truncated(TruncatedOutput<'a>),
}

impl<'a> ScriptOutput<'a> {
    /// `items` as a script's output; `None` when the first item is not a
    /// script header.
    pub(super) fn parse(items: &'a [Value]) -> Option<Self> {
        let (first, items) = items.split_first()?;
        let header = ScriptHeader::parse(input_text(first)?)?;
        let body = match TruncatedOutput::parse(items) {
            Some(truncated) => ScriptBody::Truncated(truncated),
            None => ScriptBody::Items(items),
        };
        Some(Self { header, body })
    }

    /// The header line, then each item's text on a line of its own. The
    /// output's first line follows the header line directly, without the
    /// `Output:` line. For an output Codex truncated, the header line ends
    /// with Codex's token counts in place of its warning lines.
    pub(super) fn text(&self) -> String {
        let mut text = self.header.text();
        match &self.body {
            ScriptBody::Items(items) => {
                for item_text in items.iter().filter_map(item_text) {
                    text.push('\n');
                    text.push_str(&item_text);
                }
            }
            ScriptBody::Truncated(truncated) => {
                text.push_str(" · ");
                text.push_str(&truncated.header_note());
                text.push('\n');
                text.push_str(&truncated.text());
            }
        }
        text
    }
}

/// The statuses of a script that ended, as a header's first line.
const FINISHED_STATUSES: [&str; 3] = ["Script completed", "Script failed", "Script terminated"];
/// The status of a script still running, as a header's first line before its
/// cell's ID.
const RUNNING_STATUS_PREFIX: &str = "Script running with cell ID ";
const WALL_TIME_PREFIX: &str = "Wall time ";
const OUTPUT_LINE_AND_END: &str = "\nOutput:\n";

/// The item Codex opens a script's output with:
/// `<status>\nWall time <seconds> seconds\nOutput:\n`. An experimental
/// Codex setting, off by default (`experimental_show_cell_overhead`), adds
/// the code-mode and overhead seconds after the wall time.
struct ScriptHeader<'a> {
    status: &'a str,
    /// The wall time line as Codex wrote it.
    wall_time: &'a str,
}

impl<'a> ScriptHeader<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let (status, wall_time) = text.strip_suffix(OUTPUT_LINE_AND_END)?.split_once('\n')?;
        let is_status = FINISHED_STATUSES.contains(&status)
            || status
                .strip_prefix(RUNNING_STATUS_PREFIX)
                .is_some_and(|cell_id| !cell_id.is_empty());
        let is_wall_time = wall_time.starts_with(WALL_TIME_PREFIX) && !wall_time.contains('\n');
        (is_status && is_wall_time).then_some(Self { status, wall_time })
    }

    /// One line, `<status> · <wall time line>`.
    fn text(&self) -> String {
        format!("{} · {}", self.status, self.wall_time)
    }
}

/// The text of an `input_text` item; `None` for an item of another type.
fn input_text(item: &Value) -> Option<&str> {
    if item.get("type").and_then(Value::as_str) != Some("input_text") {
        return None;
    }
    item.get("text").and_then(Value::as_str)
}

/// The text `item` of a script's output shows: [`output_item_text`]'s, or
/// the reading of the command results in it. `None` for an item without
/// text, and for a result that reads as nothing: an empty output with exit
/// code 0.
fn item_text(item: &Value) -> Option<String> {
    match input_text(item).and_then(command_results_text) {
        Some(text) => non_empty(text),
        None => output_item_text(item),
    }
}

/// The text a line of an item Codex truncated shows: the reading of the
/// command results in it, or the line as the script passed it. `None` for
/// a result that reads as nothing.
fn line_text(line: &str) -> Option<String> {
    match command_results_text(line) {
        Some(text) => non_empty(text),
        None => Some(line.to_owned()),
    }
}

/// The reading of `text` when it is JSON of a shape [`Reading::of`] reads,
/// with a command result in it; `None` leaves the text as the script
/// passed it.
fn command_results_text(text: &str) -> Option<String> {
    let value: OrderedJson = serde_json::from_str(text).ok()?;
    let reading = Reading::of(&value, &[])?;
    reading.has_command_result.then(|| reading.text())
}

/// The levels of arrays and objects a reading descends; deeper JSON stays
/// as the script passed it.
const MAX_NESTING: usize = 4;

/// A JSON array or object read as text: an optional label line, then the
/// lines of the command results in it.
struct Reading {
    /// The label line of the value's scalar fields; `None` for a value
    /// without one of its own.
    label: Option<String>,
    /// The lines below the label line, without [`Self::note`].
    body: String,
    /// The last line: the [`CommandResult::note`] of the value's last
    /// command result.
    note: Option<String>,
    has_command_result: bool,
}

impl Reading {
    /// `value` as text. `indices` are its indices in the arrays around it,
    /// such as `[0, 1]` for `[0][1]`; its depth is one more than their
    /// count. `None` for a value that isn't, or contains anything but, a
    /// command result, an object of label scalars, an object of label
    /// scalars beside one command result, or an array of those.
    fn of(value: &OrderedJson, indices: &[usize]) -> Option<Self> {
        let nesting = indices.len() + 1;
        if nesting > MAX_NESTING {
            return None;
        }
        match value {
            OrderedJson::Array(elements) if !elements.is_empty() => {
                Self::of_array(elements, indices)
            }
            OrderedJson::Object(fields) if !fields.is_empty() => Self::of_object(fields, nesting),
            _ => None,
        }
    }

    /// Each element's reading in order, under the line
    /// [`Self::under_position`] writes. An element that is an array reads
    /// its own elements in place, without a line of its own.
    fn of_array(elements: &[OrderedJson], indices: &[usize]) -> Option<Self> {
        let mut body = String::new();
        let mut note: Option<String> = None;
        let mut has_command_result = false;
        for (index, element) in elements.iter().enumerate() {
            let element_indices = [indices, &[index]].concat();
            let reading = Self::of(element, &element_indices)?;
            has_command_result |= reading.has_command_result;
            if let Some(earlier_note) = note.take() {
                append_output_note(&mut body, &earlier_note);
            }
            let (lines, element_note) = match element {
                OrderedJson::Array(_) => reading.lines_and_note(),
                _ => reading.under_position(&element_indices),
            };
            append_output_note(&mut body, &lines);
            note = element_note;
        }
        Some(Self {
            label: None,
            body,
            note,
            has_command_result,
        })
    }

    fn of_object(fields: &[(String, OrderedJson)], nesting: usize) -> Option<Self> {
        if let Some(result) = CommandResult::of(fields) {
            return Some(Self::command_result(
                label_line(script_fields(fields))?,
                &result,
            ));
        }
        let (results, scalars): (Vec<_>, Vec<_>) = fields
            .iter()
            .partition(|(_, value)| label_value(value).is_none());
        let label = label_line(scalars)?;
        match results.as_slice() {
            [] => Some(Self {
                label: non_empty(label),
                body: String::new(),
                note: None,
                has_command_result: false,
            }),
            [(_, OrderedJson::Object(result_fields))] if nesting < MAX_NESTING => {
                let result = CommandResult::of(result_fields)?;
                let has_script_fields = script_fields(result_fields).next().is_some();
                (!has_script_fields).then(|| Self::command_result(label, &result))
            }
            _ => None,
        }
    }

    fn command_result(label: String, result: &CommandResult<'_>) -> Self {
        Self {
            label: non_empty(label),
            body: output_lines(result.output),
            note: result.note(),
            has_command_result: true,
        }
    }

    /// The body below a line naming the array element at `indices`: its
    /// position, such as `[0][1]`, for an element without a label line; its
    /// label line in a top-level array; otherwise the position, ` · `, then
    /// the label line. And the note.
    fn under_position(self, indices: &[usize]) -> (String, Option<String>) {
        let position = || {
            indices
                .iter()
                .map(|index| format!("[{index}]"))
                .collect::<String>()
        };
        let line = match self.label {
            None => position(),
            Some(label) if indices.len() == 1 => label,
            Some(label) => format!("{} · {label}", position()),
        };
        (body_below(line, &self.body), self.note)
    }

    /// The label line, if any, then the body; and the note.
    fn lines_and_note(self) -> (String, Option<String>) {
        match self.label {
            Some(label) => (body_below(label, &self.body), self.note),
            None => (self.body, self.note),
        }
    }

    /// The label line, if any, then the body, then the note.
    fn text(self) -> String {
        let (mut text, note) = self.lines_and_note();
        if let Some(note) = note {
            append_output_note(&mut text, &note);
        }
        text
    }
}

/// `label`, with `body` on the lines below it.
fn body_below(mut label: String, body: &str) -> String {
    if !body.is_empty() {
        append_output_note(&mut label, body);
    }
    label
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// The fields of a command result outside [`CODEX_FIELDS`]: the ones the
/// script added.
fn script_fields(fields: &[(String, OrderedJson)]) -> impl Iterator<Item = &(String, OrderedJson)> {
    fields
        .iter()
        .filter(|(key, _)| !CODEX_FIELDS.contains(&key.as_str()))
}

/// The fields Codex writes in a command's result.
const CODEX_FIELDS: [&str; 6] = [
    "chunk_id",
    "wall_time_seconds",
    "exit_code",
    "session_id",
    "original_token_count",
    "output",
];

/// The `status` values of `Promise.allSettled`'s elements, which the label
/// line shows without their key.
const SETTLED_STATUSES: [&str; 2] = ["fulfilled", "rejected"];

/// `fields` as a label line: each `key: value` in order, joined with ` · `;
/// a settled `status` shows its value alone. `None` when a value is not a
/// label scalar ([`label_value`]).
fn label_line<'f>(fields: impl IntoIterator<Item = &'f (String, OrderedJson)>) -> Option<String> {
    let mut parts = Vec::new();
    for (key, value) in fields {
        let value = label_value(value)?;
        parts.push(
            if key == "status" && SETTLED_STATUSES.contains(&value.as_str()) {
                value
            } else {
                format!("{key}: {value}")
            },
        );
    }
    Some(parts.join(" · "))
}

/// A label scalar's text: a string without quotes, any other scalar as JSON
/// writes it, an empty array or object as `[]` or `{}`. `None` for any other
/// value, and for a string with a line break.
fn label_value(value: &OrderedJson) -> Option<String> {
    match value {
        OrderedJson::Scalar(Value::String(text)) => {
            (!text.contains(['\n', '\r'])).then(|| text.clone())
        }
        OrderedJson::Scalar(scalar) => Some(scalar.to_string()),
        OrderedJson::Array(elements) if elements.is_empty() => Some("[]".to_owned()),
        OrderedJson::Object(fields) if fields.is_empty() => Some("{}".to_owned()),
        OrderedJson::Array(_) | OrderedJson::Object(_) => None,
    }
}

/// A command's result as Codex returns it to a script.
struct CommandResult<'a> {
    output: &'a str,
    exit_code: Option<i64>,
    /// The process Codex keeps running after the result.
    session_id: Option<i64>,
}

impl<'a> CommandResult<'a> {
    /// `fields` as a command result: a string `output` and a numeric
    /// `wall_time_seconds`, with a string `chunk_id` and an integer
    /// `exit_code`, `session_id` and `original_token_count` when present.
    fn of(fields: &'a [(String, OrderedJson)]) -> Option<Self> {
        let field = |key: &str| {
            fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value)
        };
        let integer = |key: &str| match field(key) {
            None => Some(None),
            Some(value) => value.as_i64().map(Some),
        };
        let output = field("output")?.as_str()?;
        let has_codex_types = field("wall_time_seconds")?.is_number()
            && field("chunk_id").is_none_or(|chunk_id| chunk_id.as_str().is_some())
            && integer("original_token_count").is_some();
        if !has_codex_types {
            return None;
        }
        Some(Self {
            output,
            exit_code: integer("exit_code")?,
            session_id: integer("session_id")?,
        })
    }

    /// The line below the output: a failed command's exit code or a running
    /// process's session ID.
    fn note(&self) -> Option<String> {
        match (self.exit_code, self.session_id) {
            (Some(0), _) | (None, None) => None,
            (Some(code), _) => {
                let mut note = String::new();
                append_exit_code(&mut note, code);
                Some(note)
            }
            (None, Some(session_id)) => {
                Some(format!("Process running with session ID {session_id}"))
            }
        }
    }
}

/// A command's output with `\r\n` line ends read as `\n`, without blank
/// lines at either end.
fn output_lines(output: &str) -> String {
    trim_blank_lines(&output.replace("\r\n", "\n")).to_owned()
}

/// A JSON value whose objects keep their fields in the order the text gives
/// them: `serde_json::Map` sorts them, and a label line shows them in the
/// script's order.
enum OrderedJson {
    /// A string, a number, `true`, `false` or `null`.
    Scalar(Value),
    Array(Vec<OrderedJson>),
    Object(Vec<(String, OrderedJson)>),
}

impl OrderedJson {
    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Scalar(scalar) => scalar.as_str(),
            Self::Array(_) | Self::Object(_) => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Scalar(scalar) => scalar.as_i64(),
            Self::Array(_) | Self::Object(_) => None,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Self::Scalar(scalar) if scalar.is_number())
    }
}

impl<'de> Deserialize<'de> for OrderedJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(OrderedJsonVisitor)
    }
}

struct OrderedJsonVisitor;

impl<'de> Visitor<'de> for OrderedJsonVisitor {
    type Value = OrderedJson;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_bool<E>(self, value: bool) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::Bool(value)))
    }

    fn visit_i64<E>(self, value: i64) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::from(value)))
    }

    fn visit_f64<E>(self, value: f64) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::from(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::String(value.to_owned())))
    }

    fn visit_string<E>(self, value: String) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::String(value)))
    }

    fn visit_unit<E>(self) -> Result<OrderedJson, E> {
        Ok(OrderedJson::Scalar(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<OrderedJson, A::Error> {
        let mut elements = Vec::new();
        while let Some(element) = sequence.next_element()? {
            elements.push(element);
        }
        Ok(OrderedJson::Array(elements))
    }

    /// Fails on a key the object repeats: a label line or a command result
    /// would show one of its values and drop the other.
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OrderedJson, A::Error> {
        let mut fields: Vec<(String, OrderedJson)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, OrderedJson>()? {
            if fields.iter().any(|(earlier, _)| *earlier == key) {
                return Err(A::Error::custom(format!("duplicate key `{key}`")));
            }
            fields.push((key, value));
        }
        Ok(OrderedJson::Object(fields))
    }
}

#[cfg(test)]
mod tests {
    use super::super::output_text;
    use serde_json::{Value, json};

    const HEADER: &str = "Script completed\nWall time 0.3 seconds\nOutput:\n";
    /// The line [`HEADER`] reads as, with the line break before the first
    /// item.
    const HEADER_LINES: &str = "Script completed · Wall time 0.3 seconds\n";

    /// A command result with Codex's fields alone, as Codex writes them.
    const RESULT: &str = r##"{"chunk_id":"aa7720","wall_time_seconds":0.148416,"exit_code":0,"original_token_count":709,"output":"# Recorded\r\n\r\nlead | possible impact\r\n"}"##;
    /// The lines [`RESULT`] reads as.
    const RESULT_LINES: &str = "# Recorded\n\nlead | possible impact";
    const OTHER_RESULT: &str = r#"{"chunk_id":"bb8831","wall_time_seconds":0.2,"exit_code":0,"original_token_count":3,"output":"\r\nclean\r\n\r\n"}"#;
    const OTHER_RESULT_LINES: &str = "clean";

    /// The output of a tool result of `items`, each an `input_text` item.
    fn output_of(items: &[&str]) -> String {
        let items: Vec<Value> = items
            .iter()
            .map(|text| json!({"type": "input_text", "text": text}))
            .collect();
        output_text(json!({"output": items}).as_object().unwrap())
    }

    /// The text `item` reads as below a completed script's header.
    fn reads_as(item: &str) -> String {
        let output = output_of(&[HEADER, item]);
        output
            .strip_prefix(HEADER_LINES)
            .unwrap_or_else(|| panic!("the output opens with the header's lines: {output:?}"))
            .to_owned()
    }

    fn assert_stays_as_json(item: &str) {
        assert_eq!(
            reads_as(item),
            item,
            "the item stays as the script passed it"
        );
    }

    /// The output of a script with `status` that printed one line, `done`.
    fn output_with_status(status: &str) -> String {
        output_of(&[
            &format!("{status}\nWall time 0.3 seconds\nOutput:\n"),
            "done",
        ])
    }

    #[test]
    fn completed_script_reads_as_status_and_wall_time_above_output() {
        assert_eq!(
            output_with_status("Script completed"),
            "Script completed · Wall time 0.3 seconds\ndone"
        );
    }

    #[test]
    fn failed_script_reads_as_status_and_wall_time_above_output() {
        assert_eq!(
            output_with_status("Script failed"),
            "Script failed · Wall time 0.3 seconds\ndone"
        );
    }

    #[test]
    fn terminated_script_reads_as_status_and_wall_time_above_output() {
        assert_eq!(
            output_with_status("Script terminated"),
            "Script terminated · Wall time 0.3 seconds\ndone"
        );
    }

    #[test]
    fn running_script_reads_as_status_and_wall_time_above_output() {
        assert_eq!(
            output_with_status("Script running with cell ID 3"),
            "Script running with cell ID 3 · Wall time 0.3 seconds\ndone"
        );
    }

    #[test]
    fn wall_time_with_code_mode_and_overhead_seconds_reads_as_codex_wrote_it() {
        let header = "Script completed\nWall time 1.000 seconds (code-mode 1.001 seconds; overhead -0.001 seconds)\nOutput:\n";

        assert_eq!(
            output_of(&[header, "done"]),
            "Script completed · Wall time 1.000 seconds (code-mode 1.001 seconds; overhead -0.001 seconds)\ndone"
        );
    }

    #[test]
    fn script_without_output_reads_as_header_line_alone() {
        assert_eq!(
            output_of(&[HEADER]),
            "Script completed · Wall time 0.3 seconds"
        );
    }

    #[test]
    fn first_item_unlike_script_header_leaves_output_as_codex_wrote_it() {
        for header in [
            "Script running with cell ID 3",
            "Script completed\nOutput:\n",
            "Script completed\nWall time 0.3 seconds\nOutput:\nextra",
            "Script paused\nWall time 0.3 seconds\nOutput:\n",
            "Script completed\nDuration 0.3 seconds\nOutput:\n",
            "Script completed\nWall time 0.3 seconds\nextra\nOutput:\n",
            "Script running with cell ID \nWall time 0.3 seconds\nOutput:\n",
        ] {
            assert_eq!(
                output_of(&[header, RESULT]),
                format!("{header}\n{RESULT}"),
                "the items after {header:?} stay as written"
            );
        }
    }

    #[test]
    fn command_result_reads_as_its_output_lines() {
        assert_eq!(reads_as(RESULT), RESULT_LINES);
    }

    #[test]
    fn command_result_with_script_fields_opens_with_their_label_line() {
        let item = r#"{"label":"lint","part":2,"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":"ok\r\n"}"#;

        assert_eq!(reads_as(item), "label: lint · part: 2\nok");
    }

    #[test]
    fn command_result_under_one_key_reads_below_label_line_of_fields_beside_it() {
        let item = format!(r#"{{"item":"src/lib.rs","result":{RESULT},"attempt":1}}"#);

        assert_eq!(
            reads_as(&item),
            format!("item: src/lib.rs · attempt: 1\n{RESULT_LINES}")
        );
    }

    #[test]
    fn array_reads_each_element_and_numbers_one_without_label_line() {
        let item = format!(r#"[{RESULT},{{"i":1,"result":{OTHER_RESULT}}}]"#);

        assert_eq!(
            reads_as(&item),
            format!("[0]\n{RESULT_LINES}\ni: 1\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn object_of_scalar_fields_in_array_reads_as_its_label_line() {
        let item = format!(r#"[{RESULT},{{"skipped":true,"reason":"cached"}}]"#);

        assert_eq!(
            reads_as(&item),
            format!("[0]\n{RESULT_LINES}\nskipped: true · reason: cached")
        );
    }

    #[test]
    fn settled_promise_reads_as_index_and_status_then_output() {
        let item = format!(r#"{{"i":0,"status":"fulfilled","value":{RESULT}}}"#);

        assert_eq!(reads_as(&item), format!("i: 0 · fulfilled\n{RESULT_LINES}"));
    }

    #[test]
    fn indexed_result_reads_as_index_then_output() {
        let item = format!(r#"{{"i":2,"result":{RESULT}}}"#);

        assert_eq!(reads_as(&item), format!("i: 2\n{RESULT_LINES}"));
    }

    #[test]
    fn labelled_failed_result_reads_as_label_output_and_exit_code() {
        let item = r#"{"label":"build","chunk_id":"aa7720","wall_time_seconds":1.2,"exit_code":1,"original_token_count":4,"output":"error: build failed\r\n"}"#;

        assert_eq!(
            reads_as(item),
            "label: build\nerror: build failed\nExit code: 1"
        );
    }

    #[test]
    fn array_of_results_reads_as_each_index_then_its_output() {
        let item = format!("[{RESULT},{OTHER_RESULT}]");

        assert_eq!(
            reads_as(&item),
            format!("[0]\n{RESULT_LINES}\n[1]\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn settled_promises_read_as_status_then_output_or_reason() {
        let item = format!(
            r#"[{{"status":"fulfilled","value":{RESULT}}},{{"status":"rejected","reason":"timeout"}}]"#
        );

        assert_eq!(
            reads_as(&item),
            format!("fulfilled\n{RESULT_LINES}\nrejected · reason: timeout")
        );
    }

    #[test]
    fn mcp_result_stays_as_json() {
        assert_stays_as_json(r#"{"content":[{"type":"text","text":"found"}],"isError":false}"#);
    }

    #[test]
    fn running_result_shows_its_process_below_output() {
        let item = r#"{"chunk_id":"aa7720","wall_time_seconds":10.0,"session_id":24279,"original_token_count":3,"output":"Compiling rearview\r\n"}"#;

        assert_eq!(
            reads_as(item),
            "Compiling rearview\nProcess running with session ID 24279"
        );
    }

    #[test]
    fn failed_result_shows_exit_code_below_output() {
        let item = r#"{"chunk_id":"aa7720","wall_time_seconds":0.4,"exit_code":2,"original_token_count":5,"output":"No such file\r\n"}"#;

        assert_eq!(reads_as(item), "No such file\nExit code: 2");
    }

    #[test]
    fn result_without_output_reads_as_nothing_or_its_exit_code() {
        let empty = r#"{"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":0,"output":""}"#;
        let failed = r#"{"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":1,"original_token_count":0,"output":"\r\n"}"#;

        assert_eq!(
            output_of(&[HEADER, empty]),
            output_of(&[HEADER]),
            "the empty result doesn't add a line"
        );
        assert_eq!(reads_as(failed), "Exit code: 1");
    }

    #[test]
    fn output_lines_end_at_line_feed_and_carriage_return_line_feed() {
        let item = |output: &str| {
            format!(
                r#"{{"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":{}}}"#,
                json!(output)
            )
        };

        assert_eq!(reads_as(&item("one\ntwo\n")), "one\ntwo");
        assert_eq!(reads_as(&item("one\r\ntwo\r\n")), "one\ntwo");
    }

    #[test]
    fn result_outside_script_output_stays_as_json() {
        assert_eq!(output_of(&["Done", RESULT]), format!("Done\n{RESULT}"));
        assert_eq!(output_of(&[RESULT]), RESULT);
    }

    #[test]
    fn exited_process_result_doesnt_show_its_session() {
        let item = r#"{"chunk_id":"aa7720","wall_time_seconds":5.0,"exit_code":0,"session_id":24279,"original_token_count":1,"output":"Finished\r\n"}"#;

        assert_eq!(reads_as(item), "Finished");
    }

    #[test]
    fn label_line_shows_strings_bare_and_other_scalars_as_json() {
        let item = format!(
            r#"{{"name":"lint","ratio":1.5,"ok":true,"note":null,"tags":[],"meta":{{}},"result":{RESULT}}}"#
        );

        assert_eq!(
            reads_as(&item),
            format!(
                "name: lint · ratio: 1.5 · ok: true · note: null · tags: [] · meta: {{}}\n{RESULT_LINES}"
            )
        );
    }

    #[test]
    fn label_string_with_line_break_keeps_item_as_json() {
        assert_stays_as_json(&format!(r#"{{"note":"one\ntwo","result":{RESULT}}}"#));
    }

    #[test]
    fn item_with_value_of_another_shape_stays_as_json() {
        assert_stays_as_json(&format!(r#"{{"i":0,"result":{RESULT},"extra":[1,2]}}"#));
        assert_stays_as_json(&format!("[{RESULT},3]"));
        assert_stays_as_json(&format!(r#"{{"first":{RESULT},"second":{RESULT}}}"#));
    }

    #[test]
    fn item_without_command_result_stays_as_json() {
        assert_stays_as_json(r#"[{"path":"src/lib.rs","line":3}]"#);
        assert_stays_as_json(r#"{"accepted":true}"#);
    }

    #[test]
    fn array_in_array_reads_each_result_under_one_line_of_its_positions() {
        let item = format!("[[{RESULT}],[{RESULT},{OTHER_RESULT}]]");

        assert_eq!(
            reads_as(&item),
            format!("[0][0]\n{RESULT_LINES}\n[1][0]\n{RESULT_LINES}\n[1][1]\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn array_in_array_beside_result_reads_its_results_under_their_positions() {
        let item = format!("[{RESULT},[{OTHER_RESULT}]]");

        assert_eq!(
            reads_as(&item),
            format!("[0]\n{RESULT_LINES}\n[1][0]\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn array_in_wrapper_object_stays_as_json() {
        assert_stays_as_json(&format!(r#"{{"i":0,"result":[{RESULT}]}}"#));
    }

    #[test]
    fn item_nested_deeper_than_four_levels_stays_as_json() {
        assert_eq!(
            reads_as(&format!("[[[{RESULT}]]]")),
            format!("[0][0][0]\n{RESULT_LINES}")
        );
        assert_stays_as_json(&format!("[[[[{RESULT}]]]]"));
    }

    #[test]
    fn wrapped_result_in_array_in_array_reads_as_position_and_label_line() {
        assert_eq!(
            reads_as(&format!(r#"[[{{"i":0,"result":{RESULT}}}]]"#)),
            format!("[0][0] · i: 0\n{RESULT_LINES}")
        );
    }

    #[test]
    fn settled_promises_in_two_arrays_read_as_position_and_status() {
        let item = format!(
            r#"[[{{"status":"fulfilled","value":{RESULT}}}],[{{"status":"fulfilled","value":{OTHER_RESULT}}}]]"#
        );

        assert_eq!(
            reads_as(&item),
            format!("[0][0] · fulfilled\n{RESULT_LINES}\n[1][0] · fulfilled\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn wrapped_and_bare_results_in_array_in_array_read_under_their_positions() {
        let item = format!(r#"[[{{"i":0,"result":{RESULT}}},{OTHER_RESULT}]]"#);

        assert_eq!(
            reads_as(&item),
            format!("[0][0] · i: 0\n{RESULT_LINES}\n[0][1]\n{OTHER_RESULT_LINES}")
        );
    }

    #[test]
    fn scalar_object_in_array_in_array_reads_as_position_and_label_line() {
        let item = format!(r#"[[{{"skipped":true}}],{RESULT}]"#);

        assert_eq!(
            reads_as(&item),
            format!("[0][0] · skipped: true\n[1]\n{RESULT_LINES}")
        );
    }

    #[test]
    fn wrapped_result_nested_deeper_than_four_levels_stays_as_json() {
        assert_stays_as_json(&format!(r#"[[[{{"i":0,"result":{RESULT}}}]]]"#));
    }

    #[test]
    fn wrapped_result_with_field_script_added_stays_as_json() {
        assert_stays_as_json(
            r#"{"i":0,"result":{"label":"x","chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":"ok"}}"#,
        );
    }

    #[test]
    fn result_with_field_script_added_that_isnt_scalar_stays_as_json() {
        assert_stays_as_json(
            r#"{"tags":["a"],"chunk_id":"aa7720","wall_time_seconds":0.1,"exit_code":0,"original_token_count":2,"output":"ok"}"#,
        );
    }

    #[test]
    fn result_with_codex_field_of_another_type_stays_as_json() {
        assert_stays_as_json(r#"{"wall_time_seconds":"0.1","exit_code":0,"output":"ok"}"#);
        assert_stays_as_json(r#"{"wall_time_seconds":0.1,"exit_code":"0","output":"ok"}"#);
        assert_stays_as_json(
            r#"{"chunk_id":{"note":"see log"},"wall_time_seconds":1,"output":"ok"}"#,
        );
        assert_stays_as_json(r#"{"wall_time_seconds":1,"original_token_count":"9","output":"ok"}"#);
    }

    #[test]
    fn object_repeating_key_stays_as_json() {
        assert_stays_as_json(r#"{"output":"a","wall_time_seconds":1,"output":"b"}"#);
    }

    #[test]
    fn status_other_than_settled_shows_with_its_key() {
        let item = format!(r#"{{"status":"ok","result":{RESULT}}}"#);

        assert_eq!(reads_as(&item), format!("status: ok\n{RESULT_LINES}"));
    }
}
