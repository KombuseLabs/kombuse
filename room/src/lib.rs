//! Environments for persistent microVM workspaces, on Linux and, as far as
//! the microVMs they run in go there, on macOS.
//!
//! An environment is defined in text (a subset of `devcontainer.json`, see
//! [`definition`]), prepared once into an image, an imported project and the
//! inputs of an SSH access session, and then started and stopped as a
//! workspace on `microvm::workspace` of the `kombuse-microvm` package.
//!
//! Every part but the definitions is behind a feature:
//!
//! - [`definition`]: discovery, composition and validation of definitions;
//!   always there.
//! - `rpc`: strict, bounded JSON frames between local processes of one user
//!   over a private Unix socket.
//! - `import`: the bounded saved-project import.
//! - `catalog`: the client of a text environment catalog.
//! - `prepare`: preparation and the workspace lifecycle.
//! - `clone`: a public GitHub repository cloned in a microVM into a tree
//!   preparation imports with its `.git`.
//! - `service`: the environment service over `rpc`.
//! - `cli`: the command `room`.

// The modules name each other as `room::`, as every program that uses them
// does.
extern crate self as room;

#[cfg(feature = "catalog")]
pub mod catalog;
#[cfg(feature = "clone")]
pub mod clone;
pub mod definition;
#[cfg(feature = "import")]
pub mod import;
pub mod platform;
#[cfg(feature = "prepare")]
pub mod prepare;
#[cfg(feature = "rpc")]
pub mod rpc;
#[cfg(feature = "service")]
pub mod service;

/// A test's own directory, named by its real path: directories are opened
/// without following a link, and macOS' temporary directory lies behind one
/// (`/var`).
#[cfg(all(test, feature = "rpc"))]
pub(crate) fn test_dir() -> tempfile::TempDir {
    let real = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    tempfile::tempdir_in(real).unwrap()
}
