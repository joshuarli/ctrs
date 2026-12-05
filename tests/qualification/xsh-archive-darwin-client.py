"""Exercise the real native client against compressed archive responses."""

import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import threading

STAT = "eyJuYW1lIjoieCIsInNpemUiOjY0LCJtb2RlIjoyMTQ3NDg0MTQxLCJtdGltZSI6IjIwMjYtMDEtMDFUMDA6MDA6MDBaIiwibGlua1RhcmdldCI6IiJ9"


def main() -> int:
    binary = pathlib.Path(sys.argv[1]).resolve(strict=True)
    fixtures = pathlib.Path(sys.argv[2]).resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="ctrs-darwin-client-") as tmp:
        root = pathlib.Path(tmp)
        tools = root / "tools"
        tools.mkdir()
        for tool in ("bzip2", "xz", "zstd"):
            stub = tools / tool
            stub.write_text(f"#!/bin/sh\necho invoked > '{root / (tool + '-invoked')}'\nexit 1\n")
            stub.chmod(0o755)
        for format_name in ("bz2", "xz", "zst"):
            body = (fixtures / f"copy.tar.{format_name}").read_bytes()
            path = root / f"{format_name}.sock"
            destination = root / format_name
            destination.mkdir()
            server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            server.bind(str(path))
            server.listen()
            server.settimeout(0.2)
            finished = threading.Event()
            requests = []

            def serve(server=server, finished=finished, requests=requests, body=body) -> None:
                while not finished.is_set():
                    try:
                        connection, _ = server.accept()
                    except TimeoutError:
                        continue
                    except OSError:
                        break
                    with connection:
                        connection.settimeout(5)
                        data = b""
                        while b"\r\n\r\n" not in data:
                            block = connection.recv(8192)
                            if not block:
                                break
                            data += block
                        request = data.split(b"\r\n", 1)[0]
                        requests.append(request)
                        payload = b"" if request.startswith(b"HEAD ") else body
                        headers = (
                            f"HTTP/1.1 200 OK\r\nX-Docker-Container-Path-Stat: {STAT}\r\n"
                            f"Content-Length: {len(payload)}\r\nConnection: close\r\n\r\n"
                        ).encode()
                        connection.sendall(headers + payload)

            worker = threading.Thread(target=serve)
            worker.start()
            try:
                env = dict(os.environ, HOME=str(root), DOCKER_CONFIG=str(root / "config"), PATH=str(tools))
                env.pop("DOCKER_CONTEXT", None)
                result = subprocess.run(
                    [str(binary), "client", "-H", f"unix://{path}", "cp", "web:/x", str(destination)],
                    env=env, capture_output=True, text=True, timeout=30, check=False,
                )
            finally:
                finished.set()
                worker.join(timeout=2)
                server.close()
            if worker.is_alive() or result.returncode:
                raise RuntimeError(f"{format_name}: exit {result.returncode}: {result.stderr}")
            if not any(request.startswith(b"HEAD /_ping ") for request in requests):
                raise RuntimeError(f"{format_name}: no daemon ping: {requests}")
            if not any(request.startswith(b"GET ") and b"/archive" in request for request in requests):
                raise RuntimeError(f"{format_name}: no archive GET request: {requests}")
            if (destination / "x/f").read_bytes() != b"hello c7\n":
                raise RuntimeError(f"{format_name}: incorrect output")
            print(f"CLIENT_COMPRESSED_OK {format_name}")
        for tool in ("bzip2", "xz", "zstd"):
            if (root / f"{tool}-invoked").exists():
                raise RuntimeError(f"{tool} stub ran")
        print("NO_CLIENT_CODEC_STUB_EXEC")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
