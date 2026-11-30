# microvm-machine/1

The notice of one machine that runs now: posted by the run once its VMM
has started, taken down when the VMM has ended. A program that did not
start the VM reads the notices to list the machines, measure them and say
whose they are. The Rust type is `microvm::machines::Notice`.

**Status: draft.**

## Where

One directory per user, `microvm::machines::directory()`:

1. `$MICROVM_MACHINES_DIR`, when it is set and not empty;
2. else `$XDG_RUNTIME_DIR/microvm/machines`;
3. else `microvm-<uid>/machines` in the temporary directory.

The directory is made with mode 0700 and used only when it is a directory
of this user that no one else may enter; otherwise no notice is posted.
A notice is `<id>.json`, mode 0600, written whole under another name
and renamed into place.

## Rules

- A notice is a diagnostic aid, not part of the run: a run whose notice
  cannot be written runs as it would, and its result says nothing of it.
- A process killed outright leaves its notice. A reader treats a notice
  whose `pid` no longer runs, or runs with another `pid_start`, as gone and
  removes it (`microvm::machines::list`).
- Unknown fields are refused; a reader passes over a notice it cannot
  read or of another format and leaves it.
- A process is signalled only after its `pid_start` was checked.

## Fields

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-machine/1"` |
| `id` | 16 lower-case hex digits: the start of the SHA-256 of `dir`; the file's name without `.json` |
| `backend` | `firecracker` or `libkrun` |
| `pid` | the VMM's process: Firecracker, or libkrun's worker |
| `pid_start` | when it started, in clock ticks after boot (field 22 of `/proc/<pid>/stat`); absent where there is no `/proc` |
| `started_at_ms` | when the VMM started, milliseconds since the Unix epoch |
| `machine` | `{"cpus", "memory_mib"}` from the spec |
| `dir` | the run's directory |
| `helpers` | `[{"role", "pid", "pid_start"?}]`: host processes that serve this VM alone; `egress` is `fence proxy`; optional |
| `owner` | the spec's `owner`, as given; absent when it has none |
| `control` | the VMM's API socket, Firecracker's `api.sock` in the run's directory (`microvm::control`: state, pause and resume, the balloon); absent where the VMM has none (libkrun) |

## Example

```json
{
  "format": "microvm-machine/1",
  "id": "3f9c2a71d04be655",
  "backend": "firecracker",
  "pid": 41237,
  "pid_start": 918273645,
  "started_at_ms": 1795342502000,
  "machine": { "cpus": 2, "memory_mib": 2048 },
  "dir": "/run/user/1000/example/run-1",
  "helpers": [{ "role": "egress", "pid": 41240, "pid_start": 918273700 }],
  "owner": { "program": "room", "kind": "workspace", "id": "ws_7f3a", "label": "example / default" }
}
```
