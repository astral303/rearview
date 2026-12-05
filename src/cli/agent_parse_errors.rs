//! The agent errors for the parser's failures on a `rearview agent`
//! command that an agent can branch on: a flag of another `agent` command,
//! and several refs on `agent outline`.

use super::{Args, flag_position};
use crate::agent::diagnostic::AgentError;
use crate::error::AppError;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Arg, ArgAction, Command, CommandFactory};
use std::ffi::OsString;

/// The agent error for `error`, the parser's failure on `arguments`, the
/// binary's name first; `None` for a failure that keeps the parser's usage
/// text.
pub(super) fn agent_error(arguments: &[OsString], error: &clap::Error) -> Option<AgentError> {
    let [_, agent, command, ..] = arguments else {
        return None;
    };
    if agent != "agent" {
        return None;
    }
    let command = command.to_str()?;
    let agent_commands = agent_commands();
    agent_commands.find_subcommand(command)?;
    let unknown = unknown_argument(error)?;
    if unknown.starts_with('-') {
        flag_of_another_command(arguments, &agent_commands, command, unknown)
    } else if command == "outline" {
        outline_of_several_refs(arguments, &agent_commands)
    } else {
        None
    }
}

/// The word `error` reports as an unknown argument; `None` for another
/// failure.
fn unknown_argument(error: &clap::Error) -> Option<&str> {
    if error.kind() != ErrorKind::UnknownArgument {
        return None;
    }
    match error.get(ContextKind::InvalidArg) {
        Some(ContextValue::String(unknown)) => Some(unknown),
        _ => None,
    }
}

/// The `rearview agent` command, its subcommands in the order the parser
/// defines them, without the `help` command and flags the parser adds.
fn agent_commands() -> Command {
    Args::command()
        .find_subcommand("agent")
        .expect("rearview has an agent command")
        .clone()
}

/// The `invalid-flag` error for `flag`, a flag `command` doesn't accept in
/// `arguments`, naming the other agent commands whose help lists it. `None`
/// when none does, and when `flag` is a value: after `--`, or where
/// `command` lacks a required argument without it.
fn flag_of_another_command(
    arguments: &[OsString],
    agent_commands: &Command,
    command: &str,
    flag: &str,
) -> Option<AgentError> {
    let position = flag_position(arguments, flag)?;
    if leaves_required_argument_unfilled(arguments, position) {
        return None;
    }
    let listing = agent_commands
        .get_subcommands()
        .filter(|subcommand| lists_flag(subcommand, flag))
        .map(Command::get_name)
        .collect::<Vec<_>>();
    (!listing.is_empty()).then(|| AgentError::invalid_flag(flag, command, &listing))
}

/// True when `arguments` without the word at `position` leave a required
/// argument unfilled, as `agent search --match` leaves the query.
fn leaves_required_argument_unfilled(arguments: &[OsString], position: usize) -> bool {
    let others = arguments
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != position)
        .map(|(_, word)| word);
    Args::command()
        .try_get_matches_from(others)
        .is_err_and(|error| error.kind() == ErrorKind::MissingRequiredArgument)
}

/// True when `command`'s help lists `flag`, a long flag such as `--top` or
/// a short one such as `-n`, as a name or a visible alias. A command also
/// accepts flags that change nothing for it and that its help doesn't list.
fn lists_flag(command: &Command, flag: &str) -> bool {
    command
        .get_arguments()
        .filter(|argument| !argument.is_hide_set())
        .any(|argument| listed_spellings(argument).any(|spelling| spelling == flag))
}

/// Each spelling of `argument`'s flag its help lists: `--long`, `-s` and
/// their visible aliases.
fn listed_spellings(argument: &Arg) -> impl Iterator<Item = String> + '_ {
    let longs = argument
        .get_long()
        .into_iter()
        .chain(argument.get_visible_aliases().into_iter().flatten())
        .map(|long| format!("--{long}"));
    let shorts = argument
        .get_short()
        .into_iter()
        .chain(argument.get_visible_short_aliases().into_iter().flatten())
        .map(|short| format!("-{short}"));
    longs.chain(shorts)
}

