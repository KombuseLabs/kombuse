# fence

A box for any agent. `fence run -- COMMAND` runs a command, usually a coding
agent, so that it works on its working directory and on nothing else of the
machine:

| | in the box |
| --- | --- |
| the working directory | writable |
| the machine (`/`) | read-only |
| `$HOME` | empty and read-only, except what the policy lets through |
| `/tmp`, `/run/user/<uid>` | new and empty, in memory; `/tmp` at most 4 GiB |
| sockets below `/run` and `/var` | hidden (the Docker socket, D-Bus, snapd, …) |
| processes | its own PID namespace; it dies with fence |
| network | none, except through fence's proxy to the hosts the policy names |
| environment | only the variables the policy keeps |
| kernel | Landlock (writes only where the box allows them) and a syscall filter |

```sh
fence run -- sh -c 'ls -A ~; curl -sI https://example.com'      # an empty home, no network
fence run --net api.anthropic.com:443 --read ~/.local/bin --read ~/.local/share/claude -- claude -p 'hi'
fence run --policy agent.toml -- claude -p 'fix the failing test'
fence run --learn --policy agent.toml -- claude -p '…'          # what it reached for, as a policy draft
fence run --dry-run --policy agent.toml -- true                 # the merged policy and bubblewrap's arguments
fence doctor                                                    # what this machine gives fence
fence proxy --listen unix:p.sock --net index.crates.io:443      # the proxy alone, for a box of one's own
```

fence builds the box with bubblewrap (`bwrap`) and user namespaces, without
root. It stops with exit status 126, and runs nothing, when the box cannot
be built as the policy says: a policy that does not parse or check, no
bubblewrap, a box bubblewrap refuses. Otherwise it exits with the command's
status (128 + the signal when it was killed) and passes SIGINT, SIGTERM,
SIGHUP and SIGQUIT on to it.

`fence describe --json` prints this command line as JSON
([describe](../describe), `describe/1`).

## Policies

A policy is a TOML file; every key is optional, an unknown key is an error.

```toml
version = 1                               # optional; fence reads format 1

[box]
empty = ["~"]                             # an empty, read-only directory in their place
scratch = ["/run/user/$UID"]              # an empty, writable directory (memory) in their place
tmp_size = "4G"                           # the new /tmp's cap
hide_sockets = ["/run", "/var"]           # every socket found below these is hidden

[files]
read = ["~/.cargo", "~/.local/bin"]       # let through, read-only, also inside an emptied directory
write = ["$CWD"]                          # let through, writable
hide = ["~/.cargo/credentials.toml"]      # an empty file or directory in its place

[net]
allow = ["api.anthropic.com:443"]         # host:port; "*.crates.io:443" (names below), "host:*" (any port)
loopback = [8787]                         # ports of the machine's 127.0.0.1, reached under the same address

[env]
keep = ["ANTHROPIC_*", "CARGO_*"]         # passed on; a trailing * matches a prefix
drop = ["CLAUDE_CODE_OAUTH_TOKEN"]        # never passed on, even where keep matches
set = { TMPDIR = "/tmp" }                 # always set
default = { GIT_AUTHOR_NAME = "agent" }   # set where the kept environment has none

[syscalls]
allow = ["ptrace"]                        # names from the filter's list that are let through
```

