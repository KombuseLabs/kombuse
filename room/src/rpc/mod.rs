//! Strict, bounded RPC framing between local processes of one user on Linux
//! and macOS: length-prefixed strict JSON frames over a private Unix socket
//! whose peer must have the same UID, private files and directories opened
//! without following links, and canonical JSON. The same UID is one trust
//! domain; no network listener or bearer credential is used.
//!
//! Directories are named by their real path: [`directory`] follows no link
//! on the way, and on macOS `/var`, `/tmp` and `/etc` are links (a
//! temporary directory is `/private/var/folders/…`, not `/var/folders/…`).
//!
//! The framing carries any protocol: a protocol names itself in each envelope's
//! `format`, which [`request_for`] and [`call_for`] check against the caller's.
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::os::{
    fd::AsRawFd,
    unix::{
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
};
use std::{
    fmt,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};
/// Maximum JSON bytes in one frame.
pub const MAX_FRAME: usize = 1_048_576;
/// Largest exact integer representable by all clients.
pub const MAX_INTEGER: u64 = 9_007_199_254_740_991;
/// An authenticated native request; method-specific parameters are validated by the supervisor.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Exact protocol version.
    pub format: String,
    /// Stable random 128-bit identifier, persisted before sending mutations.
    pub request_id: String,
    /// Advertised operation name.
    pub method: String,
    /// Strict method-specific object.
    pub params: Value,
}
/// A protocol/input error with no host-path or credential detail.
pub fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
/// Validate lowercase hexadecimal identities of a known length.
pub fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
/// Generate a random request or entity identity.
pub fn nonce() -> io::Result<String> {
    let mut b = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut b)?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}
