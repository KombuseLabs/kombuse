# microvm-workspace/1

A private workspace directory has one authoritative `workspace.json` snapshot.
It binds the frozen profile, head artifact, revision, generation, phase, pending
requests and completed receipts. There is no independent `head` file. State
files are immutable `states/<sha256>.ext4`; runs live in `sessions/<generation>`.
The profile is backend-neutral and contains resolved artifacts/commands, never
source environment definitions or catalog lookups.

Every mutation holds `state.lock`; a session additionally holds `owner.lock`
through preparation, execution and check-in. These locks are kernel advisory
locks, opened without following symlinks. A new generation fences every owner
publication. `starting`, `ready`, `stopping` and `stopped` are durable phases;
recovery records a lost session as an error while returning to stopped.

Publication order: flush new state file, install its immutable digest name,
flush states directory, write and flush a unique snapshot temporary file,
rename over workspace.json, flush workspace directory. The snapshot rename is
the logical commit point. A failed post-rename directory flush has an unknown
outcome: reread/reconcile, never blindly repeat. Receipts are part of that same
snapshot and must replay after publication even if the response was lost.
Before publication, verify generation/revision under the state lock. Orphaned
outputs from interrupted operations never become head merely by existing.

A request carries an ASCII identifier and expected revision. A completed id
replays its original receipt before revision checks; reuse for different input
is refused. Pending requests survive crashes and receive a failed receipt on
reconcile. Request receipts are retained, with a bounded ledger; exhaustion
refuses a new request rather than evicting replay evidence.

A start claims a generation and runs the frozen profile on image + profile
layers + head. Ready requires the configured endpoint to return the expected
protocol prefix, within the startup deadline. Merely booting is insufficient.
A stop received before readiness cancels and discards the upper; after ready
it asks for clean stop. Only a ready session with a publishable clean result
may enter check-in. The merge uses image/profile context and replaces head in
the same transaction that completes stop. A failed merge leaves head unchanged.

The profile context is the image and the state's base layers
(`Profile.base_layers`, below). Layers above them are given anew to every
session and are not read by the merge, so a deletion of a file that only
such a layer holds does not persist: the merge drops its whiteout, and the
file is there again in the next session. Deletions and changes of the
image's files and of the base layers' are kept as before. A merge takes
the image, the job drive, the base layers, the head, the session's upper
and its output as block devices; a backend with fewer (libkrun on x86_64
takes eight, `Capabilities::max_drives`) refuses it when the run is
prepared, before the VM starts, and the head is left unchanged.

Inspect is read-only. Reconcile requires owner.lock to be free; a live owner's
state cannot be stolen. Capture is allowed only while stopped and exports the
configured project path/exclusions from the checked-in head. Delete requires a
stopped, unowned workspace; it records a tombstone rather than removing replay
history. No legacy registry is read or migrated by this format.

V1 retention keeps the current head and the files of the active session.
Cleanup only removes unreferenced files after successful snapshot publication
under both locks. The output filesystem has its own fixed logical capacity;
check-in temporarily needs old head + session upper + merged output and run
copies. No state deduplication, layer cache or automatic history is provided.

## Concrete API and CLI

`Creation` contains `profile` and a pinned `TreeSource`. `Profile.session` is
a command spec with an image, at most six profile layers, persistent root home,
no tree, no keep_upper and no incoming host paths. The owner adds the head and
the readiness endpoint at `sessions/<generation>/ide.sock`. `Profile.import`
is the short import/capture command. `project_path`, `exclude`, `readiness`
(port, prefix, timeout_ms) and `maintenance_ms` are explicit. The optional
`base_layers` is how many of the session's layers, bottom first, are the
state's base; without it, all are, as before. The optional
`runtime` freezes a backend name and setup; detached CLI owners require it.
The library rejects a backend differing from the frozen runtime.

`own_session` is `own` with a `Session` of that generation only: `ports`
join the session's ways out and `files` its guest files under `/job/` (the
job drive, never part of a check-in). A guest port or path the session spec
has already, the owner's readiness and incoming ports included, is refused.
`egress`, when given, takes the place of the profile's egress for that
session (what a caller grants at this start); without it the profile's
stays. None of them is written to the snapshot; `own` is `own_session`
with none.

`create` uses expected revision zero and records a creation-input digest for
exact replay. `start`, `stop`, `capture`, `reconcile`, `delete` and `relayer` require a
request id and expected revision. Revisions also advance for internal phase
transitions; clients obtain them from inspect, never calculate them from the
number of commands. A start reserves ledger space for its stop. The startup
and maintenance deadlines are each bounded to five minutes. Session limits
remain the backend's explicit command deadline.

`relayer` (since 0.5.1) gives a stopped workspace with nothing pending, and
no owner, new session layers and guest files: what is given anew to every
session, such as an editor's layer and the scripts that name it. The image,
the layers below `base_layers` (all of them without it) and the rest of the
profile stay as they are, and so do the head, the generation and
`creation_sha256`, which binds only the replay of `create`. Every new layer
and file must match its pin, and the profile must validate. The snapshot
gets the new profile, its revision advances by one, and the receipt's action
is `relayer`. The next session starts with them.

Create/import and capture use short fresh VMs. A successful capture receipt
includes the pinned tree under `captures/<request-id>/out/tree`. Captures are
retained until delete, independently of state history. Once stopped, only the
latest session's run evidence is retained; earlier sessions and unreferenced
state files are removed after publication. Snapshot temporaries are ignored.
The current runtime's default ext4 upper capacity is 2 GiB; this is logical
capacity, not allocated host bytes or a total registry quota. Output-full or
host-full failure must not replace the last published snapshot. Recovery may
require freeing space before it can publish its receipt.

Firecracker receives a parent-death signal with a parent-race check; libkrun's
existing lifetime pipe ends its worker if the owner disappears. Process death
therefore releases the VM as well as the advisory owner lock. Interrupted
current-session changes are deliberately not recovered as committed state.
A VMM that dies under a live owner ends the session as `guest-failed`: the
owner records the error, returns to stopped and keeps the previous head.

A full upper (`session.disk_mib` bounds it) is the guest's ENOSPC, not a
workspace failure: a session that frees space and stops cleanly checks in
as usual, and the host file never grows past the requested capacity.
`workspace.json` that does not parse, names another format or is a link is
refused by every operation, which then changes no file; nothing repairs or
replaces it.
