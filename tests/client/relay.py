#!/usr/bin/env python3
"""Byte-for-byte stream relay: relay.py LISTEN TARGET.

Each of LISTEN and TARGET is unix:PATH or tcp:HOST:PORT. Every accepted
connection is copied both ways to a new TARGET connection until either side
closes; nothing is parsed or rewritten. The four-cell runner uses it to give
the reference Docker Engine (whose socket lives inside a devbox container) a
Unix socket on the Mac, so both clients reach it through the same endpoint.
"""

import os
import socket
import sys
import threading


type Address = tuple[socket.AddressFamily, str | tuple[str, int]]


def address(spec: str) -> Address:
    kind, _, rest = spec.partition(":")
    if kind == "unix":
        return socket.AF_UNIX, rest
    if kind == "tcp":
        host, _, port = rest.rpartition(":")
        return socket.AF_INET, (host, int(port))
    raise SystemExit(f"relay.py: bad address {spec!r}; use unix:PATH or tcp:HOST:PORT")


def pump(src: socket.socket, dst: socket.socket) -> None:
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def serve(conn: socket.socket, target: Address) -> None:
    family, addr = target
    upstream = socket.socket(family, socket.SOCK_STREAM)
    try:
        upstream.connect(addr)
    except OSError as e:
        print(f"relay.py: connect {addr}: {e}", file=sys.stderr)
        conn.close()
        return
    back = threading.Thread(target=pump, args=(upstream, conn), daemon=True)
    back.start()
    pump(conn, upstream)
    back.join()
    conn.close()
    upstream.close()


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    family, addr = address(sys.argv[1])
    target = address(sys.argv[2])
    listener = socket.socket(family, socket.SOCK_STREAM)
    if family == socket.AF_UNIX:
        try:
            os.unlink(addr)
        except FileNotFoundError:
            pass
    else:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(addr)
    listener.listen(64)
    while True:
        conn, _ = listener.accept()
        threading.Thread(target=serve, args=(conn, target), daemon=True).start()


if __name__ == "__main__":
    main()
