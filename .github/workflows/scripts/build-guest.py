#!/usr/bin/env python3
import os
import subprocess
import tomllib
from pathlib import Path

root = Path(os.environ["GITHUB_WORKSPACE"])
with (root / "rust-toolchain.toml").open("rb") as source:
    channel = tomllib.load(source)["toolchain"]["channel"]
for args in (
    ["rustup", "toolchain", "install", "--profile", "minimal", channel],
    ["rustup", "target", "add", "--toolchain", channel, "aarch64-unknown-linux-musl"],
    ["cargo", "xtask", "kernel", "--arch", "arm64"],
    ["cargo", "xtask", "guest", "--arch", "arm64"],
    ["cargo", "xtask", "disk"],
    ["python3", ".github/workflows/scripts/package-guest.py", str(root / "guest/out"), str(root / "ctrs-guest-aarch64.tar.gz"), str(root / "ctrs-guest-aarch64.tar.xz")],
):
    subprocess.run(args, cwd=root, check=True)
