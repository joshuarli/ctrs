#!/usr/bin/env python3
"""`login` with no engine to answer: `ctrs client` and the pinned Docker
CLI against a fake registry, compared request by request (lane C11,
CTRS-145).

    tests/client/login_fallback.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--case REGEX]

When the engine gives no answer, Docker CLI 29.10.0 checks a new login
with the registry itself (`loginClientSide`), through a registry service
with no insecure registries: it tries every registry over HTTPS alone and
checks its certificate, even on a loopback address. The fake registry
serves HTTPS on 127.0.0.1 with a certificate for 127.0.0.1 and localhost
from a CA openssl makes for the run, and both clients trust that CA
through SSL_CERT_FILE. Go reads SSL_CERT_FILE on Linux alone, so on macOS
the cases that reach a certificate check are skipped. Its `/v2/` asks for
basic credentials or for a bearer token from its `/token` realm, by mode;
both hand out access to c11user with the password c11pass, and the token
service hands out a refresh token when the mode says so. A second, plain
HTTP registry answers a TLS handshake as Go's HTTP server answers a
request it cannot read, with `400 Bad Request`.

Each case runs once with each client, from the same config.json, with
DOCKER_HOST naming an engine that gives no answer: a missing socket, a
socket no one listens on, or one that answers with something that is not
HTTP. Compared: exit status, stdout, stderr (logrus's clock, Go's pointer
addresses and the client's name normalized), the config.json the case
leaves, as JSON, and every request the registries received: method, path,
query (the token request's in order) and the `Authorization` scheme with
the credential it carries. Every case also checks that the password and
the tokens reached neither stdout nor stderr. Exits 0 when every case
that ran matched, 1 otherwise.
"""

import argparse
import base64
import json
import os
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import threading
import urllib.parse
from collections.abc import Callable
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import scratch

PINNED_DOCKER = "29.10.0"
USER, PASSWORD = "c11user", "c11pass"
REFRESH = "c11-refresh-token"
SECRETS = [PASSWORD, REFRESH, "c11-token-"]
GO_TRUSTS_SSL_CERT_FILE = sys.platform != "darwin"


class Registry:
    """The fake registries' state: the mode, the tokens issued and every
    request received, in order."""

    def __init__(self) -> None:
        self.mode = ""
        self.tokens: set[str] = set()
        self.log: list[dict] = []
        self.lock = threading.Lock()

    def reset(self, mode: str) -> None:
        with self.lock:
            self.mode, self.tokens, self.log = mode, set(), []

    def issue(self) -> str:
        with self.lock:
            token = f"c11-token-{len(self.tokens)}"
            self.tokens.add(token)
            return token


def credential(header: str) -> str:
    """What an Authorization header carries, as the log records it."""
    if not header:
        return "none"
    scheme, _, value = header.partition(" ")
    if scheme == "Basic":
        return "basic " + base64.b64decode(value).decode(errors="replace")
    if scheme == "Bearer":
        return "bearer " + ("issued" if value.startswith("c11-token-") else value)
    return header


def handler(registry: Registry, realm: str) -> type:
    good = "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args: object) -> None:
            pass

        def reply(self, status: int, doc: object = None, headers: dict[str, str] | None = None) -> None:
            body = b"" if doc is None else json.dumps(doc).encode()
            self.send_response(status)
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            if doc is not None:
                self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self) -> None:
            url = urllib.parse.urlsplit(self.path)
            query = urllib.parse.parse_qsl(url.query, keep_blank_values=True)
            auth = self.headers.get("Authorization", "")
            with registry.lock:
                registry.log.append({"method": self.command, "path": url.path,
                                     "query": query if url.path == "/token" else sorted(query), "auth": credential(auth)})
            mode = registry.mode
            if url.path == "/token":
                if auth != good:
                    if mode == "token refused with errors":
                        return self.reply(401, {"errors": [{"code": "UNAUTHORIZED", "message": "c11 token service says no", "detail": None}]})
                    return self.reply(401, {"details": "c11 credentials refused"})
                grant = {"token": registry.issue(), "expires_in": 300, "issued_at": "2026-11-29T00:00:00Z"}
                if mode == "token with refresh token":
                    grant["refresh_token"] = REFRESH
                return self.reply(200, grant)
            if url.path != "/v2/":
                return self.reply(404, {"errors": [{"code": "NOT_FOUND", "message": "c11 no such route", "detail": None}]})
            if mode == "server error":
                return self.reply(500, {"errors": [{"code": "UNKNOWN", "message": "c11 broke", "detail": None}]})
            if mode == "open":
                return self.reply(200, {})
            if mode.startswith("token"):
                if auth.removeprefix("Bearer ") in registry.tokens:
                    return self.reply(200, {})
                return self.reply(401, {"errors": [{"code": "UNAUTHORIZED", "message": "authentication required", "detail": None}]},
                                  {"WWW-Authenticate": f'Bearer realm="{realm}/token",service="c11.test"'})
            if auth == good:
                if mode == "forbidden":
                    return self.reply(403, {"errors": [{"code": "DENIED", "message": "c11 denied", "detail": None}]})
                return self.reply(200, {})
            return self.reply(401, {"errors": [{"code": "UNAUTHORIZED", "message": "authentication required", "detail": None}]},
                              {"WWW-Authenticate": 'Basic realm="c11"'})

    return Handler


