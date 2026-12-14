# Cloned repositories & sync packs: room-clone/1, room-clone/2, room-sync-pack/1

A clone is one or more public HTTPS Git repositories (GitHub, GitLab including
nested subgroups, Codeberg, Bitbucket, or any public self-hosted HTTPS Git
server) fetched in a microVM of its own into a directory whose tree preparation
imports as a project, with each repository's `.git` (`room::clone`, feature
`clone`; the command `room clone`). Other programs (kai) prepare workspaces
from it and sync branches or commits later via offline-preserving sync packs
(`room-sync-pack/1`), so these directories and records are contracts.

## Input

- **URL**: `https://<host>[:<port>]/<namespace...>/<name>`, with or without
  `.git` and a trailing slash, and nothing else: no credentials (`@`), query
  (`?`), fragment (`#`), percent escapes (`%`), backslashes, whitespace or
  control characters.
  - `<host>` must be a valid public ASCII DNS domain (at least two labels,
    valid RFC labels, IANA alphabetic or `xn--` TLD; IPv4/IPv6 literals,
    shorthand/octal/hex IPv4 forms, and local/internal TLDs such as
    `.localhost`, `.local`, `.internal`, `.lan`, `.arpa` are refused).
  - For `github.com:443`, the path must be exactly `<owner>/<name>` (GitHub
    owner/name rules). For other hosts, 2 to 20 path segments are allowed
    (supporting GitLab nested subgroups); segments equal to `.`, `..`, `-` or
    starting with `-` (including GitLab web routes such as `/-/tree/...`) are
    refused.
  - The canonical URL is `https://<host>[:<port>]/<namespace...>/<name>.git`
    (omitting `:443`).
- **Reference** (optional): a branch, tag or commit, of `A-Z a-z 0-9 . _ /
  -`, at most 255 bytes, not starting with `-`, `/` or `.`, not ending with
  `/`, `.` or `.lock`, without `..`, `//` or `/.`. Without one the clone
  takes the default branch (`HEAD`).
- **Multi-repository layout (`room-clone/2`)**: 1 to 16 repositories may be
  cloned in one microVM run. A single repository without an explicit `path`
  stays at the workspace root (`room-clone/1`). Multiple repositories (or a
  single repository with an explicit `path`) are placed in validated,
  non-overlapping relative subdirectories (defaulting to each repository's
  `name`), refusing names excluded by `room-clone-import/1` (such as `build`,
  `dist`, `target`, `node_modules`) unless aliased.

## The clone run

One microVM run on the image of `images/git.Dockerfile` (Debian bookworm at
a pinned digest, git and CA certificates from snapshot.debian.org), built
once into the image cache the caller names. 2 processors, 1024 MiB, a sparse
job drive (`2048` MiB for single-repo, scaled up to `8192` MiB for multi-repo),
ten minutes (scaled up to 30 minutes for multi-repo). Its only way out is an
egress allowlist derived dynamically from the validated `<host>:<port>` of each
requested repository (plus optional public `allow_hosts`); it holds no token,
so a private repository fails cleanly. As user 1000 (git refuses a tree another
user owns), in an empty tree at `/job/tree`, with `GIT_TERMINAL_PROMPT=0` and
no system configuration, for each repository it:

1. `git init --template=` (no hooks, no sample files), default branch `main`;
2. adds the remote `origin` with the URL;
3. `git fetch --depth 1 --no-tags origin <reference>` with
   `transfer.fsckObjects=true`, `core.hooksPath=/dev/null`, and every
   protocol but HTTPS refused;
4. checks out `FETCH_HEAD` detached, hooks off;
5. prints `room-head <commit> <tree>`, the commit and its tree object.

