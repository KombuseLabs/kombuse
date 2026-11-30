//! A command-line tool says what its command line is.
//!
//! `<tool> describe --json` prints the tool's commands and arguments as one
//! JSON document, format `describe/1`, read from the clap definition the
//! tool parses its command line with. Nothing is written twice: what
//! `--help` shows and what the document says come from the same place.
//!
//! A tool answers it with one line, before it parses:
//!
//! ```no_run
//! # use clap::Parser;
//! # #[derive(Parser)] struct Cli {}
//! let cli: Cli = describe::parse(); // in place of Cli::parse()
//! ```
//!
//! or, where it builds its `clap::Command` itself, [`answer`]. Only the
//! exact command line `describe --json` is answered; every other one is the
//! tool's own, and `describe` is no command in its `--help`.
//!
//! # The document (`describe/1`)
//!
//! ```json
//! {
//!   "format": "describe/1",
//!   "name": "report",
//!   "version": "0.2.0",
//!   "about": "Render datasets as a usage report, ...",
//!   "args_conflict_with_commands": true,
//!   "commands": [
//!     { "name": "schema",
//!       "about": "Check every table's Parquet files against the schema ...",
//!       "args": [
//!         { "name": "out", "takes": "many", "long": "out",
//!           "value_name": "OUT", "default": ["./out"] },
//!         { "name": "format", "takes": "one", "long": "format", "short": "f",
//!           "values": ["text", "json"] } ] } ]
//! }
//! ```
//!
//! A command ([`Command`]) has `name`, `about` (the long help text where
//! there is one), `args` and `commands`. `needs_command` says it does
//! nothing without one of its commands; `args_conflict_with_commands` that
//! its own arguments cannot be given together with one.
//!
//! An argument ([`Arg`]) has `name`: the option's long name, or the
//! argument's id where it has none (a positional, an option with only a
//! short name). `takes` is `flag` (present or not), `count` (given several
//! times), `one` value or `many`. An option has `long`, `short` or both; a
//! positional has `index`, counted from 1, and `last` when it stands behind
//! `--`. `required`, `value_name`, `default` and `values` (the values it
//! accepts, where they are a closed list) are as clap knows them.
//!
//! False flags and empty lists are left out. Hidden commands and arguments,
//! `help` and `--version` are not described. Every value is text, as on a
//! command line: clap does not say which arguments are numbers.

use std::ffi::OsStr;

use clap::ArgAction;
use serde::{Deserialize, Serialize};

/// The format of the document, its `format` field.
pub const FORMAT: &str = "describe/1";

/// What a tool prints for `describe --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Description {
    /// [`FORMAT`].
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// The tool itself: its name, arguments and commands.
    #[serde(flatten)]
    pub command: Command,
}

/// A tool or one of its commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    /// It does nothing by itself: one of `commands` has to follow.
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_command: bool,
    /// Its own arguments cannot be given together with one of `commands`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub args_conflict_with_commands: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<Arg>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<Command>,
}

/// One argument of a command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Arg {
    /// The option's long name, or the argument's id where it has none.
    pub name: String,
    pub takes: Takes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<char>,
    /// The place of a positional, counted from 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// A positional that stands behind `--`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub last: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub default: Vec<String>,
    /// The values it accepts, where they are a closed list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

/// What an argument takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Takes {
    /// Nothing: it is given or not.
    Flag,
    /// Nothing, and it may be given several times.
    Count,
    /// One value.
    One,
    /// Several values, or one each time it is given.
    Many,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Parse the command line as `T::parse()` does, after answering
/// `describe --json` (see [`answer`]).
pub fn parse<T: clap::Parser>() -> T {
    answer(&T::command());
    T::parse()
}

/// If the program was called as `<tool> describe --json`, print what
/// `command` describes and exit with 0. Otherwise return, for the tool to
/// parse its command line.
pub fn answer(command: &clap::Command) {
    let mut args = std::env::args_os().skip(1);
    let asked = args.next().as_deref() == Some(OsStr::new("describe"))
        && args.next().as_deref() == Some(OsStr::new("--json"))
        && args.next().is_none();
    if asked {
        let text =
            serde_json::to_string_pretty(&describe(command)).expect("a description is plain data");
        println!("{text}");
        std::process::exit(0);
    }
}

/// What `command` describes, as its tool would print it.
pub fn describe(command: &clap::Command) -> Description {
    // clap fills in what it derives (the place of a positional, how many
    // values an argument takes) only when the command is built.
    let mut built = command.clone();
    built.build();
    Description {
        format: FORMAT.to_string(),
        version: built.get_version().map(str::to_string),
        command: describe_command(&built),
    }
}

fn describe_command(command: &clap::Command) -> Command {
    let commands: Vec<Command> = command
        .get_subcommands()
        .filter(|c| !c.is_hide_set() && c.get_name() != "help")
        .map(describe_command)
        .collect();
    Command {
        name: command.get_name().to_string(),
        about: command
            .get_long_about()
            .or(command.get_about())
            .map(|text| text.to_string()),
        needs_command: !commands.is_empty() && command.is_subcommand_required_set(),
        args_conflict_with_commands: !commands.is_empty()
            && command.is_args_conflicts_with_subcommands_set(),
        args: command.get_arguments().filter_map(describe_arg).collect(),
        commands,
    }
}

