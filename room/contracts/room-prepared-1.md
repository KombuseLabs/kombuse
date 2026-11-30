# A prepared copy: room-prepared/1

A prepared copy is the directory `room::prepare::prepare` makes. A service keeps
it at `<registry>/workspaces/<id>`. It is started, stopped and captured for as
long as it exists, including by later versions of room than the one that
prepared it. So the copy's directory, its record and the rule for what it
needs from outside are a contract.

## The directory

| Path | What it is |
| --- | --- |
| `prepared.json` | The record (below), mode 0600. It is written at preparation and rewritten only by a relayer (below), whole, by a rename that keeps its modification time. |
| `prepared.next.json` | Present only while a relayer is under way: `{format: "room-relayer/1", request_id, prepared}`, the record that takes the place of `prepared.json`. |
| `relayer-<request id>/` | The layers and scripts of a relayer (`access.sqfs`, the caller's layers, `inputs/`). The one the record names stays; the others are removed. |
| `import.json` | The receipt of the project import (`room-import/2`, or `room-clone-import/1`; a copy prepared before keeps its `room-import/1`, which did not read `.gitignore`). |
| `project/` | The imported tree. It is read once by the first start, then never again; the workspace's head holds the project. |
| `inputs/` | The guest scripts and keys, pinned in the record by path and SHA-256. |
| `image/` | The image of the definition, as built at preparation. |
| `access.sqfs` and the caller's layers (`editor.sqfs`, for example) | The layers given anew to each session. |
| the caller's empty files (kai: `.env`, `kai.toml`) | Files the caller's commands expect. |
| `workspace/` | The persistent workspace of `microvm::workspace` (`microvm-workspace/1`). It holds `workspace.json`, `states/`, `sessions/` and `captures/`. It is created by the first start. |
| `session.json`, `session-env.sh` | Present only while a session is being handed to its owner (`room::prepare::session`). They are never part of the record. |

## The record

`prepared.json` holds the fields of `room::prepare::Prepared`, with unknown
fields refused:

| Field | Content |
| --- | --- |
| `format` | `room-environment-prepared/1` is written. `kai-environment-prepared/1` is still read. |
| `definition` | The resolved definition (`room-devcontainer-1.md`). |
| `project` | The original project root, used for reports. It is never mounted. |
| `origin` | Optional. The clone it came from (`room-clone-1.md`). |
| `creation` | The `microvm::workspace::Creation` (see below). |
| `config` | `runtime`, `machine`, `session_ms`, `ssh`, `keygen`, `ways_out`, and the caller's own fields beside them. |
| `guest_env` | The guest environment. |

The `creation` field holds:

- `profile.runtime`, the runtime the copy starts with;
- `profile.session`, the frozen session spec;
- `profile.base_layers`, which is 0: every layer is given anew to each session;
- `tree`, the digest of `project/`.

Since room 0.5.0 the session spec holds the copy's ports, but no egress. The
egress is granted at each start. Copies prepared before 0.5.0 keep the egress
that was frozen into them.

## What a copy needs from outside

A copy is started with the runtime it was prepared with. The owner builds
its backend from the runtime frozen in `workspace/workspace.json`, which is
the same as `config.runtime` of the record. It never uses the runtime
configuration as that stands at the start. So:

- a newer runtime (another kernel, worker, initramfs, libkrun or e2fsprogs)
  reaches only copies prepared after it;
- every file a copy names outside its directory has to stay where it is,
  unchanged, until the copy is deleted.

`room::prepare::pins(directory)` lists those files and directories. It
covers:

- the runtime, from the workspace and from the record;
- the session's image, layers and files that lie outside the copy;
- `ssh` and `keygen`;
- the caller's fields that are pins (`{path, sha256}` or `{source, sha256}` at
  the top level of a field).

Each entry is a `Pin {role, path, sha256}`:

- `role` is `runtime.libkrun.kernel`, `runtime.e2fsprogs.mke2fs`, `ssh`,
  `caller.ide_bundle`, and so on;
- `sha256` is absent for a path the runtime names without a pin (`fence`,
  Firecracker's cache).

A copy whose record cannot be read is an error, never an empty list.

`room::prepare::pins::copies(registry)` lists the copies that hold a record.
A copy that is still being prepared has none yet. It is prepared with the
runtime configuration of its moment, whose files the caller keeps anyway.
`room::prepare::pins::names(pins, root)` says whether any pin lies in
`root`.

An installation that keeps one directory per runtime (kai-desktop:
`runtime/<manifest digest>/`) may remove a runtime's directory only when:

- no copy of `copies(registry)` names it;
- every copy's `pins` could be read;
- the runtime configuration does not name it.

## New layers: relayer

`room::prepare::relayer(directory, request_id, caller, current)` gives a
copy that is not running new layers from its caller as it is now: the
access layer, the caller's layers and the bootstrap scripts are built again
into `relayer-<request id>/`. From the configuration `current` the record
takes its caller fields (the caller merges them) and the host's `ssh` and
`keygen`, which never enter the guest and change with the host's system.
Its runtime, machine, session time and ways out, the definition, the image,
the keys and other inputs, the ports, the guest environment and the
workspace's state stay as they are. The workspace allows it because the copy's state is kept
against the image alone (`base_layers` 0).

It commits in three steps:

1. the next record is written whole to `prepared.next.json`;
2. `microvm::workspace::relayer` gives the workspace the new layers and
   files under the same request id, when the copy has a workspace;
3. `prepared.next.json` takes the place of `prepared.json`; then the files
   of the copy no record names any more are removed.

So the workspace never has the new layers while the record names the old
caller fields for long: `room::prepare::relayer::recover(directory)`
finishes a relayer whose request id the workspace has a receipt for, and
rolls back any other (the staged record and its directory are removed, and
the copy keeps its earlier layers). A copy without a workspace commits at
step 3 alone. `relayer` recovers first, and does nothing for a request id
the workspace has already committed, so calling it again finishes it.

## Verification

`tests/golden/upgrade-0.5.0` holds a copy prepared by room 0.5.0, as it lay in
a service's registry after one start and stop. Its README says how it was made.

The tests in `src/prepare/upgrade.rs` hold today's room to it:

- the record loads and writes back unchanged;
- `pins` names the runtime directory it was prepared with and nothing of
  another;
- a start through room's owner, on a stand-in for libkrun that boots nothing,
  gets that start's grant and the proxy variables;
- every frozen input still matches its pin;
- the session gets the frozen layers and the head;
- a stop checks the session in;
- a capture gives back the project.

They also give the golden copy new layers, and the next start gets them;
they end a relayer as if killed before and after the workspace's commit,
and recovery rolls the first back and finishes the second; a copy never
started takes them into its record alone.

These files are never regenerated. A change that breaks the tests breaks every
copy prepared before it, and needs a new version of this contract with a
migration.

No test boots a VM. A copy prepared with a real payload, started after an
update, is checked on a machine (MAC8).
