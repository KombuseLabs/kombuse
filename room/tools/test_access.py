"""access.py without Docker: the records of a collected directory, what `check`
finds in a damaged one, and the limits on what a file set may hold. The files
are invented ELF headers; nothing is built or run.

    python3 -I room/tools/test_access.py
"""

import gzip
import importlib.util
import io
import json
import tarfile
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("access", HERE / "access.py")
access = importlib.util.module_from_spec(spec)
spec.loader.exec_module(access)


def elf(machine):
    """The first bytes of a 64-bit little-endian ELF file for `machine`."""
    return b"\x7fELF\x02\x01\x01" + bytes(9) + (3).to_bytes(2, "little") + machine.to_bytes(2, "little") + bytes(44)


def collected(directory, arch, files):
    """A directory as the container leaves it, and its records written."""
    machine = access.ARCHITECTURES[arch][2]
    for guest in files:
        path = directory / "files" / guest.lstrip("/")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(elf(machine) + guest.encode())
    records, built = access.records(directory, arch, [(guest, guest) for guest in files])
    access.write_json(directory / "access.json", records)
    access.write_json(
        directory / "build.json",
        {
            "format": access.BUILD_FORMAT,
            "arch": arch,
            "files": built,
            "files_sha256": access.files_digest(built),
            "access_sha256": access.sha256(directory / "access.json"),
        },
    )
    return records


