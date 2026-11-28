import hashlib
import itertools
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile

import transfer
from diagnostics import w13_host_headroom

BASELINE = transfer.TOOL
TOOL_SHA = "3d68494d8c26206f13b33e7f1f68bf3d2820647780309cc12f8801d3ff0e423c"
WORK = Path(__file__).resolve().parent


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def tools():
    if sha(BASELINE) != TOOL_SHA:
        raise ValueError("W13 source changed")
    source = BASELINE.read_text()
    send_start = source.index("def send(")
    send_end = source.index("def read_cyclic(", send_start)
    sender = WORK.parent / "w13-sendfile-control" / "send.py"
    source = source[:send_start] + sender.read_text() + "\n\n" + source[send_end:]
    sendfile = WORK / "sendfile.py"
    sendfile.write_text(source)
    receive_start = source.index("def receive(")
    receive_end = source.index("def serve(", receive_start)
    native = WORK / "native.py"
    native.write_text(source[:receive_start] + (WORK / "receive.py").read_text() + source[receive_end:])
    return {"baseline": BASELINE, "sendfile": sendfile, "native": native}


def main():
    variants = tools()
    os.environ["W13_RECEIVER_DYLIB"] = str(WORK / "receive.dylib")
    lib_sha = sha(WORK / "receive.dylib")
    size = 1 << 30
    orders = tuple(itertools.permutations(variants))
    with tempfile.TemporaryDirectory(prefix="w13-native-loop-") as scratch:
        root = Path(scratch)
        for streams in (1, 4):
            artifact = root / "artifact.bin"
            part = size // streams
            digest = subprocess.run([sys.executable, str(BASELINE), "prepare", str(artifact), str(part)],
                                    capture_output=True, text=True, timeout=120, check=True).stdout.strip()
            for attempt, order in enumerate(orders, start=1):
                directions = ("upload", "download") if attempt % 2 else ("download", "upload")
                for direction in directions:
                    for variant in order:
                        tool = variants[variant]
                        transfer.TOOL = tool
                        receipt = root / "receiver.json"
                        result = w13_host_headroom.measure(artifact, receipt, direction, streams, part, digest)
                        row = {"variant": variant, "tool_sha256": sha(tool),
                               "native_library_sha256": lib_sha if variant == "native" else None,
                               "python": platform.python_version(), "arch": platform.machine(),
                               "streams": streams, "attempt": attempt, "size_bytes": size,
                               "direction": direction, "sha256_per_stream": digest, **result}
                        print(json.dumps(row), flush=True)
                        if not result["ok"] or result["verified_bytes"] != size:
                            raise ValueError("W13 exact loopback transfer failed")
                        receipt.unlink()
            artifact.unlink()
    transfer.TOOL = BASELINE


if __name__ == "__main__":
    main()
