#!/usr/bin/env python3
"""Registry requests through HTTP proxies: `ctrs client` and the pinned
Docker CLI, compared request by request (lane C12, CTRS-149).

    tests/client/proxy.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--case REGEX]

Docker CLI 29.10.0's registry transport takes its proxy from Go's
`http.ProxyFromEnvironment`: `HTTPS_PROXY` for an https URL and
`HTTP_PROXY` for an http one (each else its lowercase name, an empty value
counting as unset), never for localhost or a loopback address nor for a
host `NO_PROXY` names. An https request goes through a `CONNECT` tunnel; an
http one is sent to the proxy in absolute form. A proxy URL may be https,
whose certificate is checked as the registry's is.

The registry is manifest_auth.py's fake token registry, serving plain
HTTP and, with a certificate a throwaway CA signs, HTTPS on 127.0.0.1. The
cases name it `registry.c12.test`, which resolves nowhere, so a request
that bypasses the proxy fails to resolve. Its token realm is on
127.0.0.1, which no proxy carries. The proxy maps `registry.c12.test` to
127.0.0.1 and answers by mode: open, asking for the user c12user with
the password `c12 pass`, refusing with 403, a 407 with no reason, closing
without a word, or answering with something that is not HTTP; a case
may also set the registry's mode (manifest_auth.py's), as the one whose
registry answers a TLS handshake with neither TLS nor HTTP does. It serves
plain HTTP and, on a second port, HTTPS with its own certificate. A third
port speaks SOCKS5, which Go also takes from `socks5://` and `socks5h://`
proxy URLs: open, asking for the same user, or refusing every target.

Each case runs once with each client, from the same config.json, with no
engine. Compared: exit status, stdout, stderr (the client's name, the
cell's directory and logrus's clock normalized), every request the proxy
received and every request the registry received. A `CONNECT` is logged
whole: its request line and every header in order, a
`Proxy-Authorization` decoded. A request the proxy forwards is logged by
its request line and the headers a proxy acts on, `Host` and
`Proxy-Authorization`, by lowercase name: its other headers are the
registry request's own, which the registry log records as
manifest_auth.py does (Go also orders `Accept` values by map
iteration). Exits 0 when every case matched, 1 otherwise.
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

import manifest_auth
import scratch
import testca

PINNED_DOCKER = "29.10.0"
REGISTRY_HOST = "registry.c12.test"
PROXY_USER, PROXY_PASSWORD = "c12user", "c12 pass"
SECRETS = [*manifest_auth.SECRETS, PROXY_PASSWORD]
FORWARDED_HEADERS = ("host", "proxy-authorization")


class Proxy:
    """The proxy's mode and every request it received, in order."""

    def __init__(self) -> None:
        self.mode = "open"
        self.log: list[dict] = []
        self.lock = threading.Lock()

    def reset(self, mode: str) -> None:
        with self.lock:
            self.mode, self.log = mode, []


def read_head(conn: socket.socket) -> tuple[bytes, bytes]:
    """A request head and the bytes read after it."""
    data = b""
    while b"\r\n\r\n" not in data:
        chunk = conn.recv(65536)
        if not chunk:
            raise ConnectionError("the client closed before a request head")
        data += chunk
    head, _, rest = data.partition(b"\r\n\r\n")
    return head, rest


def pump(src: socket.socket, dst: socket.socket) -> None:
    try:
        while chunk := src.recv(65536):
            dst.sendall(chunk)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def relay(a: socket.socket, b: socket.socket) -> None:
    back = threading.Thread(target=pump, args=(b, a), daemon=True)
    back.start()
    pump(a, b)
    back.join(timeout=30)


def target_port(authority: str) -> int | None:
    """The local port a request for AUTHORITY goes to, if it names the registry."""
    host, _, port = authority.rpartition(":")
    return int(port) if host == REGISTRY_HOST and port.isdigit() else None


