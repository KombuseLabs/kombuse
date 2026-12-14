"""The access runtime of a room-hosted service (`room-access/1`), built from a pinned Debian container.

usage: python3 -I room/tools/access.py build --arch amd64|arm64 [--library NAME]... [--terminal PREFIX] NEW_DIRECTORY
       python3 -I room/tools/access.py check DIRECTORY
       python3 -I room/tools/access.py pack DIRECTORY NEW_ARCHIVE
       python3 -I room/tools/access.py place [--files-sha256 HEX] ARCHIVE NEW_DIRECTORY

  build   the access layer's guest files for guests of one architecture: the
          tools of TOOLS, taken from the packages of PACKAGES in a Debian
          bookworm container, and every library they name. Writes
          NEW_DIRECTORY/files/<guest path>, NEW_DIRECTORY/access.json (the
          `room-access/1` file a runtime configuration pins as `access`) and
          NEW_DIRECTORY/build.json (what it was made from), and prints the
          pin of access.json and `files_sha256`, one digest of the set that
          is the same wherever it was built. NEW_DIRECTORY must not exist;
          nothing is left when it fails. `--library NAME` adds a library no
          tool names, and what it names in turn, for programs a host puts
          into a layer of its own (an editor's server, say): NAME is what
          such a program's ELF header asks for, `libstdc++.so.6`.
          `--terminal PREFIX` adds a terminal that keeps shells alive across
          connections, under a directory of its own so that an image's own
          tmux is not shadowed: PREFIX/bin/tmux with its libraries (in the
          set's library directory, like every other), the compiled terminfo
          entries of TERMINFO_REQUIRED and, where Debian has them, of
          TERMINFO_OPTIONAL under PREFIX/terminfo/<first letter>/<name>, and
          glibc's C.UTF-8 LC_CTYPE under PREFIX/locale/C.utf8/, which tmux
          needs and which has to come from the set's own glibc. These are
          data files, not programs; build.json lists them under `data`.
  check   an existing directory against its own records: every file has its
          pinned bytes and is a program or library for the architecture, but
          the data files build.json lists.
          Needs neither Docker nor a network.
  pack    a checked directory into one archive (tar, gzip): build.json and
          files/, not access.json, which names the directory, nor
          build.json's `access_sha256`, which is its digest. The same set
          gives the same bytes wherever it lies; this is how a set built once
          is handed out (a release asset).
  place   such an archive into NEW_DIRECTORY: only build.json and files/,
          regular files, each checked against build.json, the set against
          `--files-sha256` when given; then access.json is written for
          where it lies, build.json's `access_sha256` with it, and the
          directory is as `check` wants it. Nothing is left when it fails.

Why a container and not the machine it runs on: the files overlay an
environment's image at the same paths, so their release has to be the
image's. The base image is named by digest (IMAGES) and the packages come from
snapshot.debian.org at one moment (SNAPSHOT), so that the same command makes
the same files on any machine with Docker, for either architecture; the other
architecture runs under Docker's emulation, which only has to run apt and
readelf.

The libraries are found by reading ELF headers (`readelf -l` for the
interpreter, `readelf -d` for NEEDED), never by running a collected program
or `ldd`. A library a tool only loads at run time is not found that way and
is not part of the set.

`build` needs Docker and a network (the image, snapshot.debian.org). It starts
no VM. access.json names its files by absolute path, so the directory stays
where it was built.
"""

import argparse
import gzip
import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

ACCESS_FORMAT = "room-access/1"
BUILD_FORMAT = "room-access-build/1"

# debian:bookworm at the index
# sha256:268fb24c39bca92d326dd83ea3abebe4a3f7751c804ffef23bb6d857dd343ff8,
# named per architecture by the digest of that architecture's own image: a
# Docker that keeps one image per digest cannot hold both under the index's.
IMAGES = {
    "amd64": "debian@sha256:366a6da5efcceffbaa19c560a101b97b87a1a9664eeeac8bc3d24395ddbf14f3",
    "arm64": "debian@sha256:b8dee49b29a16c89f0781356ccb07cbf6c5195dace2e6e1b6a42f4c9af1e55fa",
}
# The moment of snapshot.debian.org the packages are taken at.
SNAPSHOT = "20261118T000000Z"

