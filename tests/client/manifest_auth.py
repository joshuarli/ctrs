#!/usr/bin/env python3
"""`manifest` against a fake token-auth registry: `ctrs client` and the
pinned Docker CLI, compared request by request (lane C10).

    tests/client/manifest_auth.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--case REGEX]

The fake registry serves plain HTTP on 127.0.0.1, so every case passes
`--insecure`; both clients first try HTTPS, which the server answers as
Go's net/http server, and so a real registry, answers a TLS handshake on a
plain port: with an HTTP 400 status line, whichever Python runs it. Both
clients then fall back to HTTP. (Python's own http.server answers it with
a status line from 3.13 on, but 3.12, Alpine's, as an HTTP/0.9 request
with none, after which Go does not fall back: CTRS-174.) In the mode
"not http" it answers with an error page and no status line, neither TLS
nor HTTP. Its `/v2/` challenges for a bearer
token from its `/token` realm, which hands out tokens to anonymous callers,
to the user c10user with the password c10pass, and to a refresh token
(identity token) through OAuth's POST; a request with any token it issued
is served. A case may set the registry's mode: a broken token service,
error bodies of distribution's kinds, a realm with its own query.

Each case runs once with each client, from the same config.json, after a
setup the Docker CLI runs in the same config directory. Compared: exit
status, stdout, stderr (the client's name normalized), the files the case
left in the manifest store, and every request the registry received after
the setup: method, path, query parameters (the token request's in order),
the `Authorization` scheme and the credential it carries, `Content-Type`,
the set of `Accept` values, and a hash of the body. Every case also checks
that no password, token or identity token reached stdout or stderr.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import threading
import urllib.parse
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import scratch

PINNED_DOCKER = "29.10.0"
USER, PASSWORD = "c10user", "c10pass"
REFRESH = "c10-refresh-token"
REGISTRY_TOKEN = "c10-registry-token"
DOCKER_MANIFEST = "application/vnd.docker.distribution.manifest.v2+json"
DOCKER_CONFIG = "application/vnd.docker.container.image.v1+json"
DOCKER_LAYER = "application/vnd.docker.image.rootfs.diff.tar.gzip"
SECRETS = [PASSWORD, REFRESH, REGISTRY_TOKEN]


def digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


LAYER = b"c10 auth layer\n"
CONFIG = json.dumps({"architecture": "amd64", "os": "linux", "rootfs": {"type": "layers", "diff_ids": [digest(LAYER)]}}, separators=(",", ":")).encode()
MANIFEST = json.dumps({"schemaVersion": 2, "mediaType": DOCKER_MANIFEST, "config": {"mediaType": DOCKER_CONFIG, "size": len(CONFIG), "digest": digest(CONFIG)}, "layers": [{"mediaType": DOCKER_LAYER, "size": len(LAYER), "digest": digest(LAYER)}]}, indent=3).encode()


class Registry:
    """The fake registry's state: its mode, the tokens it issued and the
    requests it received."""

    def __init__(self) -> None:
        self.mode = ""
        self.tokens: set[str] = set()
        self.log: list[dict] = []
        self.manifests: dict[str, tuple[str, bytes]] = {}
        self.lock = threading.Lock()

    def reset(self, mode: str) -> None:
        with self.lock:
            self.mode = mode
            self.tokens = set()
            self.log = []
            self.manifests = {"c10/app:1": (DOCKER_MANIFEST, MANIFEST), "c10/app:" + digest(MANIFEST): (DOCKER_MANIFEST, MANIFEST)}

    def issue(self) -> str:
        with self.lock:
            token = f"c10-token-{len(self.tokens)}"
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
        return "bearer " + ("issued" if value.startswith("c10-token-") else value)
    return header


def handler(registry: Registry, port: int) -> type:
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args: object) -> None:
            pass

        def handle_one_request(self) -> None:
            """A request, unless the connection begins with a TLS record:
            that is answered by the registry's mode and closed."""
            if self.rfile.peek(1)[:1] != b"\x16":
                return super().handle_one_request()
            self.close_connection = True
            if registry.mode == "not http":
                self.wfile.write(b"<!DOCTYPE HTML>\n<html><body>Bad request version</body></html>\n")
            else:
                self.wfile.write(b"HTTP/1.1 400 Bad Request\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\n\r\n400 Bad Request")
            return None

        def reply(self, status: int, body: bytes = b"", headers: dict[str, str] | None = None) -> None:
            self.send_response(status)
            for k, v in (headers or {}).items():
                self.send_header(k, v)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(body)

        def json(self, status: int, doc: object, headers: dict[str, str] | None = None) -> None:
            self.reply(status, json.dumps(doc).encode(), {"Content-Type": "application/json", **(headers or {})})

        def challenge(self, error: str = "") -> dict[str, str]:
            realm = f"http://127.0.0.1:{port}/token" + ("?client=c10" if registry.mode == "realm query" else "")
            extra = f',error="{error}"' if error else ""
            return {"WWW-Authenticate": f'Bearer realm="{realm}",service="c10.test"{extra}'}

        def handle_any(self) -> None:
            url = urllib.parse.urlsplit(self.path)
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            entry = {
                "method": self.command,
                "path": url.path,
                "query": urllib.parse.parse_qsl(url.query, keep_blank_values=True),
                "auth": credential(self.headers.get("Authorization", "")),
                "content-type": self.headers.get("Content-Type", ""),
                "accept": sorted(self.headers.get_all("Accept") or []),
                "body": digest(body) if body else "",
            }
            if url.path == "/token":
                entry["query"] = urllib.parse.parse_qsl(url.query or body.decode(), keep_blank_values=True)
            else:
                entry["query"].sort()
            with registry.lock:
                registry.log.append(entry)
            self.route(url, body)

        def route(self, url: urllib.parse.SplitResult, body: bytes) -> None:
            mode = registry.mode
            auth = self.headers.get("Authorization", "")
            if url.path == "/v2/":
                return self.reply(401, b"{}", {"Content-Type": "application/json", **self.challenge()})
            if url.path == "/token":
                if mode == "token refused":
                    return self.json(401, {"errors": [{"code": "UNAUTHORIZED", "message": "c10 token service says no", "detail": None}]})
                if mode == "token missing":
                    return self.json(200, {"expires_in": 300})
                if self.command == "POST":
                    form = dict(urllib.parse.parse_qsl(body.decode()))
                    if form.get("refresh_token") != REFRESH:
                        return self.json(401, {"details": "c10 refresh token refused"})
                    return self.json(200, {"access_token": registry.issue(), "expires_in": 300})
                if auth and auth != "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode():
                    return self.json(401, {"details": "c10 credentials refused"})
                return self.json(200, {"token": registry.issue(), "expires_in": 300, "issued_at": "2026-11-29T00:00:00Z"})
            bearer = auth.removeprefix("Bearer ")
            if bearer not in registry.tokens and bearer != REGISTRY_TOKEN:
                return self.reply(401, json.dumps({"errors": [{"code": "UNAUTHORIZED", "message": "authentication required", "detail": None}]}).encode(), {"Content-Type": "application/json", **self.challenge("invalid_token" if bearer else "")})
            parts = url.path.split("/")
            repo, kind, ref = "/".join(parts[2:-2]), parts[-2], parts[-1]
            if kind == "manifests" and self.command == "GET":
                if mode == "bare error":
                    return self.json(404, {"errors": [{"code": "MANIFEST_UNKNOWN", "message": "manifest unknown"}]})
                if mode == "html error":
                    return self.reply(404, b"<html>c10 gone</html>", {"Content-Type": "text/html"})
                if mode == "server error":
                    return self.reply(500, b"oops")
                if mode == "two errors":
                    return self.json(404, {"errors": [{"code": "NAME_UNKNOWN", "message": "c10 name", "detail": {}}, {"code": "C10_CODE", "message": "c10 other"}]})
                found = registry.manifests.get(f"{repo}:{ref}")
                if not found:
                    return self.json(404, {"errors": [{"code": "MANIFEST_UNKNOWN", "message": "manifest unknown", "detail": {"Tag": ref}}]})
                return self.reply(200, found[1], {"Content-Type": found[0], "Docker-Content-Digest": digest(found[1])})
            if kind == "manifests" and self.command == "PUT":
                registry.manifests[f"{repo}:{ref}"] = (self.headers.get("Content-Type", ""), body)
                registry.manifests[f"{repo}:{digest(body)}"] = (self.headers.get("Content-Type", ""), body)
                return self.reply(201, b"", {"Docker-Content-Digest": digest(body), "Location": url.path})
            if kind == "blobs" and ref == digest(CONFIG):
                return self.reply(200, CONFIG, {"Content-Type": "application/octet-stream"})
            if kind == "blobs" and ref == digest(LAYER):
                return self.reply(200, LAYER, {"Content-Type": "application/octet-stream"})
            if url.path.endswith("/blobs/uploads/") and self.command == "POST":
                return self.reply(201, b"", {"Location": f"/v2/{'/'.join(parts[2:-3])}/blobs/{dict(urllib.parse.parse_qsl(url.query)).get('mount', '')}"})
            return self.json(404, {"errors": [{"code": "BLOB_UNKNOWN", "message": "blob unknown to registry", "detail": None}]})

        do_GET = do_PUT = do_POST = do_HEAD = do_DELETE = handle_any

    return Handler


