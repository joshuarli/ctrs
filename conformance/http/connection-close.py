#!/usr/bin/env python3
"""Close propagation: a request that asks for the connection to close
(HTTP/1.1 `Connection: close`, or HTTP/1.0 without keep-alive) is answered
and then the server closes, as RFC 9112 section 9.6 requires and dockerd
does. A client that reads to the end of the stream must not hang."""
import socket
import sys
sys.path.insert(0, __file__.rsplit("/", 1)[0])
from common import Conn, report


def closes_after(sock, request):
    c = Conn(sock, timeout=3.0)
    try:
        c.send_all(request)
        status, _, body = c.read_response()
        if (status, body) != (200, b"OK"):
            return f"answer {status} {body!r}"
        try:
            rest = c.f.read(1)
        except socket.timeout:
            return "connection still open 3 s after the response"
        return None if rest == b"" else f"unexpected bytes after the response: {rest!r}"
    finally:
        c.close()


def run(sock):
    failures = []
    for name, request in (
        ("HTTP/1.1 Connection: close", b"GET /_ping HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n"),
        ("HTTP/1.0", b"GET /_ping HTTP/1.0\r\nhost: x\r\n\r\n"),
    ):
        problem = closes_after(sock, request)
        if problem:
            failures.append(f"{name}: {problem}")
    return report("connection-close", not failures, "; ".join(failures))


if __name__ == "__main__":
    sys.exit(run(sys.argv[1]))
