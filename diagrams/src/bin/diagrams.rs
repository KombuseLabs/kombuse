use clap::{Parser, Subcommand, ValueEnum};
use diagrams::generate::Project;
use std::{path::PathBuf, process::ExitCode};
#[derive(Parser)]
#[command(
    version,
    about = "Generate structural diagrams from Rust source and detect stale documentation"
)]
struct Args {
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Check a consumer's manifest graph, architecture rules and handwritten diagrams.
    Repository {
        #[arg(long)]
        config: PathBuf,
        /// Replace only the configured graph block after all other checks pass.
        #[arg(long)]
        write: bool,
    },
    /// Generate a single view on stdout, or all configured pages with --write.
    Generate {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        view: Option<String>,
        #[arg(long)]
        write: bool,
        #[arg(long, value_enum, default_value = "markdown")]
        format: Format,
    },
    /// Regenerate in memory and check documentation without writing.
    Check {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        view: Option<String>,
    },
}
#[derive(Clone, ValueEnum)]
enum Format {
    Mermaid,
    Markdown,
    Json,
}
fn run(args: Args) -> Result<bool, String> {
    match args.command {
        Action::Repository { config, write } => {
            let findings = diagrams::repository::check(&config, write)?;
            for finding in &findings {
                eprintln!("{finding}");
            }
            Ok(findings.is_empty())
        }
        Action::Generate {
            config,
            view,
            write,
            format,
        } => {
            if !write && view.is_none() {
                return Err("stdout generation requires --view".into());
            }
            let project = Project::load(&config)?;
            let views = project.views(view.as_deref())?;
            for v in &views {
                for d in &v.unacknowledged {
                    eprintln!("{}:{}: {}: {}", d.at.path, d.at.line, d.code, d.message);
                }
            }
            if write {
                if views.iter().any(|v| !v.unacknowledged.is_empty()) {
                    return Ok(false);
                }
                project.write(&views)?;
            } else {
                let v = &views[0];
                match format {
                    Format::Mermaid => print!("{}", v.mermaid),
                    Format::Markdown => print!("{}", v.markdown),
                    Format::Json => println!(
                        "{}",
                        serde_json::to_string_pretty(
                            &serde_json::json!({"view":v,"source":project.model})
                        )
                        .map_err(|e| e.to_string())?
                    ),
                }
            }
            Ok(views.iter().all(|v| v.unacknowledged.is_empty()))
        }
        Action::Check { config, view } => {
            let p = Project::load(&config)?;
            let views = p.views(view.as_deref())?;
            let problems = p.check(&views)?;
            for problem in &problems {
                eprintln!("{problem}");
            }
            Ok(problems.is_empty())
        }
    }
}
fn main() -> ExitCode {
    match run(describe::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::from(2)
        }
    }
}
