//! The flags an `agent` command accepts without effect, as the agent typed
//! them: the command's hidden flags.

use super::{Args, flag_position};
use crate::agent::diagnostic::AgentWarning;
use clap::parser::ValueSource;
use clap::{Arg, ArgMatches, CommandFactory};
use std::ffi::OsString;

/// The flags of an `agent` command that it accepts without effect, each
/// as typed, in the order typed. Their arguments are the command's hidden
/// ones.
#[derive(Debug, Default)]
pub struct IgnoredFlags {
    command: &'static str,
    flags: Vec<String>,
}

impl IgnoredFlags {
    pub(super) fn new(command: &'static str, flags: Vec<String>) -> Self {
        Self { command, flags }
    }

    /// An `ignored-flag` warning for each flag.
    pub fn warnings(&self) -> Vec<AgentWarning> {
        self.flags
            .iter()
            .map(|flag| AgentWarning::ignored_flag(flag, self.command))
            .collect()
    }
}

/// The hidden flags `arguments` give the `agent` command `matches` parsed
/// them into, each spelt as first typed, in the order typed; empty for
/// another command. A flag whose typed word isn't found is named by its
/// `--long` spelling, after the others.
pub(super) fn typed_hidden_flags(arguments: &[OsString], matches: &ArgMatches) -> Vec<String> {
    let Some((name, command_matches)) = matches
        .subcommand_matches("agent")
        .and_then(ArgMatches::subcommand)
    else {
        return Vec::new();
    };
    let root = Args::command();
    let command = root
        .find_subcommand("agent")
        .and_then(|agent| agent.find_subcommand(name))
        .expect("the parser matched an agent command it defines");
    let mut typed = command
        .get_arguments()
        .filter(|argument| argument.is_hide_set())
        .filter(|argument| {
            command_matches.value_source(argument.get_id().as_str())
                == Some(ValueSource::CommandLine)
        })
        .map(|argument| {
            first_typed_spelling(arguments, argument).unwrap_or_else(|| {
                let long = argument
                    .get_long()
                    .expect("each hidden agent flag has a --long spelling");
                (usize::MAX, format!("--{long}"))
            })
        })
        .collect::<Vec<_>>();
    typed.sort();
    typed.into_iter().map(|(_, spelling)| spelling).collect()
}

/// The position of the first word of `arguments` typing `argument`'s flag,
/// and the spelling it types: `--long`, `-s` or an alias.
fn first_typed_spelling(arguments: &[OsString], argument: &Arg) -> Option<(usize, String)> {
    let longs = argument
        .get_long()
        .into_iter()
        .chain(argument.get_all_aliases().into_iter().flatten())
        .map(|long| format!("--{long}"));
    let shorts = argument
        .get_short()
        .into_iter()
        .chain(argument.get_all_short_aliases().into_iter().flatten())
        .map(|short| format!("-{short}"));
    longs
        .chain(shorts)
        .filter_map(|spelling| Some((flag_position(arguments, &spelling)?, spelling)))
        .min()
}

#[cfg(test)]
mod tests {
    use super::typed_hidden_flags;
    use crate::cli::{AgentCommand, Args, Commands, parse_args};
    use clap::CommandFactory;
    use std::ffi::OsString;

    /// The flags `words`, after `rearview agent`, give their command
    /// without effect, as typed.
    fn ignored_flags(words: &[&str]) -> Vec<String> {
        parsed_ignored_flags(words).unwrap_or_else(|| {
            panic!("{words:?} parses as a command that accepts flags without effect")
        })
    }

    /// [`ignored_flags`] of `words`; `None` when they don't parse as a
    /// command that accepts flags without effect.
    fn parsed_ignored_flags(words: &[&str]) -> Option<Vec<String>> {
        let arguments = [&["rearview", "agent"][..], words].concat();
        let Ok(Some(Commands::Agent { command })) = parse_args(arguments).map(|args| args.command)
        else {
            return None;
        };
        match *command {
            AgentCommand::Sessions(args) => Some(args.unused_search_flags.typed.flags),
            AgentCommand::Outline(args) => Some(args.unused_read_flags.typed.flags),
            _ => None,
        }
    }

