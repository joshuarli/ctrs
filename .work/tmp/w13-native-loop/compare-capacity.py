import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile

import compare
import transfer
from diagnostics import w13_host_headroom


def main():
    work = compare.WORK
    native = compare.tools()["native"]
    source = native.read_text()
    marker = '"sha256": digest if error is None else None,'
    assert source.count(marker) == 1
    source = source.replace(marker, '"sha256": digest if error is None and os.environ["W13_CAPACITY_VARIANT"] == "exact" else None,')
    tool = work / "capacity.py"
    tool.write_text(source)
    transfer.TOOL = tool
    with tempfile.TemporaryDirectory(prefix="w13-native-capacity-") as temporary:
        root = Path(temporary)
        size = 1 << 30
        for streams in (1, 4):
            artifact = root / "artifact.bin"
            part = size // streams
            digest = subprocess.run([sys.executable, str(compare.BASELINE), "prepare", str(artifact), str(part)],
                                    capture_output=True, text=True, timeout=120, check=True).stdout.strip()
            receipt = root / "receiver.json"
            for attempt in range(1, 6):
                directions = ("upload", "download") if attempt % 2 else ("download", "upload")
                order = ("exact", "count") if attempt % 2 else ("count", "exact")
                for direction in directions:
                    for variant in order:
                        os.environ["W13_CAPACITY_VARIANT"] = variant
                        library = work / ("receive.dylib" if variant == "exact" else "count.dylib")
                        os.environ["W13_RECEIVER_DYLIB"] = str(library)
                        result = w13_host_headroom.measure(artifact, receipt, direction, streams, part, digest)
                        row = {"variant": variant, "stream_count": streams, "attempt": attempt,
                               "tool_sha256": compare.sha(tool), "native_library_sha256": compare.sha(library),
                               "python": platform.python_version(), "arch": platform.machine(),
                               "size_bytes": size, "direction": direction, "sha256_per_stream": digest, **result}
                        print(json.dumps(row), flush=True)
                        if variant == "exact":
                            if not result["ok"] or result["verified_bytes"] != size:
                                raise ValueError("W13 exact capacity control failed")
                        elif (result["ok"] or result["verified_bytes"] or result["partial_bytes"] != size
                              or not result["partial_bytes_complete"]
                              or result["errors"] != ["byte count or hash mismatch"]
                              or any(r["sha256"] is not None or r["error"] is not None or r["bytes"] != part
                                     for r in result["receivers"])):
                            raise ValueError("W13 count-only control produced an invalid diagnostic receipt")
                        receipt.unlink()
            artifact.unlink()


if __name__ == "__main__":
    main()
