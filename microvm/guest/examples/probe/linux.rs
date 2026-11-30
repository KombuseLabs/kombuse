//! A program for the backends' tests, which put it into a test image or a
//! root of files as `/probe`. `microvm build init` (or `cargo build
//! --example probe`) builds it with the init, statically, so that a test
//! guest needs nothing else. It does every
//! action of the conformance suite.
//!
//! - `probe exit <n>` writes `out` to standard output and `err` to standard
//!   error, and exits with `n`;
//! - `probe echo <word>...` writes the words and a newline to standard
//!   output and exits with 0;
//! - `probe sleep` writes `before the hang` and sleeps until it is killed;
//!   `probe sleep <ms>` sleeps that long and exits with 0;
//! - `probe do <step> [; <step>]…` does each step and exits with 0, where a
//!   step is `write <path> <text>`, `remove <path>` (a file or a whole
//!   directory), `cat <path>` (its text, or `missing <path>`), `ls <dir>`
//!   (the names in it, sorted, one line), `reset-dir <dir>` (emptied, then
//!   holding `new`), `id` (the user and group ids, as `uid:gid`), `owner
//!   <path>` (the owner of the path itself, a link not followed, and its
//!   mode, as `uid:gid <octal>`), `can-write <file>` (whether the file
//!   opens for writing, as `yes <file>` or `no <file>`; nothing is
//!   written), `can-create <dir>` (whether a new name can be made in the
//!   directory, which also decides whether one can be removed or replaced
//!   there; what is made is removed) or
//!   `connect <port> <text>` (sends the text, `\r\n` taken as a line end, to
//!   `127.0.0.1:<port>` and prints the first line of the answer, or
//!   `cannot connect`);
//! - the step `workspace-server <port>` serves the workspace tests: per
//!   connection the banner `WORKSPACE/1`, then one request line, `write
//!   <path> <text>`, `read <path>`, `remove <path>` or `fill <path>` (1 MiB
//!   blocks until the file system refuses, answered `enospc <bytes>`); a
//!   failed step answers `error <kind>` and the server keeps serving.

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "writing to both streams is what the probe is for"
)]

use std::io::Write as _;

pub fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["exit", code] => {
            println!("out");
            eprintln!("err");
            std::process::exit(code.parse().unwrap_or(2));
        }
        ["echo", words @ ..] => println!("{}", words.join(" ")),
        ["sleep", ms] => {
            std::thread::sleep(std::time::Duration::from_millis(ms.parse().unwrap_or(0)));
        }
        ["sleep"] => {
            println!("before the hang");
            let _ = std::io::stdout().flush();
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        ["do", steps @ ..] => {
            for step in steps.split(|word| *word == ";") {
                if let Err(err) = run(step) {
                    eprintln!("probe: {step:?}: {err}");
                    std::process::exit(1);
                }
            }
        }
        _ => {
            eprintln!(
                "usage: probe exit <n> | probe echo <word>... | probe sleep [<ms>] | probe do <step> [; <step>]..."
            );
            std::process::exit(2);
        }
    }
}

