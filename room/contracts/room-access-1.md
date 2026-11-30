# The access runtime: room-access/1

A room-hosted service (`room serve`) gives every workspace an SSH way in. The
guest files of that access layer (shell tools, `sshd` and the libraries they
need) are listed in one pinned JSON file:

```json
{
  "format": "room-access/1",
  "files": [
    {"guest_path": "/usr/sbin/sshd", "artifact": {"path": "/abs/sshd", "sha256": "…"}}
  ]
}
```

- `files` are microvm `GuestFile`s: an absolute guest path and a pinned host
  file. `/bin`, `/lib` and `/lib64` paths land under `/usr`. The same guest path
  twice must hold the same bytes.
- `/usr/sbin/sshd` must be among them, a 64-bit ELF program for the
  host's guests (x86-64 on x86_64 hosts, arm64 on arm64 hosts); another is
  refused when the file is read. The guest bootstrap also runs `sh`,
  `awk`, `chmod`, `chown`, `mkdir`, `mv`, `printf` and `timeout`, and
  `setpriv` from the image.
- The file itself is pinned in the service's runtime configuration beside the
  runtime's fields, as `access: {path, sha256}`; nothing else may be there.

The service packs these files into one read-only squashfs layer per prepared
copy (`access.sqfs`), below the copy's state. A host that embeds the service
(kai) may hand the same files over through `room::prepare::Caller` instead.

## Making a file set

`room/tools/access.py` builds one for guests of either architecture from a
pinned Debian bookworm container, not from the machine it runs on:

```sh
python3 -I room/tools/access.py build --arch amd64|arm64 [--library NAME]... [--terminal PREFIX] NEW_DIRECTORY
python3 -I room/tools/access.py check DIRECTORY
```

- The base image is named by the digest of the architecture's own image, and
  the packages come from snapshot.debian.org at one moment, so the same
  command makes the same files on any machine with Docker. The architecture
  the machine does not have runs under Docker's emulation.
- The files are a fixed list of tools (`sshd`, `ssh-keygen`, the shells,
  coreutils, `git`, `rg`, `curl` and others) and every library they name,
  found by reading ELF headers (the interpreter and `NEEDED`), never by
  running a collected program. A library a tool only loads at run time,
  and data files such as git's templates, are not part of the set.
- `--library NAME` adds a library no tool names, and what it names in turn:
  for the programs a host puts into a layer of its own, an editor's server
  say, which find their libraries in this set. `NAME` is what such a
  program's ELF header asks for (`libstdc++.so.6`); one the container does
  not have is refused.
- `--terminal PREFIX` adds a terminal whose shells outlive a connection,
  under a directory of its own (not under `/usr`, `/bin`, `/lib` or `/etc`),
  so that an image's own tmux is not shadowed: `PREFIX/bin/tmux` (its
  libraries go with the others), compiled terminfo entries under
  `PREFIX/terminfo/<first letter>/<name>` (`tmux-256color`, `tmux`,
  `xterm-256color`, `xterm` and `screen-256color` required; `xterm-kitty`,
  `alacritty`, `foot` and `wezterm` where Debian has them, else listed as
  skipped), and glibc's C.UTF-8 `LC_CTYPE` under
  `PREFIX/locale/C.utf8/LC_CTYPE`, which tmux needs to start and which has
  to come from the set's own glibc. Without `--terminal` the set is as
  before, byte for byte.
- `NEW_DIRECTORY` gets `files/<guest path>`, `access.json` (the
  `room-access/1` file, whose pin `build` prints) and `build.json`. It must
  not exist, and it stays where it was built: `access.json` names its files
  by absolute path.
- `check` holds a directory to its own records without Docker or a network:
  every file has its pinned bytes and is an ELF file of the architecture, but
  the data files `build.json` lists.

## A set built once, handed out

```sh
python3 -I room/tools/access.py pack DIRECTORY NEW_ARCHIVE
python3 -I room/tools/access.py place [--files-sha256 HEX] ARCHIVE NEW_DIRECTORY
```

- `pack` writes a checked directory as one archive (tar, gzip): `build.json`
  and `files/`. It leaves out `access.json` and `build.json`'s
  `access_sha256`, which name where the set lies, so the same set gives the
  same bytes wherever it lies and whoever packs it.
- `place` takes only `build.json` and regular files under `files/` from such
  an archive, checks each against `build.json`, and the set against
  `--files-sha256` when given; then it writes `access.json` and
  `access_sha256` for where the directory lies. The directory is then as
  `check` wants it; nothing is left when it fails.
- The workflow `access-set` (started by hand, once per room version) builds
  the set for both architectures on GitHub's runners, each natively, and
  publishes the archives, their build records and `SHA256SUMS` as the
  pre-release `room-access-<version>`, whose notes give each set's
  `files_sha256`. A machine without Docker downloads an archive and places it
  with that digest.

The files overlay an environment's image at the same paths, and they win.
That is consistent only for an image of the same Debian release; a tool or
library of the set replaces the image's own of the same path in any other.

`build.json` (`room-access-build/1`) records what a set was made from:

| Field | Meaning |
| --- | --- |
| `format` | `"room-access-build/1"` |
| `arch`, `platform` | `amd64` or `arm64`, and Docker's platform |
| `image` | the base image, by digest |
| `snapshot` | the moment of snapshot.debian.org |
| `packages` | the installed packages that hold the tools, with their versions |
| `tools` | the guest paths asked for |
| `libraries` | the libraries asked for with `--library`, by name |
| `terminal`, `data` | with `--terminal` only: the prefix, and the guest paths of the data files (terminfo entries, the locale), which are not programs |
| `skipped` | optional tools the release does not have, and optional terminfo entries as `terminfo:<name>` |
| `files` | each file: `guest_path`, `from` (the file in the container it was copied from, links resolved), `bytes`, `sha256` |
| `files_sha256` | one digest of the set wherever it lies: SHA-256 over `<guest path> NUL <sha256> LF` of every file, in the order of the paths |
| `access_sha256` | the SHA-256 of `access.json`, which names absolute paths and so differs with the directory |
