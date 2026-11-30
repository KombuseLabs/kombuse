# microvm-result/1

How a run went: `result.json` in the run directory, the same document for
every backend. The Rust type is `microvm::RunResult`;
[the example](microvm-result-1.example.json) is read by the crate's tests.

**Status: draft.** It may still change until the first backend is built.

## Rules

- **Unknown is not zero.** A value nobody recorded is absent, never 0, an
  empty string or `false`.
- `exit_code` is there only for `exited`, `signal` only for `signalled`.
  A run that timed out, was cancelled or failed has neither.
- `result.json` is written once, also for a cancelled run, and never
  replaced.

## Fields

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-result/1"` |
| `backend` | `firecracker` or `libkrun` |
| `outcome` | `exited`, `signalled`, `timed-out` (the guest ended the command at its limit), `stopped` (the init completed a clean stop), `cancelled` (the caller killed the run), `killed` (the VM did not end in time and the host killed it), `guest-failed` (the VM ended without a status from its init, or its VMM was ended by a signal the run did not send, such as the OOM killer's), `launch-failed` (the VMM exited with an error status before the guest wrote one: the VM did not start; or, with the image and layers hashed while the VM boots, one was not the pinned file: the VM is killed and nothing it wrote is published) |
| `exit_code` | the command's exit status |
| `signal` | the signal that ended the command |
| `reason` | why the run, not the command, failed; also why a tree the spec asked for was not handed back (`tree` and `tree_sha256` absent), such as names that differ only in case on a host that does not tell them apart |
| `stdout`, `stderr` | `{"file", "bytes", "sha256", "complete"}`: the file in the run directory, bytes kept, their SHA-256, and whether that is all the command wrote |
| `tree` | the tree as the command left it, in `out/tree`: one record per directory, file and link, `{"path", "kind", "bytes", "mode", "sha256"?, "target"?}`, `kind` `directory`, `file` or `link`; absent when the guest left anything else there |
| `tree_sha256` | its digest |
| `kept_upper` | with `root.image.keep_upper`: whether what the command wrote outside its tree was kept as a layer; only after an exit with 0 or `stopped`, and only when `e2fsck -f` finds the drive clean and `resize2fs -M` shrinks it, file included, to what it holds (a layer is hashed whole on every pin) |
| `egress` | with an egress: `{"allowed", "refused", "refused_targets"?, "would_deny"?, "would_deny_targets"?}` counted from its ledger, `proxy.jsonl` in the run directory; `would_deny` only in learn mode; absent when the ledger could not be counted |
| `wall_ms` | milliseconds from the VM's start to its end, on the host |
| `command_ms` | milliseconds the command ran, measured in the guest |
| `pins` | the SHA-256 of every pinned file the backend booted or loaded, by the backend's name for it |

`exited`, `signalled` and `timed-out` are the command's outcomes; the
others are the run's.

## Recovery after infrastructure failure

When tree output is requested, backends attempt to recover it after guest
failure, host kill or cancellation as well as command exit. The outcome
remains the failure; recovered files do not imply successful completion.
A launch failure does not export a tree. Killed/cancelled drives are repaired
before readback, and recovered streams are incomplete.

## Requested stop

`Prepared::run_control(Control { stop, cancel })` adds a clean stop while
`run(cancel)` retains cancellation-only behavior. Cancellation takes priority
when both requests are ready. Stop uses a separate control channel, SIGTERM
and a two-second guest grace period, followed by SIGKILL/reaping of remaining
guest processes. The init normally unmounts its root and upper before writing
the status. An unmount failure publishes no successful status. The host allows
15 seconds from a stop request including boot and cleanup; failure to finish
ends as `killed`, with no kept upper. Timeout and cancel never keep an upper.
A caller must check both `outcome` and `kept_upper` before publishing state.

`stopped` is an additive wire outcome. Exhaustive Rust matches and older
readers must be updated before consuming it; the host and pinned init must be
upgraded together. No new job fields are sent to a guest that rejects unknown
fields. A missing stop listener cannot be mistaken for a successful stop.
