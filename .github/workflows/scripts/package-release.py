#!/usr/bin/env python3
import gzip
import hashlib
import lzma
import shutil
import subprocess
import sys
import tarfile
from pathlib import Path

root = Path(sys.argv[1])
guest_gz, guest_xz = "ctrs-guest-aarch64.tar.gz", "ctrs-guest-aarch64.tar.xz"
artifacts = {
    "ctrs-aarch64-apple-darwin": ["ctrs-aarch64-apple-darwin"],
    "ctrs-aarch64-unknown-linux-musl": ["ctrs-aarch64-unknown-linux-musl", "ctrs-init-aarch64-unknown-linux-musl"],
    "ctrs-x86_64-unknown-linux-musl": ["ctrs-x86_64-unknown-linux-musl", "ctrs-init-x86_64-unknown-linux-musl"],
    "ctrs-guest-aarch64": [guest_gz, guest_xz],
}
if {p.name for p in root.iterdir()} != set(artifacts):
    raise SystemExit("unexpected release artifact directories")
for directory, names in artifacts.items():
    if {p.name for p in (root / directory).iterdir()} != set(names):
        raise SystemExit(f"unexpected files in artifact {directory}")


with gzip.open(root / "ctrs-guest-aarch64" / guest_gz, "rb") as gz, lzma.open(root / "ctrs-guest-aarch64" / guest_xz, "rb") as xz:
    if hashlib.file_digest(gz, "sha256").digest() != hashlib.file_digest(xz, "sha256").digest():
        raise SystemExit(f"{guest_gz} and {guest_xz} hold different tar streams")
out = root / "release"
out.mkdir()
for directory, names in artifacts.items():
    for name in names:
        source = root / directory / name
        if directory == "ctrs-guest-aarch64":
            shutil.copyfile(source, out / name)
            continue
        source.chmod(0o755)
        subprocess.run(["zip", "-9", "--junk-paths", str((out / (name + ".zip")).resolve()), str(source)], check=True)
        with tarfile.open(out / (name + ".tar.xz"), "w:xz", format=tarfile.GNU_FORMAT) as archive:
            entry = archive.gettarinfo(source, arcname=name)
            entry.mode = 0o755
            entry.uid = entry.gid = 0
            entry.uname = entry.gname = ""
            entry.mtime = 0
            with source.open("rb") as data:
                archive.addfile(entry, data)
with (out / "SHA256SUMS").open("w", encoding="ascii") as sums:
    for path in sorted(out.iterdir()):
        if path.name != "SHA256SUMS":
            with path.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
            sums.write(f"{digest}  {path.name}\n")
