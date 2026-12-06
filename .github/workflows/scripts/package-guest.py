#!/usr/bin/env python3
import gzip
import lzma
import shutil
import subprocess
import sys
from pathlib import Path

guest = Path(sys.argv[1]).resolve()
gz_archive = Path(sys.argv[2]).resolve()
xz_archive = Path(sys.argv[3]).resolve()
args = ["tar"]
if sys.platform.startswith("linux"):
    args.append("--sparse")
elif sys.platform == "darwin":
    args.append("--no-mac-metadata")
else:
    raise SystemExit(f"unsupported packaging host: {sys.platform}")
subprocess.run(args + ["-C", str(guest), "-czf", str(gz_archive), "Image", "initramfs.cpio", "data.img"], check=True)
with gzip.open(gz_archive, "rb") as source, lzma.open(xz_archive, "wb") as target:
    shutil.copyfileobj(source, target, 1 << 20)
