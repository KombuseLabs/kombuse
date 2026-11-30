//! The import receipt and its tree digest, frozen since the crate came here from
//! kai (M0 of that move). Prepared copies keep this receipt; a
//! different digest for the same files is a behaviour change.
use std::fs;
use std::os::unix::fs::PermissionsExt;

#[test]
fn receipt_policy_exclusions_and_digest_are_frozen() {
    // By its real path: the import follows no link on the way to a project,
    // and macOS' temporary directory lies behind one (`/var`).
    let t = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
    let t = t.path();
    let p = t.join("project");
    let files: &[(&str, &[u8], u32)] = &[
        ("README.md", b"# sample\n", 0o644),
        ("src/main.rs", b"fn main() {}\n", 0o600),
        ("bin/run.sh", b"#!/bin/sh\necho run\n", 0o755),
        ("empty", b"", 0o644),
        (".env", b"SECRET=1\n", 0o600),
        (".env.local", b"SECRET=2\n", 0o600),
        ("keys/server.pem", b"pem\n", 0o600),
        ("node_modules/x/index.js", b"x\n", 0o644),
        ("app/target/out", b"build\n", 0o644),
        ("app/lib.rs", b"pub fn f() {}\n", 0o644),
    ];
    for (path, bytes, mode) in files {
        let f = p.join(path);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(&f, bytes).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(*mode)).unwrap();
    }
    let source = room::import::Source::register(&p, "project").unwrap();
    let report = room::import::copy(&source, &t.join("copy")).unwrap();
    assert_eq!(
        serde_json::to_value(&report).unwrap(),
        serde_json::json!({
            "policy": "room-import/2",
            "excluded": [".env", ".env.local", "app/target", "keys/server.pem", "node_modules"],
            "files": 5,
            "bytes": 55,
            "tree_sha256": "b66f6a876458f403fe67718f01f6b22b428dae10ce2478d3067212951be9a07e"
        })
    );
    let exec = |path: &str| {
        fs::metadata(t.join("copy").join(path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    assert_eq!(exec("bin/run.sh"), 0o755);
    assert_eq!(exec("src/main.rs"), 0o644);
    assert!(!t.join("copy/.env").exists());
}