# What installs the tools. binutils is for readelf and is not collected.
PACKAGES = """
bash dash coreutils findutils grep sed tar gzip mawk procps util-linux libc-bin
git ripgrep curl openssh-server openssh-client
""".split()

# The guest files of the access layer, by guest path: sshd, the shell tools a
# session and an editor's remote side expect, and git (including its exec-path
# multicall binaries under /usr/lib/git-core so /usr/bin/git never invokes a
# mismatched base-image git-core binary on fetch/maintenance).
TOOLS = """
/bin/bash /bin/sh /bin/tar /bin/gzip
/usr/bin/git /usr/bin/git-upload-pack /usr/bin/git-receive-pack
/usr/lib/git-core/git /usr/lib/git-core/git-upload-pack /usr/lib/git-core/git-receive-pack
/usr/bin/rg
/usr/bin/env /usr/bin/cat /usr/bin/mkdir /usr/bin/rm /usr/bin/cp /usr/bin/mv
/usr/bin/chmod /usr/bin/stat /usr/bin/head /usr/bin/tail /usr/bin/wc
/usr/bin/sort /usr/bin/cut /usr/bin/sleep /usr/bin/timeout /usr/bin/mktemp
/usr/bin/touch /usr/bin/readlink /usr/bin/basename /usr/bin/dirname
/usr/bin/tr /usr/bin/find /usr/bin/xargs /usr/bin/grep /usr/bin/sed
/usr/bin/tar /usr/bin/gzip /usr/bin/uname /usr/bin/id /usr/bin/date
/usr/bin/ln /usr/bin/ps /usr/bin/awk /usr/bin/getconf /usr/bin/flock
/usr/bin/kill /usr/bin/printf /usr/bin/curl /usr/bin/ls
/usr/sbin/sshd /usr/bin/ssh-keygen
""".split()

# What installs the terminal (`--terminal`): tmux, and the terminfo entries
# beyond ncurses-base's few.
TERMINAL_PACKAGES = "tmux ncurses-base ncurses-term".split()
# The terminfo entries a terminal has to bring: tmux's own, and the ones a
# client falls back to.
TERMINFO_REQUIRED = "tmux-256color tmux xterm-256color xterm screen-256color".split()
# Common outer terminals, taken where Debian has them.
TERMINFO_OPTIONAL = "xterm-kitty alacritty foot wezterm".split()

# Parts of sshd that newer OpenSSH releases keep in programs of their own;
# taken where the release has them.
OPTIONAL = """
/usr/lib/openssh/sshd-auth /usr/lib/openssh/sshd-session
""".split()

# Docker's platform, Debian's library directory and the ELF machine number.
ARCHITECTURES = {
    "amd64": ("linux/amd64", "x86_64-linux-gnu", 62),
    "arm64": ("linux/arm64", "aarch64-linux-gnu", 183),
}

MAX_FILES = 512
MAX_FILE_BYTES = 256 * 1024 * 1024

