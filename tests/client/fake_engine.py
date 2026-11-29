#!/usr/bin/env python3
"""A fake Docker Engine on a Unix socket: fake_engine.py SOCKET [ROUTES [API]].

Answers from fixtures/ROUTES (default routes.txt; see its header) with API
version API (default 1.47) and logs each request line to SOCKET.log, with
its Host header when FAKE_ENGINE_LOG_HOST is set. Request bodies are read and dropped;
a 204 or 304 answer has no body. capture.sh runs the pinned Docker CLI
against it to record the expected output that crates/ctrs/tests/
client_offline.rs checks `ctrs client` against, with the same fixtures.
"""

import json
import os
import re
import socket
import sys
import threading
from http import HTTPStatus
from pathlib import Path

HERE = Path(__file__).resolve().parent / "fixtures"


ROUTES = sys.argv[2] if len(sys.argv) > 2 else "routes.txt"
# The status "200-cut": the fixture's first half under the whole one's
# Content-Length, then the connection closes, as a body that breaks off.
CUT = -1
API = sys.argv[3] if len(sys.argv) > 3 else "1.47"


def routes() -> list[tuple[str, str, int, str]]:
    out = []
    for line in (HERE / ROUTES).read_text().splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        method, path, status, rest = line.split(" ", 3)
        out.append((method, path, CUT if status == "200-cut" else int(status), rest))
    return out


def answer(method: str, target: str) -> bytes:
    head = f"Api-Version: {API}\r\nOstype: linux\r\nServer: Docker/29.5.2 (linux)\r\n"
    path = re.sub(r"^/v[0-9.]+", "", target.split("?", 1)[0])
    if path == "/_ping":
        body = b"" if method == "HEAD" else b"OK"
        return f"HTTP/1.1 200 OK\r\n{head}Content-Type: text/plain; charset=utf-8\r\nContent-Length: 2\r\n\r\n".encode() + body
    for m, p, status, rest in routes():
        if m == method and p == path:
            if status == CUT:
                body = (HERE / rest).read_bytes()
                return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body[: len(body) // 2]
            if status == 200:
                body = (HERE / rest).read_bytes()
                return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body
            if status in (204, 304):
                return f"HTTP/1.1 {status} {HTTPStatus(status).phrase}\r\n{head}\r\n".encode()
            body = json.dumps({"message": rest}).encode() + b"\n"
            return f"HTTP/1.1 {status} Not Found\r\n{head}Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body
    body = json.dumps({"message": "page not found"}).encode() + b"\n"
    return f"HTTP/1.1 404 Not Found\r\n{head}Content-Type: application/json\r\nContent-Length: {len(body)}\r\n\r\n".encode() + body


def serve(conn: socket.socket, log) -> None:
    buf = b""
    with conn:
        while True:
            while b"\r\n\r\n" not in buf:
                data = conn.recv(65536)
                if not data:
                    return
                buf += data
            head, buf = buf.split(b"\r\n\r\n", 1)
            method, target, _ = head.split(b"\r\n", 1)[0].decode().split(" ", 2)
            headers = head.decode(errors="replace").lower()
            length = re.search(r"\r\ncontent-length: *(\d+)", headers)
            if length:
                while len(buf) < int(length.group(1)):
                    data = conn.recv(65536)
                    if not data:
                        return
                    buf += data
                buf = buf[int(length.group(1)):]
            elif "\r\ntransfer-encoding: chunked" in headers:
                while not re.search(rb"(^|\r\n)0\r\n\r\n", buf):
                    data = conn.recv(65536)
                    if not data:
                        return
                    buf += data
                buf = buf[re.search(rb"(^|\r\n)0\r\n\r\n", buf).end():]
            if not target.endswith("/_ping"):
                host = re.search(r"\r\nhost: *([^\r]*)", headers)
                log.write(f"{method} {target}" + (f" host={host.group(1) if host else ''}" if os.environ.get("FAKE_ENGINE_LOG_HOST") else "") + "\n")
                log.flush()
            data = answer(method, target)
            conn.sendall(data)
            if data.startswith(b"HTTP/1.1 200 OK") and len(data.split(b"\r\n\r\n", 1)[1]) < int(re.search(rb"Content-Length: (\d+)", data).group(1)):
                return


def main() -> None:
    sock = sys.argv[1]
    try:
        os.unlink(sock)
    except FileNotFoundError:
        pass
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(sock)
    listener.listen(16)
    log = open(sock + ".log", "a")
    while True:
        conn, _ = listener.accept()
        threading.Thread(target=serve, args=(conn, log), daemon=True).start()


if __name__ == "__main__":
    main()
