# microvm-setup/1

How the backends are set up on one machine: the file `microvm run` reads
(`--setup`, else `$XDG_CONFIG_HOME/microvm/setup.json` or
`~/.config/microvm/setup.json`), and `microvm::backends::Setup` in Rust.

A backend without its section is not available, and a run that names it
is refused; nothing falls back to another backend. So is a backend on a
host it does not run on: Firecracker runs on Linux on x86_64, libkrun
there and on macOS with Apple Silicon. Every file is pinned
(`{"path", "sha256", "version"?}`) and checked against its pin before a
backend is built. Unknown fields are refused.

| Field | Meaning |
| --- | --- |
| `format` | `"microvm-setup/1"` |
| `firecracker.cache` | the directory `microvm fetch` fills with the pinned Firecracker and kernel |
| `firecracker.initramfs` | the initramfs of `microvm build initramfs` |
| `firecracker.fence` | the fence program for an egress; optional, else `fence` from `PATH` |
| `libkrun.library` | libkrun 1.19.8, built with block devices (`--features blk`) |
| `libkrun.kernel` | the kernel of `microvm build kernel` for the host's architecture: `vmlinux` on x86_64, `Image` (`--arch aarch64`) on arm64; a kernel of another architecture is refused when a run is prepared |
| `libkrun.initramfs` | the initramfs of `microvm build initramfs` |
| `libkrun.worker` | the `microvm-krun-worker` program |
| `libkrun.fence` | the fence program for an egress; optional, else `fence` from `PATH` |
| `mksquashfs` | optional: the `mksquashfs` of squashfs-tools, pinned, which packs images (`microvm::image::build_with`) and layers; without it, the one of `PATH` |
| `e2fsprogs` | optional, for both backends: `mke2fs`, `e2fsck`, `debugfs` and `resize2fs`, each pinned, which make and read the drives; without it, those of `PATH`. `microvm build e2fsprogs` builds them and prints this section |

```json
{
  "format": "microvm-setup/1",
  "firecracker": {
    "cache": "/opt/microvm/cache/microvm/firecracker",
    "initramfs": { "path": "/opt/microvm/cache/microvm/initramfs.cpio", "sha256": "…" }
  },
  "libkrun": {
    "library": { "path": "/opt/libkrun/lib/libkrun.so", "sha256": "…" },
    "kernel": { "path": "/opt/microvm/cache/microvm/libkrun/vmlinux", "sha256": "…" },
    "initramfs": { "path": "/opt/microvm/cache/microvm/initramfs.cpio", "sha256": "…" },
    "worker": { "path": "/opt/microvm/bin/microvm-krun-worker", "sha256": "…" }
  },
  "e2fsprogs": {
    "mke2fs": { "path": "/opt/e2fsprogs/mke2fs", "sha256": "…" },
    "e2fsck": { "path": "/opt/e2fsprogs/e2fsck", "sha256": "…" },
    "debugfs": { "path": "/opt/e2fsprogs/debugfs", "sha256": "…" },
    "resize2fs": { "path": "/opt/e2fsprogs/resize2fs", "sha256": "…" }
  },
  "mksquashfs": { "path": "/opt/squashfs-tools/mksquashfs", "sha256": "…" }
}
```