Submodules and Git LFS objects are not fetched. The tree comes back as the
run's tree output, within microvm's tree bounds (65536 entries, 256 MiB,
which room's import has too).

## The directory

```text
<destination>/
  clone.json   the record, mode 0600
  tree/        the checked-out files and .git
  run/         the clone run's directory: spec, result, streams
```

`<destination>` must not exist. Everything is made in
`.<name>.partial-<nonce>` beside it and renamed onto it only after the
record is written and flushed, so a directory with that name is a whole
clone. A clone whose run failed leaves its partial directory, with the
run, as evidence, and no record; its error names the run directory. A run
that could not start leaves nothing.

## The record

```json
{
  "format": "room-clone/1",
  "origin": {
    "url": "https://github.com/owner/name.git",
    "reference": "main",
    "commit": "1111111111111111111111111111111111111111",
    "tree": "2222222222222222222222222222222222222222"
  },
  "tree_sha256": "<64 hex>",
  "submodules": false
}
```

- `origin.reference` is absent for the default branch. `commit` and `tree`
  are what the run printed (40 or 64 lowercase hex); the host does not
  recompute them.
- `tree_sha256` is `microvm::tree::identify` of `tree/`, `.git` included,
  equal to the digest the run returned for its tree output. A reader
  (`Clone::read`) re-identifies the tree and refuses a mismatch: a clone is
  not edited in place; work happens in the workspace prepared from it.
- `submodules` says whether `tree/.gitmodules` exists.

## Through the service

`room-service-rpc/1`'s `source.clone` runs the same clone in the service, into
its registry, and registers the tree as a project with its origin; see that
contract.

## Preparing from a clone

`room::prepare::prepare` takes the clone's `tree/` as the project and its
`origin`. With an origin, the tree must have a `.git`, and:

- the import receipt (`import.json`) has the policy `room-clone-import/1`
  and the origin; it is the shared exclusion list without `.git`, so the
  clone's `.git` is imported and secrets, dependencies and build output
  are still left out (a directory's policy is `room-import/2`, which also leaves out what its `.gitignore` files ignore). A
  symbolic link is kept as a link when its target is relative and stays
  inside the tree (counted in the receipt's `links`, hashed as the path, a
  NUL, `l:`, the target and a newline); any other link is refused. A
  directory's import refuses every link and names it;
- the prepared record has the origin;
- the workspace's exclusion list, which check-in and capture use, is the
  same list without `.git`, so commits made in the workspace are kept.

The exclusions match one name at every depth, inside `.git` too: a branch
or tag named like an excluded name (`build`, `dist`, `target`, …) is
dropped from `.git/refs` at check-in.

## Offline-preserving sync packs (`room-sync-pack/1`)

`room::clone::fetch_sync` / `fetch_sync_with` runs the same `room-git` image
with egress restricted to the target repository's `<host>:<port>` (plus any
explicit `allow_hosts`), fetches the target reference (shallow `--depth N` by
default, or full history when `depth` is `None`), repacks objects, strips hooks
and upstream remotes into a sanitized minimal bare repository (`fetch.git`),
and writes `sync.tar` alongside `sync.json` (`room-sync-pack/1`, carrying the
resolved `origin`, `depth`, `archive_sha256`, and `bytes`). Callers stream
`sync.tar` into an offline workspace and fetch from it with
`git fetch --update-shallow --no-tags file://<tmp>/fetch.git +refs/kai/sync:refs/kai/sync`
with `transfer.fsckObjects=true` and `core.hooksPath=/dev/null`, preserving
strict offline workspace isolation.

## Verification

Run on 2026-11-18 on libkrun against GitHub: the default branch of a small
repository, a tag of a larger one (220 files, the tag's peeled commit) and
a commit by its sha came back with their `.git`, no hooks, `origin` set
and one connection through the egress; a missing repository failed with
the message above. Preparing a workspace from a clone is not run yet: no
program passes an origin to preparation so far.

`room::clone`'s tests check the URL and reference rules, that the recipe
keeps microvm's image rules, the run's spec (egress, tree output,
arguments), the script itself run with the host's git against a local
repository (the default branch, a tag, a branch and a commit; no hooks;
`origin`; depth 1; `file://` refused unless the test allows it), the record
and its read-back, and every way a run's result is refused. `room::import`'s
tests check that a clone keeps its `.git` and a directory does not. No test
boots a VM or reaches the network.