# Runs in the container, as root, with TOOLS, OPTIONAL, LIBRARIES, PACKAGES,
# TRIPLET, SNAPSHOT, HOST_UID and HOST_GID in its environment, and TERMINAL
# (the prefix, empty without one), TERMINFO_REQUIRED and TERMINFO_OPTIONAL.
# Writes /out/data.txt (the data files' guest paths) besides
# /out/files/<guest path>, /out/files.tsv (guest path, the file it was copied
# from), /out/packages.tsv and /out/skipped.txt. Whatever it wrote is the
# caller's when it ends, however it ends: with a Docker that runs as root on
# the host the files would otherwise be root's there, and the caller could not
# remove them.
COLLECT = r"""
set -eu
trap 'chown -R "$HOST_UID:$HOST_GID" /out' EXIT
export DEBIAN_FRONTEND=noninteractive
rm -f /etc/apt/sources.list.d/*
{
  echo "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian/$SNAPSHOT bookworm main"
  echo "deb [check-valid-until=no] http://snapshot.debian.org/archive/debian-security/$SNAPSHOT bookworm-security main"
} > /etc/apt/sources.list
apt-get update -qq >/dev/null
# shellcheck disable=SC2086
apt-get install -y -qq --no-install-recommends $PACKAGES binutils >/dev/null
mkdir -p /out/files
: > /out/files.tsv
: > /out/skipped.txt
: > /out/data.txt
# Where a library of this name is, in the order the loader looks.
library() {
  if [ -e "/lib/$TRIPLET/$1" ]; then
    echo "/lib/$TRIPLET/$1"
  elif [ -e "/usr/lib/$TRIPLET/$1" ]; then
    echo "/usr/lib/$TRIPLET/$1"
  else
    return 1
  fi
}
# A file at its guest path, copied from where it really is.
place() {
  mkdir -p "/out/files$(dirname "$1")"
  cp "$2" "/out/files$1"
  printf '%s\t%s\n' "$1" "$2" >> /out/files.tsv
}
# The interpreter and the libraries a program or library names.
needs() {
  interpreter=$(readelf -l "$1" 2>/dev/null | sed -n 's/.*Requesting program interpreter: \(.*\)\]/\1/p')
  [ -z "$interpreter" ] || echo "$interpreter"
  for name in $(readelf -d "$1" 2>/dev/null | sed -n 's/.*(NEEDED).*Shared library: \[\(.*\)\]/\1/p'); do
    library "$name" || { echo "$1 needs $name, which is in neither library directory" >&2; return 1; }
  done
}
queue=""
if [ -n "$TERMINAL" ]; then
  tmux=$(readlink -f /usr/bin/tmux)
  place "$TERMINAL/bin/tmux" "$tmux"
  queue="$queue $(needs "$tmux")"
  for name in $TERMINFO_REQUIRED $TERMINFO_OPTIONAL; do
    found=""
    for dir in /etc/terminfo /lib/terminfo /usr/share/terminfo; do
      first=$(printf '%.1s' "$name")
      if [ -f "$dir/$first/$name" ]; then found=$(readlink -f "$dir/$first/$name"); break; fi
    done
    if [ -z "$found" ]; then
      case " $TERMINFO_REQUIRED " in
        *" $name "*) echo "the terminfo entry $name is not in the container" >&2; exit 1 ;;
      esac
      echo "terminfo:$name" >> /out/skipped.txt
      continue
    fi
    place "$TERMINAL/terminfo/$first/$name" "$found"
    echo "$TERMINAL/terminfo/$first/$name" >> /out/data.txt
  done
  locale=$(readlink -f /usr/lib/locale/C.utf8/LC_CTYPE)
  [ -f "$locale" ] || { echo "glibc's C.utf8 LC_CTYPE is not in the container" >&2; exit 1; }
  place "$TERMINAL/locale/C.utf8/LC_CTYPE" "$locale"
  echo "$TERMINAL/locale/C.utf8/LC_CTYPE" >> /out/data.txt
fi
for tool in $TOOLS; do
  [ -e "$tool" ] || { echo "$tool is not in the container" >&2; exit 1; }
  queue="$queue $tool"
done
for tool in $OPTIONAL; do
  if [ -e "$tool" ]; then queue="$queue $tool"; else echo "$tool" >> /out/skipped.txt; fi
done
for name in $LIBRARIES; do
  found=$(library "$name") || { echo "the library $name is in neither library directory" >&2; exit 1; }
  queue="$queue $found"
done
seen=" "
while [ -n "${queue# }" ]; do
  # shellcheck disable=SC2086
  set -- $queue
  path=$1
  shift
  queue="$*"
  case "$seen" in *" $path "*) continue ;; esac
  seen="$seen$path "
  real=$(readlink -f "$path")
  [ -f "$real" ] || { echo "$path leads to no file" >&2; exit 1; }
  place "$path" "$real"
  queue="$queue $(needs "$real")"
done
# shellcheck disable=SC2086
dpkg-query -W -f='${Package}\t${Version}\n' $PACKAGES > /out/packages.tsv
"""


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def elf_machine(path):
    """The machine number of a 64-bit little-endian ELF file, else None."""
    with open(path, "rb") as file:
        header = file.read(20)
    if len(header) < 20 or header[:6] != b"\x7fELF\x02\x01":
        return None
    return int.from_bytes(header[18:20], "little")


