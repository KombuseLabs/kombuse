//! One definition for a project without a person to pick it: the project's
//! own when room supports it, else a fallback, with the reason either way.
//!
//! The resolver lists and never selects; a UI lets its user choose. A
//! caller that goes from a repository to a workspace in one step (`room
//! clone`, then preparation) takes [`choose`]: it follows the order the Dev
//! Container tools look in, and says what it did not take and why.

use crate::definition::{Catalog, Diagnostic, Status};
use serde::Serialize;
use std::fmt;
use std::path::Path;

/// A language stack inferred from a project root's manifest files.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stack {
    /// Rust (`Cargo.toml`).
    Rust,
    /// Bun (`bun.lock` or `bun.lockb`, even when `package.json` is also present).
    Bun,
    /// Node.js (`package.json` without a Bun lockfile).
    Node,
    /// Python (`pyproject.toml` or `requirements.txt`).
    Python,
}

impl Stack {
    /// Lower-case identifier matching the stack recipe name.
    pub const fn name(self) -> &'static str {
        match self {
            Stack::Rust => "rust",
            Stack::Bun => "bun",
            Stack::Node => "node",
            Stack::Python => "python",
        }
    }
}

/// Result of inspecting a project root for well-known stack manifest files.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StackDetection {
    /// Exactly one stack matched via a root manifest file.
    Detected {
        /// The detected stack.
        stack: Stack,
        /// The root manifest filename that triggered the match.
        manifest: &'static str,
    },
    /// Multiple distinct stacks matched in the project root; no stack is guessed.
    Ambiguous {
        /// Every matched `(stack, manifest)` pair in deterministic order.
        matches: Vec<(Stack, &'static str)>,
    },
    /// No recognized root manifest file was found.
    None,
}

fn has_root_file(project_root: &Path, name: &str) -> bool {
    project_root
        .join(name)
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_file())
}

/// Inspect only the direct root of `project_root` for well-known stack
/// manifest files. Never walks parent directories and never follows symlinks.
///
/// Bun projects commonly include `package.json` alongside `bun.lock` or
/// `bun.lockb`; when a Bun lockfile is present, `package.json` does not create
/// an ambiguity with Node.js.
pub fn detect_stack(project_root: &Path) -> StackDetection {
    let mut matches = Vec::new();
    if has_root_file(project_root, "Cargo.toml") {
        matches.push((Stack::Rust, "Cargo.toml"));
    }
    if has_root_file(project_root, "bun.lock") {
        matches.push((Stack::Bun, "bun.lock"));
    } else if has_root_file(project_root, "bun.lockb") {
        matches.push((Stack::Bun, "bun.lockb"));
    } else if has_root_file(project_root, "package.json") {
        matches.push((Stack::Node, "package.json"));
    }
    if has_root_file(project_root, "pyproject.toml") {
        matches.push((Stack::Python, "pyproject.toml"));
    } else if has_root_file(project_root, "requirements.txt") {
        matches.push((Stack::Python, "requirements.txt"));
    }
    match matches.as_slice() {
        [] => StackDetection::None,
        [(stack, manifest)] => StackDetection::Detected {
            stack: *stack,
            manifest,
        },
        _ => StackDetection::Ambiguous { matches },
    }
}

/// Choose from `catalog` for `project_root`: the project's own valid
/// definition always takes precedence (identical to [`choose`]). Only when the
/// project has no supported definition does this inspect `project_root` via
/// [`detect_stack`] and prefer the matching entry from `stack_fallbacks` when
/// that reference is listed and valid in `catalog`; otherwise it falls back to
/// `default_fallback`.
pub fn choose_for_project(
    catalog: &Catalog,
    project_root: &Path,
    stack_fallbacks: &[(Stack, &str)],
    default_fallback: &str,
) -> Result<(Choice, StackDetection), Diagnostic> {
    let detection = detect_stack(project_root);
    let fallback = match &detection {
        StackDetection::Detected { stack, .. } => stack_fallbacks
            .iter()
            .find(|(candidate, _)| candidate == stack)
            .map(|(_, reference)| *reference)
            .filter(|reference| {
                catalog
                    .entries
                    .iter()
                    .any(|entry| entry.reference == *reference && entry.status == Status::Valid)
            })
            .unwrap_or(default_fallback),
        StackDetection::Ambiguous { .. } | StackDetection::None => default_fallback,
    };
    let choice = choose(catalog, fallback)?;
    Ok((choice, detection))
}

