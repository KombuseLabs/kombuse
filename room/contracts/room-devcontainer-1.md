# File-defined environments: room-devcontainer/1

The library module `room::definition` discovers and resolves environment definitions
written as a subset of `devcontainer.json`. Both operations are read-only: no
network request, image preparation, hook execution or VM start. Callers pass
explicit roots; the library depends on no VM, desktop or command-line crate.
A command line comes with the `room` binary in a later step.

## Names: written and still read

This profile was first implemented in kai. room writes its own names and keeps
reading kai's, so existing definitions, catalog texts and prepared copies stay
valid:

| Written | Also read | Where |
| --- | --- | --- |
| `room-devcontainer/1` | `kai-devcontainer/1` | `support_profile` of a resolved record, catalog entries |
| `customizations.room` (`version`, `extends`) | `customizations.kai` | the composition namespace; a file with both is refused (`unsupported_field`) |
| `room-environment-list/1`, `-resolved/1`, `-export/1`, `-save/1`, `-prepared/1` | the same with `kai-environment-` | record formats |
| `room-environment-catalog/1`, `-catalog-package/1`, `-catalog-entry/1` | the same with `kai-environment-` | formats a catalog server answers with (read only) |

Kept unchanged:

| Value | Where |
| --- | --- |
| `kai-environment-sources/1` + NUL | the source revision's domain separator, **frozen permanently**: changing it changes every revision |
| `$XDG_CONFIG_HOME/kai/environments`, `~/.config/kai/environments` | the global root (one root; a second would change discovery) |
| `KAI_` | a refused variable-name prefix |

## Locations and references

- Project: `.devcontainer/devcontainer.json`, `.devcontainer.json`, and
  `.devcontainer/<id>/devcontainer.json` one directory deep. Discovery never
  searches parent projects.
- Global: `$XDG_CONFIG_HOME/kai/environments/<id>/devcontainer.json`, or
  `~/.config/kai/environments/<id>/devcontainer.json`. An unset/relative XDG
  directory falls back to an absolute HOME; without either, global scope is absent.
- Built-in: library callers may supply an installed resource directory with
  the same `<id>/devcontainer.json` layout. room ships one definition,
  `builtin:default` (Debian bookworm with git and build tools,
  `buildpack-deps:bookworm` at a pinned digest), compiled in;
  `room::definition::builtin::install` writes it into a directory the caller
  names. room does not guess an installation path.

References are `project:<entry-path>`, `global:<id>` and `builtin:<id>`.
IDs match `^[a-z0-9]+(?:-[a-z0-9]+)*$` and have at most 64 bytes. Display names
are never identities; same-name entries remain separate. List order is project,
global, built-in, with lexical reference order within each scope. Selection and
suggested defaults belong to the UI, not the resolver.

A caller that goes from a project to a workspace without a person to choose
(a clone, `room-clone/1`) takes `room::definition::choose` over the list: the
first valid of `project:.devcontainer/devcontainer.json` and
`project:.devcontainer.json`; else the one valid `project:.devcontainer/<id>/…`
(several are refused with the code `ambiguous`, and the caller names one);
else the fallback it passes (`builtin:default`), which must be listed and
valid (`missing_reference` otherwise). The choice records why
(`project`, `no_definition`, `unsupported`) and the diagnostics of every
project definition it skipped as invalid or unsupported.

## Input and support profile

Files contain UTF-8 JSONC: JSON plus line/block comments and trailing commas.
Duplicate object keys (including nested objects), invalid types and unknown
execution fields are errors. Syntax diagnostics name the file and one-based
line/byte column. Definition fragments use `.json` or `.jsonc`.

Supported fields:

| Field | Behavior |
| --- | --- |
| `name` | Display string; an empty/missing effective name falls back to the reference. |
| `image` | Required after composition; OCI/Docker registry name with optional tag and mandatory `@sha256:<64 lowercase hex>`. No URLs, host paths or credentials. |
| `workspaceFolder`, `remoteUser` | Absent or `/workspace` and `"1000"` respectively. |
| `containerEnv` | Map of literal strings. Names use shell identifier syntax; no NUL or host interpolation. |
| `forwardPorts` | Integers 1–65535, at most 16 in each source and composed result. |
| `postCreateCommand`, `postStartCommand` | Shell string or nonempty argv string array; argv[0] must not be empty. Stored, never executed by the resolver. |
| `customizations.kai` | Required `version: 1` when present, optional `extends: string[]`, no other keys. |
| Other `customizations` namespaces | Object values retained as unapplied data, never executed. |
| `$schema` | Optional string metadata, never fetched. |

Fixed optional values are `userEnvProbe: "none"`, `updateRemoteUserUID: false`,
`shutdownAction: "none"`, `overrideCommand: true`, `waitFor: "postCreateCommand"`.
These and workspace/user defaults are this supported profile. Other values
are unsupported; their omission never resets an inherited value.

