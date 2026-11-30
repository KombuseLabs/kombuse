# kombuse-tauron

Frontend packages for [Tauri](https://tauri.app) 2 shells. A Tauri app
embeds its web frontend at build time; with this library the native shell
and the web frontend are released apart. The shell serves an installed
frontend package from disk when one is active and usable, otherwise the
frontend it was built with, and installs newer packages from a package feed
in the background. A new package is used from the next start.

The library is `tauron` (`tauron = { package = "kombuse-tauron", ... }`).

## Serving a frontend

```rust,ignore
use tauron::{Frontends, Versions, frontend};

let mut context = tauri::generate_context!();
let versions = Versions::parse(env!("CARGO_PKG_VERSION"), EMBEDDED_FRONTEND_VERSION)?;
let frontends = Frontends::new(&context.config().identifier, versions)
    .require(["pages/settings/index.html"]); // optional: files every package must hold
let selection = frontends.select(std::env::var_os("MY_FRONTEND_DIR").map(Into::into));
let served = frontend::install(&mut context, &selection, false);
```

`frontend::install` replaces the asset provider of the generated `Context`
and keeps the generated assets as the fallback. The webview keeps its
origin (`tauri://localhost`), so IPC and capabilities are unchanged, and
everything that reads assets through Tauri reads the selected frontend: the
default protocol, `AppHandle::asset_resolver()`, and an app's own URI scheme
handler built on either. `served.get(key)` is an exact look-up for such a
handler: a missing file is `None`, never `index.html`.

`Selection` serializes as `{"source":"embedded","version":"…"}` or
`{"source":"installed","version":"…","path":"…"}`, for a UI that shows which
frontend runs.

### Layout and selection

```text
<data_dir>/<identifier>/
  rollout.json       {"bucket": 37}            (updater, shell)
  frontends/
    active.json      {"version":"0.3.0","confirmed":false,"starts":1,"previous":"0.2.0"}
    bad.json         {"versions":["0.2.5"]}
    .lock
    0.3.0/
      manifest.json
      index.html
      assets/…
    0.2.0/…
```

`<data_dir>` is the platform's data directory (`~/.local/share` on Linux,
`~/Library/Application Support` on macOS), the base of Tauri's
`app_data_dir()`. `Frontends::select` takes the override directory if one
is given, else the version `active.json` names, and serves it only if
`Frontends::accept` does:

- `manifest.json` is readable and its `entry` (default `index.html`) exists;
- every file passed to `require` exists;
- `version` is semver and not older than the embedded frontend;
- `minShellVersion`, if present, is not newer than the shell.

Anything else falls back to the version active before (`previous`), then
to the embedded frontend, and logs why.

### Probation and rollback

A package the updater installs is on probation (`"confirmed": false`) until
the UI it serves calls `Selection::confirm()`, through a command the page
invokes once it has rendered:

```rust,ignore
#[tauri::command]
async fn frontend_ready(selection: tauri::State<'_, Selection>) -> Result<(), String> {
    selection.confirm().map(|_| ())
}
```

`select` counts the starts of an unconfirmed package. After two starts
without a confirmation (`MAX_UNCONFIRMED_STARTS`) the third marks it bad in
`bad.json` and makes `previous` active, or none, so the embedded frontend
runs. A bad version is never served or installed again. An `active.json`
without `confirmed` (written by 0.2) counts as confirmed.

`select` writes only when it gets the directory's lock at once; installs,
rollbacks and `confirm` take it too, so two instances never write at the
same time. `confirm` waits for the lock: call it off the main thread.

### Package manifest

```json
{
  "name": "my-frontend",
  "version": "0.2.0",
  "minShellVersion": "0.1.0",
  "entry": "index.html"
}
```

Other fields are ignored, so the same file can carry what a feed needs
(`author`, `type`, `channel`, …).

## Updates from a feed

The default feature `updater` (HTTP client, TLS, tar.gz). Without it
(`default-features = false`) the crate only selects and serves packages.