fn run(step: &[&str]) -> std::io::Result<()> {
    match step {
        ["hardlink", source, target] => std::fs::hard_link(source, target),
        ["symlink", source, target] => std::os::unix::fs::symlink(source, target),
        ["chmod", path, mode] => {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(
                path,
                std::fs::Permissions::from_mode(u32::from_str_radix(mode, 8).unwrap()),
            )
        }
        ["xattr-hex", path, key, hex] => {
            let value = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect::<Vec<_>>();
            let path = std::ffi::CString::new(*path).unwrap();
            let key = std::ffi::CString::new(*key).unwrap();
            if unsafe {
                libc::lsetxattr(
                    path.as_ptr(),
                    key.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            } == 0
            {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
        ["xattr", path, key, value] => {
            let path = std::ffi::CString::new(*path).unwrap();
            let key = std::ffi::CString::new(*key).unwrap();
            if unsafe {
                libc::lsetxattr(
                    path.as_ptr(),
                    key.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            } == 0
            {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        }
        ["manifest", path] => manifest(std::path::Path::new(path)),
        ["flood", port] => {
            let mut stream =
                std::net::TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap()))?;
            let bytes = [0x5a; 16384];
            loop {
                stream.write_all(&bytes)?;
            }
        }
        ["pty"] => {
            use std::os::fd::{AsRawFd as _, FromRawFd as _};
            let fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let master = unsafe { std::fs::File::from_raw_fd(fd) };
            if unsafe { libc::grantpt(fd) } != 0 || unsafe { libc::unlockpt(fd) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Bytes, cast for the call: a C `char` is signed on x86_64 and
            // unsigned on aarch64.
            let mut name = [0u8; 256];
            if unsafe { libc::ptsname_r(fd, name.as_mut_ptr().cast(), name.len()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let path = std::ffi::CStr::from_bytes_until_nul(&name)
                .map_err(std::io::Error::other)?
                .to_str()
                .map_err(std::io::Error::other)?;
            let slave = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)?;
            println!(
                "pty master={} slave={}",
                unsafe { libc::isatty(master.as_raw_fd()) },
                unsafe { libc::isatty(slave.as_raw_fd()) }
            );
            Ok(())
        }
        ["workspace-server", port] => {
            use std::io::{BufRead as _, Write as _};
            let listener =
                std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap()))?;
            for stream in listener.incoming() {
                let mut stream = stream?;
                stream.write_all(b"WORKSPACE/1\n")?;
                let mut line = String::new();
                if std::io::BufReader::new(stream.try_clone()?).read_line(&mut line)? == 0 {
                    continue;
                }
                let parts: Vec<_> = line.trim_end().splitn(3, ' ').collect();
                // A failed step answers `error <kind>` and keeps serving, so
                // that a full disk is something a session recovers from.
                match parts.as_slice() {
                    ["write", path, value] => match std::fs::write(path, value) {
                        Ok(()) => stream.write_all(b"ok\n")?,
                        Err(e) => writeln!(stream, "error {:?}", e.kind())?,
                    },
                    ["read", path] => match std::fs::read(path) {
                        Ok(bytes) => {
                            stream.write_all(&bytes)?;
                            stream.write_all(b"\n")?;
                        }
                        Err(e) => writeln!(stream, "error {:?}", e.kind())?,
                    },
                    ["remove", path] => match std::fs::remove_file(path) {
                        Ok(()) => stream.write_all(b"ok\n")?,
                        Err(e) => writeln!(stream, "error {:?}", e.kind())?,
                    },
                    ["fill", path] => {
                        // Write 1 MiB blocks until the file system refuses.
                        let block = vec![0x5a_u8; 1 << 20];
                        let mut file = std::fs::File::create(path)?;
                        let mut written = 0u64;
                        let refused = loop {
                            match file.write(&block) {
                                Ok(0) => break None,
                                Ok(n) => written += n as u64,
                                Err(e) => break Some(e),
                            }
                        };
                        match refused.or_else(|| file.sync_all().err()) {
                            Some(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
                                writeln!(stream, "enospc {written}")?;
                            }
                            other => writeln!(stream, "not-full {other:?}")?,
                        }
                    }
                    _ => stream.write_all(b"invalid\n")?,
                }
            }
            Ok(())
        }
        ["serve", port] => {
            let listener =
                std::net::TcpListener::bind(("127.0.0.1", port.parse::<u16>().unwrap()))?;
            for stream in listener.incoming() {
                let mut stream = stream?;
                std::thread::spawn(move || {
                    use std::io::Read as _;
                    let mut buffer = [0u8; 4096];
                    while let Ok(n) = stream.read(&mut buffer) {
                        if n == 0 || stream.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
            Ok(())
        }
        ["write-home", text] => std::fs::write(
            std::path::Path::new(&std::env::var("HOME").unwrap()).join("saved"),
            text,
        ),
        ["cat-home"] => {
            println!(
                "{}",
                std::fs::read_to_string(
                    std::path::Path::new(&std::env::var("HOME").unwrap()).join("saved")
                )?
            );
            Ok(())
        }
        ["sleep", ms] => {
            std::thread::sleep(std::time::Duration::from_millis(ms.parse().unwrap()));
            Ok(())
        }
        ["write", path, text] => {
            if let Some(parent) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, text)
        }
        ["remove", path] => {
            if std::fs::symlink_metadata(path)?.is_dir() {
                std::fs::remove_dir_all(path)
            } else {
                std::fs::remove_file(path)
            }
        }
        ["cat", path] => {
            match std::fs::read_to_string(path) {
                Ok(text) => println!("{text}"),
                Err(_) => println!("missing {path}"),
            }
            Ok(())
        }
        ["ls", dir] => {
            let mut names: Vec<String> = std::fs::read_dir(dir)?
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect::<Result<_, _>>()?;
            names.sort();
            println!("{}", names.join(" "));
            Ok(())
        }
        ["reset-dir", dir] => {
            std::fs::remove_dir_all(dir)?;
            std::fs::create_dir(dir)?;
            std::fs::write(format!("{dir}/new"), "new")
        }
        ["id"] => {
            let status = std::fs::read_to_string("/proc/self/status")?;
            let field = |name: &str| {
                status
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or("?")
                    .to_owned()
            };
            println!("{}:{}", field("Uid:"), field("Gid:"));
            Ok(())
        }
        ["owner", path] => {
            use std::os::unix::fs::MetadataExt as _;
            let meta = std::fs::symlink_metadata(path)?;
            println!("{}:{} {:o}", meta.uid(), meta.gid(), meta.mode() & 0o7777);
            Ok(())
        }
        ["can-write", path] => {
            let opened = std::fs::OpenOptions::new().write(true).open(path);
            println!("{} {path}", if opened.is_ok() { "yes" } else { "no" });
            Ok(())
        }
        ["can-create", dir] => {
            let probe = format!("{dir}/.probe-can-create");
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&probe);
            if made.is_ok() {
                std::fs::remove_file(&probe)?;
            }
            println!("{} {dir}", if made.is_ok() { "yes" } else { "no" });
            Ok(())
        }
        ["connect", port, text] => {
            use std::io::{BufRead as _, Write as _};
            let Ok(mut stream) =
                std::net::TcpStream::connect(("127.0.0.1", port.parse().unwrap_or(0)))
            else {
                println!("cannot connect");
                return Ok(());
            };
            stream.write_all(text.replace("\\r\\n", "\r\n").as_bytes())?;
            let mut line = String::new();
            std::io::BufReader::new(stream).read_line(&mut line)?;
            println!("{}", line.trim_end());
            Ok(())
        }
        _ => Err(std::io::Error::other("unknown step")),
    }
}

fn manifest(root: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;
    let mut todo = vec![root.to_path_buf()];
    let mut entries = Vec::new();
    let mut links = std::collections::BTreeMap::new();
    while let Some(path) = todo.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        let name = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut entry = serde_json::json!({"path":name, "mode":meta.mode(), "uid":meta.uid(), "gid":meta.gid(), "mtime":[meta.mtime(),meta.mtime_nsec()]});
        if meta.is_dir() {
            let mut children = std::fs::read_dir(&path)?
                .map(|e| e.map(|e| e.path()))
                .collect::<std::io::Result<Vec<_>>>()?;
            children.sort();
            todo.extend(children.into_iter().rev());
        } else if meta.is_file() {
            entry["bytes"] = serde_json::json!(std::fs::read(&path)?);
            entry["link_group"] = serde_json::json!(
                links
                    .entry((meta.dev(), meta.ino()))
                    .or_insert_with(|| name.clone())
            );
        } else if meta.file_type().is_symlink() {
            entry["target"] = serde_json::json!(std::fs::read_link(&path)?.to_string_lossy());
        }
        let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut names = vec![0u8; 65536];
        let n = unsafe { libc::llistxattr(cpath.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut attrs = std::collections::BTreeMap::new();
        for key in names[..n as usize]
            .split(|c| *c == 0)
            .filter(|k| !k.is_empty() && !k.starts_with(b"trusted.overlay."))
        {
            let ckey = std::ffi::CString::new(key).unwrap();
            let mut value = vec![0u8; 65536];
            let n = unsafe {
                libc::lgetxattr(
                    cpath.as_ptr(),
                    ckey.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                )
            };
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            value.truncate(n as usize);
            attrs.insert(String::from_utf8_lossy(key).into_owned(), value);
        }
        entry["xattrs"] = serde_json::json!(attrs);
        entries.push(entry);
    }
    println!("{}", serde_json::to_string(&entries)?);
    Ok(())
}