fn parse_kombuse_stack_semver(reference: &str, stack: Stack) -> Option<(u64, u64, u64)> {
    let prefix = format!("global:kombuse-{}-", stack.name());
    let rest = reference.strip_prefix(&prefix)?;
    let mut parts = rest.split('-');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Find the best valid installed stack definition in `catalog` for `stack`.
///
/// Precedence (all must be `Status::Valid`):
/// 1. Exact `global:<stack>` (e.g. `global:rust`)
/// 2. Highest semantic version of `global:kombuse-<stack>-<major>-<minor>-<patch>`
/// 3. Built-in `builtin:<stack>`
pub fn stack_fallback(catalog: &Catalog, stack: Stack) -> Option<String> {
    let exact_global = format!("global:{}", stack.name());
    if catalog
        .entries
        .iter()
        .any(|e| e.reference == exact_global && e.status == Status::Valid)
    {
        return Some(exact_global);
    }
    if let Some(best_kombuse) = catalog
        .entries
        .iter()
        .filter(|e| e.status == Status::Valid)
        .filter_map(|e| {
            parse_kombuse_stack_semver(&e.reference, stack).map(|ver| (ver, &e.reference))
        })
        .max_by(|(va, ra), (vb, rb)| va.cmp(vb).then_with(|| ra.cmp(rb)))
        .map(|(_, reference)| reference.clone())
    {
        return Some(best_kombuse);
    }
    let exact_builtin = format!("builtin:{}", stack.name());
    catalog
        .entries
        .iter()
        .any(|e| e.reference == exact_builtin && e.status == Status::Valid)
        .then_some(exact_builtin)
}

/// Choose from `catalog` for `project_root` using installed stack definitions
/// discovered via [`stack_fallback`], falling back to `default_fallback` when
/// none is installed or when root manifests are ambiguous.
pub fn choose_auto(
    catalog: &Catalog,
    project_root: &Path,
    default_fallback: &str,
) -> Result<(Choice, StackDetection), Diagnostic> {
    let detection = detect_stack(project_root);
    let fallback = match &detection {
        StackDetection::Detected { stack, .. } => {
            stack_fallback(catalog, *stack).unwrap_or_else(|| default_fallback.to_owned())
        }
        StackDetection::Ambiguous { .. } | StackDetection::None => default_fallback.to_owned(),
    };
    let choice = choose(catalog, &fallback)?;
    Ok((choice, detection))
}

/// The fallback of a one-step caller: room's built-in default
/// ([`builtin::DEFAULT`](crate::definition::builtin::DEFAULT)).
pub const FALLBACK: &str = "builtin:default";

/// The two standard project locations, in the order they are taken.
const STANDARD: [&str; 2] = [
    "project:.devcontainer/devcontainer.json",
    "project:.devcontainer.json",
];

/// Why a definition was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Why {
    /// The project's own definition.
    Project,
    /// The project has no definition: the fallback.
    NoDefinition,
    /// The project's definitions are all invalid or outside room's
    /// profile: the fallback.
    Unsupported,
}

/// The chosen definition and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Choice {
    /// The reference to inspect and prepare.
    pub reference: String,
    /// Why it was chosen.
    pub why: Why,
    /// The project definitions that were not taken because they are invalid
    /// or unsupported, each with its error.
    pub skipped: Vec<Diagnostic>,
}

impl fmt::Display for Choice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.why {
            Why::Project => write!(f, "{}: the project's definition", self.reference)?,
            Why::NoDefinition => write!(f, "{}: the project has no definition", self.reference)?,
            Why::Unsupported => write!(
                f,
                "{}: room supports none of the project's definitions",
                self.reference
            )?,
        }
        for skipped in &self.skipped {
            write!(f, "\n  skipped {skipped}")?;
        }
        Ok(())
    }
}

/// Choose from `catalog` (a [`Resolver::list`](crate::definition::Resolver::list)):
/// the first valid of `.devcontainer/devcontainer.json` and
/// `.devcontainer.json`, else the one valid `.devcontainer/<id>/` (several
/// are refused as `ambiguous`: the caller names one), else `fallback`,
/// which must be listed and valid. Invalid and unsupported project
/// definitions are reported in [`Choice::skipped`].
pub fn choose(catalog: &Catalog, fallback: &str) -> Result<Choice, Diagnostic> {
    let project: Vec<_> = catalog
        .entries
        .iter()
        .filter(|e| e.scope == "project")
        .collect();
    let skipped: Vec<Diagnostic> = project
        .iter()
        .filter(|e| e.status != Status::Valid)
        .map(|e| {
            e.error.clone().unwrap_or_else(|| {
                Diagnostic::new("invalid_file", &e.reference, "not a valid definition")
            })
        })
        .collect();
    let valid = |reference: &str| {
        project
            .iter()
            .any(|e| e.reference == reference && e.status == Status::Valid)
    };
    let chosen = |reference: &str, why| Choice {
        reference: reference.into(),
        why,
        skipped: skipped.clone(),
    };
    if let Some(reference) = STANDARD.into_iter().find(|r| valid(r)) {
        return Ok(chosen(reference, Why::Project));
    }
    let others: Vec<&str> = project
        .iter()
        .filter(|e| e.status == Status::Valid && !STANDARD.contains(&e.reference.as_str()))
        .map(|e| e.reference.as_str())
        .collect();
    match others.as_slice() {
        [one] => return Ok(chosen(one, Why::Project)),
        [] => {}
        several => {
            return Err(Diagnostic::new(
                "ambiguous",
                "project:",
                format!(
                    "the project has several definitions; name one: {}",
                    several.join(", ")
                ),
            ));
        }
    }
    let entry = catalog
        .entries
        .iter()
        .find(|e| e.reference == fallback)
        .ok_or_else(|| {
            Diagnostic::new(
                "missing_reference",
                fallback,
                "the fallback definition is not listed",
            )
        })?;
    if entry.status != Status::Valid {
        return Err(entry.error.clone().unwrap_or_else(|| {
            Diagnostic::new(
                "invalid_file",
                fallback,
                "the fallback definition is invalid",
            )
        }));
    }
    let why = if project.is_empty() {
        Why::NoDefinition
    } else {
        Why::Unsupported
    };
    Ok(chosen(fallback, why))
}
