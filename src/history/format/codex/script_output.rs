//! The output of a Codex code-mode script (`exec`, and a later `wait`). Codex
//! opens it with a header item: the script's status, its wall time and
//! `Output:`, each on a line of its own. A command's result that the script
//! passes to `text()` follows as one JSON line, which reads here as the
//! command's output.

use super::output_item_text;
use crate::history::format::{append_exit_code, append_output_note, trim_blank_lines};
use serde::de::{Deserialize, Deserializer, Error as _, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;

/// A tool result's output items that open with a script header.
pub(super) struct ScriptOutput<'a> {
    header: ScriptHeader<'a>,
    /// The items after the header.
    items: &'a [Value],
}

impl<'a> ScriptOutput<'a> {
    /// `items` as a script's output; `None` when the first item is not a
    /// script header.
    pub(super) fn parse(items: &'a [Value]) -> Option<Self> {
        let (first, items) = items.split_first()?;
        let header = ScriptHeader::parse(input_text(first)?)?;
        Some(Self { header, items })
    }

    /// The header, then each item's text on a line of its own.
    pub(super) fn text(&self) -> String {
        let mut text = self.header.text();
        for item_text in self.items.iter().filter_map(item_text) {
            text.push('\n');
            text.push_str(&item_text);
        }
        text
    }
}

/// The statuses a script header opens with. A running script's status
/// continues with its cell's ID.
const FINISHED_STATUSES: [&str; 3] = ["Script completed", "Script failed", "Script terminated"];
const RUNNING_STATUS_PREFIX: &str = "Script running with cell ID ";
const WALL_TIME_PREFIX: &str = "Wall time ";
const OUTPUT_LINE_AND_END: &str = "\nOutput:\n";

/// The item Codex opens a script's output with:
/// `<status>\nWall time <seconds> seconds\nOutput:\n`, where some versions
/// add the code-mode and overhead seconds after the wall time.
struct ScriptHeader<'a> {
    text: &'a str,
}

impl<'a> ScriptHeader<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        let (status, wall_time) = text.strip_suffix(OUTPUT_LINE_AND_END)?.split_once('\n')?;
        let is_status = FINISHED_STATUSES.contains(&status)
            || status
                .strip_prefix(RUNNING_STATUS_PREFIX)
                .is_some_and(|cell_id| !cell_id.is_empty());
        let is_wall_time = wall_time.starts_with(WALL_TIME_PREFIX) && !wall_time.contains('\n');
        (is_status && is_wall_time).then_some(Self { text })
    }

    fn text(&self) -> String {
        self.text.to_owned()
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
        Some(text) => (!text.is_empty()).then_some(text),
        None => output_item_text(item),
    }
}

/// The reading of `text` when it is JSON of a shape [`Reading::of`] reads,
/// with a command result in it; `None` leaves the text as the script
/// passed it.
fn command_results_text(text: &str) -> Option<String> {
    let value: OrderedJson = serde_json::from_str(text).ok()?;
    let reading = Reading::of(&value, 1)?;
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
    /// The lines below the label line.
    body: String,
    has_command_result: bool,
}

impl Reading {
    /// `value`, at `nesting` levels deep, as text. `None` for a value that
    /// isn't, or contains anything but, a command result, an object of label
    /// scalars, an object of label scalars beside one command result, or an
    /// array of those.
    fn of(value: &OrderedJson, nesting: usize) -> Option<Self> {
        if nesting > MAX_NESTING {
            return None;
        }
        match value {
            OrderedJson::Array(elements) if !elements.is_empty() => {
                Self::of_array(elements, nesting)
            }
            OrderedJson::Object(fields) if !fields.is_empty() => Self::of_object(fields, nesting),
            _ => None,
        }
    }

    /// Each element's reading in order, under its own label line or `[N]`,
    /// its index.
    fn of_array(elements: &[OrderedJson], nesting: usize) -> Option<Self> {
        let mut body = String::new();
        let mut has_command_result = false;
        for (index, element) in elements.iter().enumerate() {
            let reading = Self::of(element, nesting + 1)?;
            has_command_result |= reading.has_command_result;
            append_output_note(&mut body, &reading.under_label(|| format!("[{index}]")));
        }
        Some(Self {
            label: None,
            body,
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
            body: result.text(),
            has_command_result: true,
        }
    }

    /// The label line, or `fallback`'s line for a value without one, then
    /// the body.
    fn under_label(self, fallback: impl FnOnce() -> String) -> String {
        body_below(self.label.unwrap_or_else(fallback), &self.body)
    }

    /// The label line, if any, then the body.
    fn text(self) -> String {
        match self.label {
            Some(label) => body_below(label, &self.body),
            None => self.body,
        }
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

    /// The output without blank lines at either end, with a failed
    /// command's exit code or a running process's session ID below it.
    fn text(&self) -> String {
        let mut text = trim_blank_lines(&self.output.replace("\r\n", "\n")).to_owned();
        match (self.exit_code, self.session_id) {
            (Some(0), _) | (None, None) => {}
            (Some(code), _) => append_exit_code(&mut text, code),
            (None, Some(session_id)) => append_output_note(
                &mut text,
                &format!("Process running with session ID {session_id}"),
            ),
        }
        text
    }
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
    /// The lines [`HEADER`] reads as, with the line break before the first
    /// item.
    const HEADER_LINES: &str = "Script completed\nWall time 0.3 seconds\nOutput:\n\n";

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
    fn item_nested_deeper_than_four_levels_stays_as_json() {
        assert_eq!(
            reads_as(&format!("[[[{RESULT}]]]")),
            format!("[0]\n[0]\n[0]\n{RESULT_LINES}")
        );
        assert_stays_as_json(&format!("[[[[{RESULT}]]]]"));
    }

    #[test]
    fn wrapped_result_nested_deeper_than_four_levels_stays_as_json() {
        assert_eq!(
            reads_as(&format!(r#"[[{{"i":0,"result":{RESULT}}}]]"#)),
            format!("[0]\ni: 0\n{RESULT_LINES}")
        );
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
