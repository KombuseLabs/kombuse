# describe

A command-line tool says what its command line is: `<tool> describe --json`
prints its commands and arguments as one JSON document, read from the clap
definition the tool parses its command line with. What `--help` shows and
what the document says come from the same place, so nothing is written
twice and nothing drifts.

A program reads the document instead of parsing `--help`: an agent that
learns a tool's commands, or a server that offers them over HTTP.

```sh
diagrams describe --json | head
```

## In a tool

One line, before the tool parses:

```rust
let cli: Cli = describe::parse();   // in place of Cli::parse()
```

or, where the tool builds its `clap::Command` itself:

```rust
describe::answer(&command);         // prints and exits when asked, else returns
let matches = command.get_matches();
```

Only the exact command line `describe --json` is answered. Every other one
is the tool's own, and `describe` is no command in its `--help`.

`describe::describe(&command)` returns the document as a value
(`Description`), for a program that wants it without running the tool.

## The document (`describe/1`)

```json
{
  "format": "describe/1",
  "version": "0.2.0",
  "name": "report",
  "about": "Render datasets as a usage report, ...",
  "args_conflict_with_commands": true,
  "args": [ ... ],
  "commands": [
    {
      "name": "schema",
      "about": "Check every table's Parquet files against the schema contract ...",
      "args": [
        { "name": "out", "takes": "many", "long": "out", "value_name": "OUT",
          "default": ["./out"], "help": "dataset directory (repeatable: datasets read as one)" },
        { "name": "format", "takes": "one", "long": "format", "short": "f", "value_name": "FORMAT",
          "default": ["text"], "values": ["text", "json"], "help": "Output format" }
      ]
    }
  ]
}
```

The tool itself and each of its commands:

| field | meaning |
| --- | --- |
| `format` | `describe/1`; only on the tool |
| `version` | the tool's version, where it states one; only on the tool |
| `name` | the tool's or the command's name |
| `about` | its help text, the long one where there is one |
| `needs_command` | it does nothing by itself: one of `commands` has to follow |
| `args_conflict_with_commands` | its own arguments cannot be given together with one of `commands` |
| `args` | its arguments, in the order clap holds them |
| `commands` | its commands, each of the same shape |

An argument:

| field | meaning |
| --- | --- |
| `name` | the option's long name; the argument's id where it has none (a positional, an option with only a short name) |
| `takes` | `flag` (given or not), `count` (a flag given several times), `one` value, or `many` (several values, or one each time it is given) |
| `long`, `short` | how an option is spelled; a positional has neither |
| `index` | the place of a positional, counted from 1 |
| `last` | a positional that stands behind `--` |
| `required` | it has to be given |
| `value_name` | what `--help` calls its value |
| `default` | the values it has when not given |
| `values` | the values it accepts, where they are a closed list |
| `help` | its help text, the long one where there is one |

False flags, empty lists and missing texts are left out. Hidden commands
and arguments, `help`, `--help` and `--version` are not described.

What the document cannot say, because clap does not: which arguments are
numbers (every value is text, as on a command line), what a command
prints, and rules between arguments (one required unless another is given).
The tool enforces those when it runs.

A change that a reader of `describe/1` would misread makes it `describe/2`.
New optional fields do not.

## Build and test

```sh
cargo test --release --manifest-path describe/Cargo.toml
```
