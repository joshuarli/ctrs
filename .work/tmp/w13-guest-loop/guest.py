import concurrent.futures
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import socket
import subprocess
import sys
import tempfile
import time

TOOLS = {mode: Path("/tmp/w13-" + mode + ".py") for mode in ("baseline", "native")}
LIB = Path("/tmp/w13-receiver.so")
TOTAL = 1 << 30
SIZE_CAP = 120


def sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def admission(root):
    os.environ["W13_RECEIVER_DYLIB"] = str(LIB)
    spec = importlib.util.spec_from_file_location("w13_native", TOOLS["native"])
    native = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(native)
    source = root / "admission.bin"
    source.write_bytes(b"abcd")
    controls = ((b"abcdabcd", True), (b"abcdabce", False), (b"abcdabc", False), (b"abcdabcdx", False))
    for payload, accept in controls:
        writer, reader = socket.socketpair()
        with writer, reader:
            reader.settimeout(1)
            header = {"id": "0", "bytes": 8, "sha256": "admission"}
            writer.sendall(json.dumps(header).encode() + b"\n" + payload)
            writer.shutdown(socket.SHUT_WR)
            receipt = native.receive(reader, "0", 8, "admission", source)
            if (receipt["error"] is None) != accept or (receipt["sha256"] == "admission") != accept:
                raise ValueError("Linux receiver admission failed")


def command(tool, args):
    return [sys.executable, str(tool), *map(str, args)]


def checked(tool, args):
    result = subprocess.run(command(tool, args), capture_output=True, text=True, timeout=SIZE_CAP, check=True)
    return result.stdout.strip()


def transfer(tool, direction, streams, artifact, part, digest, received):
    with socket.socket() as allocator:
        allocator.bind(("127.0.0.1", 0))
        port = allocator.getsockname()[1]
    address = ("127.0.0.1", port)
    server = subprocess.Popen(command(tool, ["server", *address, direction, streams,
                                            artifact, part, digest, received]),
                              stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
    try:
        time.sleep(0.5)
        if server.poll() is not None:
            raise RuntimeError("loopback server exited: " + server.communicate()[1])
        client = json.loads(checked(tool, ["client", *address, direction, streams, artifact, part, digest]))
        _, error = server.communicate(timeout=SIZE_CAP)
        if server.returncode:
            raise RuntimeError("loopback server failed: " + error)
        server_rows = json.loads(received.read_text())
        received.unlink()
        return client, server_rows
    finally:
        if server.poll() is None:
            server.kill()
            server.wait()
        server.stderr.close()


def main():
    if platform.machine() != "aarch64" or platform.system() != "Linux":
        raise ValueError("W13 control requires native Linux ARM64")
    start, stop = map(int, sys.argv[1:])
    with tempfile.TemporaryDirectory(dir="/w13") as scratch:
        root = Path(scratch)
        admission(root)
        lib_sha = sha(LIB)
        tool_shas = {name: sha(path) for name, path in TOOLS.items()}
        for streams in (1, 4):
            part = TOTAL // streams
            artifact = root / "artifact.bin"
            digest = checked(TOOLS["baseline"], ["prepare", artifact, part])
            if len(digest) != 64:
                raise ValueError("fixture returned an invalid artifact identity")
            for pair in range(start, stop + 1):
                directions = ("upload", "download") if pair % 2 else ("download", "upload")
                modes = ("baseline", "native") if pair % 2 else ("native", "baseline")
                for direction in directions:
                    for mode in modes:
                        client, server = transfer(TOOLS[mode], direction, streams, artifact,
                                                  part, digest, root / "receiver.json")
                        print(json.dumps({"variant": mode, "pair": pair, "direction": direction,
                                          "streams": streams, "size_bytes": TOTAL, "digest": digest,
                                          "arch": platform.machine(), "kernel": platform.release(),
                                          "python": platform.python_version(), "tool_sha256": tool_shas[mode],
                                          "library_sha256": lib_sha, "client":client, "server":server}), flush=True)
            artifact.unlink()


if __name__ == "__main__":
    main()