def guest_path_ok(path):
    parts = path.split("/")
    return (
        path.startswith("/")
        and len(parts) > 1
        and all(part not in ("", ".", "..") for part in parts[1:])
        and all(32 < ord(c) < 127 for c in path)
    )


def library_name_ok(name):
    """Whether `name` is a shared library's name as an ELF header gives it."""
    return (
        ".so" in name
        and not name.startswith(".")
        and all(c.isascii() and (c.isalnum() or c in "_.+-") for c in name)
    )


def records(directory, arch, collected, data=()):
    """access.json and the files' part of build.json, from what was collected.

    `collected` is a list of (guest path, where it was copied from). Refuses
    a file that is not a program or library for `arch`, but the guest paths
    of `data`.
    """
    machine = ARCHITECTURES[arch][2]
    if not 0 < len(collected) <= MAX_FILES:
        raise SystemExit(f"{len(collected)} files; an access runtime holds 1 to {MAX_FILES}")
    access, built = [], []
    for guest, source in sorted(collected):
        if not guest_path_ok(guest):
            raise SystemExit(f"{guest!r} is not a guest path")
        path = directory / "files" / guest.lstrip("/")
        size = path.stat().st_size
        if size > MAX_FILE_BYTES:
            raise SystemExit(f"{guest} is larger than a guest file may be")
        found = elf_machine(path)
        if found != machine and guest not in data:
            raise SystemExit(f"{guest} is not a 64-bit ELF file for {arch} (machine {found})")
        digest = sha256(path)
        access.append({"guest_path": guest, "artifact": {"path": str(path), "sha256": digest}})
        built.append({"guest_path": guest, "from": source, "bytes": size, "sha256": digest})
    if not any(entry["guest_path"] == "/usr/sbin/sshd" for entry in access):
        raise SystemExit("no /usr/sbin/sshd among the files")
    return {"format": ACCESS_FORMAT, "files": access}, built


def files_digest(files):
    """One digest for a set of files wherever it lies: over each guest path
    and its SHA-256, in the order of the paths."""
    digest = hashlib.sha256()
    for entry in sorted(files, key=lambda entry: entry["guest_path"]):
        digest.update(f"{entry['guest_path']}\0{entry['sha256']}\n".encode())
    return digest.hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def terminal_ok(prefix):
    """Whether `prefix` is a directory of its own for the terminal, not
    one the tools or libraries are in."""
    return guest_path_ok(prefix) and not any(
        prefix == top or prefix.startswith(top + "/")
        for top in ("/bin", "/sbin", "/lib", "/lib64", "/usr", "/etc")
    )


def build(arch, out, libraries=(), terminal=None):
    platform, triplet, _ = ARCHITECTURES[arch]
    libraries = sorted(set(libraries))
    for name in libraries:
        if not library_name_ok(name):
            raise SystemExit(f"{name!r} is not a library's name, such as libstdc++.so.6")
    if terminal is not None and not terminal_ok(terminal):
        raise SystemExit(f"{terminal!r} is no directory of its own for the terminal, such as /opt/terminal")
    if out.exists():
        raise SystemExit(f"{out}: must not exist")
    out = Path(os.path.abspath(out))
    out.mkdir(parents=True)
    try:
        # Its real path: access.json names files by a path without links.
        out = out.resolve(strict=True)
        made = _build(arch, platform, triplet, out, libraries, terminal)
    except BaseException:
        shutil.rmtree(out, ignore_errors=True)
        if out.exists():
            # Said, not hidden: "nothing is left" did not hold this time.
            print(f"{out}: could not be removed; what is left there is not a file set", file=sys.stderr)
        raise
    print(json.dumps(made, indent=2, sort_keys=True))