@dataclass
class Case:
    name: str
    args: list[str]
    config: dict = field(default_factory=dict)
    mode: str = ""
    # Docker CLI commands run in the case's config directory first; the
    # registry forgets what they asked.
    setup: list[list[str]] = field(default_factory=list)


def cases() -> list[Case]:
    app = "{registry}/c10/app:1"
    creds = {"auths": {"{registry}": {"auth": base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()}}}
    identity = {"auths": {"{registry}": {"identitytoken": REFRESH}}}
    registry_token = {"auths": {"{registry}": {"registrytoken": REGISTRY_TOKEN}}}
    made = [["manifest", "create", "--insecure", "{registry}/c10/list:1", app]]
    return [
        Case("inspect anonymous", ["manifest", "inspect", "--insecure", app]),
        Case("inspect with credentials", ["manifest", "inspect", "--insecure", "-v", app], creds),
        Case("inspect wrong password", ["manifest", "inspect", "--insecure", app], {"auths": {"{registry}": {"auth": base64.b64encode(f"{USER}:nope".encode()).decode()}}}),
        Case("inspect identity token", ["manifest", "inspect", "--insecure", app], identity),
        Case("inspect bad identity token", ["manifest", "inspect", "--insecure", app], {"auths": {"{registry}": {"identitytoken": "c10-stale"}}}),
        Case("inspect registry token", ["manifest", "inspect", "--insecure", app], registry_token),
        Case("inspect realm with a query", ["manifest", "inspect", "--insecure", app], creds, mode="realm query"),
        Case("inspect token refused", ["manifest", "inspect", "--insecure", app], creds, mode="token refused"),
        Case("inspect token missing", ["manifest", "inspect", "--insecure", app], mode="token missing"),
        Case("inspect bare error code", ["manifest", "inspect", "--insecure", app], mode="bare error"),
        Case("inspect html error", ["manifest", "inspect", "--insecure", app], mode="html error"),
        Case("inspect server error", ["manifest", "inspect", "--insecure", app], mode="server error"),
        Case("inspect two errors", ["manifest", "inspect", "--insecure", app], mode="two errors"),
        Case("inspect missing tag", ["manifest", "inspect", "--insecure", "{registry}/c10/app:2"], creds),
        Case("inspect without insecure", ["manifest", "inspect", app]),
        Case("create with credentials", ["manifest", "create", "--insecure", "{registry}/c10/list:1", app], creds),
        Case("push with credentials", ["manifest", "push", "--insecure", "{registry}/c10/list:1"], creds, setup=made),
        Case("push identity token", ["manifest", "push", "--insecure", "{registry}/c10/list:1"], identity, setup=made),
        Case("push anonymous", ["manifest", "push", "--insecure", "{registry}/c10/list:1"], {}, setup=made),
        Case("push without insecure", ["manifest", "push", "{registry}/c10/list:1"], creds, setup=made),
    ]


