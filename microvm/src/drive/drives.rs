//! The run's drives on the host. They are made and read here and never
//! mounted: the job drive, made with `mke2fs -d` from a staged directory,
//! repaired after a kill, read back with `debugfs`; the upper drive, made
//! empty beside its target, kept as a layer or removed. The e2fsprogs
//! programs are the setup's pinned ones or those of `PATH`
//! ([`Programs`]).

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;

use microvm::e2fsprogs::Programs;
use microvm_guest::{JOB_FILE, Job, OUT_DIR, TREE_DIR};
use tokio::process::Command;

/// The most names of a collision a refusal lists.
const MAX_LISTED: usize = 10;

/// Writes `job.json` into `stage`, then makes `job.ext4` in `dir` from it.
pub(crate) async fn job_drive(
    programs: &Programs,
    stage: &Path,
    job: &Job,
    dir: &Path,
    size_mib: u64,
) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(job).map_err(|err| err.to_string())?;
    std::fs::write(stage.join(JOB_FILE), text).map_err(|err| format!("write job.json: {err}"))?;
    mke2fs(programs, dir, Some(stage), &dir.join("job.ext4"), size_mib).await
}

/// An ext4 file of `size_mib` at `file`, sparse, holding `content` when one
/// is given, owned by root at its top.
pub(crate) async fn mke2fs(
    programs: &Programs,
    dir: &Path,
    content: Option<&Path>,
    file: &Path,
    size_mib: u64,
) -> Result<(), String> {
    let mut command = Command::new(&programs.mke2fs);
    command.args(["-q", "-t", "ext4", "-E", "root_owner=0:0"]);
    if let Some(content) = content {
        command.arg("-d").arg(content);
    }
    command
        .arg(file)
        .arg(format!("{size_mib}M"))
        .current_dir(dir)
        .stdin(Stdio::null());
    run(&mut command, "mke2fs").await.map(drop)
}