**Variables**, in paths and in `env.set`/`env.default` values: a leading `~`,
`$HOME`, `$CWD` (the working directory), `$BOX` (the run's directory), `$UID`,
and with `--km` `$KM_HOME`; `${NAME}` as well. Any other `$NAME` is an error.
Paths must be absolute once expanded.

**Merging.** Every run starts from the base policy (the values shown for
`box`, `files.write = ["$CWD"]`, and `env.keep` = `PATH`, `HOME`, `USER`,
`LOGNAME`, `SHELL`, `LANG`, `LANGUAGE`, `LC_*`, `TZ`, `TERM`, `COLORTERM`,
`NO_COLOR`, `XDG_RUNTIME_DIR`), adds km's part with `--km`, then the
`--policy` files in the order given, then `--read`, `--hide`, `--net`,
`--loopback`. Lists are appended, `set`/`default` take the later value,
`tmp_size` the last. Nothing removes what an earlier part added: a policy
only lets more through, so a missing policy file makes the box narrower,
never wider.

**Checks.** `/` cannot be emptied or writable; a writable path cannot hold an
emptied directory (a work tree that holds the home directory would hand all
of it over) or lie in a hidden one; a read-only path cannot hold an emptied
directory, except the directory itself (`read = ["~"]` lets the whole home
through, read-only). Paths that do not exist are passed over; writable ones
below `$BOX` are created.

## What fence builds, and how

1. **bubblewrap** gets one argument list: new user, PID, network, IPC and
   cgroup namespaces, `/` read-only, new `/dev`, `/proc` and `/tmp`, then the
   policy's paths, parents before children, and finally the programs the
   command line names (the command as found on `PATH` outside the box, and
   every argument that is an absolute path to a file), each as the one file
   it is where it would not be there otherwise: `~/.local/bin/claude` may
   link into a hidden directory. Sockets are hidden by covering them with
   `/dev/null`; fence finds them below `box.hide_sockets` without following
   links or leaving a file system, eight levels deep.
2. **A stage inside the box** (`fence __enter`) opens the proxy's listening
   socket on the box's `127.0.0.1` (and one per `net.loopback` port), applies
   Landlock and the syscall filter, hands the sockets out to fence over a
   UNIX socket (`SCM_RIGHTS`), waits for fence's go and executes the command
   with `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY` (and lower case) pointing at
   the proxy and `NO_PROXY=localhost,127.0.0.1,::1`.
3. **The proxy** runs in fence, outside the box, and accepts on that socket.
   `CONNECT host:port` and plain `http://` requests are checked against
   `net.allow`; allowed ones are connected from the machine and relayed
   without looking into them (TLS stays end to end), refused ones get
   `403 Forbidden` with a line that names fence and the policy. Names are
   resolved outside; the box resolves none. An allowed name whose
   addresses are all of this machine or a private network (loopback,
   private, link-local, unspecified, carrier-grade NAT, broadcast,
   unique-local) is refused as well, with `403` and a ledger line `deny`
   whose `error` is `non-public address <ip>`, unless a rule names that
   address and port: a name in a policy must not reach `127.0.0.1`
   because its DNS says so, and `127.0.0.1:8787` opens that port only
   (since 0.3.0). `fence run --learn` lets these through too; `fence proxy
   --learn` does not. Clients that ignore the proxy variables find no route.
   `net.loopback` ports are relayed to the same
   port of the machine's `127.0.0.1`, e.g. to a model-API proxy that keeps
   the real key outside the box. Each proxy listener and loopback forwarder
   caps simultaneous connections at 256 (`proxy::MAX_CONNECTIONS`): excess
   HTTP/CONNECT requests receive `503 Service Unavailable`, and excess
   loopback connections are refused and recorded as `deny` (`too many
   connections`).
4. **Landlock** (best effort up to ABI 9): read and execute everywhere the box
   shows, write only below `files.write`, the scratch directories, `/tmp`,
   `/dev` and `/proc`; no signals or abstract UNIX sockets beyond the box.
   With ABI 9 (Linux 7.1) it also limits connecting to pathname sockets to
   the writable paths; below that, `box.hide_sockets` does that job alone.
5. **The syscall filter** (seccomp, for the build's architecture, x86_64 or
   aarch64) refuses with EPERM: kernel modules, BPF, `ptrace` and
   `process_vm_*`, keyrings, mounting and `pivot_root`, the clock, swap,
   reboot, `perf_event_open`, `userfaultfd`, handles (`open_by_handle_at`),
   `kcmp`, `syslog`, quotas, `setns`, `clone`/`unshare` with a namespace
   flag, `ioctl(TIOCSTI)`; with ENOSYS `io_uring_*` and `clone3`, so that
   libraries fall back. `syscalls.allow` names exceptions, plus the names
   `namespaces` and `tiocsti`.

## The run's directory and the ledger

The run's directory is `--box DIR`, in `--km` wrapper mode
`$KM_HOME/var/fence/<session id>`, otherwise
`$XDG_STATE_HOME/fence/<ms>-<pid>` (default `~/.local/state`). fence creates
it with mode 0700 and writes `policy.toml`, the merged policy as the run
applied it; learn mode adds `trace.strace` and `proposal.toml`. fence never
deletes run directories.

The ledger (`--ledger FILE`; in `--km` wrapper mode
`$KM_HOME/sessions/<id>.x-fence.jsonl`; otherwise `ledger.jsonl` in the run's
directory) gets one JSON line per decision. Every line has `v` (1), `ts`
(RFC 3339, UTC) and `kind`:

| kind | fields |
| --- | --- |
| `net` | `host`, `port`, `via` (`connect`, `http`, `loopback`), `decision` (`allow`, `deny`, or in learn mode `would-deny`), `error` when an allowed host could not be reached |
| `file` | learn mode: `path`, `op` (`read`, `write`, `exec`), `count`, `decision` (`would-deny`: below an emptied directory and there on the machine; `hidden`: hidden by `files.hide` or as a socket) |
| `run` | at the end: `session` (with `--km`), `learn`, `exit`, `landlock` (`full`, `partial`, `none`), `landlock_abi`, `seccomp`, `allowed`, `denied`, `would_deny` |

Lines hold hosts and paths of the machine, never anything the command read or
sent. The first refusal of each host also goes to stderr
(`fence: refused example.com:443: not in net.allow`), so the agent's session
shows it.

## `fence proxy`: the proxy alone

`fence proxy` is the same proxy with no box around it, on a UNIX socket, for
a caller that brings its own box, such as a [microvm](../microvm) whose one
way out is a vsock port that ends at such a socket.

```sh
fence proxy --listen unix:PATH [--net HOST:PORT]... [--policy FILE]... [--ledger FILE] [--learn]
```

- **The rules** are `--net` and the `net.allow` of each `--policy`; nothing
  else of a policy is used. Without any, it refuses everything.
- **`--listen unix:PATH`**, taken from the working directory. A file at
  `PATH` is refused, never removed; the socket is made with mode 0600.
- **The ready line:** once the socket accepts, exactly one line on standard
  output, `listening unix:PATH` as given, flushed. Nothing else is ever
  written to standard output. Refusals go to standard error, the first of
  each host once, as in `fence run`.
- **The end:** when its standard input closes, or on SIGTERM or SIGINT, it
  removes its socket and exits with 0; tunnels still open end with it.
- **Exit status:** 0 as above; 2 for a command line or rule it refuses; 1
  when it cannot open the ledger or listen, before the ready line.
- **The ledger** is `fence run`'s format, one `kind: "net"` line per
  decision; there is no `run` line, since there is no command.
- **`--learn`** lets every name through and records those outside the
  rules as `would-deny`, but keeps the address check: the caller's box is
  the boundary, and the host's loopback and network stay out of its reach.

## Learn mode

`fence run --learn` keeps the box as the policy says and records what the
command reached for beyond it: the proxy lets every host through and records
those outside `net.allow` as `would-deny`; bubblewrap runs under
`strace -f --seccomp-bpf -e trace=%file` from outside the box (the box's own
filter stays on), and the absolute paths the command opened, read or
executed below an emptied directory that exist on the machine become
`would-deny` lines. The command's own accesses start at the path
`/.fence-learn-start`, which the stage touches right before it; relative
paths are not resolved and are left out. At the end fence writes a policy
draft to stderr and `proposal.toml`; `fence propose LEDGER...` writes one from
the ledgers of several learn runs. A draft names each path as accessed, or
the directory two levels below its emptied directory where more than eight
paths share it, and writes paths that usually hold credentials or the user's
own agent configuration (`~/.ssh`, `~/.config/gh`, `~/.claude`, …)
commented out with the reason. It is a draft to read, never applied by
itself. Learn mode needs `strace`; it runs as the user, without privileges.

## Wrapper mode (`--km`)

When invoked as a session wrapper (`exec fence run --km -- "$@"`), fence reads
the run's configuration from `KM_*` environment variables:

- `KM_HOME` and `KM_SESSION_ID` are required; `$KM_HOME` is emptied like the
  home directory, `$KM_HOME/bin` and the directories of `KM_CONFIG_PATH`
  (default `$KM_HOME/config`) are let through read-only, and `KM_*` variables
  are kept. Sessions, evals and the spool stay outside the box.
- Policy fragments `fence.d/<name>.toml` in the directories of
  `KM_CONFIG_PATH` are merged in byte order of their names with drop-in
  precedence: an earlier directory's file hides a later one of the same name,
  and an empty file or a link to `/dev/null` masks it.
- The headers `X-Fence-Read`, `X-Fence-Hide`, `X-Fence-Net` and
  `X-Fence-Loopback` (or their `KM_X_FENCE_*` environment variables set by an
  outer wrapper) add to `files.read`, `files.hide`, `net.allow` and
  `net.loopback`. No header makes anything writable.
- On stdout, before the command's first output, fence emits an `x-fence.start`
  event (`text`, `box`, `policy`, `ledger`, `net_allow`, `loopback`,
  `landlock`, `landlock_abi`, `seccomp`, `learn`, `sockets_hidden`), and after
  its last an `x-fence.end` event (`text`, `allowed`, `denied`, `would_deny`,
  `refused`, and in learn mode `proposal`). Refusals arrive as `stderr` events.

## What it does not protect against

- **Allowed hosts are allowed for anything.** A model API reached through
  the proxy can carry whatever the agent puts into a request. The proxy
  checks host and port, not content.
- **Kept variables are visible to every command in the box**, an API key
  included. Keeping a key out of the box requires an external proxy that
  injects it outside the sandbox, reached through `net.loopback`.
- **Everything the box shows is readable**: the machine outside the emptied
  directories, other users' readable files, `/sys`. Empty or hide what
  matters.
- **Sockets fence cannot list are not hidden** (in a directory without read
  permission), and with Landlock below ABI 9 nothing else stops a connection
  to them.
- **The filter and Landlock hold for the command, not for fence**: the
  proxy and bubblewrap's own setup run outside them, as the user.
- **A kernel bug** in namespaces, Landlock or seccomp is a way out; the filter
  narrows that surface, it does not close it.

## Requirements

Linux with unprivileged user namespaces, bubblewrap on `PATH`, and for learn
mode strace. Checked on 2026-11-12 with Linux 7.0 (Landlock ABI 8),
bubblewrap 0.11.1, strace 6.19, Claude Code as installed then: its requests
go through the proxy (`HTTPS_PROXY`), its telemetry host
(`http-intake.logs.us5.datadoghq.com`) is refused unless allowed.

On macOS (checked to compile for `aarch64-apple-darwin` on 19 November
2026) fence builds without the box: `fence proxy` and `fence propose` work
as on Linux, and `run`, `doctor` and `enter` end with 2 and say that the
box needs Linux. The proxy is what a microVM's egress needs there; its
policy files are checked as on Linux, `syscalls.allow` included.

## Building and testing

```sh
cargo test --locked --release --manifest-path fence/Cargo.toml
```

fence is a package of its own, outside the root workspace (`exclude`): it
builds serde_json with `preserve_order`. `tests/box.rs` builds real boxes
(files, environment, network through the proxy, loopback ports, the syscall
filter, hidden sockets, exit statuses, wrapper mode, learn mode);
`tests/proxy.rs` tests `fence proxy` over a Unix socket without network.
Without bubblewrap or user namespaces the box tests pass over the box.