fn describe_arg(arg: &clap::Arg) -> Option<Arg> {
    if arg.is_hide_set() {
        return None;
    }
    let several = arg.get_num_args().is_some_and(|n| n.max_values() > 1);
    let takes = match arg.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => Takes::Flag,
        ArgAction::Count => Takes::Count,
        ArgAction::Append => Takes::Many,
        ArgAction::Set if several => Takes::Many,
        ArgAction::Set => Takes::One,
        // --help, --version and whatever clap adds later.
        _ => return None,
    };
    let valued = matches!(takes, Takes::One | Takes::Many);
    let long = arg.get_long().map(str::to_string);
    Some(Arg {
        name: long.clone().unwrap_or_else(|| arg.get_id().to_string()),
        takes,
        long,
        short: arg.get_short(),
        index: arg.get_index(),
        last: arg.is_last_set(),
        required: arg.is_required_set(),
        value_name: arg
            .get_value_names()
            .filter(|_| valued)
            .map(|names| names.join(" ")),
        default: if valued {
            arg.get_default_values()
                .iter()
                .map(|v| v.to_string_lossy().into_owned())
                .collect()
        } else {
            Vec::new()
        },
        values: if valued {
            arg.get_possible_values()
                .iter()
                .filter(|v| !v.is_hide_set())
                .map(|v| v.get_name().to_string())
                .collect()
        } else {
            Vec::new()
        },
        help: arg
            .get_long_help()
            .or(arg.get_help())
            .map(|text| text.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

    use super::*;

    /// A tool to describe.
    #[derive(Parser)]
    #[command(name = "tool", version = "1.2.3")]
    struct Cli {
        /// Where the data is.
        #[arg(long, value_name = "DIR")]
        data: Option<String>,
        #[arg(long, hide = true)]
        secret: bool,
        #[command(subcommand)]
        command: Cmd,
    }

    #[derive(Subcommand)]
    enum Cmd {
        /// Print rows.
        ///
        /// All of them, unless told otherwise.
        Rows {
            table: String,
            #[arg(long = "where", value_name = "COLUMN=VALUE")]
            filters: Vec<String>,
            #[arg(short = 'n', long, default_value_t = 20)]
            limit: usize,
            #[arg(long, value_enum, default_value_t = By::Name)]
            by: By,
            #[arg(long)]
            json: bool,
            #[arg(short)]
            verbose: bool,
            #[arg(last = true)]
            rest: Vec<String>,
        },
        #[command(hide = true)]
        Internal,
    }

    #[derive(Clone, ValueEnum)]
    enum By {
        Name,
        Age,
    }

    fn arg<'a>(command: &'a Command, name: &str) -> &'a Arg {
        command
            .args
            .iter()
            .find(|a| a.name == name)
            .unwrap_or_else(|| panic!("no argument `{name}`"))
    }

    #[test]
    fn the_tool_and_what_clap_adds() {
        let d = describe(&Cli::command());
        assert_eq!(d.format, FORMAT);
        assert_eq!(d.version.as_deref(), Some("1.2.3"));
        assert_eq!(d.command.name, "tool");
        assert_eq!(d.command.about.as_deref(), Some("A tool to describe"));
        assert!(d.command.needs_command);
        // --help, --version and the hidden flag are not described.
        let names: Vec<&str> = d.command.args.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["data"]);
        // Neither are `help` and the hidden command.
        let commands: Vec<&str> = d.command.commands.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(commands, ["rows"]);
    }

    #[test]
    fn arguments_as_clap_knows_them() {
        let d = describe(&Cli::command());
        let rows = &d.command.commands[0];
        assert_eq!(
            rows.about.as_deref(),
            Some("Print rows.\n\nAll of them, unless told otherwise.")
        );
        assert!(!rows.needs_command);

        let table = arg(rows, "table");
        assert_eq!(
            (table.takes, table.index, table.required),
            (Takes::One, Some(1), true)
        );
        assert_eq!(table.long, None);

        // An option is named by its long name, not by the field it fills.
        let filters = arg(rows, "where");
        assert_eq!(filters.takes, Takes::Many);
        assert_eq!(filters.value_name.as_deref(), Some("COLUMN=VALUE"));
        assert!(!filters.required);

        let limit = arg(rows, "limit");
        assert_eq!((limit.takes, limit.short), (Takes::One, Some('n')));
        assert_eq!(limit.default, ["20"]);

        let by = arg(rows, "by");
        assert_eq!(by.values, ["name", "age"]);
        assert_eq!(by.default, ["name"]);

        let json = arg(rows, "json");
        assert_eq!(json.takes, Takes::Flag);
        assert!(json.values.is_empty() && json.default.is_empty());

        // Only a short name: the id names it.
        let verbose = arg(rows, "verbose");
        assert_eq!((verbose.long.as_deref(), verbose.short), (None, Some('v')));

        let rest = arg(rows, "rest");
        assert!(rest.last);
        assert_eq!((rest.takes, rest.index), (Takes::Many, Some(2)));
    }

    #[test]
    fn the_document_reads_back() {
        let d = describe(&Cli::command());
        let text = serde_json::to_string(&d).unwrap();
        assert_eq!(serde_json::from_str::<Description>(&text).unwrap(), d);
        // The keys come in the order of the fields, also where serde_json is
        // built to keep the order of insertion (`preserve_order`): no map
        // is built on the way.
        assert!(
            text.starts_with(
                r#"{"format":"describe/1","version":"1.2.3","name":"tool","about":"A tool to describe","needs_command":true,"args":[{"name":"data","takes":"one","long":"data","value_name":"DIR","help":"Where the data is"}],"commands":[{"name":"rows","about":"#
            ),
            "{text}"
        );
        // What is false or empty is left out.
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let json = &value["commands"][0]["args"][4];
        assert_eq!(
            json,
            &serde_json::json!({"name": "json", "takes": "flag", "long": "json"})
        );
    }
}