class Access(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        # By its real path, as `build` names its directory.
        self.dir = Path(temp.name).resolve()

    def test_the_records_pin_every_file_by_its_real_path_and_bytes(self):
        files = ["/usr/sbin/sshd", "/bin/sh", "/lib/aarch64-linux-gnu/libc.so.6"]
        records = collected(self.dir, "arm64", files)
        self.assertEqual(records["format"], "room-access/1")
        self.assertEqual([f["guest_path"] for f in records["files"]], sorted(files))
        for entry in records["files"]:
            path = Path(entry["artifact"]["path"])
            self.assertEqual(path, self.dir / "files" / entry["guest_path"].lstrip("/"))
            self.assertEqual(entry["artifact"]["sha256"], access.sha256(path))
        self.assertEqual(access.check(self.dir), [])

    def test_a_file_set_needs_sshd_and_files_of_its_architecture(self):
        with self.assertRaises(SystemExit) as refused:
            collected(self.dir, "arm64", ["/bin/sh"])
        self.assertIn("/usr/sbin/sshd", str(refused.exception))
        other = self.dir / "other"
        machine = access.ARCHITECTURES["amd64"][2]
        (other / "files/usr/sbin").mkdir(parents=True)
        (other / "files/usr/sbin/sshd").write_bytes(elf(machine))
        with self.assertRaises(SystemExit) as refused:
            access.records(other, "arm64", [("/usr/sbin/sshd", "/usr/sbin/sshd")])
        self.assertIn("not a 64-bit ELF file for arm64", str(refused.exception))
        script = self.dir / "script"
        (script / "files/usr/sbin").mkdir(parents=True)
        (script / "files/usr/sbin/sshd").write_bytes(b"#!/bin/sh\n")
        with self.assertRaises(SystemExit):
            access.records(script, "arm64", [("/usr/sbin/sshd", "/usr/sbin/sshd")])

    def test_the_terminals_data_files_are_taken_and_checked_as_data(self):
        machine = access.ARCHITECTURES["amd64"][2]
        files = {
            "/usr/sbin/sshd": elf(machine),
            "/opt/terminal/bin/tmux": elf(machine),
            "/opt/terminal/terminfo/x/xterm": b"compiled terminfo",
            "/opt/terminal/locale/C.utf8/LC_CTYPE": b"locale",
        }
        for guest, data in files.items():
            path = self.dir / "files" / guest.lstrip("/")
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        data = ["/opt/terminal/locale/C.utf8/LC_CTYPE", "/opt/terminal/terminfo/x/xterm"]
        collected_files = [(guest, guest) for guest in files]
        # Without being named as data, a terminfo entry is no program.
        with self.assertRaises(SystemExit):
            access.records(self.dir, "amd64", collected_files)
        records, built = access.records(self.dir, "amd64", collected_files, data)
        access.write_json(self.dir / "access.json", records)
        record = {
            "format": access.BUILD_FORMAT,
            "arch": "amd64",
            "terminal": "/opt/terminal",
            "data": data,
            "files": built,
            "files_sha256": access.files_digest(built),
            "access_sha256": access.sha256(self.dir / "access.json"),
        }
        access.write_json(self.dir / "build.json", record)
        self.assertEqual(access.check(self.dir), [])
        # tmux is a program all the same: data does not cover it.
        (self.dir / "files/opt/terminal/bin/tmux").write_bytes(b"not a program")
        self.assertTrue(any("tmux" in p for p in access.check(self.dir)))

    def test_the_terminal_lies_in_a_directory_of_its_own(self):
        for prefix in ["/opt/terminal", "/opt/kai/terminal"]:
            self.assertTrue(access.terminal_ok(prefix), prefix)
        for prefix in ["/usr", "/usr/local/terminal", "/bin", "/lib/terminal", "/etc/x", "opt/t", "/opt/../usr"]:
            self.assertFalse(access.terminal_ok(prefix), prefix)

    def test_a_guest_path_is_absolute_plain_and_without_dots(self):
        for good in ["/usr/sbin/sshd", "/lib/x86_64-linux-gnu/libc.so.6", "/bin/sh"]:
            self.assertTrue(access.guest_path_ok(good), good)
        for bad in ["usr/sbin/sshd", "/usr/../etc/passwd", "/usr//sbin", "/", "/a b", "/a\tb", "/café"]:
            self.assertFalse(access.guest_path_ok(bad), bad)

    def test_check_names_what_is_not_as_recorded(self):
        collected(self.dir, "amd64", ["/usr/sbin/sshd", "/bin/sh"])
        self.assertEqual(access.check(self.dir), [])
        (self.dir / "files/bin/sh").write_bytes(elf(62) + b"changed")
        self.assertEqual(access.check(self.dir), ["/bin/sh: not the pinned bytes"])
        (self.dir / "files/bin/sh").unlink()
        self.assertEqual(access.check(self.dir), ["/bin/sh: not there"])
        records = json.loads((self.dir / "access.json").read_text())
        records["files"] = [f for f in records["files"] if f["guest_path"] != "/bin/sh"]
        access.write_json(self.dir / "access.json", records)
        problems = access.check(self.dir)
        self.assertIn("access.json is not the one build.json records", problems)
        self.assertIn("build.json and access.json list different files", problems)
        self.assertEqual(len(access.check(self.dir / "missing")), 1)

    def test_a_moved_directory_is_not_as_recorded(self):
        first = self.dir / "first"
        first.mkdir()
        collected(first, "arm64", ["/usr/sbin/sshd"])
        moved = self.dir / "moved"
        first.rename(moved)
        problems = access.check(moved)
        self.assertEqual(len(problems), 1, problems)
        self.assertIn("access.json names", problems[0])

    def test_the_digest_of_a_set_does_not_depend_on_where_it_lies(self):
        one, two = self.dir / "one", self.dir / "two"
        for directory in (one, two):
            directory.mkdir()
            collected(directory, "arm64", ["/usr/sbin/sshd", "/bin/sh"])
        digests = [json.loads((d / "build.json").read_text())["files_sha256"] for d in (one, two)]
        self.assertEqual(digests[0], digests[1])
        self.assertNotEqual(access.sha256(one / "access.json"), access.sha256(two / "access.json"))
        (two / "files/bin/sh").write_bytes(elf(183) + b"other bytes")
        records, built = access.records(two, "arm64", [("/usr/sbin/sshd", ""), ("/bin/sh", "")])
        self.assertNotEqual(access.files_digest(built), digests[0])
        built_json = json.loads((one / "build.json").read_text())
        built_json["files_sha256"] = "0" * 64
        access.write_json(one / "build.json", built_json)
        self.assertEqual(access.check(one), ["build.json's files_sha256 is not that of its files"])

    def packed(self):
        """A set of the terminal's kind, packed: (archive, files_sha256)."""
        built = self.dir / "built"
        built.mkdir()
        collected(built, "arm64", ["/usr/sbin/sshd", "/bin/sh", "/lib/aarch64-linux-gnu/libc.so.6"])
        (built / "files/usr/sbin/sshd").chmod(0o755)
        archive = self.dir / "access.tar.gz"
        digest, files = access.pack(built, archive)
        self.assertEqual(digest, access.sha256(archive))
        return archive, files

    def test_a_packed_set_is_placed_anywhere_as_recorded(self):
        archive, files = self.packed()
        placed = access.place(archive, self.dir / "elsewhere", files)
        self.assertEqual(access.check(placed), [])
        built = json.loads((placed / "build.json").read_text())
        self.assertEqual(built["files_sha256"], files)
        self.assertFalse(any(p.name.endswith(".part") for p in self.dir.iterdir()))
        self.assertTrue(access.os.access(placed / "files/usr/sbin/sshd", access.os.X_OK))
        # Packed again from where it lies now, it is the same archive.
        again = self.dir / "again.tar.gz"
        self.assertEqual(access.pack(placed, again)[0], access.sha256(archive))

    def test_a_set_that_is_not_the_one_asked_for_is_not_placed(self):
        archive, files = self.packed()
        with self.assertRaises(SystemExit):
            access.place(archive, self.dir / "other", "0" * 64)
        self.assertFalse((self.dir / "other").exists())
        self.assertFalse((self.dir / ".other.part").exists())
        with self.assertRaises(SystemExit):
            access.place(archive, self.dir / "built", files)

    def rewritten(self, archive, change):
        """`archive` with its members as `change` leaves the list of
        (TarInfo, bytes)."""
        with tarfile.open(archive, "r:gz") as tar:
            members = [(m, tar.extractfile(m).read()) for m in tar]
        out = self.dir / "changed.tar.gz"
        out.unlink(missing_ok=True)
        with tarfile.open(out, "w:gz") as tar:
            for info, data in change(members):
                tar.addfile(info, io.BytesIO(data) if info.isreg() else None)
        return out

    def test_an_archive_with_other_bytes_links_or_paths_is_refused(self):
        archive, files = self.packed()

        def other_bytes(members):
            for info, data in members:
                if info.name == "files/bin/sh":
                    data = data + b"x"
                    info.size = len(data)
                yield info, data

        def a_link(members):
            yield from members
            info = tarfile.TarInfo("files/usr/bin/evil")
            info.type = tarfile.SYMTYPE
            info.linkname = "/etc/passwd"
            yield info, b""

        def outside(members):
            yield from members
            info = tarfile.TarInfo("files/../../escape")
            info.size = 1
            yield info, b"x"

        def unlisted(members):
            yield from members
            info = tarfile.TarInfo("files/usr/bin/extra")
            info.size = 1
            yield info, b"x"

        for change in [other_bytes, a_link, outside, unlisted]:
            target = self.dir / change.__name__
            with self.assertRaises(SystemExit, msg=change.__name__):
                access.place(self.rewritten(archive, change), target)
            self.assertFalse(target.exists(), change.__name__)
        self.assertFalse((self.dir / "escape").exists())

    def test_the_lists_hold_sshd_and_both_architectures_have_an_image(self):
        self.assertIn("/usr/sbin/sshd", access.TOOLS)
        # /usr/bin/git dispatches subcommands (rev-list, upload-pack, maintenance)
        # via its compiled-in GIT_EXEC_PATH (/usr/lib/git-core); keep them paired
        # so access.sqfs never mixes git versions across base images.
        self.assertIn("/usr/bin/git", access.TOOLS)
        self.assertIn("/usr/lib/git-core/git", access.TOOLS)
        self.assertIn("/usr/lib/git-core/git-upload-pack", access.TOOLS)
        self.assertIn("/usr/lib/git-core/git-receive-pack", access.TOOLS)
        self.assertEqual(len(access.TOOLS), len(set(access.TOOLS)))
        self.assertFalse(set(access.TOOLS) & set(access.OPTIONAL))
        for path in access.TOOLS + access.OPTIONAL:
            self.assertTrue(access.guest_path_ok(path), path)
        self.assertEqual(set(access.IMAGES), set(access.ARCHITECTURES))
        for image in access.IMAGES.values():
            self.assertRegex(image, r"^debian@sha256:[0-9a-f]{64}$")
        self.assertRegex(access.SNAPSHOT, r"^\d{8}T\d{6}Z$")

    def test_a_library_is_named_as_an_elf_header_names_it(self):
        for name in ("libstdc++.so.6", "libutil.so.1", "ld-linux-aarch64.so.1", "libgcc_s.so.1"):
            self.assertTrue(access.library_name_ok(name), name)
        for name in ("", "libstdc++", "/lib/libc.so.6", "../libc.so.6", "libc.so.6 x", ".so", "libc.so.6;id", "$(id).so"):
            self.assertFalse(access.library_name_ok(name), name)
        # Refused before anything is made, and before Docker is asked.
        new = self.dir / "new"
        with self.assertRaises(SystemExit) as refused:
            access.build("arm64", new, ["libc.so.6 /etc/passwd"])
        self.assertIn("not a library's name", str(refused.exception))
        self.assertFalse(new.exists())


if __name__ == "__main__":
    unittest.main()