    #[test]
    fn ignored_flags_are_named_as_typed_in_order_typed() {
        assert_eq!(
            ignored_flags(&["sessions", "--tools", "-B", "2", "--all", "--mode=semantic"]),
            ["--tools", "-B", "--mode"]
        );
        assert_eq!(
            ignored_flags(&["sessions", "--before-context", "2", "-C3", "--hybrid"]),
            ["--before-context", "-C", "--hybrid"]
        );
        assert_eq!(
            ignored_flags(&["sessions", "-C=3", "-A", "1"]),
            ["-C", "-A"]
        );
        assert_eq!(ignored_flags(&["outline", "--hit", "m3", "x"]), ["--hit"]);
    }

    #[test]
    fn flags_with_effect_arent_ignored_flags() {
        assert!(
            ignored_flags(&["sessions", "--all", "-n", "3", "--before", "2026-11-01"]).is_empty()
        );
        assert!(ignored_flags(&["outline", "x", "-B", "1", "--tools"]).is_empty());
    }

    /// A hidden flag the parser matched, in words the scan for typed
    /// spellings doesn't read, is named by its `--long` spelling after the
    /// flags it finds.
    #[test]
    fn matched_flag_without_typed_word_is_named_by_its_long_spelling() {
        let parsed = ["rearview", "agent", "sessions", "-C", "3", "-B", "1"].map(OsString::from);
        let matches = Args::command().try_get_matches_from(&parsed).unwrap();
        let scanned = ["rearview", "agent", "sessions", "-B", "1"].map(OsString::from);
        assert_eq!(typed_hidden_flags(&scanned, &matches), ["-B", "--context"]);
    }

    /// No hidden flag conflicts with a flag its command reads: each hidden
    /// flag parses beside each of the command's other flags, and is
    /// recorded.
    #[test]
    fn hidden_flags_parse_beside_every_flag_of_their_command() {
        let root = Args::command();
        let agent = root
            .find_subcommand("agent")
            .expect("rearview has an agent command");
        let mut failures = Vec::new();
        let mut pairs = 0;
        for command in agent.get_subcommands() {
            let (hidden_flags, read_flags): (Vec<_>, Vec<_>) = command
                .get_arguments()
                .filter(|argument| !argument.is_positional())
                .partition(|argument| argument.is_hide_set());
            let positionals = command
                .get_positionals()
                .filter(|positional| positional.is_required_set())
                .map(|_| "ch_abc123".to_owned());
            let base = std::iter::once(command.get_name().to_owned())
                .chain(positionals)
                .collect::<Vec<_>>();
            for hidden_flag in &hidden_flags {
                for read_flag in &read_flags {
                    pairs += 1;
                    let words = [&base[..], &typed(hidden_flag), &typed(read_flag)].concat();
                    let words = words.iter().map(String::as_str).collect::<Vec<_>>();
                    let long = format!("--{}", hidden_flag.get_long().unwrap());
                    if parsed_ignored_flags(&words) != Some(vec![long]) {
                        failures.push(words.join(" "));
                    }
                }
            }
        }
        assert!(
            pairs > 0 && failures.is_empty(),
            "each of {pairs} commands of a hidden flag beside another flag parses and records \
             the hidden flag:\n{}",
            failures.join("\n")
        );
    }

    /// `argument`'s flag as `--long`, with a value the parser accepts when
    /// it accepts values.
    fn typed(argument: &clap::Arg) -> Vec<String> {
        let flag = format!("--{}", argument.get_long().unwrap());
        if !argument.get_action().takes_values() {
            return vec![flag];
        }
        let takes_time = argument
            .get_value_names()
            .is_some_and(|names| names.iter().any(|name| name == "WHEN"));
        let value = match argument.get_possible_values().first() {
            Some(value) => value.get_name().to_owned(),
            None if takes_time => "2d".to_owned(),
            None => "1".to_owned(),
        };
        vec![flag, value]
    }
}
