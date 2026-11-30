//! Frontend packages for Tauri shells.
//!
//! A Tauri app embeds its web frontend at build time. This crate lets the
//! shell (the native binary) and the frontend (the web build) be released
//! apart: the shell serves an installed frontend package from disk when one
//! is active and usable, else the frontend it was built with, and installs
//! newer packages from a package feed in the background.
//!
//! ```ignore
//! # fn main() -> Result<(), String> {
//! use tauron::{Frontends, Versions, frontend, updater};
//!
//! let mut context = tauri::generate_context!();
//! let versions = Versions::parse(env!("CARGO_PKG_VERSION"), "0.4.0")?;
//! let frontends = Frontends::new(&context.config().identifier, versions);
//! let selection = frontends.select(std::env::var_os("MY_FRONTEND_DIR").map(Into::into));
//! frontend::install(&mut context, &selection, false);
//! let updater = updater::Updater::new("me/my-frontend", "https://feed.example", frontends)
//!     .trust("RWQ…")?; // the minisign public key packages are signed with
//! let state = updater::State::new(updater, &selection);
//! tauri::Builder::default()
//!     .manage(selection)
//!     .manage(state)
//!     .setup(|app| {
//!         updater::spawn(app.handle());
//!         Ok(())
//!     })
//!     .run(context)
//!     .map_err(|e| e.to_string())
//! # }
//! ```
//!
//! What is checked, in [`Frontends::accept`]: a readable `manifest.json`,
//! its entry file, the files the app requires, a semver `version` not older
//! than the embedded frontend and a `minShellVersion` not newer than the
//! shell. A downloaded package must also match the feed's SHA-256 and carry
//! a minisign signature, by a key the app trusts, that names its package and
//! version. A new package is on probation until its UI calls
//! [`Selection::confirm`]; one that does not within two starts is rolled
//! back.
//!
//! Features:
//! - `updater` (default): newer frontend packages from a package feed
//!   (`updater`). Without it the crate only selects and serves packages
//!   and needs no HTTP client.
//! - `shell`: shell self-updates through `tauri-plugin-updater`
//!   (`shell`). With `updater` also `updates`, which coordinates both:
//!   shell first, no frontend download the new shell brings anyway, and a
//!   frontend that needs the new shell installed with it.
//!
//! Neither opens a dialog, builds a menu or restarts the app: they report
//! a status and act when the app calls them.
//!
//! Logging goes through the `log` crate; the app decides where it goes.

mod disk;
pub mod frontend;
#[cfg(any(feature = "updater", feature = "shell"))]
mod net;
pub mod rollout;
#[cfg(feature = "shell")]
pub mod shell;
#[cfg(feature = "updater")]
mod signature;
#[cfg(feature = "updater")]
pub mod updater;
#[cfg(all(feature = "updater", feature = "shell"))]
pub mod updates;

pub use frontend::{Frontends, Manifest, Selection, Served, Versions};

#[cfg(test)]
mod testing {
    use std::path::PathBuf;

    /// A new, empty directory of this test process under the temporary
    /// directory.
    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tauron-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