def make_certificates(d: Path) -> tuple[Path, Path, Path]:
    """A CA, and a certificate it signs for 127.0.0.1 and localhost."""
    ca, ca_key, cert, key = d / "ca.crt", d / "ca.key", d / "server.crt", d / "server.key"
    ext = d / "server.ext"
    ext.write_text("basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\nsubjectAltName=IP:127.0.0.1,DNS:localhost\n")
    ca_ext = d / "ca.ext"
    ca_ext.write_text("[req]\ndistinguished_name=dn\n[dn]\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n")
    ec = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
    quiet = {"check": True, "capture_output": True}
    subprocess.run(["openssl", "req", "-x509", *ec, "-keyout", str(ca_key), "-out", str(ca), "-days", "2", "-subj", "/CN=c11 test CA", "-config", str(ca_ext), "-extensions", "ca"], **quiet)
    subprocess.run(["openssl", "req", *ec, "-keyout", str(key), "-out", str(d / "server.csr"), "-subj", "/CN=127.0.0.1"], **quiet)
    subprocess.run(["openssl", "x509", "-req", "-in", str(d / "server.csr"), "-CA", str(ca), "-CAkey", str(ca_key), "-CAcreateserial", "-out", str(cert), "-days", "2", "-extfile", str(ext)], **quiet)
    return ca, cert, key


GO_BAD_REQUEST = b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n400 Bad Request"


class Services:
    """The run's listeners and the threads that answer them. Closing stops
    every thread, joins it and closes every socket."""

    def __init__(self) -> None:
        self.stopping = threading.Event()
        self.threads: list[threading.Thread] = []
        self.servers: list[ThreadingHTTPServer] = []
        self.sockets: list[socket.socket] = []

    def start(self, target: Callable[[], None]) -> None:
        thread = threading.Thread(target=target)
        thread.start()
        self.threads.append(thread)

    def registry(self, registry: Registry, tls: ssl.SSLContext) -> int:
        """The fake registry over HTTPS; returns its port."""
        server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
        port = server.server_address[1]
        server.RequestHandlerClass = handler(registry, f"https://127.0.0.1:{port}")
        server.socket = tls.wrap_socket(server.socket, server_side=True)
        self.servers.append(server)
        self.start(lambda: server.serve_forever(poll_interval=0.2))
        return port

    def answering(self, family: socket.AddressFamily, address: str | tuple[str, int], reply: bytes) -> socket.socket:
        """A listener that answers whatever it is sent with REPLY, then
        closes the connection."""
        listener = socket.socket(family)
        listener.bind(address)
        listener.listen(16)
        listener.settimeout(0.2)
        self.sockets.append(listener)

        def answer() -> None:
            while not self.stopping.is_set():
                try:
                    conn, _ = listener.accept()
                except TimeoutError:
                    continue
                with conn:
                    conn.settimeout(10)
                    try:
                        conn.recv(65536)
                        conn.sendall(reply)
                    except OSError:
                        pass

        self.start(answer)
        return listener

    def unheard(self, path: Path) -> None:
        """A socket bound at PATH that no one listens on."""
        unheard = socket.socket(socket.AF_UNIX)
        unheard.bind(str(path))
        self.sockets.append(unheard)

    def close(self) -> None:
        self.stopping.set()
        for server in self.servers:
            server.shutdown()
        for thread in self.threads:
            thread.join(timeout=10)
        for server in self.servers:
            server.server_close()
        for sock in self.sockets:
            sock.close()


def engines(services: Services, d: Path) -> dict[str, str]:
    """Engines that give no answer, as DOCKER_HOST values, by case engine."""
    services.unheard(d / "unheard.sock")
    services.answering(socket.AF_UNIX, str(d / "babbler.sock"), b"NOT HTTP\r\n\r\n")
    return {"missing": f"unix://{d}/missing.sock", "refused": f"unix://{d}/unheard.sock", "not_http": f"unix://{d}/babbler.sock"}


@dataclass
class Case:
    name: str
    args: list[str]
    mode: str = "basic"
    engine: str = "missing"
    config: dict = field(default_factory=dict)
    stdin: str = PASSWORD + "\n"
    # Reaches a certificate check, so it runs only where Go trusts SSL_CERT_FILE.
    trusted: bool = True