```rust,ignore
use tauron::updater::{self, State, Updater};

let updater = Updater::new("me/my-frontend", "https://feed.example", frontends)
    .trust(FRONTEND_PUBLIC_KEY)?; // once per key; any of them verifies
let state = State::new(updater, &selection);
tauri::Builder::default()
    .manage(selection)
    .manage(state)
    .setup(|app| { updater::spawn(app.handle()); Ok(()) })
```

The feed is an HTTP API:

- `GET <feed>/api/pkg/<author>/<name>/versions` returns
  `{"versions":[{"version","channel","checksum":"sha256:…","archive_size","signature","yanked","rollout","download_url","manifest":{"minShellVersion"}}]}`;
  404 means the package is not published there. `yanked` (default false)
  withdraws a version; `rollout` (0–100, default all) is the share of
  installations that get it.
- `download_url`, relative to the feed or absolute on the feed's origin (or
  one added with `Updater::allow_origin`), returns the package as a
  `.tar.gz` with `manifest.json` at its root.

The feed and every download use HTTPS; plain HTTP is accepted only to this
machine (`localhost`, loopback addresses), for a test feed. Redirects from
an HTTPS feed stay on HTTPS.

`updater::spawn` runs one check on a thread of its own and does nothing
while one runs. It takes the newest version on the `stable` channel (or
without a channel), without a pre-release, above both the running and the
embedded frontend, whose `minShellVersion` the shell meets, leaving out
versions that are yanked, marked bad, or whose rollout does not reach this
installation. Then it:

1. downloads at most 100 MiB and compares the SHA-256 with the feed's
   checksum;
