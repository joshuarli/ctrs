"""Prints every TCP and UDP payload sent to the port in argv[1], gzip and zlib unpacked."""

import gzip
import socket
import sys
import threading
import zlib


def show(kind: str, payload: bytes) -> None:
    if payload[:2] == b"\x1f\x8b":
        payload = b"gzip:" + gzip.decompress(payload)
    elif payload[:1] == b"\x78":
        payload = b"zlib:" + zlib.decompress(payload)
    print(kind, repr(payload), flush=True)


def serve_tcp(port: int) -> None:
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("0.0.0.0", port))
    server.listen(16)
    while True:
        conn, _ = server.accept()
        threading.Thread(target=read_tcp, args=(conn,), daemon=True).start()


def read_tcp(conn: socket.socket) -> None:
    while True:
        payload = conn.recv(65536)
        if not payload:
            return
        show("TCP", payload)


def main() -> None:
    port = int(sys.argv[1])
    threading.Thread(target=serve_tcp, args=(port,), daemon=True).start()
    udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    udp.bind(("0.0.0.0", port))
    print("ready", flush=True)
    while True:
        show("UDP", udp.recvfrom(65536)[0])


main()
