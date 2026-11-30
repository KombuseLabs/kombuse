//! The definitions room ships, for the `builtin:` scope.
//!
//! They are compiled in; [`install`] writes them into a directory the
//! caller owns (room guesses no installation path), which the caller then
//! passes as [`Roots::builtin`](crate::definition::Roots::builtin).

use std::fs;
use std::io::{self, Write};
use std::path::Path;

/// `builtin:default`: Debian bookworm with git and build tools.
pub const DEFAULT: &str = include_str!("../../builtin/default/devcontainer.json");

/// Every built-in definition: its id and text.
pub const ALL: &[(&str, &str)] = &[("default", DEFAULT)];

/// Write every built-in definition into `directory` as
/// `<id>/devcontainer.json`. A file that holds the text already is left; one
/// that differs (an older room's) is replaced whole.
pub fn install(directory: &Path) -> io::Result<()> {
    for (id, text) in ALL {
        let dir = directory.join(id);
        fs::create_dir_all(&dir)?;
        let path = dir.join("devcontainer.json");
        if fs::read(&path).is_ok_and(|old| old == text.as_bytes()) {
            continue;
        }
        let part = dir.join(".devcontainer.json.part");
        let _ = fs::remove_file(&part);
        let mut f = fs::File::create_new(&part)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&part, &path)?;
        fs::File::open(&dir)?.sync_all()?;
    }
    Ok(())
}