def _build(arch, platform, triplet, out, libraries, terminal=None):
    packages_wanted = PACKAGES + (TERMINAL_PACKAGES if terminal else [])
    environment = {
        "TOOLS": " ".join(TOOLS),
        "OPTIONAL": " ".join(OPTIONAL),
        "LIBRARIES": " ".join(libraries),
        "PACKAGES": " ".join(packages_wanted),
        "TERMINAL": terminal or "",
        "TERMINFO_REQUIRED": " ".join(TERMINFO_REQUIRED),
        "TERMINFO_OPTIONAL": " ".join(TERMINFO_OPTIONAL),
        "TRIPLET": triplet,
        "SNAPSHOT": SNAPSHOT,
        "HOST_UID": str(os.getuid()),
        "HOST_GID": str(os.getgid()),
    }
    command = ["docker", "run", "--rm", "-i", "--platform", platform, "-v", f"{out}:/out"]
    for name, value in environment.items():
        command += ["-e", f"{name}={value}"]
    command += [IMAGES[arch], "sh", "-s"]
    try:
        ran = subprocess.run(command, input=COLLECT.encode(), capture_output=True)
    except FileNotFoundError:
        raise SystemExit("docker was not found: the files come from a Debian container")
    if ran.returncode != 0:
        # Docker's own last line is often only a pointer to its help.
        lines = [line for line in ran.stderr.decode(errors="replace").splitlines() if line.strip()]
        said = " | ".join(lines[-3:]) if lines else "no message"
        raise SystemExit(f"the container failed ({ran.returncode}): {said}")
    collected = [tuple(line.split("\t")) for line in (out / "files.tsv").read_text().splitlines()]
    packages = dict(line.split("\t") for line in (out / "packages.tsv").read_text().splitlines())
    skipped = (out / "skipped.txt").read_text().split()
    data = sorted((out / "data.txt").read_text().split())
    for name in ("files.tsv", "packages.tsv", "skipped.txt", "data.txt"):
        (out / name).unlink()
    access, files = records(out, arch, collected, data)
    write_json(out / "access.json", access)
    write_json(
        out / "build.json",
        {
            "format": BUILD_FORMAT,
            "arch": arch,
            "platform": platform,
            "image": IMAGES[arch],
            "snapshot": SNAPSHOT,
            "packages": packages,
            "tools": TOOLS,
            "libraries": libraries,
            **({"terminal": terminal, "data": data} if terminal else {}),
            "skipped": skipped,
            "files": files,
            "files_sha256": files_digest(files),
            "access_sha256": sha256(out / "access.json"),
        },
    )
    return {
        "access": {"path": str(out / "access.json"), "sha256": sha256(out / "access.json")},
        "arch": arch,
        "files": len(files),
        "files_sha256": files_digest(files),
        "bytes": sum(entry["bytes"] for entry in files),
        "skipped": skipped,
    }


def check(directory):
    """The directory against build.json and access.json; the problems found."""
    problems = []
    try:
        directory = Path(os.path.abspath(directory)).resolve(strict=True)
        built = json.loads((directory / "build.json").read_text())
        access = json.loads((directory / "access.json").read_text())
    except (OSError, ValueError) as error:
        return [f"cannot read the records: {error}"]
    if built.get("format") != BUILD_FORMAT or access.get("format") != ACCESS_FORMAT:
        return ["build.json or access.json has another format"]
    arch = built.get("arch")
    if arch not in ARCHITECTURES:
        return [f"build.json names the architecture {arch!r}"]
    if sha256(directory / "access.json") != built.get("access_sha256"):
        problems.append("access.json is not the one build.json records")
    recorded = {entry["guest_path"]: entry for entry in built.get("files", [])}
    listed = {entry["guest_path"]: entry["artifact"] for entry in access.get("files", [])}
    if set(recorded) != set(listed):
        problems.append("build.json and access.json list different files")
    if "files_sha256" in built and built["files_sha256"] != files_digest(built.get("files", [])):
        problems.append("build.json's files_sha256 is not that of its files")
    if "/usr/sbin/sshd" not in listed:
        problems.append("no /usr/sbin/sshd among the files")
    machine = ARCHITECTURES[arch][2]
    data = set(built.get("data", []))
    for guest, artifact in sorted(listed.items()):
        expected = directory / "files" / guest.lstrip("/")
        if Path(artifact["path"]) != expected:
            problems.append(f"{guest}: access.json names {artifact['path']}, not {expected}")
            continue
        if not expected.is_file():
            problems.append(f"{guest}: not there")
            continue
        if sha256(expected) != artifact["sha256"]:
            problems.append(f"{guest}: not the pinned bytes")
        elif guest in recorded and recorded[guest]["sha256"] != artifact["sha256"]:
            problems.append(f"{guest}: build.json records other bytes")
        if elf_machine(expected) != machine and guest not in data:
            problems.append(f"{guest}: not a 64-bit ELF file for {arch}")
    return problems


