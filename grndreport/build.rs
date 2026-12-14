//! Without the `bundled` feature, libduckdb-sys links a downloaded libduckdb
//! and copies it into target/<profile>/deps. Its rpath does not reach this
//! package's programs, so point them at that copy, or at one placed next to
//! them: the binaries in target/<profile>/, and the test programs, which
//! cargo puts in target/<profile>/deps/ up to 1.99 and in
//! target/<profile>/build/grndreport/<hash>/out/ from 1.100 on. Before
//! 1.100 `cargo test` also found the library through the search path it
//! sets for a run; from 1.100 it does not, and the tests failed to start.
fn main() {
    if std::env::var_os("CARGO_FEATURE_DUCKDB").is_none()
        || std::env::var_os("CARGO_FEATURE_BUNDLED").is_some()
    {
        return;
    }
    let origin = match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => "@loader_path",
        Ok("windows") => return,
        _ => "$ORIGIN",
    };
    for dir in ["", "/deps"] {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{origin}{dir}");
    }
    let has_integration_tests = std::env::var_os("CARGO_MANIFEST_DIR")
        .map(std::path::PathBuf::from)
        .is_some_and(|dir| dir.join("tests").is_dir());
    if has_integration_tests {
        for dir in ["", "/../../../../deps"] {
            println!("cargo:rustc-link-arg-tests=-Wl,-rpath,{origin}{dir}");
        }
    }
}