def expand(text: str, registry: str) -> str:
    return text.replace("{registry}", registry)


def run_cell(argv: list[str], case: Case, cell: Path, registry: Registry, address: str, docker: str) -> dict:
    cfg = cell / "config"
    cfg.mkdir(parents=True)
    (cfg / "config.json").write_text(expand(json.dumps(case.config), address))
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(cell), "DOCKER_CONFIG": str(cfg), "TZ": "UTC", "NO_COLOR": "1"}
    registry.reset(case.mode)
    for step in case.setup:
        subprocess.run([docker, *[expand(a, address) for a in step]], env=env, capture_output=True, check=True, timeout=60)
    registry.reset(case.mode)
    p = subprocess.run(argv + [expand(a, address) for a in case.args], env=env, capture_output=True, timeout=120, check=False)
    store = {}
    for f in sorted((cfg / "manifests").rglob("*")) if (cfg / "manifests").exists() else []:
        if f.is_file():
            store[str(f.relative_to(cfg))] = f.read_text()
    neutral = lambda t: t.decode(errors="replace").replace("ctrs client", "docker").replace(str(cell), "{cell}")
    return {"exit": p.returncode, "stdout": neutral(p.stdout), "stderr": neutral(p.stderr), "store": store, "requests": list(registry.log)}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--case", default="", help="only cases whose name matches this regular expression")
    args = parser.parse_args()
    version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, check=False).stdout
    if f"version {PINNED_DOCKER}," not in version:
        raise SystemExit(f"manifest_auth.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
    client = str(Path(args.client).resolve())
    registry = Registry()
    server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    port = server.server_address[1]
    server.RequestHandlerClass = handler(registry, port)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    address = f"127.0.0.1:{port}"
    work = scratch.make("manifest-auth-")
    passed = failed = 0
    try:
        for i, case in enumerate(c for c in cases() if re.search(args.case, c.name)):
            docker = run_cell([args.docker], case, work / f"{i}-docker", registry, address, args.docker)
            ours = run_cell([client, "client"], case, work / f"{i}-client", registry, address, args.docker)
            problems = [f"{k}: docker {docker[k]!r}\n      ctrs client {ours[k]!r}" for k in docker if docker[k] != ours[k]]
            problems += [f"a secret reached the output: {s}" for s in SECRETS if s in ours["stdout"] + ours["stderr"]]
            passed += not problems
            failed += bool(problems)
            print(f"{case.name:40} {'pass' if not problems else 'FAIL'} ({len(ours['requests'])} requests)", flush=True)
            for p in problems:
                print(f"    {p}")
    finally:
        server.shutdown()
        shutil.rmtree(work, ignore_errors=True)
    print(f"manifest_auth.py: {passed} pass, {failed} fail ({version.strip()})")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("manifest_auth.py: interrupted", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