2. verifies `signature` with the keys passed to `Updater::trust` (see
   [Signing packages](#signing-packages)); without a key nothing is
   installed, unless the app called `Updater::allow_unsigned()` (tests and
   development feeds only);
3. extracts regular files and directories only: no links, nothing outside
   the target, at most 20 000 entries, paths of at most 512 bytes and 32
   levels;
4. checks that the manifest names the package (`name` is the part after
   `/`) and the feed's version, and accepts the result like any installed
   package;
5. syncs the files, renames the directory into place and writes
   `active.json` (synced temporary file, rename), on probation, with the
   confirmed version it replaces as `previous`.

Steps 3–5 hold the directory's lock. The running version, the active one,
`previous` and `keep_inactive` (default 2) older ones stay installed.

When the active version is yanked on the feed, the check marks it bad and
makes `previous` (or the embedded frontend) active: `yanked`.

When the newest version needs a newer shell and nothing older was
installed, the status is `needs-shell`.

Progress is the managed `State` (`state.status()`) and the event
`frontend-update`, both a `Status`:
`{"state":"idle"|"disabled"|"checking"|"up-to-date"}`,
`{"state":"downloading"|"ready"|"via-shell","version":"…"}`,
`{"state":"needs-shell","version":"…","minShellVersion":"…"}`,
`{"state":"yanked","version":"…","fallback":"…"}` or
`{"state":"failed","error":"…"}` (`via-shell` only from `updates`, below).
`updater::disable` records that checks are turned off. `Status` is
`#[non_exhaustive]`; a UI treats an unknown `state` like `idle`.

## Shell updates

The feature `shell` builds on
[tauri-plugin-updater](https://crates.io/crates/tauri-plugin-updater). The
app registers the plugin and configures its endpoints and minisign public
key as usual; the plugin checks the signature. `shell::check` looks for a
newer shell and keeps it; `shell::install` downloads and installs it,
and is the app's call after the user agreed. Neither opens a dialog nor
restarts the app: the new shell runs from the next start.

A shell release names the frontend it embeds in its `update.json`, as an
extra field the plugin ignores:

```json
{ "version": "0.4.0", "frontendVersion": "0.6.0", "notes": "…", "platforms": { … } }
```

It may carry `"rollout": 0–100`: an installation outside that share sees no
update (same bucket as the frontends). `shell::State::endpoint` and
`updates::State::shell_endpoint` accept HTTPS, or HTTP to this machine.

`shell::State` and the event `shell-update` carry a `ShellStatus`:
`{"state":"idle"|"disabled"|"checking"|"up-to-date"|"no-build"}`,
`{"state":"available","version":"…","frontendVersion"?:"…","notes"?:"…"}`,
`{"state":"downloading","version":"…","received":n,"total"?:n}`,
`{"state":"installed","version":"…"}` or `{"state":"failed","error":"…"}`.
A release whose `platforms` names no build for this system is reported as
`no-build` (since 0.4.0; `up-to-date` before), not as a failure: a feed may
serve one platform only, and the shell stays as it is. `ShellStatus` is
`#[non_exhaustive]`; a UI treats an unknown `state` like `idle`.

## Both, coordinated

With `updater` and `shell`, `tauron::updates` is one state for both:

```rust,ignore
use tauron::updates;

let state = updates::State::new(Updater::new("me/my-frontend", feed, frontends), &selection);
tauri::Builder::default()
    .plugin(tauri_plugin_updater::Builder::new().build())
    .manage(state)
    .setup(|app| { updates::check(app.handle()); Ok(()) })
// later, after the user agreed: updates::install_shell(app)
```

`updates::check` asks for a shell first, then for a frontend:

1. If a shell update is available and the frontend it embeds is not
   older than the newest frontend on the feed, no frontend is downloaded
   (`via-shell`).
2. A frontend that needs a newer shell is `needs-shell`. Once
   `updates::install_shell` has installed the new shell, the newest
   frontend that shell can run is installed against it and activated, so
   the next start brings both. If the old shell starts instead, it refuses
   that package and serves its embedded frontend.
3. Otherwise the frontend is updated as `updater::spawn` does.

`updates::State` (`state.updates()`) and the event `updates` carry

```json
{ "shell": ShellStatus, "frontend": Status, "restartNeeded": false }
```

`restartNeeded` is true once a new frontend is ready, a yanked one was
rolled back, or a new shell is installed. A yanked frontend is rolled back
even when the pending shell update brings a newer one. Checks run only when the app calls `updates::check` (at start,
from a menu); the crate keeps no timer.

## Staged rollouts

A release with `rollout: n` reaches the installations whose bucket is below
`n`. Each installation draws its bucket (0–99) once and keeps it in
`<data_dir>/<identifier>/rollout.json`; it never leaves the machine. Raising
`n` keeps the installations that had the release and adds others; `0` stops
it for everyone who does not have it yet, and `yanked` takes it back.

## Signing packages

A package is signed with [minisign](https://jedisct1.github.io/minisign/)
(or a compatible tool such as rsign2). The trusted comment names the package
and the version as `key:value` tokens; other tokens are ignored:

```sh
minisign -S -s frontend.key -m my-frontend-0.7.0.tar.gz \
  -t "package:me/my-frontend version:0.7.0"
base64 -w0 my-frontend-0.7.0.tar.gz.minisig   # the feed entry's "signature"
```

The signature covers the trusted comment, so a valid signature of another
package or version is refused. `Updater::trust` takes the public key in the
form `tauri signer generate` prints (base64 of the key file), as the key
file's text, or as its `RW…` line. Several keys may be trusted at once: ship
the new key in a shell, then sign with it.

## Limits

- A signature proves who released a package, not that it works: a broken
  package runs until its UI fails to confirm and is rolled back on a later
  start.
- The feed's `yanked` and `rollout` are not signed: whoever controls the
  feed can withdraw a version or hold one back, never ship one.
- Content Security Policy hashes computed at build time do not apply to
  files from disk; a shell that serves packages sets no CSP in its config,
  or sets one per response in its own protocol.
- A new package is used from the next start; the running UI is never
  swapped.
- No free-space check before extracting: a failed extraction removes its
  temporary directory, and `active.json` is replaced atomically.
- Pruning keeps the version this process runs. A second instance of the
  same app that still serves an older version can lose its files when
  more than `keep_inactive` newer versions arrive.
- `Selection::Installed` carries the package's absolute path; a UI that
  shows it shows a path in the user's home directory.
- With `updater` and `shell` both HTTP clients are linked: ureq for the
  feed, reqwest inside the plugin.
- Tested on Linux. macOS uses the same paths through `dirs`; Windows is not
  tested.

Logging goes through the `log` crate; the app decides where it goes.

## Licence

MIT