def serve(proxy: Proxy, conn: socket.socket) -> None:
    with conn:
        conn.settimeout(30)
        try:
            head, rest = read_head(conn)
        except (OSError, ConnectionError):
            return
        lines = head.decode("latin-1").split("\r\n")
        method, target, version = (lines[0].split(" ", 2) + ["", ""])[:3]
        headers = [tuple(part.strip() for part in line.split(":", 1)) for line in lines[1:] if ":" in line]
        shown = [(k, decode_basic(v) if k.lower() == "proxy-authorization" else v) for k, v in headers]
        if method != "CONNECT":
            shown = [(k.lower(), v) for k, v in shown if k.lower() in FORWARDED_HEADERS]
        with proxy.lock:
            mode = proxy.mode
            proxy.log.append({"line": f"{method} {target} {version}", "headers": shown})
        given = dict((k.lower(), v) for k, v in headers).get("proxy-authorization", "")
        wanted = "Basic " + base64.b64encode(f"{PROXY_USER}:{PROXY_PASSWORD}".encode()).decode()
        if mode == "close":
            return
        if mode == "not http":
            conn.sendall(b"SSH-2.0-c12\r\n")
            return
        if mode == "forbid":
            conn.sendall(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
            return
        if mode == "bare 407":
            conn.sendall(b"HTTP/1.1 407\r\nContent-Length: 0\r\n\r\n")
            return
        if mode == "auth" and given != wanted:
            conn.sendall(b'HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm="c12"\r\nContent-Length: 0\r\n\r\n')
            return
        if method == "CONNECT":
            port = target_port(target)
            if port is None:
                conn.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
                return
            with socket.create_connection(("127.0.0.1", port), timeout=30) as upstream:
                conn.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
                if rest:
                    upstream.sendall(rest)
                relay(conn, upstream)
            return
        url = urllib.parse.urlsplit(target)
        port = target_port(url.netloc)
        if url.scheme != "http" or port is None:
            conn.sendall(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n")
            return
        path = url.path + (f"?{url.query}" if url.query else "")
        kept = [f"{k}: {v}" for k, v in headers if k.lower() != "proxy-authorization"]
        with socket.create_connection(("127.0.0.1", port), timeout=30) as upstream:
            upstream.sendall("\r\n".join([f"{method} {path} {version}", *kept, "", ""]).encode("latin-1") + rest)
            relay(conn, upstream)


def recv_exact(conn: socket.socket, n: int) -> bytes:
    data = b""
    while len(data) < n:
        chunk = conn.recv(n - len(data))
        if not chunk:
            raise ConnectionError("the client closed inside a SOCKS message")
        data += chunk
    return data


def serve_socks(proxy: Proxy, conn: socket.socket) -> None:
    """A SOCKS5 proxy: no authentication, or in mode auth the user
    c12user with the password `c12 pass`; in mode refuse it answers every
    connect request with reply code 5, connection refused."""
    with conn:
        conn.settimeout(30)
        try:
            version, count = recv_exact(conn, 2)
            methods = list(recv_exact(conn, count))
            with proxy.lock:
                mode = proxy.mode
                entry = {"socks": version, "methods": methods}
                proxy.log.append(entry)
            if mode == "auth":
                if 2 not in methods:
                    conn.sendall(b"\x05\xff")
                    return
                conn.sendall(b"\x05\x02")
                _, ulen = recv_exact(conn, 2)
                user = recv_exact(conn, ulen).decode()
                (plen,) = recv_exact(conn, 1)
                password = recv_exact(conn, plen).decode()
                entry["user"] = f"{user}:{password}"
                if (user, password) != (PROXY_USER, PROXY_PASSWORD):
                    conn.sendall(b"\x01\x01")
                    return
                conn.sendall(b"\x01\x00")
            else:
                conn.sendall(b"\x05\x00")
            _, command, _, kind = recv_exact(conn, 4)
            if kind == 3:
                (n,) = recv_exact(conn, 1)
                host = recv_exact(conn, n).decode()
            else:
                host = socket.inet_ntop(socket.AF_INET if kind == 1 else socket.AF_INET6, recv_exact(conn, 4 if kind == 1 else 16))
            port = int.from_bytes(recv_exact(conn, 2), "big")
            entry.update({"command": command, "address type": kind, "target": f"{host}:{port}"})
            local = target_port(f"{host}:{port}")
            if mode == "refuse" or local is None:
                conn.sendall(b"\x05\x05\x00\x01" + bytes(6))
                return
            with socket.create_connection(("127.0.0.1", local), timeout=30) as upstream:
                conn.sendall(b"\x05\x00\x00\x01\x7f\x00\x00\x01" + upstream.getsockname()[1].to_bytes(2, "big"))
                relay(conn, upstream)
        except (OSError, ConnectionError, ValueError):
            return


def decode_basic(value: str) -> str:
    scheme, _, credentials = value.partition(" ")
    if scheme != "Basic":
        return value
    return "basic " + base64.b64decode(credentials).decode(errors="replace")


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

    def registry(self, registry: manifest_auth.Registry, tls: ssl.SSLContext | None, realm_port: int) -> int:
        """The fake registry, over HTTPS with TLS, else plain HTTP; returns its port."""
        server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
        server.RequestHandlerClass = manifest_auth.handler(registry, realm_port or server.server_address[1])
        if tls:
            server.socket = tls.wrap_socket(server.socket, server_side=True)
        self.servers.append(server)
        self.start(lambda: server.serve_forever(poll_interval=0.2))
        return server.server_address[1]

    def proxy(self, proxy: Proxy, tls: ssl.SSLContext | None, protocol: Callable[[Proxy, socket.socket], None] = serve) -> int:
        """The proxy, over TLS with a context, speaking PROTOCOL; returns its port."""
        listener = socket.socket()
        listener.bind(("127.0.0.1", 0))
        listener.listen(64)
        listener.settimeout(0.2)
        self.sockets.append(listener)

        def accept() -> None:
            while not self.stopping.is_set():
                try:
                    conn, _ = listener.accept()
                except TimeoutError:
                    continue
                conn.settimeout(30)
                if tls:
                    try:
                        conn = tls.wrap_socket(conn, server_side=True)
                    except (OSError, ssl.SSLError):
                        conn.close()
                        continue
                threading.Thread(target=protocol, args=(proxy, conn), daemon=True).start()

        self.start(accept)
        return listener.getsockname()[1]

    def closed_port(self) -> int:
        """A port no one listens on."""
        probe = socket.socket()
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
        probe.close()
        return port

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


@dataclass
class Case:
    name: str
    args: list[str]
    env: dict[str, str]
    mode: str = "open"
    config: dict = field(default_factory=dict)
    registry_mode: str = ""
    setup: list[list[str]] = field(default_factory=list)
    stdin: str = ""


def cases() -> list[Case]:
    tls_app = "{registry}:{tls}/c10/app:1"
    plain_app = "{registry}:{plain}/c10/app:1"
    inspect = ["manifest", "inspect", "--insecure", tls_app]
    via = {"HTTPS_PROXY": "http://127.0.0.1:{proxy}"}
    both = {"HTTPS_PROXY": "http://127.0.0.1:{proxy}", "HTTP_PROXY": "http://127.0.0.1:{proxy}"}
    creds = {"auths": {"{registry}:{tls}": {"auth": base64.b64encode(f"{manifest_auth.USER}:{manifest_auth.PASSWORD}".encode()).decode()}}}
    made = [["manifest", "create", "--insecure", "{registry}:{tls}/c10/list:1", tls_app]]
    return [
        Case("connect", inspect, via),
        Case("connect lowercase name", inspect, {"https_proxy": "http://127.0.0.1:{proxy}"}),
        Case("connect empty uppercase name", inspect, {"HTTPS_PROXY": "", "https_proxy": "http://127.0.0.1:{proxy}"}),
        Case("connect without scheme", inspect, {"HTTPS_PROXY": "127.0.0.1:{proxy}"}),
        Case("connect with credentials", inspect, {"HTTPS_PROXY": "http://c12user:c12%20pass@127.0.0.1:{proxy}"}, mode="auth"),
        Case("connect registry credentials", ["manifest", "inspect", "--insecure", "-v", tls_app], via, config=creds),
        Case("connect authentication required", inspect, via, mode="auth"),
        Case("connect forbidden", inspect, via, mode="forbid"),
        Case("connect status without reason", inspect, via, mode="bare 407"),
        Case("connect closed", inspect, via, mode="close"),
        Case("connect not http", inspect, via, mode="not http"),
        Case("proxy refuses connections", inspect, {"HTTPS_PROXY": "http://127.0.0.1:{closed}"}),
        Case("proxy name unresolvable", inspect, {"HTTPS_PROXY": "http://proxy.c12.test:3128"}),
        Case("proxy unparsable", inspect, {"HTTPS_PROXY": "http://[::1"}),
        Case("no_proxy names the host", inspect, {**via, "NO_PROXY": REGISTRY_HOST}),
        Case("no_proxy domain suffix", inspect, {**via, "no_proxy": ".c12.test"}),
        Case("no_proxy wildcard domain", inspect, {**via, "NO_PROXY": "*.c12.test"}),
        Case("no_proxy other port", inspect, {**via, "NO_PROXY": f"{REGISTRY_HOST}:1"}),
        Case("no_proxy star", inspect, {**via, "NO_PROXY": "other.test, *"}),
        Case("no_proxy other names", inspect, {**via, "NO_PROXY": "c12.test.example,10.0.0.0/8,[::1]"}),
        Case("http proxy for plain http", ["manifest", "inspect", "--insecure", plain_app], both),
        Case("https through a proxy to a registry that answers neither TLS nor HTTP", ["manifest", "inspect", "--insecure", plain_app], both, registry_mode="not http"),
        Case("http proxy with credentials", ["manifest", "inspect", "--insecure", plain_app], {k: "http://c12user:c12%20pass@127.0.0.1:{proxy}" for k in both}, mode="auth"),
        Case("http proxy in a cgi environment", ["manifest", "inspect", "--insecure", plain_app], {**both, "REQUEST_METHOD": "GET"}),
        Case("https proxy", inspect, {"HTTPS_PROXY": "https://127.0.0.1:{tls_proxy}"}),
        Case("socks5", inspect, {"HTTPS_PROXY": "socks5://127.0.0.1:{socks}"}),
        Case("socks5h", inspect, {"HTTPS_PROXY": "socks5h://127.0.0.1:{socks}"}),
        Case("socks5 with credentials", inspect, {"HTTPS_PROXY": "socks5://c12user:c12%20pass@127.0.0.1:{socks}"}, mode="auth"),
        Case("socks5 authentication required", inspect, {"HTTPS_PROXY": "socks5://127.0.0.1:{socks}"}, mode="auth"),
        Case("socks5 wrong password", inspect, {"HTTPS_PROXY": "socks5://c12user:nope@127.0.0.1:{socks}"}, mode="auth"),
        Case("socks5 connection refused", inspect, {"HTTPS_PROXY": "socks5://127.0.0.1:{socks}"}, mode="refuse"),
        Case("socks5 for plain http", ["manifest", "inspect", "--insecure", plain_app], {k: "socks5://127.0.0.1:{socks}" for k in both}),
        Case("push", ["manifest", "push", "--insecure", "{registry}:{tls}/c10/list:1"], via, config=creds, setup=made),
    ]


def expand(text: str, values: dict[str, str]) -> str:
    for k, v in values.items():
        text = text.replace("{" + k + "}", v)
    return text


def neutral(raw: bytes, cell: Path) -> str:
    text = raw.decode(errors="replace").replace("ctrs client", "docker").replace(str(cell), "{cell}")
    return re.sub(r'time="[^"]*"', 'time="<time>"', text)


def run_cell(argv: list[str], case: Case, cell: Path, registry: manifest_auth.Registry, proxy: Proxy, values: dict[str, str], docker: str) -> dict:
    cfg = cell / "config"
    cfg.mkdir(parents=True)
    (cfg / "config.json").write_text(expand(json.dumps(case.config), values))
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(cell), "DOCKER_CONFIG": str(cfg), "DOCKER_HOST": f"unix://{cell}/no-engine.sock", "TZ": "UTC", "NO_COLOR": "1"}
    env.update({k: expand(v, values) for k, v in case.env.items()})
    proxy.reset("open")
    registry.reset("")
    for step in case.setup:
        subprocess.run([docker, *[expand(a, values) for a in step]], env=env, capture_output=True, check=True, timeout=60)
    proxy.reset(case.mode)
    registry.reset(case.registry_mode)
    p = subprocess.run(argv + [expand(a, values) for a in case.args], env=env, input=case.stdin.encode(), capture_output=True, timeout=120, check=False)
    return {"exit": p.returncode, "stdout": neutral(p.stdout, cell), "stderr": neutral(p.stderr, cell), "proxy": list(proxy.log), "registry": list(registry.log)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--case", default="", help="only cases whose name matches this regular expression")
    args = parser.parse_args()
    version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, check=False).stdout
    if f"version {PINNED_DOCKER}," not in version:
        raise SystemExit(f"proxy.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
    if not testca.available():
        raise SystemExit("proxy.py: GnuTLS certtool is needed to make the registry's and the proxy's certificates")
    client = str(Path(args.client).resolve())
    work = scratch.make("proxy-")
    ca = testca.authority(work, "c12 proxy test CA")
    registry_tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    registry_tls.load_cert_chain(*testca.issue(work, ca, "registry", REGISTRY_HOST, "serverAuth", [REGISTRY_HOST]))
    proxy_tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    proxy_tls.load_cert_chain(*testca.issue(work, ca, "proxy", "127.0.0.1", "serverAuth", ["127.0.0.1"]))
    registry, proxy = manifest_auth.Registry(), Proxy()
    services = Services()
    passed = failed = 0
    try:
        plain = services.registry(registry, None, 0)
        values = {
            "registry": REGISTRY_HOST,
            "plain": str(plain),
            "tls": str(services.registry(registry, registry_tls, plain)),
            "proxy": str(services.proxy(proxy, None)),
            "tls_proxy": str(services.proxy(proxy, proxy_tls)),
            "socks": str(services.proxy(proxy, None, serve_socks)),
            "closed": str(services.closed_port()),
        }
        for i, case in enumerate(c for c in cases() if re.search(args.case, c.name)):
            docker = run_cell([args.docker], case, work / f"{i}-docker", registry, proxy, values, args.docker)
            ours = run_cell([client, "client"], case, work / f"{i}-client", registry, proxy, values, args.docker)
            problems = [f"{k}: docker {docker[k]!r}\n      ctrs client {ours[k]!r}" for k in docker if docker[k] != ours[k]]
            problems += [f"a secret reached the output: {s}" for s in SECRETS if s in ours["stdout"] + ours["stderr"]]
            passed += not problems
            failed += bool(problems)
            print(f"{case.name:40} {'pass' if not problems else 'FAIL'} ({len(ours['proxy'])} proxied, {len(ours['registry'])} registry requests)", flush=True)
            for p in problems:
                print(f"    {p}")
    finally:
        services.close()
        shutil.rmtree(work, ignore_errors=True)
    print(f"proxy.py: {passed} pass, {failed} fail ({version.strip()})")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("proxy.py: interrupted", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
