import importlib.util
import json
import os
from pathlib import Path
import socket
import tempfile
from contextlib import contextmanager

import compare

os.environ["W13_RECEIVER_DYLIB"] = str(compare.WORK / "receive.dylib")
spec = importlib.util.spec_from_file_location("w13", compare.tools()["native"])
tool = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tool)

@contextmanager
def socket_pair():
    writer, reader = socket.socketpair()
    with writer, reader:
        yield writer, reader

with tempfile.TemporaryDirectory() as directory:
    expected = Path(directory) / "artifact"
    expected.write_bytes(b"abcd")
    for payload, valid in ((b"abcdabcdab", True), (b"abcxabcdab", False),
                           (b"abcdabcd", False), (b"abcdabcdabc", False)):
        with socket_pair() as (writer, reader):
            reader.settimeout(1)
            header = {"id": "0", "bytes": 10, "sha256": "pinned"}
            writer.sendall(json.dumps(header).encode() + b"\n" + payload)
            writer.shutdown(socket.SHUT_WR)
            receipt = tool.receive(reader, "0", 10, "pinned", expected)
            assert (receipt["error"] is None) == valid, receipt
            assert (receipt["sha256"] == "pinned") == valid, receipt
            if valid:
                assert receipt["bytes"] == 10 and receipt["first_byte_seconds"] >= 0
    with socket_pair() as (writer, reader):
        reader.settimeout(.01)
        writer.sendall(json.dumps(header).encode() + b"\n")
        receipt = tool.receive(reader, "0", 10, "pinned", expected)
        assert receipt["error"] and "timed out" in receipt["error"].lower(), receipt
print("exact, corrupt, short, long and stalled payload controls passed")