# A packed set: the files and build.json, without access.json, which names
# the directory the set lies in.
PACK_LIMIT = 1 << 30


def pack(directory, archive):
    """`directory`, as recorded, into the archive `archive` (tar, gzip): the
    same set gives the same bytes wherever it lies and whoever packs it."""
    directory = Path(os.path.abspath(directory)).resolve(strict=True)
    problems = check(directory)
    if problems:
        raise SystemExit(f"{directory}: not as recorded: {problems[0]}")
    built = json.loads((directory / "build.json").read_text())
    archive = Path(archive)
    if archive.exists():
        raise SystemExit(f"{archive} exists")
    # access_sha256 is that of access.json, which names where the set lies:
    # left out, and written again where it is placed.
    record = {key: value for key, value in built.items() if key != "access_sha256"}
    record = (json.dumps(record, indent=2, sort_keys=True) + "\n").encode()
    members = [("build.json", record)]
    members += [
        ("files/" + entry["guest_path"].lstrip("/"), directory / "files" / entry["guest_path"].lstrip("/"))
        for entry in sorted(built["files"], key=lambda entry: entry["guest_path"])
    ]
    temp = archive.with_name(archive.name + ".part")
    try:
        with open(temp, "wb") as raw:
            with gzip.GzipFile(filename="", mode="wb", fileobj=raw, compresslevel=9, mtime=0) as zipped:
                with tarfile.open(fileobj=zipped, mode="w", format=tarfile.PAX_FORMAT) as tar:
                    for name, source in members:
                        info = tarfile.TarInfo(name)
                        info.mtime = 0
                        info.uid = info.gid = 0
                        info.uname = info.gname = ""
                        if isinstance(source, bytes):
                            info.size, info.mode = len(source), 0o644
                            tar.addfile(info, io.BytesIO(source))
                            continue
                        info.size = source.stat().st_size
                        info.mode = 0o755 if os.access(source, os.X_OK) else 0o644
                        with open(source, "rb") as file:
                            tar.addfile(info, file)
        os.replace(temp, archive)
    finally:
        temp.unlink(missing_ok=True)
    return sha256(archive), built["files_sha256"]


def place(archive, out, files_sha256=None):
    """The set packed in `archive`, as a directory `out` of its own: every
    file checked against build.json, the set against `files_sha256` when
    given, and access.json written for where it lies now. `out` must not
    exist; nothing is left when it fails."""
    out = Path(os.path.abspath(out))
    if out.exists() or out.is_symlink():
        raise SystemExit(f"{out} exists")
    if not out.parent.is_dir():
        raise SystemExit(f"{out.parent} is not a directory")
    out.parent.resolve(strict=True)
    temp = out.parent.resolve() / f".{out.name}.part"
    if temp.exists():
        shutil.rmtree(temp)
    try:
        _place(Path(archive), temp, files_sha256)
        os.rename(temp, out.parent.resolve() / out.name)
    finally:
        if temp.exists():
            shutil.rmtree(temp)
    return out