/// After a kill: `e2fsck -fy` replays the job drive's journal, so that what
/// the guest wrote before is read back.
pub(crate) async fn repair(programs: &Programs, dir: &Path) {
    let _ = Command::new(&programs.e2fsck)
        .args(["-fy", "job.ext4"])
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

/// A kept upper drive cut down to what it holds, before it becomes a layer.
/// It was made at the job drive's size, sparse, and a layer is hashed
/// whole on every pin, so a 16 GiB drive holding 3 GiB costs a read of
/// 16 GiB per later run. `e2fsck -f` must find it clean (exit 0): the
/// init unmounted it, and a drive e2fsck had to change is not the one the
/// guest left. `resize2fs -M` then shrinks the file system to its minimum
/// and truncates the file to match.
pub(crate) async fn shrink(programs: &Programs, file: &Path) -> Result<(), String> {
    let mut check = Command::new(&programs.e2fsck);
    check.arg("-fy").arg(file).stdin(Stdio::null());
    run(&mut check, "e2fsck").await?;
    let mut resize = Command::new(&programs.resize2fs);
    resize.arg("-M").arg(file).stdin(Stdio::null());
    run(&mut resize, "resize2fs").await.map(drop)
}

/// `out/<name>` from the job drive into `out/<name>` of the run directory,
/// as a plain file whatever the guest left there. debugfs ends with 0 when
/// the file is not on the drive; the caller sees that by its absence.
pub(crate) async fn dump(programs: &Programs, dir: &Path, name: &str) -> Result<(), String> {
    let mut command = Command::new(&programs.debugfs);
    command
        .arg("-R")
        .arg(format!("dump /{OUT_DIR}/{name} {OUT_DIR}/{name}"))
        .arg("job.ext4")
        .current_dir(dir)
        .stdin(Stdio::null());
    run(&mut command, "debugfs").await.map(drop)
}

/// The job drive's tree into `out/tree` of the run directory, through
/// `debugfs rdump`: names from the guest are written below `out/`, owned by
/// the caller, modes kept, links as links, device files left out. No host
/// path goes into debugfs's request, which it splits at spaces.
///
/// On a host file system that does not tell names apart by case (APFS as
/// macOS formats it), names that differ only in case would be written
/// over each other; such a tree is refused with the names, before
/// anything of it is written.
pub(crate) async fn tree_out(programs: &Programs, dir: &Path) -> Result<(), String> {
    let out = dir.join(OUT_DIR);
    if !case_sensitive(&out)
        .map_err(|err| format!("cannot tell how {} compares names: {err}", out.display()))?
    {
        let collisions = case_collisions(programs, dir).await?;
        if !collisions.is_empty() {
            return Err(collisions_refused(&collisions));
        }
    }
    let output = Command::new(&programs.debugfs)
        .arg("-R")
        .arg(format!("rdump /{TREE_DIR} ."))
        .arg(dir.join("job.ext4"))
        .current_dir(dir.join(OUT_DIR))
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| format!("cannot run debugfs: {err}"))?;
    if output.status.success() && dir.join(OUT_DIR).join(TREE_DIR).is_dir() {
        Ok(())
    } else {
        Err(format!(
            "debugfs rdump: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

/// Whether the file system `dir` is on tells names apart by case: a file
/// made under one name is looked for under that name in upper case.
pub(crate) fn case_sensitive(dir: &Path) -> std::io::Result<bool> {
    let probe = dir.join(".microvm-case-probe");
    std::fs::File::create_new(&probe)?;
    let found = std::fs::symlink_metadata(dir.join(".MICROVM-CASE-PROBE")).is_ok();
    std::fs::remove_file(&probe)?;
    Ok(!found)
}

/// The pairs of names in the job drive's tree that differ only in case,
/// each as two paths below the tree, in the order debugfs lists them.
///
/// The tree is listed one level at a time, every directory of a level in
/// one debugfs run (`ls -p`), directories named by inode so that no name
/// from the guest goes into a request. A listing that cannot be read is an
/// error, never an empty answer.
pub(crate) async fn case_collisions(
    programs: &Programs,
    dir: &Path,
) -> Result<Vec<(String, String)>, String> {
    let commands = dir.join("tree-names.cmd");
    let mut collisions = Vec::new();
    // (the directory's path below the tree, how debugfs names it)
    let mut level = vec![(String::new(), format!("/{TREE_DIR}"))];
    while !level.is_empty() {
        let text: String = level
            .iter()
            .map(|(_, spec)| format!("ls -p {spec}\n"))
            .collect();
        std::fs::write(&commands, text)
            .map_err(|err| format!("write {}: {err}", commands.display()))?;
        let mut command = Command::new(&programs.debugfs);
        command
            .arg("-f")
            .arg(&commands)
            .arg("job.ext4")
            .current_dir(dir)
            .stdin(Stdio::null());
        let listed = run(&mut command, "debugfs").await;
        let _ = std::fs::remove_file(&commands);
        let listings = listings(&String::from_utf8_lossy(&listed?), level.len())?;
        let mut next = Vec::new();
        for ((path, _), entries) in level.iter().zip(listings) {
            let mut seen: HashMap<String, String> = HashMap::new();
            for entry in entries {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                let full = if path.is_empty() {
                    entry.name.clone()
                } else {
                    format!("{path}/{}", entry.name)
                };
                match seen.get(&entry.name.to_lowercase()) {
                    Some(first) => collisions.push((first.clone(), full.clone())),
                    None => {
                        seen.insert(entry.name.to_lowercase(), full.clone());
                    }
                }
                if entry.directory {
                    next.push((full, format!("<{}>", entry.inode)));
                }
            }
        }
        level = next;
    }
    Ok(collisions)
}

/// One entry of `ls -p`.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    inode: u64,
    directory: bool,
    name: String,
}

/// The entries of each of `count` listings in the output of `debugfs -f`,
/// which starts each with its request (`debugfs: ls -p …`), then one line
/// per entry: `/inode/mode/uid/gid/name/size/`.
fn listings(output: &str, count: usize) -> Result<Vec<Vec<Entry>>, String> {
    let unreadable = |line: &str| format!("cannot read the tree's names from debugfs: {line:?}");
    let mut all: Vec<Vec<Entry>> = Vec::new();
    for line in output.lines() {
        if line.starts_with("debugfs: ") {
            all.push(Vec::new());
            continue;
        }
        if line.is_empty() || all.is_empty() && line.starts_with("debugfs ") {
            continue;
        }
        let fields: Vec<&str> = line.split('/').collect();
        let ["", inode, mode, _, _, name, _, ""] = fields.as_slice() else {
            return Err(unreadable(line));
        };
        let (Ok(inode), Ok(mode), Some(listing)) =
            (inode.parse(), u32::from_str_radix(mode, 8), all.last_mut())
        else {
            return Err(unreadable(line));
        };
        listing.push(Entry {
            inode,
            directory: mode & 0o170000 == 0o040000,
            name: (*name).to_owned(),
        });
    }
    if all.len() != count {
        return Err(format!(
            "debugfs listed {} directories of {count}",
            all.len()
        ));
    }
    Ok(all)
}

/// Why a tree with names that differ only in case is not handed back.
fn collisions_refused(collisions: &[(String, String)]) -> String {
    let listed: Vec<String> = collisions
        .iter()
        .take(MAX_LISTED)
        .map(|(a, b)| format!("{a:?} and {b:?}"))
        .collect();
    let more = collisions.len().saturating_sub(MAX_LISTED);
    format!(
        "the tree was not handed back: this host's file system does not tell names apart by case, and the tree has names that differ only in case: {}{}",
        listed.join(", "),
        if more > 0 {
            format!(", and {more} more")
        } else {
            String::new()
        }
    )
}

/// Runs `command` to its end and returns its standard output, or why it
/// failed, with its standard error.
async fn run(command: &mut Command, name: &str) -> Result<Vec<u8>, String> {
    let output = command
        .output()
        .await
        .map_err(|err| format!("cannot run {name}: {err}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(format!(
            "{name} {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sparse 512 MiB drive holding one file comes out a fraction of
    /// that, still clean and with the file on it.
    #[tokio::test]
    async fn a_kept_upper_is_shrunk_to_what_it_holds() {
        let temp = tempfile::tempdir().unwrap();
        let content = temp.path().join("content");
        std::fs::create_dir(&content).unwrap();
        std::fs::write(content.join("kept"), vec![7u8; 4 << 20]).unwrap();
        let file = temp.path().join("upper.ext4");
        let programs = Programs::from_path();
        mke2fs(&programs, temp.path(), Some(&content), &file, 512)
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 512 << 20);
        shrink(&programs, &file).await.unwrap();
        let len = std::fs::metadata(&file).unwrap().len();
        assert!(len < 64 << 20, "still {len} bytes");
        let mut check = Command::new("e2fsck");
        check.arg("-fn").arg(&file).stdin(Stdio::null());
        run(&mut check, "e2fsck").await.unwrap();
        let mut stat = Command::new("debugfs");
        stat.arg("-R")
            .arg("stat /kept")
            .arg(&file)
            .stdin(Stdio::null());
        let out = String::from_utf8(run(&mut stat, "debugfs").await.unwrap()).unwrap();
        assert!(out.contains("Size: 4194304"), "{out}");
    }

    /// A file that is no ext4 drive is refused, not taken as shrunk.
    #[tokio::test]
    async fn what_is_no_drive_is_not_shrunk() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("upper.ext4");
        std::fs::write(&file, vec![0u8; 1 << 20]).unwrap();
        assert!(shrink(&Programs::from_path(), &file).await.is_err());
    }

    /// Names that differ only in case are found at every depth, with a
    /// space or none in a directory's name, and a link is not followed.
    #[tokio::test]
    async fn names_that_differ_only_in_case_are_found_at_every_depth() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        let tree = stage.join(TREE_DIR);
        for dir in ["Sub/deep", "with space", "alone"] {
            std::fs::create_dir_all(tree.join(dir)).unwrap();
        }
        for file in ["Foo", "Sub/deep/README", "with space/A", "alone/x"] {
            std::fs::write(tree.join(file), b"").unwrap();
        }
        std::os::unix::fs::symlink("Sub", tree.join("link")).unwrap();
        let programs = Programs::from_path();
        mke2fs(
            &programs,
            temp.path(),
            Some(&stage),
            &temp.path().join("job.ext4"),
            64,
        )
        .await
        .unwrap();
        // The second name of each pair is written into the drive itself, as
        // a guest writes it: a host that does not tell names apart by case
        // (APFS on a Mac) cannot hold both in the stage.
        std::fs::write(temp.path().join("empty"), b"").unwrap();
        let pairs = temp.path().join("pairs.cmd");
        std::fs::write(
            &pairs,
            format!(
                "cd /{TREE_DIR}\nwrite empty foo\ncd /{TREE_DIR}/Sub/deep\nwrite empty readme\n\
                 cd \"/{TREE_DIR}/with space\"\nwrite empty a\n"
            ),
        )
        .unwrap();
        let mut write = Command::new(&programs.debugfs);
        write
            .args(["-w", "-f"])
            .arg(&pairs)
            .arg("job.ext4")
            .current_dir(temp.path())
            .stdin(Stdio::null());
        run(&mut write, "debugfs").await.unwrap();
        let mut found = case_collisions(&programs, temp.path()).await.unwrap();
        found.sort();
        assert_eq!(
            found,
            [
                ("Foo".to_owned(), "foo".to_owned()),
                ("Sub/deep/README".to_owned(), "Sub/deep/readme".to_owned()),
                ("with space/A".to_owned(), "with space/a".to_owned()),
            ]
        );
        let reason = collisions_refused(&found);
        assert!(reason.contains(r#""Foo" and "foo""#), "{reason}");
        assert!(!temp.path().join("tree-names.cmd").exists());
    }

    /// A tree without such names has none, and the listing of a tree
    /// with nothing in it reads.
    #[tokio::test]
    async fn a_tree_without_such_names_has_none() {
        let temp = tempfile::tempdir().unwrap();
        let stage = temp.path().join("stage");
        std::fs::create_dir_all(stage.join(TREE_DIR).join("a/b")).unwrap();
        std::fs::write(stage.join(TREE_DIR).join("a/B.txt"), b"").unwrap();
        let programs = Programs::from_path();
        mke2fs(
            &programs,
            temp.path(),
            Some(&stage),
            &temp.path().join("job.ext4"),
            64,
        )
        .await
        .unwrap();
        assert!(
            case_collisions(&programs, temp.path())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_listing_that_cannot_be_read_is_an_error() {
        let good = "debugfs 1.47.2 (1-Jan-2025)\ndebugfs: ls -p /tree\n/13/040775/0/0/.//\n/14/100644/0/0/x/0/\n\n";
        let read = listings(good, 1).unwrap();
        assert_eq!(
            read[0][1],
            Entry {
                inode: 14,
                directory: false,
                name: "x".into()
            }
        );
        assert!(listings(good, 2).is_err());
        let broken = "debugfs: ls -p /tree\n/14/100644/0/0/a\nname/0/\n";
        assert!(listings(broken, 1).is_err());
    }

    #[test]
    fn a_long_list_of_collisions_is_cut() {
        let many: Vec<(String, String)> = (0..12)
            .map(|i| (format!("A{i}"), format!("a{i}")))
            .collect();
        assert!(collisions_refused(&many).ends_with(", and 2 more"));
    }

    #[test]
    fn this_hosts_temporary_directory_is_probed_and_left_as_it_was() {
        let temp = tempfile::tempdir().unwrap();
        let sensitive = case_sensitive(temp.path()).unwrap();
        if cfg!(target_os = "linux") {
            assert!(sensitive);
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
