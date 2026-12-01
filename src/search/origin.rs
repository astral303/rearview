//! The origin of a session's search text: what the session did with the
//! text, as lexical search weighs a match in it. A session that wrote a line
//! ranks above sessions that read it.

use crate::log_entry::Tool;

/// A search text's origin in its session. The session cache stores it with
/// each text ([`Self::code`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchOrigin {
    /// The text of an edit, write or patch call.
    Wrote,
    /// A prompt, a reply, thinking, a sub-agent's prompt, message or report.
    /// Also a sub-agent's metadata, and the session's title and summary
    /// where they count in the body.
    Said,
    /// The text of any other call: a command, a search pattern.
    Ran,
    /// The result of a shell command, of an edit or write, of any other tool.
    Output,
    /// The result of a read, search, listing, file reference or web tool.
    Read,
}

impl SearchOrigin {
    pub const ALL: [Self; 5] = [Self::Wrote, Self::Said, Self::Ran, Self::Output, Self::Read];

    /// The factor a match in a text of this origin scores by.
    pub fn weight(self) -> f64 {
        match self {
            Self::Wrote => 4.0,
            Self::Said => 2.0,
            Self::Ran => 2.0,
            Self::Output => 1.0,
            Self::Read => 0.5,
        }
    }

    /// True when a line of this origin ranks before a line of `other`: a
    /// higher weight, or the same weight and an earlier place in
    /// [`Self::ALL`]. The session's line bonus and the viewer's first stop
    /// rank lines by it.
    pub fn precedes(self, other: Self) -> bool {
        self.weight() > other.weight()
            || (self.weight() == other.weight() && self.index() < other.index())
    }

    /// The origin's name, as `--debug-search` prints it.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Wrote => "wrote",
            Self::Said => "said",
            Self::Ran => "ran",
            Self::Output => "output",
            Self::Read => "read",
        }
    }

    /// True for the text of a tool call other than a sub-agent's.
    pub fn is_tool_call(self) -> bool {
        matches!(self, Self::Wrote | Self::Ran)
    }

    /// True for the text of a tool result other than a sub-agent's.
    pub fn is_tool_result(self) -> bool {
        matches!(self, Self::Output | Self::Read)
    }

    /// The origin's position in [`Self::ALL`].
    pub fn index(self) -> usize {
        self as usize
    }

    /// The `search_origin` column's value for this origin.
    pub fn code(self) -> i64 {
        self.index() as i64
    }

    /// The origin stored as `code`; `None` for an unknown code.
    pub fn of_code(code: i64) -> Option<Self> {
        usize::try_from(code)
            .ok()
            .and_then(|index| Self::ALL.get(index).copied())
    }

    /// The origin of a call of `tool`.
    pub fn of_call(tool: Tool) -> Self {
        match tool {
            Tool::Edit | Tool::Write => Self::Wrote,
            Tool::Agent | Tool::AgentMessage | Tool::ReceivedMessage | Tool::AgentReport => {
                Self::Said
            }
            Tool::Shell
            | Tool::Script
            | Tool::UserShell
            | Tool::Read
            | Tool::Grep
            | Tool::Glob
            | Tool::DirectoryListing
            | Tool::FileReference
            | Tool::Skill
            | Tool::Wait
            | Tool::UserQuestion
            | Tool::TaskList
            | Tool::WebFetch
            | Tool::WebSearch
            | Tool::ResultReceipt
            | Tool::Other => Self::Ran,
        }
    }

    /// The origin of a result answering a call of `tool`. `tool` is `None`
    /// for a result without a call.
    pub fn of_result(tool: Option<Tool>) -> Self {
        let Some(tool) = tool else {
            return Self::Output;
        };
        match tool {
            Tool::Read
            | Tool::Grep
            | Tool::Glob
            | Tool::DirectoryListing
            | Tool::FileReference
            | Tool::WebFetch
            | Tool::WebSearch => Self::Read,
            Tool::Agent | Tool::AgentMessage | Tool::ReceivedMessage | Tool::AgentReport => {
                Self::Said
            }
            Tool::Edit
            | Tool::Write
            | Tool::Shell
            | Tool::Script
            | Tool::UserShell
            | Tool::Skill
            | Tool::Wait
            | Tool::UserQuestion
            | Tool::TaskList
            | Tool::ResultReceipt
            | Tool::Other => Self::Output,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tool_gives_its_calls_and_results_their_origin() {
        use SearchOrigin::{Output, Ran, Read, Said, Wrote};
        let expected = [
            (Tool::Edit, Wrote, Output),
            (Tool::Write, Wrote, Output),
            (Tool::Agent, Said, Said),
            (Tool::AgentMessage, Said, Said),
            (Tool::ReceivedMessage, Said, Said),
            (Tool::AgentReport, Said, Said),
            (Tool::Read, Ran, Read),
            (Tool::Grep, Ran, Read),
            (Tool::Glob, Ran, Read),
            (Tool::DirectoryListing, Ran, Read),
            (Tool::FileReference, Ran, Read),
            (Tool::WebFetch, Ran, Read),
            (Tool::WebSearch, Ran, Read),
            (Tool::Shell, Ran, Output),
            (Tool::Script, Ran, Output),
            (Tool::UserShell, Ran, Output),
            (Tool::Skill, Ran, Output),
            (Tool::Wait, Ran, Output),
            (Tool::UserQuestion, Ran, Output),
            (Tool::TaskList, Ran, Output),
            (Tool::ResultReceipt, Ran, Output),
            (Tool::Other, Ran, Output),
        ];
        for (tool, call, result) in expected {
            assert_eq!(
                (
                    SearchOrigin::of_call(tool),
                    SearchOrigin::of_result(Some(tool))
                ),
                (call, result),
                "{tool:?}: its call is {call:?} and its result {result:?}"
            );
        }
        assert_eq!(
            SearchOrigin::of_result(None),
            Output,
            "a result without a call is output"
        );
    }

    #[test]
    fn origins_rank_by_weight_then_by_their_order() {
        use SearchOrigin::{Output, Ran, Read, Said, Wrote};
        let ranked = [Wrote, Said, Ran, Output, Read];
        for (index, origin) in ranked.iter().enumerate() {
            for (other_index, other) in ranked.iter().enumerate() {
                assert_eq!(
                    origin.precedes(*other),
                    index < other_index,
                    "{origin:?} precedes {other:?} when it ranks earlier"
                );
            }
        }
    }

    #[test]
    fn origin_reads_back_from_its_code() {
        for origin in SearchOrigin::ALL {
            assert_eq!(SearchOrigin::of_code(origin.code()), Some(origin));
        }
        assert_eq!(SearchOrigin::of_code(5), None, "5 is not an origin's code");
        assert_eq!(
            SearchOrigin::of_code(-1),
            None,
            "-1 is not an origin's code"
        );
    }
}
