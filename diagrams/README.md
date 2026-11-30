# diagrams

Generate Mermaid package, module and type diagrams from Rust source, and detect
stale documentation. The analyzer reads manifests and source text; it does not
run Cargo, build scripts, source programs, models or a renderer.

```sh
cargo run -p kombuse-diagrams -- generate --config diagrams.toml --write
cargo run -p kombuse-diagrams -- check --config diagrams.toml
cargo run -p kombuse-diagrams -- generate --config diagrams.toml --view overview --format json
cargo run -p kombuse-diagrams -- describe --json
```

`generate` without `--write` requires `--view` and prints Markdown (default),
Mermaid or JSON. `--write` always writes the configured Markdown pages, using
atomic replacement per file. `check` regenerates in memory and writes nothing.
Exit statuses: 0 success; 1 stale/missing output or unacknowledged coverage gaps;
2 invalid inputs, configuration, selectors or I/O failure. No output is written
when analysis fails or any selected view has an unacknowledged gap. A filesystem
failure during a multi-page write can leave earlier pages updated; rerun to finish.

## Configuration

`diagrams-config/1` has these fields:

| Field | Meaning |
| --- | --- |
| `root` | Source root relative to the configuration file, independent of working directory. The configuration must be inside it. |
| `manifests` | Explicit normalized paths below root; workspace inheritance reads root `Cargo.toml`. No workspace auto-discovery. |
| `targets` | `lib` (default), `bin:NAME`; each requested target must exist in at least one selected package. |
| `output_root` | Normalized relative directory below root. |
| `views` | Nonempty list with unique `id` and Markdown `output`. |
| `max_files`, `max_bytes` | Acquisition limits, default 4096 and 64 MiB. |
| `handwritten` | Optional Markdown paths for the legacy checker. |
| `acknowledge` | Exact `code`, `scope`, `message`, nonempty `reason` for an understood coverage gap. Still displayed. |

Each view specifies `kind` (`packages`, `modules`, `types`), `select` (exact
identities or a single trailing `*`) and `output` (`.md`). Unknown selectors fail.
`visibility` is `public` (default) or `all`, controlling types and their members;
it does not calculate effective visibility through re-exports/private modules.
`external` is `omit` (default) or `boundary`. `max_nodes` defaults to 40 and is a
hard limit: split a large view. `methods` defaults to false; `direction` is `LR` (default) or `TB`. Package views accept
`dependencies = ["normal", "dev", "build"]`, defaulting to normal only; boundary
packages are direct local dependencies. Registry dependencies remain in JSON.

Identities include package, target, module and item, e.g.
`my_app::lib::drafting::Draft`, `my_app::bin:my-app`. Duplicate package names or
conditional definitions with the same identity fail. Mermaid IDs hash the whole
identity; labels retain it. Paths in source evidence are root-relative.

## Evidence and limits

Type arrows are field/variant references and explicit local trait realizations;
they do not assert ownership or runtime behavior. Methods retain complete token
signatures. Module arrows are resolved imports and qualified syntax references,
combined per pair in Mermaid with each source occurrence retained in JSON. They
are not a call graph: method dispatch, unqualified calls and runtime ordering are
not inferred. Package arrows are manifest declarations, not Cargo's active build
graph. Generic containers and reference types are traversed for contained types.

Syntax mode skips `#[test]` and exact `#[cfg(test)]` items, derived impls and macro
expansion. Other cfg predicates on declarations, fields, variants and methods are retained, not evaluated; duplicate conditional
identities fail. Unsupported item macros, custom attributes, `#[path]`, associated
items and ambiguous/unresolved local types yield diagnostics. Qualified types
from declared dependencies, `std`, `core` and `alloc` may appear as boundaries.
This is not compiler name resolution, trait solving or a proof that code builds.
Custom target entry files are supported; file modules outside their acquired
`src/` tree fail as missing inputs. In-memory callers can supply those files.

