# A copy prepared by room 0.5.0

This is a copy as it lay in a service's registry after its preparation and one
start and stop. Its records name their paths below `/fixture`, which a test
replaces with a directory of its own. `contracts/room-prepared-1.md` says what
it holds room to.

## How it was made

It was made once, on 2026-11-19, by a one-off program that is not kept:

1. room's `prepare` prepared the copy. That was the code of 0.6.0, whose
   preparation is unchanged since 0.5.0.
2. The definition is `projects/sample` with an Alpine image at a digest, a
   container variable, a forwarded port and a `postCreateCommand`.
3. The caller had kai's shape:
   - the fields `ide_bundle`, `editor_commit`, `code` and `extension`;
   - the files `.env` and `kai.toml`;
   - an `editor.sqfs` layer;
   - kai's PATH entry and bootstrap lines;
   - a small access set.
4. The runtime configuration had the layout of kai-desktop's installation:
   - libkrun's library, kernel, initramfs and worker, the four e2fsprogs
     programs and fence lie in `state/runtime/<manifest digest>/`, under the
     digest of payload 0.3.0's manifest;
   - the egress grant was `example.com:443`.

   The files were Linux builds. Their names and digests stand for the
   payload's; no test reads them.
5. Then `microvm::workspace` 0.5.0 created the workspace, started it once
   with the grant and stopped it, on a stand-in for libkrun
   (`src/prepare/standin.rs`). The state in `workspace/states/` is the
   stand-in's text, not a file system.

## What was left out

- the image, `access.sqfs` and `editor.sqfs`, which are large;
- the workspace's locks, log and empty directories;
- the private keys `inputs/host-key` and `inputs/client-key`. No test reads
  them; `/job/host-key` is the one pinned input missing here.
