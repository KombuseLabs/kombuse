//! `probe`, the program of the backends' tests: what it does is the
//! documentation of `linux.rs`. Like the init it is built for the guest
//! (`microvm build init`); on another host it only builds and refuses to
//! run.

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "linux")]
fn main() {
    linux::main();
}

#[cfg(not(target_os = "linux"))]
#[allow(
    clippy::print_stderr,
    reason = "a program that cannot run says why on standard error"
)]
fn main() -> std::process::ExitCode {
    eprintln!("probe runs in a Linux guest; build it with `microvm build init`");
    std::process::ExitCode::FAILURE
}
