# microvm-spec/1

What to run, in what, with how much: one run, the same document for every
backend. The Rust type is `microvm::Spec`; [the example](microvm-spec-1.example.json)
is read by the crate's tests.

**Status: draft.** It may still change until the first backend is built.
After that, a change that a reader of `/1` would misread is a new format.

## Rules

- Unknown fields are refused, everywhere in the document. Nothing in a spec
  is ever ignored: what the chosen backend cannot do is refused before
  anything is made, with every missing need named.
- The VMM, the kernel and the guest init are not in the spec. They belong
  to the backend, which is set up once with its own pinned files.
- Every host file is pinned: `{"path", "sha256", "version"?}`, an absolute
  path without links, a lower-case hex SHA-256, and a version only when one
  was recorded.

## Fields

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-spec/1"` |
| `machine.cpus` | processors, at least 1 |
| `machine.memory_mib` | memory in MiB, at least 128 |
| `root` | exactly one of `image` or `files` |
| `root.image.image` | the image (squashfs or ext4), pinned |
| `root.image.layers` | read-only layers over it, bottom first; optional |
| `root.image.keep_upper` | where what the command wrote outside its tree is kept as a new layer, when it exits with 0 or stops cleanly; must not exist; optional |
| `root.files.files` | single pinned files at absolute guest paths: a program and what it loads |
| `command.argv` | the program and its arguments; no shell unless it names one |
| `command.env` | the whole environment; names as a shell takes them; optional |
| `command.cwd` | the directory it starts in, absolute |
| `command.user` | `{"uid", "gid"}`; absent: root |
| `command.timeout_ms` | milliseconds it may run; at least 1; the guest ends it then |
| `tree.input` | `{"source", "sha256"}`: a directory frozen into the run if it still has that digest; absent: an empty tree |
| `tree.output` | whether the tree comes back into `out/tree` of the run directory |
| `files` | host files copied into the guest, `{"guest_path", "artifact"}`; optional |
| `directories` | absolute guest paths of directories made beside the files, for one that holds no file; optional |
| `ways_out.egress` | `{"allow": ["host:port", "*.name:port", …], "learn"?: true}`: a proxy on the guest's `127.0.0.1:3128` that lets through only the hosts `allow` names, with `HTTPS_PROXY` and the rest set for the command; `learn` lets every host through and records those not named; port 3128 is then the egress's; a learn run cannot keep its upper layer |
| `owner` | `{"program", "kind", "id", "label"?}`: who started the run, each at most 256 bytes without control characters, `label` what a person reads; written into the run's [notice](microvm-machine-1.md) and read by nothing else; optional |
| `ways_out.ports` | `{"guest", "to"}`: the guest's `127.0.0.1:<guest>` reaches `{"unix": path}` or `{"tcp": "host:port"}`; none: the guest reaches nothing |

A tree holds directories, regular files (each read once, whatever other
names it has) and symbolic links, which are kept as links and never
followed; permission bits are kept as they are, set-id and sticky bits
included. Names are UTF-8 without NUL. Its digest is defined in the crate's `tree` module: per file
and link, in byte order of the names within each directory, depth first,
the path, a NUL, then `x:` or `-:` for the executable bit and the file's
SHA-256, or `link:` and the link's target (backslash and newline escaped as
`\\` and `\n`), and a newline; the SHA-256 of all of it.

## Explicit drive capacity

Optional `disk_mib` selects the job and upper drive size for image roots.
It must be at least 64 MiB and fit the staged contents plus filesystem
headroom; otherwise preparation fails. Without it, sizing remains twice
the staged contents plus 2048 MiB. Files-only roots refuse this field.

### Persistent home

`command.home` is `job` by default (the previous transient `/job/home`
behavior). `root` requires an image root and prepares `/home/<uid>` in the
writable overlay, mode 0700, owned by the command's user. Its contents remain
in a kept upper layer. The job's `HOME` is set to that path, overriding any
explicit `HOME`. Existing home contents are not recursively re-owned or
cleared. A symlink or non-directory at `/home` or `/home/<uid>` is refused
before the command runs. The guest's optional `home_root` field is omitted
for the default; an older init rejects the new field rather than losing data
silently. Deploy the pinned init and host together.

### Project placement and export

`tree.at` optionally places the input in the image overlay, for example
`/workspace`, so its contents are kept in an upper layer. It must be a normal
absolute path outside `/job`, `/proc`, `/sys`, `/dev` and `/tmp`; files-only
roots refuse it. Ancestor symlinks are refused. An input replaces the directory
at that path and is owned by the command user; without an input an existing
project is left untouched. Default placement remains `/job/tree`.

`tree.exclude` is an optional list of at most 128 file/directory names or
single edge-`*` patterns, such as `node_modules`, `*.tmp` and `.env.*`. It applies
only to output, at every depth, pruning matching directories before traversal.
The guest copies the bounded output after the command and before unmounting
state. Symlinks are preserved, never followed. Special files and exceeded
limits fail the export, rather than publishing a partial tree. These new
fields require the updated pinned guest; defaults omit the new job fields.

### Host-to-guest connections

`ways_in: [{"guest": 2222, "from": "/absolute/host/ssh.sock"}]` binds new
host Unix sockets and forwards connections only to the declared guest's
`127.0.0.1` TCP port. At most 16 distinct, nonzero ports and distinct absolute
socket paths are accepted. Incoming ports must not overlap outgoing/egress
ports. A pre-existing socket or file is never replaced. Run cleanup removes
only the socket inode it created and closes active connections.

Firecracker initiates a vsock connection to an init listener on the guest
port. libkrun uses host-opened streams over the existing data console, with
the high bit distinguishing host stream IDs. Unlisted ports are refused by
the guest and absent services close the connection. Incoming traffic shares
data backpressure with outgoing traffic, but never the dedicated stop channel.
The fake backend refuses incoming ports. Updated hosts and pinned guest init
are required together; older guests reject the new optional job field.

## Merge operation

`kind` defaults to `command`; `kind: "merge"` requests the init's state merge
operation. Use `Spec::merge` to construct it. `root` must be an image root
with at least two layers and `keep_upper`. The last two layers are lower and
upper state, the earlier layers plus image are the base context. The total
eight-layer limit still applies: at most six profile layers during merge.

The reserved command descriptor is `argv: ["microvm-merge"]`, `cwd: "/"`,
with the requested timeout, no environment/user and default home. No image
command is executed. Tree, files, directories and network ports/egress are
refused. Backends must advertise `merge_layers`; old callers/guests that do
not understand `kind` reject the spec/job instead of running a program.

The regular run result reports `exited` with exit code zero and
`kept_upper: true` only after successful merge and unmount. Cancellation,
timeout, unsupported metadata or output-capacity failure does not publish
the output. Input layers remain immutable. The configured run timeout also
bounds a merge; a stop request is not a merge commit operation.
