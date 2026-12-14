use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "fence",
    version,
    about = "A box for any agent: its work tree writable, the home directory hidden, network only to the hosts a policy names",
    long_about = "A box for any agent: the machine read-only, the home directory empty, the working \
directory writable, a new /tmp, sockets hidden, no network except through fence's proxy to the hosts \
the policy names, Landlock and a syscall filter on top. Built with bubblewrap. README.md has the \
policy format, the ledger and the records it writes under kernel-mesh."
)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run a command in the box: fence run [OPTIONS] -- COMMAND [ARGS]...
    Run {
        /// A policy file (TOML); repeatable, merged in order
        #[arg(short, long = "policy", value_name = "FILE")]
        policies: Vec<PathBuf>,
        /// Let a path through read-only (repeatable)
        #[arg(long, value_name = "PATH")]
        read: Vec<String>,
        /// Hide a path (repeatable)
        #[arg(long, value_name = "PATH")]
        hide: Vec<String>,
        /// Let the proxy connect to HOST:PORT (repeatable)
        #[arg(long, value_name = "HOST:PORT")]
        net: Vec<String>,
        /// Relay a port of the machine's 127.0.0.1 into the box (repeatable)
        #[arg(long, value_name = "PORT")]
        loopback: Vec<u16>,
        /// Run as a kernel-mesh wrap.d entry: read KM_HOME, KM_SESSION_ID,
        /// KM_CONFIG_PATH, fence.d/ and the X-Fence-* headers; write km events
        #[arg(long)]
        km: bool,
        /// The run's directory (policy.toml, ledger, learn files)
        #[arg(long = "box", value_name = "DIR")]
        box_dir: Option<PathBuf>,
        /// Where ledger lines go
        #[arg(long, value_name = "FILE")]
        ledger: Option<PathBuf>,
        /// Record what the command reaches for beyond the box and propose a
        /// policy; hosts are let through, files stay hidden
        #[arg(long)]
        learn: bool,
        /// Print the merged policy and bubblewrap's arguments, run nothing
        #[arg(long)]
        dry_run: bool,
        /// Say on stderr how the box was built and what it let through
        #[arg(short, long)]
        verbose: bool,
        /// The command and its arguments
        #[arg(required = true, last = true, value_name = "COMMAND")]
        cmd: Vec<OsString>,
    },
    /// The proxy alone, on a Unix socket, for a caller that brings its own box: fence proxy --listen unix:PATH [--net HOST:PORT]...
    ///
    /// Prints `listening unix:PATH` once it accepts, and nothing else on
    /// stdout. Ends with 0 when stdin closes or on SIGTERM or SIGINT, 2 for
    /// a command line or policy it refuses, 1 when it cannot open the ledger
    /// or bind.
    Proxy {
        /// Where to listen: unix:PATH, relative to the working directory; a file there is refused
        #[arg(long, value_name = "unix:PATH")]
        listen: String,
        /// A policy file (TOML); repeatable; only its net.allow is used
        #[arg(short, long = "policy", value_name = "FILE")]
        policies: Vec<PathBuf>,
        /// Let the proxy connect to HOST:PORT (repeatable)
        #[arg(long, value_name = "HOST:PORT")]
        net: Vec<String>,
        /// Where ledger lines go
        #[arg(long, value_name = "FILE")]
        ledger: Option<PathBuf>,
        /// Let every host through and record those outside the rules as would-deny
        #[arg(long)]
        learn: bool,
    },
    /// Turn the would-deny lines of learn runs' ledgers into a policy draft
    Propose {
        #[arg(required = true, value_name = "LEDGER")]
        ledgers: Vec<PathBuf>,
    },
    /// Show what this machine gives fence: bubblewrap, namespaces, Landlock, strace
    Doctor,
    /// The stage inside the box; fence starts it, nobody else
    #[command(name = "__enter", hide = true)]
    Enter {
        #[arg(long)]
        ctl: i32,
        #[arg(required = true, last = true)]
        cmd: Vec<OsString>,
    },
}

fn main() {
    let cli: Cli = describe::parse();
    let code = match cli.command {
        Cmd::Proxy {
            listen,
            policies,
            net,
            ledger,
            learn,
        } => fence::commands::proxy(&fence::commands::ProxyOptions {
            listen,
            policies,
            net,
            ledger,
            learn,
        }),
        Cmd::Propose { ledgers } => fence::commands::propose(&ledgers),
        boxed => in_the_box(boxed),
    };
    std::process::exit(code);
}

/// The commands that build or enter a box, which is Linux only.
#[cfg(target_os = "linux")]
fn in_the_box(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Run {
            policies,
            read,
            hide,
            net,
            loopback,
            km,
            box_dir,
            ledger,
            learn,
            dry_run,
            verbose,
            cmd,
        } => fence::run::run(&fence::run::Options {
            policies,
            read,
            hide,
            net,
            loopback,
            km,
            box_dir,
            ledger,
            learn,
            dry_run,
            verbose,
            cmd,
        }),
        Cmd::Doctor => fence::run::doctor(),
        Cmd::Enter { ctl, cmd } => fence::enter::enter(ctl, &cmd),
        Cmd::Proxy { .. } | Cmd::Propose { .. } => unreachable!("handled in main"),
    }
}

/// Off Linux there is no box: `run`, `doctor` and `enter` are refused (2,
/// a command line fence does not take), `proxy` and `propose` work.
#[cfg(not(target_os = "linux"))]
fn in_the_box(_: Cmd) -> i32 {
    eprintln!(
        "fence: the box needs Linux; on {} fence has `proxy` and `propose` only",
        std::env::consts::OS
    );
    2
}