Runtime-owned environment variables are refused: prefixes `KAI_`, `MICROVM_`,
and `HOME`, `USER`, `LOGNAME`, `UID`, `GID`, `SHELL`, `PWD`, `OLDPWD`,
`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, `XDG_RUNTIME_DIR`,
`LD_PRELOAD`, `LD_LIBRARY_PATH`. Ordinary variables such as PATH are literal
configuration. `${...}` substitutions are unsupported in applied configuration;
explicit hook shell strings may contain guest-shell expansion. Opaque editor
customizations and `$schema` are retained without interpolation.

Dockerfile/build, Compose, Features, arbitrary mounts/users, host hooks,
parallel hook objects, privileges and other unlisted fields are unsupported.
Image availability, executable compatibility and `devcontainer.metadata` labels
cannot be checked by a text resolver. The future preparation adapter must verify
them before asserting runtime readiness; inspect success is not such evidence.

## Text extension

A project definition can extend a global definition and a local fragment:

```json
{
  "name": "Project Rust",
  "customizations": {
    "kai": {
      "version": 1,
      "extends": ["global:rust", "./layers/project.json"]
    }
  },
  "containerEnv": { "RUST_BACKTRACE": "full" },
  "postCreateCommand": ["cargo", "--version"]
}
```

`customizations.kai.extends` is this profile's extension, not a standard top-level
Dev Container `extends` field. Other tools do not resolve it automatically.

Relative references begin `./` or `../` and resolve from the canonical source
file's directory. Symlinks are resolved before containment checks. Project
sources stay within the selected project; global/built-in sources stay within
that definition's folder. Global and built-in aliases are allowed, but no
project aliases, URLs, absolute paths, tilde or interpolation. A symlinked
global/built-in definition directory must remain within its configured scope
root. Sources must be regular files.

Parents apply depth-first, left-to-right, then the child. A shared canonical
file applies once at its first occurrence; a repeat on the active path is a
cycle. All sources are validated before applying their fields. Limits per
resolution: 16 reference edges on any path, 32 unique files, 64 KiB per file,
1 MiB total UTF-8 bytes.

- Scalars: last explicitly specified value wins.
- Variables: merge per key, child wins; `{}` adds nothing, null is invalid.
- Ports: stable union; `[]` adds nothing. No deletion/replacement directive.
- Hooks: append in source order, separately for create and start. An argv
  array remains a single command.
- Other customization namespaces: replace the whole namespace object.
- The `extends` directive is absent from the execution plan.

Editing/copying the base is how to remove inherited fields in this version.
Text composition does not create filesystem layers or an environment cache.

## Output and error contracts

List JSON uses `room-environment-list/1`: `entries` and `diagnostics`.
Each entry has `reference`, `scope`, `name`, `status`, and either
`source_revision` or `error`. **Status is definition validity only:** `valid`,
`invalid`, `unsupported`. There is no `ready_to_start` claim. Missing optional
roots are empty; other root failures appear in `diagnostics`. Invalid entries
do not suppress siblings. Exit is 0 for a successfully enumerated catalog,
including invalid rows; 1 for a root/discovery error.

Inspect JSON uses `room-environment-resolved/1`: `support_profile`, `reference`,
`source_revision`, `sources` and `plan`. Sources contain `identity` and exact
`text` in merge order. These are captured bytes, not deferred path reads.
`plan` uses camelCase field names, including `containerEnv`, `forwardPorts`,
`postCreateCommands`, `postStartCommands`, `unappliedCustomizations` and the
fixed profile settings. Commands are `{kind: "shell", value: "..."}` or
`{kind: "argv", value: ["program", "arg"]}`. No source values are redacted from
an explicit inspect: keep secrets out of definition files.

The revision is SHA-256 of `kai-environment-sources/1` followed by a NUL byte,
then each ordered source's identity and text as UTF-8. Each of these two byte
strings is preceded by its length as an unsigned 64-bit big-endian integer.
Comments and whitespace therefore change the revision.

On inspect failure a caller gets one diagnostic. Diagnostics contain `code`,
`source`, `message`, `chain`, and optional `line`, `column`. Codes include
`syntax`, `invalid_type`, `invalid_image`, `invalid_env_name`, `invalid_ports`,
`reserved_env`, `invalid_reference`, `invalid_file`, `invalid_utf8`,
`missing_reference`, `missing_image`, `outside_root`, `cycle`, `limit`, `io`,
`unsupported_field`, `unsupported_value`, and `ambiguous` from a choice. Messages and chains are diagnostic,
not identity keys.

Each operation rereads its sources and returns a new snapshot. It does not
promise a filesystem-wide atomic transaction against simultaneous edits.
Consumers must compare the expected revision and dispatch from the captured
snapshot. Export writes a relative-only closure (`room-environment-export/1`)
into a new directory, put in place whole.

## Verification

`cargo test --locked --all-features --manifest-path room/Cargo.toml` checks composition,
JSONC, errors, containment, source revisions and limits on synthetic files.
`definition/tests/compat.rs` holds the source revision, the resolved, list and
export records byte for byte against `tests/golden/definition/`; regenerate those only on
purpose, with `ROOM_BLESS=1`. No check needs a VM, network or model.
