#!/usr/bin/env python3
import hashlib
import shutil
import subprocess
import sys
from pathlib import Path

root = Path(sys.argv[1])
artifacts = {
    "ctrs-aarch64-apple-darwin": ["ctrs-aarch64-apple-darwin"],
    "ctrs-aarch64-unknown-linux-musl": ["ctrs-aarch64-unknown-linux-musl", "ctrs-init-aarch64-unknown-linux-musl"],
    "ctrs-x86_64-unknown-linux-musl": ["ctrs-x86_64-unknown-linux-musl", "ctrs-init-x86_64-unknown-linux-musl"],
    "ctrs-guest-aarch64": ["ctrs-guest-aarch64.tar.gz"],
}
if {p.name for p in root.iterdir()} != set(artifacts):
    raise SystemExit("unexpected release artifact directories")
for directory, names in artifacts.items():
    if {p.name for p in (root / directory).iterdir()} != set(names):
        raise SystemExit(f"unexpected files in artifact {directory}")
out = root / "zips"
out.mkdir()
for directory, names in artifacts.items():
    for name in names:
        source = root / directory / name
        if name.endswith(".tar.gz"):
            shutil.copyfile(source, out / name)
        else:
            source.chmod(0o755)
            subprocess.run(["zip", "-9", "--junk-paths", str((out / (name + ".zip")).resolve()), str(source)], check=True)
with (out / "SHA256SUMS").open("w", encoding="ascii") as sums:
    for path in sorted(out.iterdir()):
        if path.name != "SHA256SUMS":
            with path.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
            sums.write(f"{digest}  {path.name}\n")
