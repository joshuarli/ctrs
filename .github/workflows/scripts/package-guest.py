#!/usr/bin/env python3
import subprocess
import sys
from pathlib import Path

guest = Path(sys.argv[1]).resolve()
archive = Path(sys.argv[2]).resolve()
args = ["tar"]
if sys.platform.startswith("linux"):
    args.append("--sparse")
elif sys.platform != "darwin":
    raise SystemExit(f"unsupported packaging host: {sys.platform}")
subprocess.run(args + ["-C", str(guest), "-czf", str(archive), "Image", "initramfs.cpio", "data.img"], check=True)
