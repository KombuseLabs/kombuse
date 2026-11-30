# Baselines of the environment service: room-baselines/1

A baseline is a frozen copy of a stopped workspace's checked-in project,
captured by `microvm::workspace` with the shared exclusion list and kept in the
service's registry. Other programs (kai's comparisons) start from it, so its id
and tree are a contract.

## Methods

On the service's endpoint, in its envelope (`room-rpc/1` or `kai-desktop-rpc/1`):

| Method | Parameters | Result |
| --- | --- | --- |
| `baseline.capture` | `workspace_id`, `expected_revision` | `{workspace_id, capture_id, completion: "accepted"}`. Only a `stopped` copy; a copy that is starting, ready or stopping, or has an operation pending, is refused with a message that starts with `busy:`. Asynchronous: the copy shows `capturing`, then `stopped` again; the outcome is in `baseline.list`. Replayed by request id. |
| `baseline.list` | none | `{baselines: [record…]}` |
| `baseline.get` | `baseline_id` | a `ready` record plus `tree: {source, sha256}` |
| `baseline.delete` | `baseline_id`, `confirm: true` | `{baseline_id, deleted: true}`; removes the frozen copy. Replayed by request id. |

A record is `{capture_id, baseline_id, workspace_id, definition_id,
source_revision, head_sha256, tree_sha256, created_ms, state, error}`; `state`
is `capturing`, `ready` or `failed`; `baseline_id`, `head_sha256` and
`tree_sha256` are null until `ready`, `error` is set only when `failed`.

## Identity and tree

- `baseline_id` is the lowercase hex SHA-256 of the canonical JSON bytes
  (sorted keys, no whitespace, exact integers, as `room::rpc::canonical`
  writes them) of `[workspace_id, head_sha256, tree_sha256]`. The same head and
  tree give the same baseline; capturing it again keeps the copy there.
  Changing this rule is a new version of this contract.
- `tree.source` is `<registry>/baselines/<baseline_id>/tree`, written once and
  never rewritten; `tree.sha256` is exactly `microvm::tree::identify` of that
  path, equal to the capture's digest. A consumer re-identifies it before use
  and refuses a mismatch.

## Verification

`room::service`'s tests pin the id rule with a fixed vector, refuse a running
copy as `busy:`, replay a capture, freeze a capture's tree under its id with the
digest of the frozen path, and delete it. No test boots a VM.