/// The error `agent outline` prints for the list of the refs `arguments`
/// give it as several arguments, or for a flag of another command among
/// them; `None` when they don't parse as an `agent outline` of several
/// refs.
fn outline_of_several_refs(arguments: &[OsString], agent_commands: &Command) -> Option<AgentError> {
    let several_refs = Args::command().mut_subcommand("agent", |agent| {
        agent.mut_subcommand("outline", |outline| {
            outline.mut_arg("conversation", |conversation| {
                conversation.num_args(1..).action(ArgAction::Append)
            })
        })
    });
    let matches = match several_refs.try_get_matches_from(arguments) {
        Ok(matches) => matches,
        Err(error) => {
            let flag = unknown_argument(&error).filter(|word| word.starts_with('-'))?;
            return flag_of_another_command(arguments, agent_commands, "outline", flag);
        }
    };
    let refs = matches
        .subcommand_matches("agent")?
        .subcommand_matches("outline")?
        .get_many::<String>("conversation")?
        .map(String::as_str)
        .collect::<Vec<_>>();
    match crate::agent::refs::parse_outline_ref(&refs.join(",")) {
        Err(AppError::Agent(error)) => Some(error),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::diagnostic::format_error;
    use crate::cli::{ArgsFailure, parse_args};
    use clap::{Arg, Parser};

    /// `rearview agent <command>` with a value for each argument it
    /// requires, then `flag` and, when `takes_value`, a value.
    fn words_with_flag(command: &Command, flag: &str, takes_value: bool) -> Vec<String> {
        let required = command
            .get_positionals()
            .filter(|positional| positional.is_required_set())
            .map(|_| "x".to_owned());
        ["rearview", "agent", command.get_name()]
            .into_iter()
            .map(str::to_owned)
            .chain(required)
            .chain([flag.to_owned()])
            .chain(takes_value.then(|| "1".to_owned()))
            .collect()
    }

    /// True when the parser accepts the flag of `words`: it parses them or
    /// fails for another reason than an unknown argument, such as a value
    /// the flag doesn't accept.
    fn parser_accepts(words: &[String]) -> bool {
        Args::try_parse_from(words)
            .map_or_else(|error| error.kind() != ErrorKind::UnknownArgument, |_| true)
    }

    /// Each spelling of `argument`'s flag a help lists: `--long`, `-s` and
    /// their visible aliases, such as `--top` of `sessions`'s `--limit`.
    fn spellings(argument: &Arg) -> Vec<String> {
        let aliases = argument.get_visible_aliases().unwrap_or_default();
        let short_aliases = argument.get_visible_short_aliases().unwrap_or_default();
        argument
            .get_long()
            .into_iter()
            .chain(aliases)
            .map(|long| format!("--{long}"))
            .chain(
                argument
                    .get_short()
                    .into_iter()
                    .chain(short_aliases)
                    .map(|short| format!("-{short}")),
            )
            .collect()
    }

    /// True when `command`'s help lists an argument spelt `flag`.
    fn help_lists(command: &Command, flag: &str) -> bool {
        command
            .get_arguments()
            .filter(|argument| !argument.is_hide_set())
            .any(|argument| spellings(argument).iter().any(|spelling| spelling == flag))
    }

    /// Each agent command with each flag the other agent commands list
    /// either fails as the parser fails, or is an `invalid-flag` error
    /// naming the commands whose help lists the flag.
    #[test]
    fn flag_of_another_agent_command_is_invalid_flag_naming_commands_listing_it() {
        let agent_commands = agent_commands();
        let commands = agent_commands.get_subcommands().collect::<Vec<_>>();
        let mut wrong = Vec::new();
        let mut invalid_flags = 0;
        for command in &commands {
            let others = commands
                .iter()
                .filter(|other| other.get_name() != command.get_name());
            let listed_by_others = others
                .flat_map(|other| other.get_arguments())
                .filter(|argument| !argument.is_hide_set());
            for argument in listed_by_others {
                let takes_value = argument.get_action().takes_values();
                for flag in spellings(argument) {
                    let listing = commands
                        .iter()
                        .filter(|candidate| help_lists(candidate, &flag))
                        .map(|candidate| candidate.get_name())
                        .collect::<Vec<_>>();
                    let words = words_with_flag(command, &flag, takes_value);
                    let typed_error = match parse_args(&words) {
                        Err(ArgsFailure::Agent(error)) => Some(format_error(&error)),
                        _ => None,
                    };
                    let expected = (!parser_accepts(&words)).then(|| {
                        format_error(&AgentError::invalid_flag(
                            &flag,
                            command.get_name(),
                            &listing,
                        ))
                    });
                    invalid_flags += usize::from(expected.is_some());
                    if typed_error != expected {
                        wrong.push(format!(
                            "{}: {typed_error:?}, expected {expected:?}",
                            words[2..].join(" ")
                        ));
                    }
                }
            }
        }
        assert!(
            invalid_flags > 0 && wrong.is_empty(),
            "each pair parses, or is an invalid-flag error naming each command listing \
             the flag:\n{}",
            wrong.join("\n")
        );
    }

    /// The record `words` print, or the parser's failure.
    fn failure_of(words: &[&str]) -> Result<String, clap::Error> {
        match parse_args(words) {
            Ok(_) => panic!("{words:?} doesn't parse"),
            Err(ArgsFailure::Agent(error)) => Ok(format_error(&error)),
            Err(ArgsFailure::Parser(error)) => Err(error),
        }
    }

    #[test]
    fn invalid_flag_names_flag_as_typed_without_its_value() {
        assert_eq!(
            failure_of(&["rearview", "agent", "read", "x", "-n", "3"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=-n command=read \
             detail=-n%20is%20a%20flag%20of%20sessions\n"
        );
        assert_eq!(
            failure_of(&["rearview", "agent", "read", "x", "--top=3"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=--top command=read \
             detail=--top%20is%20a%20flag%20of%20sessions%2C%20search%20and%20within\n"
        );
    }

    /// The detail names a command whose help lists the flag as an alias,
    /// such as `--top` of `sessions`, and leaves out a command accepting it
    /// unlisted, such as `--mode` and `--semantic` on `sessions`.
    #[test]
    fn invalid_flag_names_commands_listing_flag_as_alias_and_not_unlisted_ones() {
        assert_eq!(
            failure_of(&["rearview", "agent", "outline", "x", "--top", "3"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=--top command=outline \
             detail=--top%20is%20a%20flag%20of%20sessions%2C%20search%20and%20within\n"
        );
        assert_eq!(
            failure_of(&["rearview", "agent", "read", "x", "--mode", "lexical"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=--mode command=read \
             detail=--mode%20is%20a%20flag%20of%20search%20and%20within\n"
        );
        assert_eq!(
            failure_of(&["rearview", "agent", "read", "x", "--semantic"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=--semantic command=read \
             detail=--semantic%20is%20a%20flag%20of%20search%20and%20within\n"
        );
    }

    /// A flag of another command before the ref, and after several refs on
    /// `outline`.
    #[test]
    fn flag_of_another_command_beside_refs_is_invalid_flag() {
        for words in [
            &["rearview", "agent", "outline", "--top", "3", "x"][..],
            &["rearview", "agent", "outline", "x", "m5", "--top", "3"],
        ] {
            assert_eq!(
                failure_of(words).unwrap(),
                "protocol agent-error kind=invalid-flag flag=--top command=outline \
                 detail=--top%20is%20a%20flag%20of%20sessions%2C%20search%20and%20within\n",
                "{words:?} prints the invalid-flag error of --top"
            );
        }
    }

    /// An unknown flag, such as a misspelt one, a missing value, a missing
    /// ref, a flag of an agent command outside `rearview agent`, and a flag
    /// of another command where the command reads a value: as the query,
    /// and after `--`.
    #[test]
    fn other_parser_failures_keep_usage_text() {
        for (words, kind) in [
            (
                &["rearview", "agent", "read", "x", "--zz"][..],
                ErrorKind::UnknownArgument,
            ),
            (
                &["rearview", "agent", "within", "x", "--lines"],
                ErrorKind::UnknownArgument,
            ),
            (
                &["rearview", "agent", "search", "--match"],
                ErrorKind::UnknownArgument,
            ),
            (
                &["rearview", "agent", "sessions", "--", "--top"],
                ErrorKind::UnknownArgument,
            ),
            (
                &["rearview", "agent", "outline", "x", "--", "--top"],
                ErrorKind::UnknownArgument,
            ),
            (
                &["rearview", "agent", "read", "x", "--hit"],
                ErrorKind::InvalidValue,
            ),
            (
                &["rearview", "agent", "read"],
                ErrorKind::MissingRequiredArgument,
            ),
            (&["rearview", "--top", "3"], ErrorKind::UnknownArgument),
        ] {
            let failure = failure_of(words).map(|record| {
                panic!("{words:?} prints the parser's usage text, not the record {record}")
            });
            assert_eq!(
                failure.unwrap_err().kind(),
                kind,
                "{words:?} fails as the parser fails"
            );
        }
    }

    #[test]
    fn invalid_flag_names_outline_and_within_for_tail() {
        assert_eq!(
            failure_of(&["rearview", "agent", "search", "x", "--tail", "3"]).unwrap(),
            "protocol agent-error kind=invalid-flag flag=--tail command=search \
             detail=--tail%20is%20a%20flag%20of%20within%2C%20read%20and%20outline\n"
        );
    }

    /// `within`, `read` and `outline` address one conversation, and no
    /// record or recipe pairs `--agent` with them.
    #[test]
    fn invalid_flag_names_sessions_and_search_for_agent() {
        for command in [
            &["within", "x", "cache"][..],
            &["read", "x"],
            &["outline", "x"],
        ] {
            let words = [&["rearview", "agent"][..], command, &["--agent", "grok"]].concat();
            assert_eq!(
                failure_of(&words).unwrap(),
                format!(
                    "protocol agent-error kind=invalid-flag flag=--agent command={} \
                     detail=--agent%20is%20a%20flag%20of%20sessions%20and%20search\n",
                    command[0]
                )
            );
        }
    }

    #[test]
    fn outline_of_several_refs_prints_error_of_their_list() {
        let list_failure = crate::agent::refs::parse_outline_ref("ch_0123456789ab,m5")
            .expect_err("an outline of a list fails");
        let AppError::Agent(list_error) = list_failure else {
            panic!("the list's failure is an agent error: {list_failure:?}");
        };

        assert_eq!(
            failure_of(&["rearview", "agent", "outline", "ch_0123456789ab", "m5"]).unwrap(),
            format_error(&list_error)
        );
    }
}
