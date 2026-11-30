#!/usr/bin/env python3
"""Lint generated Mermaid and optionally render previews with merman-cli 0.9.3."""
import argparse
from pathlib import Path
import re
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--merman", required=True)
parser.add_argument("--render-dir", type=Path)
parser.add_argument("pages", nargs="+", type=Path)
args = parser.parse_args()
version = subprocess.check_output([args.merman, "--version"], text=True).strip()
if version.split()[-1] != "0.9.3":
    parser.error(f"expected merman-cli 0.9.3, found {version}")
count = 0
for page in args.pages:
    blocks = re.findall(r"^```mermaid\n(.*?)^```\s*$", page.read_text(), re.M | re.S)
    if not blocks:
        continue
    subprocess.run([args.merman, "lint", str(page)], check=True)
    for index, block in enumerate(blocks):
        count += 1
        if args.render_dir:
            args.render_dir.mkdir(parents=True, exist_ok=True)
            source = args.render_dir / f"{page.stem}-{index}.mmd"
            source.write_text(block)
            subprocess.run([args.merman, "render", "-q", "-f", "png", "-b", "#ffffff",
                            "-o", str(source.with_suffix(".png")), str(source)], check=True)
if not count:
    parser.error("no Mermaid blocks found")
print(f"Checked {count} Mermaid blocks with {version}.")