struct Strict(Value);
impl<'de> Deserialize<'de> for Strict {
    fn deserialize<D: de::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Strict;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("canonical-compatible JSON with unique ASCII keys and exact integers")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Strict, E> {
                Ok(Strict(Value::Null))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_string<E: de::Error>(self, v: String) -> Result<Strict, E> {
                Ok(Strict(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Strict, E> {
                if v > MAX_INTEGER {
                    return Err(E::custom("integer exceeds exact range"));
                }
                Ok(Strict(v.into()))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Strict, E> {
                if v.unsigned_abs() > MAX_INTEGER {
                    return Err(E::custom("integer exceeds exact range"));
                }
                Ok(Strict(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut v = Vec::new();
                while let Some(x) = a.next_element::<Strict>()? {
                    v.push(x.0)
                }
                Ok(Strict(Value::Array(v)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Strict, A::Error> {
                let mut v = Map::new();
                while let Some(k) = a.next_key::<String>()? {
                    if !k.is_ascii() || v.contains_key(&k) {
                        return Err(de::Error::custom("duplicate or non-ASCII key"));
                    }
                    v.insert(k, a.next_value::<Strict>()?.0);
                }
                Ok(Strict(Value::Object(v)))
            }
        }
        d.deserialize_any(V)
    }
}
/// Decode JSON while rejecting duplicate keys, floats, invalid UTF-8 and inexact integers.
pub fn decode(bytes: &[u8]) -> io::Result<Value> {
    let mut d = serde_json::Deserializer::from_slice(bytes);
    let v = Strict::deserialize(&mut d).map_err(|_| invalid("invalid strict JSON"))?;
    d.end().map_err(|_| invalid("trailing JSON"))?;
    Ok(v.0)
}
/// Canonical JSON bytes (sorted keys, exact integers); validates numeric and
/// object-key restrictions first.
pub fn canonical(value: &Value) -> io::Result<Vec<u8>> {
    let b = serde_json::to_vec(value)?;
    serde_json::to_vec(&decode(&b)?).map_err(Into::into)
}
/// Parse and validate a request envelope of the protocol `format`.
/// Unsupported versions close the connection.
pub fn request_for(value: Value, format: &str) -> io::Result<Request> {
    let r: Request = serde_json::from_value(value)?;
    if r.format != format || !hex(&r.request_id, 32) || !r.params.is_object() || r.method.len() > 64
    {
        return Err(invalid("invalid request envelope"));
    }
    Ok(r)
}
/// Read exactly one bounded length-prefixed object, without unbounded allocation.
pub fn read_frame(r: &mut impl Read) -> io::Result<Value> {
    let mut n = [0; 4];
    r.read_exact(&mut n)?;
    let n = u32::from_be_bytes(n) as usize;
    if n == 0 || n > MAX_FRAME {
        return Err(invalid("invalid frame length"));
    }
    let mut b = vec![0; n];
    r.read_exact(&mut b)?;
    let v = decode(&b)?;
    if !v.is_object() {
        return Err(invalid("frame must be object"));
    }
    Ok(v)
}
/// Write one frame, refusing oversized responses before writing any bytes.
pub fn write_frame(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let b = canonical(v)?;
    if b.is_empty() || b.len() > MAX_FRAME {
        return Err(invalid("response exceeds frame bound"));
    }
    w.write_all(&(b.len() as u32).to_be_bytes())?;
    w.write_all(&b)
}
/// Open a directory through no-follow ancestor handles; lexical parent traversal is rejected.
pub fn directory(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(invalid("absolute directory required"));
    }
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open("/")?;
    for c in path.components() {
        match c {
            Component::RootDir => (),
            Component::Normal(s) => {
                use std::os::{fd::FromRawFd, unix::ffi::OsStrExt};
                let s =
                    std::ffi::CString::new(s.as_bytes()).map_err(|_| invalid("invalid path"))?;
                let fd = unsafe {
                    libc::openat(
                        f.as_raw_fd(),
                        s.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                f = unsafe { File::from_raw_fd(fd) };
            }
            _ => return Err(invalid("non-normal directory")),
        }
    }
    Ok(f)
}
/// Require a private, owned real directory.
pub fn private_directory(path: &Path) -> io::Result<File> {
    let f = directory(path)?;
    let m = f.metadata()?;
    if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o777 != 0o700 {
        return Err(invalid("directory must be owned and mode 0700"));
    }
    Ok(f)
}
/// Open an owned single-link 0600 regular file without blocking on a FIFO or following links.
pub fn private_file(path: &Path) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.nlink() != 1
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o777 != 0o600
    {
        return Err(invalid("file must be owned regular single-link mode 0600"));
    }
    Ok(f)
}
/// Read a bounded private JSON configuration or journal snapshot.
pub fn read_private(path: &Path, max: u64) -> io::Result<Value> {
    let f = private_file(path)?;
    if f.metadata()?.len() > max {
        return Err(invalid("private file exceeds bound"));
    }
    let mut b = Vec::new();
    f.take(max + 1).read_to_end(&mut b)?;
    if b.len() as u64 > max {
        return Err(invalid("private file exceeds bound"));
    }
    decode(&b)
}
/// Atomically replace a private state file and sync its containing directory.
pub fn persist(path: &Path, value: &Value) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| invalid("missing parent"))?;
    let dir = private_directory(parent)?;
    let tmp = parent.join(format!(".write-{}", nonce()?));
    let b = canonical(value)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    f.write_all(&b)?;
    f.sync_all()?;
    std::fs::rename(tmp, path)?;
    dir.sync_all()
}
/// Authenticate the connected peer using kernel credentials, before reading frames.
pub fn peer(stream: &UnixStream) -> io::Result<()> {
    same_user(peer_uid(stream)?)
}
/// Refuse a peer that is not this process' own user.
fn same_user(uid: libc::uid_t) -> io::Result<()> {
    if uid != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer UID mismatch",
        ));
    }
    Ok(())
}
/// The peer's UID as the kernel recorded it when the peer connected or
/// listened (`SO_PEERCRED`); nothing the peer sends is trusted for it.
#[cfg(target_os = "linux")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let mut c: libc::ucred = unsafe { std::mem::zeroed() };
    let mut n = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    if unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut c as *mut libc::ucred).cast(),
            &mut n,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(c.uid)
}
/// The peer's effective UID as the kernel recorded it when the peer
/// connected or listened (`getpeereid`, which reads `LOCAL_PEERCRED`): the
/// same moment and the same source as `SO_PEERCRED` on Linux.
#[cfg(target_os = "macos")]
fn peer_uid(stream: &UnixStream) -> io::Result<libc::uid_t> {
    let (mut uid, mut gid) = (libc::uid_t::MAX, libc::gid_t::MAX);
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}
/// Peer credentials are not inferred on a system they were not checked on.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn peer_uid(_stream: &UnixStream) -> io::Result<libc::uid_t> {
    Err(invalid("desktop transport requires Linux or macOS"))
}
/// Bytes a Unix socket path may have, without its terminating NUL:
/// `sun_path` holds 108 on Linux and 104 on macOS.
pub const MAX_SOCKET_PATH: usize = if cfg!(target_os = "macos") { 103 } else { 107 };
/// The service's socket in `root`, refused with its length when the path is
/// too long for a Unix socket here (a deep runtime directory on macOS hits
/// this first).
pub fn control_socket(root: &Path) -> io::Result<PathBuf> {
    let path = root.join("control.sock");
    let len = path.as_os_str().len();
    if len > MAX_SOCKET_PATH {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "socket path {} has {len} bytes; at most {MAX_SOCKET_PATH} fit a Unix socket on this system",
                path.display()
            ),
        ));
    }
    Ok(path)
}
/// Connect to the owned private socket and verify the actual server's UID.
pub fn connect(root: &Path) -> io::Result<UnixStream> {
    private_directory(root)?;
    let p = control_socket(root)?;
    let m = std::fs::symlink_metadata(&p)?;
    if !m.file_type().is_socket()
        || m.uid() != unsafe { libc::geteuid() }
        || m.mode() & 0o777 != 0o600
    {
        return Err(invalid("unsafe supervisor socket"));
    }
    let s = UnixStream::connect(p)?;
    peer(&s)?;
    s.set_read_timeout(Some(Duration::from_secs(15)))?;
    s.set_write_timeout(Some(Duration::from_secs(15)))?;
    Ok(s)
}
/// One correlated request of the protocol `format`; callers retain identical
/// mutation bytes after uncertain I/O.
pub fn call_for(root: &Path, r: &Request, format: &str) -> io::Result<Value> {
    let mut s = connect(root)?;
    write_frame(&mut s, &serde_json::to_value(r)?)?;
    let v = read_frame(&mut s)?;
    if v["format"] != format
        || v["request_id"] != r.request_id
        || v["method"] != r.method
        || !v["ok"].is_boolean()
    {
        return Err(invalid("uncorrelated supervisor response"));
    }
    Ok(v)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_of_the_same_user_is_authenticated() {
        let (a, _b) = UnixStream::pair().unwrap();
        peer(&a).unwrap();
    }

    #[test]
    fn a_socket_path_too_long_for_the_system_is_refused_with_its_length() {
        let short = control_socket(Path::new("/run/user/1000/room")).unwrap();
        assert!(short.ends_with("control.sock"));
        let deep = PathBuf::from("/").join("d".repeat(MAX_SOCKET_PATH));
        let err = control_socket(&deep).unwrap_err().to_string();
        assert!(err.contains("at most"), "{err}");
        let edge = PathBuf::from("/").join("e".repeat(MAX_SOCKET_PATH - "/control.sock".len() - 1));
        assert_eq!(
            control_socket(&edge).unwrap().as_os_str().len(),
            MAX_SOCKET_PATH
        );
    }

    #[test]
    fn strict_json_rejects_ambiguous_or_inexact_input() {
        for b in [
            br#"{"a":1,"a":2}"#.as_slice(),
            br#"{"a":{"b":1,"b":2}}"#,
            br#"{"a":1.0}"#,
            br#"{"a":9007199254740992}"#,
            br#"{"a":"\ud800"}"#,
        ] {
            assert!(decode(b).is_err())
        }
        assert_eq!(
            canonical(&decode("{\"z\":\"é/\",\"a\":1}".as_bytes()).unwrap()).unwrap(),
            "{\"a\":1,\"z\":\"é/\"}".as_bytes()
        );
    }
    #[test]
    fn request_envelope_names_its_protocol() {
        let v = serde_json::json!({"format":"sample-rpc/1","request_id":"0".repeat(32),"method":"m","params":{}});
        assert!(request_for(v.clone(), "sample-rpc/1").is_ok());
        assert!(request_for(v, "other-rpc/1").is_err());
    }
    #[test]
    fn a_peer_is_this_user_on_both_ends_and_another_user_is_refused() {
        let dir = room::test_dir();
        let path = dir.path().join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let client = UnixStream::connect(&path).unwrap();
        let (server, _) = listener.accept().unwrap();
        // Each end asks the kernel who the other is.
        peer(&client).unwrap();
        peer(&server).unwrap();
        assert_eq!(peer_uid(&client).unwrap(), unsafe { libc::geteuid() });
        // No test can connect as someone else; the comparison is what refuses.
        let other = unsafe { libc::geteuid() }.wrapping_add(1);
        assert_eq!(
            same_user(other).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
    #[test]
    fn a_call_reaches_a_private_socket_and_an_open_directory_or_socket_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = room::test_dir();
        let root = dir.path().join("runtime");
        std::fs::create_dir(&root).unwrap();
        let mode = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        mode(&root, 0o700);
        let socket = root.join("control.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        mode(&socket, 0o600);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            peer(&stream).unwrap();
            let r = request_for(read_frame(&mut stream).unwrap(), "sample-rpc/1").unwrap();
            let answer = serde_json::json!({"format":r.format,"request_id":r.request_id,"method":r.method,"ok":true});
            write_frame(&mut stream, &answer).unwrap();
        });
        let request = Request {
            format: "sample-rpc/1".into(),
            request_id: nonce().unwrap(),
            method: "m".into(),
            params: serde_json::json!({}),
        };
        let answer = call_for(&root, &request, "sample-rpc/1").unwrap();
        assert_eq!(answer["ok"], true);
        server.join().unwrap();
        // A socket others could reach, or a directory others could enter,
        // is not connected to.
        mode(&socket, 0o666);
        assert!(connect(&root).is_err());
        mode(&socket, 0o600);
        mode(&root, 0o755);
        assert!(connect(&root).is_err());
    }
    #[test]
    fn frame_rejects_boundaries_and_truncation() {
        for n in [0u32, MAX_FRAME as u32 + 1] {
            assert!(read_frame(&mut n.to_be_bytes().as_slice()).is_err())
        }
        assert!(read_frame(&mut [0, 0, 0, 2, b'{'].as_slice()).is_err());
        let mut b = Vec::new();
        write_frame(&mut b, &serde_json::json!({"ok":true})).unwrap();
        assert_eq!(read_frame(&mut b.as_slice()).unwrap()["ok"], true);
    }
}
