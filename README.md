# Kombuse

Public Rust crates and binaries from Kombuse Labs.

## Crates

| Crate | Path | Version | License | Description |
| --- | --- | --- | --- | --- |
| [`kombuse-describe`](https://crates.io/crates/kombuse-describe) | [`describe/`](./describe) | `0.1.0` | `MIT` | A command-line tool says what its command line is: `<tool> describe --json` prints its commands and arguments as JSON (describe/1), read from its clap definition |
| [`kombuse-diagrams`](https://crates.io/crates/kombuse-diagrams) | [`diagrams/`](./diagrams) | `0.1.0` | `Apache-2.0` | Generates structural Mermaid diagrams from Rust source and checks documentation against its code |
| `kombuse-fence` | [`fence/`](./fence) | `0.3.1` | `MIT` | A box for any agent: its work tree writable, the home directory hidden, network only through a proxy to the hosts a policy names, Landlock and a syscall filter on top, and a learn mode that proposes the policy |
| [`kombuse-grindstone`](https://crates.io/crates/kombuse-grindstone) | [`grindstone/`](./grindstone) | `0.7.0` | `MIT` | Turns Claude Code, Codex, Antigravity, and Kai session transcripts into a Parquet metrics dataset |
| [`kombuse-grindstone-cli`](https://crates.io/crates/kombuse-grindstone-cli) | [`grindstone/cli/`](./grindstone/cli) | `0.7.0` | `MIT` | The grindstone command: scans Claude Code, Codex, Antigravity, and Kai transcripts into a Parquet metrics dataset and checks it |
| [`kombuse-grndreport`](https://crates.io/crates/kombuse-grndreport) | [`grndreport/`](./grndreport) | `0.2.1` | `MIT` | Reads grindstone datasets with DuckDB: usage reports (text, Markdown for agents, self-contained HTML, JSON), per-session tables of catalogued metrics, schema checks against grindstone's contract, and value comparisons with other analytics |
| [`kombuse-microvm`](https://crates.io/crates/kombuse-microvm) | [`microvm/`](./microvm) | `0.8.1` | `MIT` | One command in a fresh microVM, on Firecracker or libkrun, chosen explicitly behind one interface: pinned artefacts, a tree in and out, the command's streams and status, and nothing kept between runs |
| [`kombuse-microvm-guest`](https://crates.io/crates/kombuse-microvm-guest) | [`microvm/guest/`](./microvm/guest) | `0.1.2` | `MIT` | The guest side of microvm: the job and status a run passes to its init (microvm-guest/1), and the init itself, PID 1 of every microVM |
| [`kombuse-microvm-krun-worker`](https://crates.io/crates/kombuse-microvm-krun-worker) | [`microvm/worker/`](./microvm/worker) | `0.2.1` | `MIT` | The process that runs one libkrun VM: it loads the pinned library, confines itself (Landlock and a syscall filter on Linux, a Seatbelt profile on macOS), and hands itself to libkrun, which never returns |
| [`kombuse-room`](https://crates.io/crates/kombuse-room) | [`room/`](./room) | `0.16.0` | `MIT` | Environments for persistent microVM workspaces: definitions from devcontainer.json text, their preparation into images and SSH access, the environment service and a catalog client |
| [`kombuse-tauron`](https://crates.io/crates/kombuse-tauron) | [`tauron/`](./tauron) | `0.4.0` | `MIT` | Frontend packages for Tauri shells: serve a separately released web frontend from disk, fall back to the embedded one, and install newer packages from a package feed |

## Building and testing

The root Cargo workspace covers `describe/`, `diagrams/`, `grindstone/`, `grindstone/cli/`, `grndreport/`. Standalone workspaces (`fence/`, `microvm/`, `room/`, `tauron/`) each carry their own `Cargo.lock` and are built with `--manifest-path`:

```sh
cargo test --workspace
cargo test -p kombuse-diagrams --all-features
cargo test -p kombuse-grindstone --no-default-features && cargo test -p kombuse-grindstone --all-features
cargo test -p kombuse-grndreport --no-default-features
cargo test --locked --manifest-path fence/Cargo.toml
cargo test --locked --manifest-path microvm/Cargo.toml --workspace --all-features
cargo test --locked --manifest-path room/Cargo.toml --all-features
python3 -m unittest room/tools/test_access.py
# Requires GTK/WebKit development headers on Linux
cargo test --locked --manifest-path tauron/Cargo.toml --all-features
```

## Mirror and contributing

This repository is a curated, history-free public snapshot mirror published from Kombuse Labs' internal development repository. Bug reports and questions are welcome via GitHub Issues; please read [`CONTRIBUTING.md`](./CONTRIBUTING.md) before opening a pull request.

To report a security vulnerability privately, see [`SECURITY.md`](./SECURITY.md).

## License

The repository root [`LICENSE`](./LICENSE) is MIT. Individual crates carry their own `LICENSE` file and `Cargo.toml` license field — in particular, `kombuse-diagrams` (`diagrams/`, `Apache-2.0`).
