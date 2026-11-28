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
    os.environ["W13_RECEIVER_DYLIB"] = str(work / "receive.dylib")
    native = compare.tools()["native"]
    source = native.read_text()
    assert source.count("with socket.socket() as listener:") == 1
    assert source.count("with socket.create_connection((host, port), timeout=120) as sock:") == 1
    source = source.replace("with socket.socket() as listener:", "with _TransferListener() as listener:")
    source = source.replace("with socket.create_connection((host, port), timeout=120) as sock:",
                            "with _transfer_connection((host, port)) as sock:")
    tool = work / "native-buffered.py"
    preamble = (work / "buffers.py").read_text()
    head = source.index("def serve(")
    tool.write_text(source[:head] + preamble + source[head:])
    transfer.TOOL = tool
    with tempfile.TemporaryDirectory(prefix="w13-native-buffers-") as temporary:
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
                order = ("default", "tuned") if attempt % 2 else ("tuned", "default")
                for direction in directions:
                    for variant in order:
                        os.environ["W13_BUFFER_VARIANT"] = variant
                        result = w13_host_headroom.measure(artifact, receipt, direction, streams, part, digest)
                        row = {"variant": variant, "stream_count": streams, "attempt": attempt,
                               "tool_sha256": compare.sha(tool), "native_library_sha256": compare.sha(work / "receive.dylib"),
                               "python": platform.python_version(), "arch": platform.machine(),
                               "size_bytes": size, "direction": direction, "sha256_per_stream": digest, **result}
                        print(json.dumps(row), flush=True)
                        if not result["ok"] or result["verified_bytes"] != size:
                            raise ValueError("W13 exact buffered transfer failed")
                        receipt.unlink()
            artifact.unlink()


if __name__ == "__main__":
    main()
