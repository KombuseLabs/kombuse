# microvm-guest/1

What the host and the guest init (`microvm-init`, PID 1 of every VM) pass
between them on the job drive: `job.json` in, `out/status.json` back. The
Rust types are `microvm_guest::Job` and `microvm_guest::Status`.

The host and the init ship together, so a run never mixes versions; the
format string is still checked on both sides, and either refuses another.

## The job drive

```text
job.json         the job
tree/            the work tree; the command's directory by default
home/            the home of a command that does not run as root
out/stdout       what the command wrote to standard output
out/stderr       what it wrote to standard error; the init's own line too
                 when the command did not start
out/status.json  how it ended, written by the init after the command
upper/, work/    the overlay's upper layer, unless it has a drive of its own
```

## job.json

Unknown fields are refused; at most 1 MiB.

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-guest/1"` |
| `argv` | the program and its arguments, at least the program; looked up on the `PATH` of `env` unless it holds a `/` |
| `env` | the whole environment; nothing else is passed on |
| `cwd` | the command's directory in the guest |
| `uid`, `gid` | who the command runs as; the init gives that user the tree and a home and makes the rest of the drive root's |
| `tree_at`, `tree_input`, `tree_output`, `tree_exclude` | optional placement, import/export flags and excluded names; defaults are absent/false/empty and preserve the previous job drive behavior |
| `home_root` | optional false by default; true prepares `/home/<uid>` in the overlay, owned by that user and mode 0700; host sets `HOME` accordingly |
| `timeout_ms` | milliseconds from the command's start until the init ends its process group |
| `layers` | read-only layers between the image and the upper layer: the drives from `/dev/vdc` on, the last on top; at most 8; default 0 |
| `upper_out` | whether the upper layer goes to a drive of its own, the last one, which the host keeps as a layer; default false |
| `incoming` | optional list of allowed host-to-guest loopback ports; absent/empty preserves old behavior |
| `ports` | for each, the init listens on `127.0.0.1:<port>` and passes every connection to the host as `ports_over` says; default none |
| `ports_over` | `vsock` (default): each connection to vsock port `<port>` of the host; `console`: every connection as a stream of `microvm-ports/1` over the virtio console port named `microvm-ports` |

## out/status.json

```json
{"format":"microvm-guest/1","outcome":"exited","exit_code":7,"command_ms":310}
```

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-guest/1"` |
| `outcome` | `exited`, `signalled`, `timed-out` or `stopped` |
| `exit_code` | with `exited`: the status; a program that did not start ends with 127 (not there) or 126 (could not run), as a shell says |
| `signal` | with `signalled`: the signal's number |
| `command_ms` | milliseconds the command ran, measured in the guest; absent when it did not start |

No status means the guest failed before or while running the command; the
host reports that as `guest-failed`, never as an exit status.

## microvm-ports/1

How the ports reach the host over one stream, when there is no vsock to
carry them (libkrun's confined worker may not open sockets). Every
connection the guest accepts becomes a stream with an id the guest gives
it; both sides send frames:

```text
stream  u32 little-endian   the connection
kind    u8                  1 open, 2 data, 3 end
zero    u8
length  u16 little-endian   bytes that follow, at most 16384
payload                     open: the port, u16 little-endian
                            data: the bytes
                            end:  nothing; the sender sends no more
```

A connection is done when both sides have sent its end; a host that
cannot reach a port's target sends the end at once. There is no flow
control per connection: one slow connection holds up the others.

## microvm-control/1

A dedicated control channel exists even without forwarded ports. Firecracker
connects to the init's vsock listener at port 100000; libkrun passes a separate
virtio console port named `microvm.control`. It never shares the data mux's
queues. The only request is the exact ASCII message `microvm-control/1 stop`
followed by a newline. EOF or invalid input does not request shutdown.

The init sends SIGTERM, allows two seconds, then kills and reaps remaining
guest processes. `stopped` has no exit code or signal. Root/upper mounts must
unmount normally before the init writes a status; lazy-detach cleanup on an
error cannot publish a successful result. The VMM must also terminate before
the host may retain the upper. See `microvm-result-1.md` for host deadlines
and caller/guest compatibility.

### Host-opened streams

The `microvm-ports/1` frame layout remains unchanged. Stream IDs with bit 31
set belong to the host; guest-opened IDs are nonzero and below that boundary.
An Open in either direction carries the two-byte port. A host Open must name
one of `job.incoming`; otherwise the guest sends End without connecting.
Duplicate Open IDs or IDs in the wrong namespace terminate the transport.
Both directions retain half-close behavior. Registered stream entries are
bounded to 128 per side; data queues apply backpressure instead of dropping payload bytes.
The dedicated `microvm-control/1` console is independent of those queues.

Before a libkrun stop, the host closes relayed connections and keeps draining
the data console until VM exit. This is required because libkrun joins its
console TX thread during device shutdown; a full host socket can otherwise
prevent shutdown even with a separate control port. Drained bytes are discarded
only after stop was requested. Cancellation remains an immediate VMM kill.

## Merge job

`job.kind` defaults to `command`. `merge` requires at least two layers and
`upper_out`; it runs entirely in init before starting any image program.
The last two layers are merged into the new upper drive's `upper/` directory.
Image and earlier profile layers provide the visible base namespace. The
host does not mount or parse the state filesystems.

The runtime explicitly mounts OverlayFS with `index=off`, `redirect_dir=off`,
`metacopy=off`. Whiteouts hiding visible base names survive; whiteouts of
state-only names disappear with their targets. Opaque directories and
file-to-directory replacements retain the barrier hiding older children.
Regular whiteouts carry their parent directory's opaque `x` hint.

Contents, uid/gid, permission/setid bits, atime/mtime, symlink targets,
hard-link relationships within each source filesystem, device nodes, FIFOs
and filesystem-visible xattrs are copied. Live sockets fail the merge.
Overlay `origin` file handles and `impure` readdir bookkeeping are dropped
because they refer to the source inodes; `opaque` and `whiteout` are retained.
Redirect, metacopy, index and unknown overlay attributes fail closed.
Inode numbers, ctime, filesystem allocation and links to files in other
filesystems are not preserved. Metadata unavailable in the configured guest
kernel/filesystem cannot be qualified by this operation; kernel features
are part of deployment qualification.

Failure leaves the output unpublished. A clean unmount precedes the zero
exit status. Merge may copy the whole accumulated state, uses the output
drive's capacity and needs a new drive beside the prior state and session
upper. It provides no caching, retention policy or workspace transaction.

## Terminals and bootstrap ownership

The init mounts a private devpts instance and connects `/dev/ptmx` to it.
Terminal device state never enters a persistent layer. The shared kernel
fragment enables Unix98 PTYs, ext4 ACL/security xattrs and squashfs xattrs.
Frozen job inputs are made root-owned even when the initial command is root:
a bootstrap that later drops privileges must not expose caller-owned inputs
to its unprivileged descendants. Normal shutdown unmounts devpts with the
other guest mounts before reporting a publishable state.

KVM qualification includes opening a real PTY as UID 1000, continued use after
125 seconds on both backends, and ACL/capability metadata surviving repeated
state merge. Consumer SSH/editor bootstrap remains separate from guest init.
