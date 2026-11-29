"""Takes TCP connections on the port in argv[1] but reads them only while
/tmp/go exists, counting the lines marked `L:<name>:` per name; the
totals, as `name=count` words, are kept in /tmp/counts."""

import os
import re
import socket
import sys
import threading
import time

MARK = re.compile(rb"L:([a-z]+):")
counts: dict[str, int] = {}
lock = threading.Lock()


def save() -> None:
    with lock:
        text = " ".join(f"{k}={v}" for k, v in sorted(counts.items()))
    with open("/tmp/counts.tmp", "w") as f:
        f.write(text + "\n")
    os.replace("/tmp/counts.tmp", "/tmp/counts")


def read(conn: socket.socket) -> None:
    rest = b""
    while True:
        if not os.path.exists("/tmp/go"):
            time.sleep(0.05)
            continue
        data = conn.recv(1 << 16)
        if not data:
            return
        *lines, rest = (rest + data).split(b"\n")
        with lock:
            for line in lines:
                m = MARK.search(line)
                if m:
                    name = m[1].decode()
                    counts[name] = counts.get(name, 0) + 1
        save()


def main() -> None:
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("0.0.0.0", int(sys.argv[1])))
    server.listen(16)
    save()
    print("ready", flush=True)
    while True:
        conn, _ = server.accept()
        threading.Thread(target=read, args=(conn,), daemon=True).start()


main()