JSON contains `view` (`schema = "diagrams-result/1"`) and `source`: qualified
nodes/edges, declarations/signatures, source locations, diagnostics, per-file byte hashes, source and
configuration digests, generator version, and Mermaid/Markdown. Digests and line
numbers do not enter generated Markdown, so comments and body-only changes do
not churn type diagrams. A new qualified body reference can change a module view.
Unknown configuration keys fail. Reads and writes are confined to the declared
root; source symlinks in acquired trees are refused. Input bytes are rechecked
after acquisition to detect changes; the source set is immutable during analysis.

## Repository script integration

An installed CLI can preserve handwritten documentation checks and generate a
manifest graph without adding a Rust dependency to the consumer:

```sh
diagrams repository --config diagrams.toml
diagrams repository --config diagrams.toml --write
```

The separate `diagrams-repository/1` configuration describes an existing
Markdown page and consumer-owned architecture rules:

```toml
schema = "diagrams-repository/1"
root = "."
crates = "crates"
exclude = ["target", "board"]
leaves = [{ name = "types", reason = "Domain data has no local dependencies" }]
forbidden = [{ name = "diagrams", reason = "Tooling stays outside the runtime" }]

[graph]
page = "docs/crates.md"
generator = "tools/diagrams"
```

Paths are relative to `root`, itself relative to the config; the caller's working
directory does not affect them. `generator` must name an existing consumer
script. The page must contain exactly one Mermaid block starting with
`%% generated by tools/diagrams; do not edit`. The command discovers
`crates/*/Cargo.toml` and Markdown recursively, excluding dot directories and the
configured directories. It checks all discovered handwritten blocks, source
stamps and variant coverage using the legacy checker. Package names map to
their actual crate directories. Checked-against headers name source directories.

The graph retains the legacy format: local top-level normal dependency edges,
not dev, build or target-specific edges. Leaf rules apply to these edges.
Forbidden-package rules additionally inspect normal/build dependencies under
target tables and resolve renamed and workspace-inherited dependencies.
`--write` atomically replaces only the graph block, preserving surrounding
prose, after every other check passes. Without it, a stale graph fails without
writing. Findings return 1; invalid config/I/O returns 2. This compatibility
command is for trusted repositories; the legacy checker is not a sandbox.
Use `generate` with `diagrams-config/1` for new module/type/package views.

## Library and compatibility

Consumers use `default-features = false`. `generate::{Config, Files, analyze,
render}` is the pure interface; `generate::Project` is the filesystem adapter.
No CLI or renderer is needed. The crate preserves the earlier Markdown/Mermaid
checker, source-stamp algorithm and planned-class stub generator under Apache-2.0.
The legacy checker compares method name/receiver/visibility, not full signatures;
generated views use full regeneration instead. `Checker::with_layout` supplies
crate paths and excluded directories. Legacy graph functions take explicit
manifest paths, generator identity and consumer policies.

The optional reverse command stays deliberately small:

```sh
cargo run -p kombuse-diagrams --features stubs --bin diagram-stubs -- planned.md
```

A consumer binary can forward to `diagrams::stubs_cli::main()` with `cli` and
`stubs` enabled, sharing argument handling, block selection and formatting.
It prints stubs, never writes source. It accepts the documented planned-class
subset, not every generated architecture diagram. Stub enhancements and runtime
sequences are separate future work.

## Install and verify

Requires Rust 1.98 or newer. From a checkout:

```sh
cargo install --path diagrams --bin diagrams
cargo install --path diagrams --features stubs --bin diagram-stubs
cargo test -p kombuse-diagrams --all-features
cargo test -p kombuse-diagrams --no-default-features
cargo clippy -p kombuse-diagrams --all-targets --all-features -- -D warnings
python3 diagrams/tools/lint.py --merman /path/to/merman-cli docs/architecture/*.md
```

`merman-cli` 0.9.3 is the tested optional renderer/linter. The library does not
download it. The package is `kombuse-diagrams` on crates.io
(`cargo install kombuse-diagrams --locked`); the library keeps its name,
`diagrams`, and `describe` (`kombuse-describe`) is needed only with the CLI.
