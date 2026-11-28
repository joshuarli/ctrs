import hashlib
import json
import os
from pathlib import Path
import sys

from diagnostics import mixed_pilot
import mixed_cycle

root = Path(os.environ["W11_PRIVATE_ROOT"]).resolve()
mode = os.environ["W11_DISCARD_MODE"]
if mode not in {"stock", "discard"}:
    raise ValueError("invalid comparison mode")
disk = root / "data/vm/data.img"
device = disk.stat()
original = mixed_cycle.cleanup_cycle_items

def cleanup(engine, database, writes, directory):
    original(engine, database, writes, directory)
    if engine.name != "ctrs" or engine.dir.resolve() != root:
        raise ValueError("discard observer requires the owned ctrs guest")
    current = disk.stat()
    if disk.is_symlink() or (current.st_dev, current.st_ino) != (device.st_dev, device.st_ino):
        raise ValueError("owned backing identity changed")
    shell = 'printf "%s\\n" "$PGDATA"; cat /proc/self/mountinfo; printf "diskstat "; cat /sys/class/block/vda/stat'
    output = engine.sh(["exec", database, "sh", "-ec", shell], timeout=30).stdout.splitlines()
    pgdata, *mounts, diskstat = output
    prefix, *counts = diskstat.split()
    if prefix != "diskstat" or len(counts) != 17:
        raise ValueError("missing vda statistics")
    matching = []
    for row in mounts:
        front, _, back = row.partition(" - ")
        fields = front.split()
        if fields[4] == pgdata:
            matching.append((fields[2], back.split()))
    (guest_dev, (filesystem, source, options)), = matching
    if filesystem != "ext4" or source != "/dev/vda" or (("discard" in options.split(",")) != (mode == "discard")):
        raise ValueError(f"unexpected data mount: {matching}")
    mixed_cycle.save(directory / "discard-observation.json", {
        "mode": mode, "mount": matching, "vda_stat": [int(field) for field in counts],
        "host_device": current.st_dev, "host_inode": current.st_ino,
        "observer_sha256": hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
    })

mixed_cycle.cleanup_cycle_items = cleanup
try:
    sys.exit(mixed_pilot.main())
finally:
    mixed_cycle.cleanup_cycle_items = original
