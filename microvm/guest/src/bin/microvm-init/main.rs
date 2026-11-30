//! `microvm-init`, PID 1 of every microVM: what it does is the
//! documentation of `linux.rs`. It is a Linux program, built for the guest
//! (`microvm build init`); on another host it only builds, so that the
//! workspace does, and refuses to run.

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
    eprintln!("microvm-init is the init of a Linux guest; build it with `microvm build init`");
    std::process::ExitCode::FAILURE
}