def cases() -> list[Case]:
    login = ["login", "-u", USER, "--password-stdin"]
    stored = {"auths": {"{tls}": {"auth": base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()}}}
    return [
        Case("basic", [*login, "{tls}"]),
        Case("basic wrong password", [*login, "{tls}"], stdin="nope\n"),
        Case("basic forbidden", [*login, "{tls}"], mode="forbidden"),
        Case("token", [*login, "{tls}"], mode="token"),
        Case("token with refresh token", [*login, "{tls}"], mode="token with refresh token"),
        Case("token refused with details", [*login, "{tls}"], mode="token", stdin="nope\n"),
        Case("token refused with errors", [*login, "{tls}"], mode="token refused with errors", stdin="nope\n"),
        Case("no credentials asked", [*login, "{tls}"], mode="open"),
        Case("server error", [*login, "{tls}"], mode="server error"),
        Case("localhost by name", [*login, "localhost:{tls_port}"]),
        Case("address with scheme and path", [*login, "https://{tls}/v1/"]),
        Case("existing auths kept", [*login, "{tls}"], config={"auths": {"other.test": {"auth": "b3RoZXI6b3RoZXI="}}}),
        Case("engine socket refused", [*login, "{tls}"], engine="refused"),
        Case("engine answers not HTTP", [*login, "{tls}"], engine="not_http"),
        Case("plain HTTP registry", [*login, "{plain}"], trusted=False),
        Case("closed port", [*login, "127.0.0.1:{closed}"], trusted=False),
        Case("closed port, engine socket refused", [*login, "127.0.0.1:{closed}"], engine="refused", trusted=False),
        Case("stored credentials", ["login", "{tls}"], config=stored, stdin="", trusted=False),
    ]


def expand(text: str, values: dict[str, str]) -> str:
    for k, v in values.items():
        text = text.replace("{" + k + "}", v)
    return text


LOGRUS_CLOCK = re.compile(r'^time="[^"]*"', re.M)
GO_POINTER = re.compile(r" 0x[0-9a-f]+\}")


def neutral(raw: bytes, cell: Path) -> str:
    text = raw.decode(errors="replace").replace(str(cell), "{cell}").replace("ctrs client", "docker")
    return GO_POINTER.sub(" 0xADDRESS}", LOGRUS_CLOCK.sub('time="<time>"', text))


def run_cell(argv: list[str], case: Case, cell: Path, registry: Registry, values: dict[str, str], engine: str, ca: Path | None) -> dict:
    cfg = cell / "config"
    cfg.mkdir(parents=True)
    (cfg / "config.json").write_text(expand(json.dumps(case.config), values))
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(cell), "DOCKER_CONFIG": str(cfg), "DOCKER_HOST": engine, "TZ": "UTC", "NO_COLOR": "1"}
    if ca:
        env["SSL_CERT_FILE"] = str(ca)
    registry.reset(case.mode)
    p = subprocess.run(argv + [expand(a, values) for a in case.args], env=env, input=case.stdin.encode(), capture_output=True, timeout=120, check=False)
    with registry.lock:
        requests = list(registry.log)
    return {"exit": p.returncode, "stdout": neutral(p.stdout, cell), "stderr": neutral(p.stderr, cell),
            "config": json.loads((cfg / "config.json").read_text()), "requests": requests}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--case", default="", help="only cases whose name matches this regular expression")
    args = parser.parse_args()
    version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, check=False).stdout
    if f"version {PINNED_DOCKER}," not in version:
        raise SystemExit(f"login_fallback.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
    client = str(Path(args.client).resolve())
    work = scratch.Short("c11login-")
    registry = Registry()
    services = Services()
    selected = [c for c in cases() if re.search(args.case, c.name)]
    try:
        ca = cert = key = None
        tls = None
        if shutil.which("openssl"):
            ca, cert, key = make_certificates(work.path)
            tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            tls.load_cert_chain(str(cert), str(key))
        elif any(c.trusted for c in selected) and GO_TRUSTS_SSL_CERT_FILE:
            raise SystemExit("login_fallback.py: openssl is needed to make the registry's certificate")
        tls_port = services.registry(registry, tls) if tls else 0
        plain_port = services.answering(socket.AF_INET, ("127.0.0.1", 0), GO_BAD_REQUEST).getsockname()[1]
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            closed = probe.getsockname()[1]
        endpoints = engines(services, work.path)
        values = {"tls": f"127.0.0.1:{tls_port}", "tls_port": str(tls_port), "plain": f"127.0.0.1:{plain_port}", "closed": str(closed)}
        passed = failed = skipped = 0
        for i, case in enumerate(selected):
            if case.trusted and not GO_TRUSTS_SSL_CERT_FILE:
                print(f"{case.name:40} skipped: Go reads SSL_CERT_FILE on Linux alone")
                skipped += 1
                continue
            engine = endpoints[case.engine]
            docker = run_cell([args.docker], case, work.path / f"{i}-docker", registry, values, engine, ca)
            ours = run_cell([client, "client"], case, work.path / f"{i}-client", registry, values, engine, ca)
            problems = [f"{k}: docker {docker[k]!r}\n      ctrs client {ours[k]!r}" for k in docker if docker[k] != ours[k]]
            problems += [f"a secret reached the output: {s}" for s in SECRETS if s in ours["stdout"] + ours["stderr"]]
            passed += not problems
            failed += bool(problems)
            print(f"{case.name:40} {'pass' if not problems else 'FAIL'} (exit {ours['exit']}, {len(ours['requests'])} requests)", flush=True)
            for p in problems:
                print(f"    {p}")
    finally:
        services.close()
        work.close()
    print(f"login_fallback.py: {passed} pass, {failed} fail, {skipped} skipped ({version.strip()}, {sys.platform})")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("login_fallback.py: interrupted", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
