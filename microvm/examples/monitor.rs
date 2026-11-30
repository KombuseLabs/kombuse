//! Prints how loaded this computer and its running machines are, measured
//! twice a second apart, as JSON (`microvm::monitor::Load`): a check of
//! the monitor on a host, Linux or macOS.
//!
//! `cargo run --example monitor`

#![allow(
    clippy::print_stdout,
    reason = "an example's output is its standard output"
)]

fn main() {
    let proc = microvm::monitor::Proc::system();
    let machines = microvm::machines::directory();
    match microvm::monitor::measure(
        &proc,
        machines.as_deref(),
        std::time::Duration::from_secs(1),
    ) {
        Ok(load) => println!(
            "{}",
            serde_json::to_string_pretty(&load).unwrap_or_else(|e| e.to_string())
        ),
        Err(error) => {
            println!("cannot measure this host: {error}");
            std::process::exit(1);
        }
    }
}
