# A cloned repository: room-clone/1

A clone is a public GitHub repository fetched in a microVM of its own into
a directory whose tree preparation imports as a project, with its `.git`
(`room::clone`, feature `clone`; the command `room clone`). Other programs
(kai) prepare workspaces from it, so its directory and record are a
contract.

## Input

- **URL**: `https://github.com/<owner>/<name>`, with or without `.git` and a
  trailing slash. Nothing else is cloned: no other host, scheme, user
  information, query or path below the repository. The owner is letters,
  digits and inner hyphens (at most 39), the name letters, digits, `.`, `_`
  and `-` (at most 100, not `.` or `..`). The record names it as
  `https://github.com/<owner>/<name>.git`.
- **Reference** (optional): a branch, tag or commit, of `A-Z a-z 0-9 . _ /
  -`, at most 255 bytes, not starting with `-`, `/` or `.`, not ending with
  `/`, `.` or `.lock`, without `..`, `//` or `/.`. Without one the clone
  takes the default branch (`HEAD`).

## The clone run

One microVM run on the image of `images/git.Dockerfile` (Debian bookworm at
a pinned digest, git and CA certificates from snapshot.debian.org), built
once into the image cache the caller names. 2 processors, 1024 MiB, a
2048 MiB job drive, ten minutes. Its one way out is an egress to
`github.com:443`; it holds no token, so a private repository fails, and
the error says that a missing or private repository is not cloned. As user
1000 (git refuses a tree another user owns), in an empty tree at
`/job/tree`, with `GIT_TERMINAL_PROMPT=0` and no system configuration, it:

1. `git init --template=` (no hooks, no sample files), default branch `main`;
2. adds the remote `origin` with the URL;
3. `git fetch --depth 1 --no-tags origin <reference>` with
   `transfer.fsckObjects=true`, `core.hooksPath=/dev/null`, and every
   protocol but HTTPS refused;
4. checks out `FETCH_HEAD` detached, hooks off;
5. prints `room-head <commit> <tree>`, the commit and its tree object.

Submodules and Git LFS objects are not fetched. The tree comes back as the
run's tree output, within microvm's tree bounds (4096 entries, 256 MiB,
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