def _place(archive, temp, files_sha256):
    temp.mkdir(mode=0o700)
    total = 0
    names = set()
    with tarfile.open(archive, mode="r:gz") as tar:
        for member in tar:
            name = member.name
            if member.isdir():
                continue
            if not member.isreg():
                raise SystemExit(f"{name}: not a regular file")
            if name != "build.json" and not (
                name.startswith("files/") and guest_path_ok(name[len("files") :])
            ):
                raise SystemExit(f"{name!r}: no file of a set")
            if name in names:
                raise SystemExit(f"{name}: twice")
            names.add(name)
            total += member.size
            if member.size > MAX_FILE_BYTES or total > PACK_LIMIT:
                raise SystemExit(f"{name}: larger than a set may be")
            target = temp / name
            target.parent.mkdir(parents=True, exist_ok=True)
            source = tar.extractfile(member)
            with open(target, "xb") as file:
                shutil.copyfileobj(source, file)
            os.chmod(target, 0o755 if member.mode & 0o111 else 0o644)
    if "build.json" not in names:
        raise SystemExit("no build.json in the archive")
    built = json.loads((temp / "build.json").read_text())
    if built.get("format") != BUILD_FORMAT or built.get("arch") not in ARCHITECTURES:
        raise SystemExit("build.json has another format or architecture")
    recorded = {entry["guest_path"]: entry for entry in built.get("files", [])}
    if {"files" + guest for guest in recorded} != names - {"build.json"}:
        raise SystemExit("the archive's files are not the ones build.json lists")
    if built.get("files_sha256") != files_digest(built["files"]):
        raise SystemExit("build.json's files_sha256 is not that of its files")
    if files_sha256 is not None and built["files_sha256"] != files_sha256:
        raise SystemExit(f"the set is {built['files_sha256']}, not {files_sha256}")
    final = temp.parent / temp.name[1:-len(".part")]
    collected = [(guest, entry["from"]) for guest, entry in recorded.items()]
    records_, again = records(temp, built["arch"], collected, set(built.get("data", [])))
    if {e["guest_path"]: e for e in again} != recorded:
        raise SystemExit("a file is not the one build.json records")
    # access.json names the files where the directory will lie.
    for entry in records_["files"]:
        entry["artifact"]["path"] = str(final / "files" / entry["guest_path"].lstrip("/"))
    write_json(temp / "access.json", records_)
    built["access_sha256"] = sha256(temp / "access.json")
    write_json(temp / "build.json", built)


def main(argv):
    parser = argparse.ArgumentParser(prog="access.py", description=__doc__.splitlines()[0])
    commands = parser.add_subparsers(dest="command", required=True)
    build_command = commands.add_parser("build", help="build the file set from a Debian container")
    build_command.add_argument("--arch", required=True, choices=sorted(ARCHITECTURES))
    build_command.add_argument(
        "--library",
        action="append",
        default=[],
        metavar="NAME",
        help="also this library and what it names, for programs of a host's own layer",
    )
    build_command.add_argument(
        "--terminal",
        metavar="PREFIX",
        help="also tmux, its terminfo entries and C.UTF-8 under this directory of its own",
    )
    build_command.add_argument("directory", type=Path, help="the directory to make; must not exist")
    check_command = commands.add_parser("check", help="check a built directory against its records")
    check_command.add_argument("directory", type=Path)
    pack_command = commands.add_parser("pack", help="pack a checked directory into one archive")
    pack_command.add_argument("directory", type=Path)
    pack_command.add_argument("archive", type=Path, help="the archive to write; must not exist")
    place_command = commands.add_parser("place", help="unpack an archive into a directory of its own")
    place_command.add_argument("--files-sha256", metavar="HEX", help="the set it must be")
    place_command.add_argument("archive", type=Path)
    place_command.add_argument("directory", type=Path, help="the directory to make; must not exist")
    args = parser.parse_args(argv)
    if args.command == "build":
        build(args.arch, args.directory, args.library, args.terminal)
        return 0
    if args.command == "pack":
        archive, files = pack(args.directory, args.archive)
        print(f"{args.archive}: sha256 {archive}, files_sha256 {files}")
        return 0
    if args.command == "place":
        place(args.archive, args.directory, args.files_sha256)
    problems = check(args.directory)
    for problem in problems:
        print(problem, file=sys.stderr)
    if not problems:
        print(f"{args.directory}: as recorded")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
