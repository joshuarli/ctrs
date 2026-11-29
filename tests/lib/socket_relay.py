import json
import os
import socket
import subprocess
import sys
import time
import uuid

ctrs = sys.argv[1] == "Ctrs"
suffix = uuid.uuid4().hex[:12]
server = "cs-relay-server-" + suffix
other = "cs-relay-other-" + suffix
clients = []
code = '''import socketserver
class Handler(socketserver.BaseRequestHandler):
    def handle(self):
        if self.request.recv(1):
            block = b'x' * 65536
            for _ in range(8192):
                self.request.sendall(block)
class Server(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True
Server(('0.0.0.0', 8080), Handler).serve_forever()
'''


def run(*args, timeout=60):
    return subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout, check=True).stdout.strip()


def counts():
    sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    sock.settimeout(5)
    try:
        sock.connect(os.environ["CTRS_SOCKET"])
        sock.sendall(b"GET /ctrs/relays HTTP/1.0\r\nHost: localhost\r\n\r\n")
        data = b""
        while True:
            part = sock.recv(65536)
            if not part:
                break
            data += part
        return json.loads(data.split(b"\r\n\r\n", 1)[1])["published"]
    finally:
        sock.close()


try:
    mapped = os.environ.get("CTRS_TEST_RELAY_PORT", "0")
    run("run", "-d", "--name", server, "-p", f"0.0.0.0:{mapped}:8080", "python:3.13-alpine", "python", "-u", "-c", code, timeout=120)
    run("run", "-d", "--name", other, "alpine:3.23", "sleep", "300", timeout=120)
    run("exec", server, "python", "-c", "import socket,time\nfor _ in range(100):\n try:\n  socket.create_connection((\"127.0.0.1\",8080),timeout=1).close(); break\n except OSError: time.sleep(.1)\nelse: raise SystemExit(1)")
    port = int(os.environ.get("CTRS_TEST_RELAY_CONNECT_PORT", run("port", server, "8080/tcp").splitlines()[0].rsplit(":", 1)[1]))
    before = counts() if ctrs else None
    deadline = time.monotonic() + 60
    attempts = 0
    while True:
        client = socket.create_connection(("127.0.0.1", port), timeout=5)
        clients.append(client)
        attempts += 1
        if not ctrs:
            break
        accepted_by = time.monotonic() + 6
        while time.monotonic() < accepted_by:
            current = counts()
            if current["vsock"] > before["vsock"] or current["nat_leg"] > before["nat_leg"] or current["vmnet"] > before["vmnet"]:
                break
            time.sleep(.001)
        if current["vsock"] > before["vsock"]:
            break
        if current == before:
            raise RuntimeError(f"relay did not accept the connection: {before} {current} port={port} clients={len(clients)}")
        before = current
        if len(clients) > 16:
            clients.pop(0).close()
        if time.monotonic() >= deadline or attempts >= 2000:
            raise RuntimeError("could not force a published-port vsock relay")
    client.sendall(b"x")
    client.settimeout(10)
    if client.recv(1) != b"x":
        raise RuntimeError("published download did not start")
    time.sleep(3)
    started = time.monotonic()
    run("exec", other, "true", timeout=10)
    elapsed = time.monotonic() - started
    print(f"relay held; exec answered in {elapsed:.3f}s; connections={len(clients)}")
except (subprocess.SubprocessError, OSError, ValueError, RuntimeError) as error:
    print(error, file=sys.stderr)
    sys.exit(1)
finally:
    for client in clients:
        client.close()
    for name in (other, server):
        try:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        except subprocess.TimeoutExpired:
            pass
