# The environment service protocol: room-service-rpc/1

`room::service` serves a registry of projects, definition selections and
prepared copies to native desktop clients of the same user, over `room::rpc`
(length-prefixed strict JSON frames on a private Unix socket, same-UID peer).
Every envelope names the protocol: `room-rpc/1`, or `kai-desktop-rpc/1`, the
name it had when the service lived in kai, which the service still accepts. An
answer names what its request named. `capabilities.get` reports the request's
`protocol`, both accepted names in `protocols`, and `environment_definitions_v1`.

The service runs inside a host program: `room serve --config FILE` (no editor;
`workspace.open` is refused) or kai's `kai env serve --desktop-config FILE`
(kai's editor and `kai env own`). The configuration is a private JSON file with
absolute `registry`, `runtime_dir`, `runtime_config` paths and optional
`global` and `catalog_url`. When `global` is absent, discovery uses the
resolver's XDG/HOME rules. A webview cannot supply endpoint, runtime-input or
project paths; only a native folder picker registers a source, or the service
itself, for a repository it clones (`source.clone`). A client keeps a
private outbox that retains exact requests across closure or response loss.

## Methods

| Method | Exact parameters | Result |
| --- | --- | --- |
| `capabilities.get` | none | Protocol, capability and supported method names. |
| `environment.view` | none | Projects, selected project, retained selection, per-file validation, diagnostics and workspace states; `profile` names the platform the service runs on and the backend the runtime configuration chooses (`Linux x86_64 / firecracker` or `Linux x86_64 / libkrun`; on a Mac with Apple Silicon `macOS arm64 / libkrun`). |
| `environment.definitions` | `project_id` | `{project_id, selection, selection_missing, entries, diagnostics}` of that registered project, as `environment.view` shows them for the selected one, without selecting it; read-only, not journalled. An unknown project is refused; one that cannot be opened has no `entries` and its reason in `diagnostics`. Since room 0.15.0. |
| `source.register` | `path` from native picker | Registered identity and selected project. Does not choose a definition. |
| `source.unregister` | `project_id` | `{project_id}`. Forgets a registered project and its definition selection; a selected project becomes unselected. Refused while the project has a copy that is not `removed` or `deleted` (delete its copies first). No file is touched: a folder stays where it is and a cloned project's files stay in the registry. Registering the same folder again gives it its former `project_id`. |
| `source.clone` | `url`, optional `ref` | `{clone_id, completion: "accepted"}`. Clones a public GitHub repository (`room-clone/1`: the URL and reference rules, the clone run) into `<registry>/clones/<clone_id>`, its run's image built once into `<registry>/images`. One clone at a time; another is refused while one is `cloning`. Asynchronous: the view's `clones` show `cloning`, then `ready` with the new `project_id`, the `commit` and the definition `choice` (`room::definition::choose` with the fallback `builtin:default`), or `failed` with `error`. A ready clone is a registered, selected project whose source carries its origin, so its `.git` is imported and checked in; the choice becomes its selection, which the user may change. Replayed by request id. |
| `project.select` | `project_id` | Explicit project selection. |
| `environment.select` | `project_id`, `definition_id` | Retained scoped reference, including an invalid listed definition. |
| `environment.prepare` | `project_id`, `definition_id`, `source_revision`, optional `with` | New workspace ID and asynchronous acceptance. Captures the resolved text before accepting. `with` names what the host adds to this copy, each a name of the view's `offers`, once, at most 8; a name the host does not offer now is refused. Without `with` nothing is added. |
| `environment.extend` | `project_id`, `base_reference`, optional `target_id`, `name`, `env_key`, `env_value`, `marker_text` | Creates a new project-local `devcontainer.json` extending `base_reference` without overwriting existing files. |
| `environment.export` | `project_id`, `definition_id`, `out_path` (from native picker) | Exports the resolved text closure with relative-only references into `out_path`, refusing non-empty targets. |
| `catalog.list` | optional `q`, `limit`, `cursor` | Lists published `room-environment-catalog/1` (or `kai-environment-catalog/1`) entries from the configured `catalog_url`. |
| `catalog.versions` | `publisher`, `name` | Lists published exact versions for one catalog package. |
| `catalog.save` | `publisher`, `name`, `version`, `scope` (`global` or `project`), optional `target_id`, `project_id` | Downloads, verifies SHA-256/composition, and atomically installs into a new directory without overwrite. |
| `workspace.start` | `workspace_id`, `expected_revision` | Starts a prepared/stopped copy. |
| `workspace.stop` | same | Stops a ready guest and waits for durable check-in. |
| `workspace.open` | same | Opens the host's editor for the ready generation; refused by a host without one. |
| `workspace.endpoint` | `workspace_id` | The ssh connection of the ready generation: `{host, executable, config, editor}`; read-only, not journalled. |
| `baseline.capture`, `baseline.list`, `baseline.get`, `baseline.delete` | see [room-baselines/1](room-baselines-1.md) | Baselines of stopped copies. |
| `workspace.reconcile` | same | Reconciles a lost owner against the runtime's last checked-in head. |
| `workspace.remove` | same | Hides a failed preparation attempt; retains partial files. |
| `workspace.relayer` | `workspace_id`, `expected_revision` | Gives a `prepared` or `stopped` copy new layers from the host as it is now (an editor that updated itself, say): the phase is `relayering` until it ends, then the copy's phase again, its `host` as the host now describes it. Its project, state and runtime are untouched. A host without it refuses; the copy keeps its layers and gets the error. See [room-prepared/1](room-prepared-1.md). |
| `workspace.delete` | `workspace_id`, `expected_revision`, `confirm: true` | Deletes a stopped copy, or a `prepared` one that was never started, and its private data, or retries an incomplete deletion. |

All mutations use the envelope's durable `request_id`. Identical replay returns
the original receipt; reusing an ID with different input fails. Workspace actions
reject stale revisions. Acceptance is not completion: clients poll the view for
the final state and error. Source revisions bind the exact supported resolved text;
a changed source requires refresh and another explicit preparation request.

## State and ownership

The view has `clones`: every clone record, `{clone_id, url, reference,
created_ms, state, project_id, commit, choice, error}`. A clone interrupted by
a restart is `failed` ("Cloning was interrupted"), never resumed; its partial
directory stays as evidence. Every project's entries include room's built-in
definitions (`builtin:default`), installed into `<registry>/builtin` when the
service opens. The host's `prepare` receives the project's origin.

`definition_id` binds project identity and scoped reference; `source_revision`
binds the resolved definition closure. A selection does not change when the
file disappears. `selection_missing` reports that case. Validation errors remain
on individual entries; a broken definition cannot suppress valid siblings.
Each prepared copy reports its captured revision and whether its current source
changed or disappeared. Neither event mutates that copy's frozen inputs.

Preparation validates the explicit runtime, snapshots saved project files, creates
fresh credentials, and materializes a workspace without starting its owner. States
include `preparing`, `prepared`, `relayering`, `starting`, `ready`, `stopping`, `stopped`,
`failed`, `lost` and `reconciling`. An interrupted preparation remains failed;
retry creates a separate copy. The UI does not expose pre-ready cancellation in
this slice. An operation error stays with its workspace; the runtime's actual
state remains authoritative. One guest may be active in this registry at a time.
The view's `active` lists, across all projects, every copy that keeps another
from starting (`workspace.start` refuses while it is not empty): one that is
not `prepared`, `stopped`, `failed`, `removed` or `deleted`, or has an operation
pending. Each is `{workspace_id, project_id, project_label, name, phase,
revision, pending}`, so a client whose selected project does not show the
guest can name it and stop it with `workspace.stop`.
The view's `copies` lists every visible copy of every project, each as a
`workspaces` record plus `project_id`, `project_label` and `pending`, so a
client can show and act on all copies without changing the selected project.
Only the selected project's definitions are resolved: another project's copy
omits `definition_changed` and `definition_missing` (unknown, not false).
`environment.definitions` resolves any one project's on request.
A `workspaces` or `copies` record has `prepared_ms` once the copy is
prepared: when its preparation finished, the time its `prepared.json`
([room-prepared/1](room-prepared-1.md)) was written, in milliseconds since
the epoch. It is absent while the copy is being prepared, for a preparation
that failed before its record, and where the file system does not say.

The view's `offers` lists what the host can add to a preparation now, one
object each: `name`, what `environment.prepare`'s `with` takes; `label`, its
name for people; `opens`, whether the host can open it for a ready copy
prepared with it (its own program does that, not this service); `kind`,
`agent` (a program that talks to a model for the copy's user) or `tool`
(anything else); `api`, for an agent only and only when the host says, the
model API it speaks in the host's words (such as `anthropic-messages` or
`openai-responses`), so a client can tell whether a key for it is there.
`kind` and `api` came with room 0.11.0. A host asks
again for every request, so the list may change while the service runs (a
host that adds nothing offers none). Until room 0.9.0 `offers` held the
names alone; a client that looks for a name among them finds none now and
offers nothing, which it reads correctly as nothing to add. A `workspaces` or
`copies` record has `host`, an object, when the host described that copy
(what it added, or its editor's commit, for example), as the host gave it:
after preparing it, after giving it new layers, and for every copy at rest
each time the service starts, so a copy prepared before the host described
copies, or described in an earlier form, shows what the host says now.
`host` is `{}` when the host read the copy and found nothing to say; a copy
the host never described, or cannot read, has none (one it cannot read
keeps what it had). Until room 0.12.0 an empty description was left out and
`host` was set only after preparing or new layers. A relayer
that a restart interrupted is finished, when the copy's workspace had
committed it, or rolled back, when it had not; the copy then keeps its
earlier layers and its record says so in `error`.

The service and detached workspace owner outlive the window. Closing the editor is not a
workspace stop. Ordinary stop checks project/home changes in; abandoned-session
recovery preserves only the last successful check-in. An existing prepared copy
can still start using its original definition when the source file is missing.

Removal never changes the selected definition, its source file or the original
project. `removed` and `deleted` records stay as small replay tombstones and are
omitted from the view. They do not consume the 100-visible-copy allowance.
Deletion passes through the new runtime's stopped-state check and owner lock.
The service durably records its runtime tombstone before removing the copy's
entire private directory (saved project/home files, images, credentials and IDE
data). `deleting` survives restart; `delete_failed` retains an actionable error
and can be retried. A committed cleanup can resume after runtime metadata is
already gone. A `prepared` copy that was never started has no runtime
workspace and so no tombstone: its directory is removed once the service has
recorded the deletion, and a workspace found there meanwhile stops the
deletion (`delete_failed`, retried through the runtime). A `prepared` copy whose
first start created its workspace is deleted through that workspace like a
stopped one. The UI requires an explicit confirmation; stale revisions and
active/pending workspaces are rejected by the service as well.

Bounds: 32 simultaneous connections, transport frame/deadline limits, a private
16 MiB registry, 100 registered projects, 100 visible copies and 10,000 normal
mutation receipts. Stop remains admitted beyond the ordinary receipt count so a
full request journal does not by itself prevent stopping a guest. Registry disk
or size failure is still an explicit error, never claimed as durable completion.
