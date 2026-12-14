use grindstone_cli::{check, export, scan};

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

/// Turns Claude Code, Codex, Antigravity, and Kai session transcripts into a Parquet metrics dataset.
#[derive(Parser)]
#[command(name = "grindstone", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

/// Which tool wrote the transcripts.
#[derive(Clone, Copy, ValueEnum)]
enum AgentArg {
    /// Claude Code: ~/.claude/projects
    ClaudeCode,
    /// Codex: ~/.codex (sessions/ and archived_sessions/)
    Codex,
    /// Antigravity: ~/.gemini/antigravity (brain/)
    Antigravity,
    /// Kai: microVM agent sessions (kai-agent-session/1 events.jsonl[.zst])
    Kai,
}

impl AgentArg {
    fn agent(self) -> scan::Agent {
        match self {
            AgentArg::ClaudeCode => scan::Agent::ClaudeCode,
            AgentArg::Codex => scan::Agent::Codex,
            AgentArg::Antigravity => scan::Agent::Antigravity,
            AgentArg::Kai => scan::Agent::Kai,
        }
    }

    fn default_root(self) -> PathBuf {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
        match self {
            AgentArg::ClaudeCode => home.join(".claude").join("projects"),
            AgentArg::Codex => home.join(".codex"),
            AgentArg::Antigravity => home.join(".gemini").join("antigravity"),
            AgentArg::Kai => home.join(".local").join("share").join("kai").join("bursts"),
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Parse transcripts and write facts/*.parquet + manifest.json
    Scan {
        /// Which tool's transcripts to read
        #[arg(long, value_enum, default_value = "claude-code")]
        agent: AgentArg,
        /// Transcript root directory [default: ~/.claude/projects, ~/.codex, ~/.gemini/antigravity, or ~/.local/share/kai/bursts]
        #[arg(long)]
        root: Option<PathBuf>,
        /// Output dataset directory
        #[arg(long, default_value = "./out")]
        out: PathBuf,
        /// Only scan files modified since (e.g. 30d, 12h, 2026-08-01)
        #[arg(long)]
        since: Option<String>,
        /// Only scan these project slugs (repeatable); for Codex the slug of
        /// the session's working directory, spelled as Claude Code does
        #[arg(long = "project")]
        projects: Vec<String>,
        /// Relative path glob(s) below --root selecting transcripts (repeatable;
        /// supports *, ?, [...], **; e.g. '*/sessions/*/runs/*/arms/*/events.jsonl')
        #[arg(long = "glob")]
        globs: Vec<String>,
        /// Also write the content tables, texts and tool_inputs (message
        /// bodies, tool inputs; off by default)
        #[arg(long)]
        include_text: bool,
        /// Ignore checkpoints and rebuild the dataset from scratch
        #[arg(long)]
        force: bool,
    },
    /// Validate manifest / hashes / parquet integrity of an output dataset
    Check {
        #[arg(long, value_enum, default_value = "claude-code")]
        agent: AgentArg,
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long, default_value = "./out")]
        out: PathBuf,
    },
    /// Export lossless session logs and captured /tmp scratchpad files into one Parquet archive
    Export {
        /// Audit work directory or kai burst root containing sessions/ or runs/
        #[arg(long)]
        root: PathBuf,
        /// Destination single Parquet file path (e.g. ./exports/session-logs.parquet)
        #[arg(long)]
        out: PathBuf,
        /// Optional audit slug stamped onto every exported row
        #[arg(long)]
        audit_slug: Option<String>,
        /// Relative path glob(s) below --root selecting events.jsonl files (repeatable)
        #[arg(long = "glob")]
        globs: Vec<String>,
        /// Omit captured guest /tmp scratchpad files from the exported Parquet
        #[arg(long)]
        no_scratchpad: bool,
        /// Emit machine-readable grindstone-export/1 JSON receipt on stdout
        #[arg(long)]
        json: bool,
    },
    /// LLM classification pass (not yet implemented)
    Enrich,
    /// Cost/aggregate reporting (not yet implemented)
    Stats,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Scan {
            agent,
            root,
            out,
            since,
            projects,
            globs,
            include_text,
            force,
        } => scan::run(scan::ScanOpts {
            agent: agent.agent(),
            root: root.unwrap_or_else(|| agent.default_root()),
            out,
            since,
            projects,
            globs,
            include_text,
            force,
        }),
        Command::Check { agent, root, out } => {
            check::run(&root.unwrap_or_else(|| agent.default_root()), &out)
        }
        Command::Export {
            root,
            out,
            audit_slug,
            globs,
            no_scratchpad,
            json,
        } => export::run(export::ExportOpts {
            root,
            out,
            audit_slug,
            globs,
            include_scratchpad: !no_scratchpad,
            json,
        })
        .map(|_| ()),
        Command::Enrich | Command::Stats => {
            eprintln!("not yet implemented");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}
