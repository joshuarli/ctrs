#!/usr/bin/env python3
"""Credentials and contexts: `ctrs client` against the pinned Docker CLI,
with no engine (lane C4).

    tests/client/config.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs]

Each case runs once with each client, from the same starting config.json
in its own config directory, against a fake engine on a Unix socket. The
fake engine answers `/_ping`, `POST /auth` (the password `good` logs in,
`token` also returns an identity token, anything else is refused with
401), the pull and push routes, and `create` and `run -d`, whose first
`POST /containers/create` finds no image until a pull, and records each
request's decoded `X-Registry-Auth` header, `/auth` body, and the query
of pulls and creates. Credential helpers are stubs
that keep a JSON store and log their calls; PATH holds only them and the
system directories, so no case reaches a real credential store, and the
run refuses to start if a real helper is on that PATH.

Compared per case: exit status, stdout, stderr (the client's name and the
cell's directory normalized), the resulting config.json as JSON, the
helper calls and stores, and what the engine received. Cases marked
`intentional` are declared differences of `ctrs client`; for them the
runner checks the declared property instead of equality and says so.
Every case also checks that no secret reached stdout, stderr or the
engine in any form but the header and body that carry it.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import threading
import urllib.parse
from dataclasses import dataclass, field
from pathlib import Path

import scratch

PINNED_DOCKER = "29.10.0"
REGISTRY = "registry.c4.test:5000"
SECRETS = ("good", "token", "c4-identity-token", "c4-wrong")
USE_NOTE = "ctrs client: this sets the Docker CLI's current context; ctrs client itself selects an engine only with --context, -H, DOCKER_HOST or DOCKER_CONTEXT\n"

STUB = """#!{python}
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
name = os.path.basename(__file__)
store = os.path.join(here, "store-" + name + ".json")
action, data = sys.argv[1], sys.stdin.read()
with open(os.path.join(here, "calls.log"), "a") as log:
    log.write(name + " " + action + " " + (json.loads(data).get("ServerURL", "") + " " + json.loads(data).get("Username", "") if action == "store" else data.strip()) + "\\n")
creds = json.load(open(store)) if os.path.exists(store) else {{}}
if name.endswith("-broken"):
    print("c4 helper is broken")
    sys.exit(3)
if action == "get":
    if data.strip() not in creds:
        print("credentials not found in native keychain")
        sys.exit(1)
    print(json.dumps(creds[data.strip()]))
elif action == "store":
    entry = json.loads(data)
    creds[entry["ServerURL"]] = entry
elif action == "erase":
    if data.strip() not in creds:
        print("c4: no such item")
        sys.exit(1)
    creds.pop(data.strip())
elif action == "list":
    print(json.dumps({{k: v["Username"] for k, v in creds.items()}}))
json.dump(creds, open(store, "w"))
"""


class FakeEngine:
    def __init__(self, path: Path):
        self.path = path
        self.seen: list[dict] = []
        self.pulled = False
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(path))
        self.listener.listen(16)
        threading.Thread(target=self.accept, daemon=True).start()

    def accept(self) -> None:
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            threading.Thread(target=self.serve, args=(conn,), daemon=True).start()

    def serve(self, conn: socket.socket) -> None:
        with conn:
            buf = b""
            while True:
                while b"\r\n\r\n" not in buf:
                    data = conn.recv(65536)
                    if not data:
                        return
                    buf += data
                head, buf = buf.split(b"\r\n\r\n", 1)
                lines = head.decode(errors="replace").split("\r\n")
                method, target, _ = lines[0].split(" ", 2)
                headers = {k.strip().lower(): v.strip() for k, v in (l.split(":", 1) for l in lines[1:] if ":" in l)}
                length = int(headers.get("content-length", "0"))
                while len(buf) < length:
                    data = conn.recv(65536)
                    if not data:
                        break
                    buf += data
                body, buf = buf[:length], buf[length:]
                path = re.sub(r"^/v[0-9.]+", "", target.split("?", 1)[0])
                record = {"method": method, "path": path}
                if "x-registry-auth" in headers:
                    raw = headers["x-registry-auth"]
                    try:
                        record["auth"] = json.loads(base64.urlsafe_b64decode(raw + "=" * (-len(raw) % 4)))
                    except ValueError:
                        record["auth"] = raw
                if path == "/auth":
                    record["body"] = json.loads(body or b"{}")
                if path in ("/images/create", "/containers/create"):
                    record["query"] = sorted(urllib.parse.parse_qsl(target.split("?", 1)[1] if "?" in target else ""))
                if path != "/_ping":
                    self.seen.append(record)
                conn.sendall(self.answer(method, path, record))
                if path != "/_ping":
                    return

    def answer(self, method: str, path: str, record: dict) -> bytes:
        head = "Api-Version: 1.54\r\nOstype: linux\r\n"
        if path != "/_ping":
            head += "Connection: close\r\n"
        if path == "/_ping":
            body = b"" if method == "HEAD" else b"OK"
            return f"HTTP/1.1 200 OK\r\n{head}Content-Length: 2\r\n\r\n".encode() + body
        if path == "/auth":
            password = record["body"].get("password", "")
            if password in ("good", "token"):
                answer = {"Status": "Login Succeeded"}
                if password == "token":
                    answer["IdentityToken"] = "c4-identity-token"
                data = json.dumps(answer).encode()
                return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
            data = json.dumps({"message": "Get \"https://registry.c4.test:5000/v2/\": unauthorized: incorrect username or password"}).encode()
            return f"HTTP/1.1 401 Unauthorized\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
        if path == "/containers/create":
            if not self.pulled:
                data = json.dumps({"message": "No such image: c4/app:1"}).encode()
                return f"HTTP/1.1 404 Not Found\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
            self.pulled = False
            data = json.dumps({"Id": "c4" * 32, "Warnings": []}).encode()
            return f"HTTP/1.1 201 Created\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
        if path.endswith("/start"):
            return f"HTTP/1.1 204 No Content\r\n{head}\r\n".encode()
        if path.endswith("/wait"):
            data = b'{"StatusCode":0}'
            return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
        if path == "/images/create":
            self.pulled = True
        if path == "/images/create" or path.endswith("/push"):
            lines = [{"status": "c4 transfer"}, {"status": "Digest: sha256:" + "a" * 64}]
            data = b"".join(json.dumps(l).encode() + b"\r\n" for l in lines)
            return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
        data = json.dumps({"message": "page not found"}).encode()
        return f"HTTP/1.1 404 Not Found\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data


@dataclass
class Case:
    name: str
    args: list[str]
    # A config.json: a JSON value written tab-indented, or bytes written as
    # they are.
    config: object = None
    stdin: str = ""
    env: dict = field(default_factory=dict)
    stores: dict = field(default_factory=dict)
    engine: bool = True
    contexts: bool = False
    intentional: str = ""
    # The default context's endpoint is the ctrs socket for ctrs client
    # (intentional): compare its output with that endpoint read as
    # Docker's, and column padding collapsed.
    default_endpoint: bool = False
    # Run on a terminal: each (prompt, answer) types the answer once the
    # prompt has appeared; stdout and stderr are the one transcript.
    tty: list = field(default_factory=list)


def cases() -> list[Case]:
    good = base64.b64encode(b"c4user:good").decode()
    other = {"auth": base64.b64encode(b"x:y").decode()}
    hub = "https://index.docker.io/v1/"
    c = [
        Case("login file store", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={}, stdin="good\n"),
        Case("login no config file", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], stdin="good\n"),
        Case("login credsStore", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credsStore": "c4stub"}, stdin="good\n"),
        Case("login credHelpers", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credHelpers": {REGISTRY: "c4stub"}, "auths": {"other.test": other}}, stdin="good\n"),
        Case("login credHelpers for another host", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credHelpers": {"other.test": "c4stub"}}, stdin="good\n"),
        Case("login identity token file", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={}, stdin="token\n"),
        Case("login identity token helper", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credsStore": "c4stub"}, stdin="token\n"),
        Case("login refused", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={}, stdin="c4-wrong\n"),
        Case("login stored", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": good}}}),
        Case("login stored in helper", ["login", REGISTRY], config={"credsStore": "c4stub"}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
        Case("login stored refused", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": base64.b64encode(b"c4user:c4-wrong").decode()}}}),
        Case("login broken helper", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credsStore": "c4stub-broken"}, stdin="good\n"),
        Case("login missing helper", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"credsStore": "c4-nosuch"}, stdin="good\n"),
        Case("login url", ["login", "https://" + REGISTRY + "/v2/", "-u", "c4user", "--password-stdin"], config={}, stdin="good\n"),
        Case("login docker.io", ["login", "docker.io", "-u", "c4user", "--password-stdin"], config={}, stdin="good\n"),
        Case("login DOCKER_AUTH_CONFIG", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={}, stdin="good\n", env={"DOCKER_AUTH_CONFIG": json.dumps({"auths": {REGISTRY: {"auth": good}}})}),
        Case("login password flag", ["login", REGISTRY, "-u", "c4user", "-p", "good"], config={}),
        Case("login no tty", ["login", REGISTRY], config={}),
        Case("login prompts on a terminal", ["login", REGISTRY], config={}, tty=[("Username: ", "c4user"), ("Password: ", "good")]),
        Case("login prompts with a default user", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": base64.b64encode(b"c4user:c4-wrong").decode()}}}, tty=[("Username (c4user): ", ""), ("Password: ", "good")]),
        Case("login prompts for the password", ["login", REGISTRY, "-u", "c4user"], config={}, tty=[("Password: ", "token")]),
        Case("login empty username on a terminal", ["login", REGISTRY], config={}, tty=[("Username: ", "")]),
        Case("login keeps known keys", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"psFormat": "{{.ID}}", "auths": {"other.test": other}, "HttpHeaders": {"X-C4": "1"}, "currentContext": "default"}, stdin="good\n"),
        Case("login keeps unknown keys", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"x-c4-custom": {"b": [1, 2]}, "auths": {"other.test": dict(other, email="c4@example.com")}}, stdin="good\n",
             intentional="ctrs client keeps keys Docker does not know and every other entry as it was; Docker rewrites config.json from its Go type and drops them"),
        Case("logout file store", ["logout", REGISTRY], config={"auths": {REGISTRY: {"auth": good}, "other.test": other}}),
        Case("logout helper", ["logout", REGISTRY], config={"credsStore": "c4stub", "auths": {REGISTRY: {}}}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
        Case("logout helper missing entry", ["logout", REGISTRY], config={"credsStore": "c4stub"}),
        Case("logout url forms", ["logout", "http://" + REGISTRY], config={"auths": {REGISTRY: {"auth": good}, "https://" + REGISTRY: {"auth": good}}}),
        Case("logout docker hub", ["logout"], config={"auths": {hub: {"auth": good}}}),
        Case("logout docker hub helper", ["logout"], config={"credsStore": "c4stub"}, stores={"c4stub": {hub: {"ServerURL": hub, "Username": "c4user", "Secret": "good"}}}),
        Case("logout DOCKER_AUTH_CONFIG", ["logout", REGISTRY], config={"auths": {REGISTRY: {"auth": good}}}, env={"DOCKER_AUTH_CONFIG": json.dumps({"auths": {REGISTRY: {"auth": good}}})}),
    ]
    for verb, ref in (("pull", f"{REGISTRY}/c4/app:1"), ("push", f"{REGISTRY}/c4/app:1"), ("create", f"{REGISTRY}/c4/app:1")):
        c += [
            Case(f"{verb} no credentials", [verb, "-q", ref], config={}),
            Case(f"{verb} auths", [verb, "-q", ref], config={"auths": {REGISTRY: {"auth": good}}}),
            Case(f"{verb} auths by url", [verb, "-q", ref], config={"auths": {"https://" + REGISTRY + "/v2/": {"auth": good}}}),
            Case(f"{verb} identity token", [verb, "-q", ref], config={"auths": {REGISTRY: {"identitytoken": "c4-identity-token"}}}),
            Case(f"{verb} credsStore", [verb, "-q", ref], config={"credsStore": "c4stub"}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
            Case(f"{verb} credsStore token", [verb, "-q", ref], config={"credsStore": "c4stub"}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "<token>", "Secret": "c4-identity-token"}}}),
            Case(f"{verb} credHelpers", [verb, "-q", ref], config={"credHelpers": {REGISTRY: "c4stub"}, "auths": {REGISTRY: {"auth": base64.b64encode(b"file:file").decode()}}}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
            Case(f"{verb} helper without entry", [verb, "-q", ref], config={"credsStore": "c4stub"}),
            Case(f"{verb} broken helper", [verb, "-q", ref], config={"credsStore": "c4stub-broken"}),
            Case(f"{verb} missing helper", [verb, "-q", ref], config={"credsStore": "c4-nosuch"}),
            Case(f"{verb} default store", [verb, "-q", ref], stores={"osxkeychain" if sys.platform == "darwin" else "secretservice": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
            Case(f"{verb} DOCKER_AUTH_CONFIG", [verb, "-q", ref], config={"auths": {REGISTRY: {"auth": base64.b64encode(b"file:file").decode()}}}, env={"DOCKER_AUTH_CONFIG": json.dumps({"auths": {REGISTRY: {"auth": good}}})}),
            Case(f"{verb} bad DOCKER_AUTH_CONFIG", [verb, "-q", ref], config={"auths": {REGISTRY: {"auth": good}}}, env={"DOCKER_AUTH_CONFIG": '{"auths": {"x": {"auth": ""}}}'}),
            Case(f"{verb} docker hub", [verb, "-q", "c4/app:1"], config={"auths": {hub: {"auth": good}}}),
        ]
    ref = f"{REGISTRY}/c4/app:1"
    c += [
        Case("create pull progress", ["create", ref], config={"auths": {REGISTRY: {"auth": good}}}),
        Case("create pull always", ["create", "-q", "--pull", "always", ref], config={"credsStore": "c4stub"}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
        Case("create platform", ["create", "-q", "--platform", "linux/arm64/v8", ref], config={}),
        Case("create DOCKER_DEFAULT_PLATFORM", ["create", "-q", ref], config={}, env={"DOCKER_DEFAULT_PLATFORM": "linux/amd64"}),
        Case("create short digest is a name", ["create", "-q", "sha256:" + "f" * 40], config={"auths": {hub: {"auth": good}}}),
        Case("run credsStore", ["run", "-d", "-q", ref], config={"credsStore": "c4stub"}, stores={"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
        Case("run default store", ["run", "-d", "-q", ref], stores={"osxkeychain" if sys.platform == "darwin" else "secretservice": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}),
    ]
    for label, auth in (("base64", "!!!"), ("no colon", base64.b64encode(b"c7nocolon").decode()), ("empty user", base64.b64encode(b":c7").decode())):
        c.append(Case(f"config auth {label} warns", ["pull", "-q", ref], config={"auths": {REGISTRY: {"auth": auth}, "other.test": other}, "psFormat": "{{.ID}}"}))
    for label, text in [
        ("cut", b'{"auths": {'),
        ("bad key", b"{bad"),
        ("byte order mark", b'\xef\xbb\xbf{"psFormat": "{{.ID}}"}'),
        ("escape", b'{"psFormat": "\\q"}'),
        ("control character", b'{"psFormat": "a\tb"}'),
        ("number", b'{"psFormat": 1.x}'),
        ("not an object", b"[1]"),
        ("null", b"null"),
        ("only space", b" \n "),
        ("trailing data", b'{"auths": {"' + REGISTRY.encode() + b'": {"auth": "' + good.encode() + b'"}}} {trailing'),
        ("non-ASCII", '{"psFormat": \u00e9}'.encode()),
    ]:
        c.append(Case(f"config syntax {label}", ["pull", "-q", ref], config=text))
    for label, value in [("cut", '{"auths":'), ("array", "[1]"), ("second object", '{"auths": {}} {}'), ("closing brace after", '{"auths": {}} }'), ("base64", '{"auths": {"x": {"auth": "!!"}}}'), ("escape", '{"auths": {"\\q": {}}}')]:
        c.append(Case(f"DOCKER_AUTH_CONFIG {label}", ["pull", "-q", ref], config={"auths": {REGISTRY: {"auth": good}}}, env={"DOCKER_AUTH_CONFIG": value}))
    ctx_env = {"DOCKER_HOST": "unix:///tmp/c4-config-host.sock"}
    for name, args, env, config in [
        ("context ls", ["context", "ls"], ctx_env, None),
        ("context ls quiet", ["context", "ls", "-q"], ctx_env, None),
        ("context ls json", ["context", "ls", "--format", "json"], ctx_env, None),
        ("context ls template", ["context", "list", "--format", "{{.Name}}|{{.Current}}|{{.DockerEndpoint}}|{{.Description}}"], ctx_env, None),
        ("context ls context flag", ["--context", "c4ctx", "context", "ls"], ctx_env, None),
        ("context ls DOCKER_CONTEXT", ["context", "ls"], {"DOCKER_CONTEXT": "c4ctx"}, "endpoint"),
        ("context ls missing current", ["context", "ls"], {"DOCKER_CONTEXT": "c4-nosuch"}, "endpoint"),
        ("context show", ["context", "show"], ctx_env, None),
        ("context show flag", ["--context", "c4ctx", "context", "show"], {}, None),
        ("context show DOCKER_CONTEXT", ["context", "show"], {"DOCKER_CONTEXT": "c4ctx"}, None),
        ("context inspect", ["context", "inspect"], ctx_env, None),
        ("context inspect named", ["context", "inspect", "c4ctx", "default"], ctx_env, None),
        ("context inspect format", ["context", "inspect", "-f", "{{.Name}} {{.Endpoints.docker.Host}} {{.Metadata.Description}}", "c4ctx"], ctx_env, None),
        ("context inspect missing", ["context", "inspect", "c4-nosuch", "c4ctx"], ctx_env, None),
        ("context use", ["context", "use", "c4ctx"], {}, {"auths": {"other.test": other}}),
        ("context use default", ["context", "use", "default"], {}, {"currentContext": "c4ctx", "psFormat": "{{.ID}}"}),
        ("context use missing", ["context", "use", "c4-nosuch"], {}, None),
        ("context use invalid", ["context", "use", "-bad"], {}, None),
        ("context use no argument", ["context", "use"], {}, None),
        ("context use DOCKER_HOST", ["context", "use", "c4ctx"], ctx_env, None),
    ]:
        note = USE_NOTE if name in ("context use", "context use default", "context use DOCKER_HOST") else ""
        if config == "endpoint":
            c.append(Case(name, args, env=env, engine=False, contexts=True, default_endpoint=True))
        else:
            c.append(Case(name, args, config=config, env=env, engine=False, contexts=True, intentional=note))
    c += [
        Case("context show after use", ["context", "show"], config={"currentContext": "c4ctx"}, engine=False, contexts=True,
             intentional="ctrs client does not follow currentContext, so its current context stays default (docs/decisions.md, C1)"),
        Case("context ls default endpoint", ["context", "ls", "--format", "{{.Name}} {{.DockerEndpoint}}"], engine=False, contexts=True,
             intentional="the default context's endpoint is the ctrs socket, where Docker's is /var/run/docker.sock"),
    ]
    return c


def program_name(text: str) -> str:
    text = re.sub(r"^docker: ", "ctrs client: ", text, flags=re.M)
    text = text.replace("'docker ", "'ctrs client ").replace("Usage:  docker ", "Usage:  ctrs client ")
    return text


def make_context(config: Path, name: str, host: str) -> None:
    meta = config / "contexts" / "meta" / hashlib.sha256(name.encode()).hexdigest()
    meta.mkdir(parents=True, exist_ok=True)
    (meta / "meta.json").write_text(json.dumps({"Name": name, "Metadata": {"Description": "c4 context"}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": False}}}))


def run_cell(argv: list[str], case: Case, cell: Path, stubs: Path, engine: FakeEngine, base_env: dict) -> dict:
    config = cell / "config"
    config.mkdir(parents=True)
    if case.contexts:
        make_context(config, "c4ctx", "unix:///tmp/c4-config-ctx.sock")
    if isinstance(case.config, bytes):
        (config / "config.json").write_bytes(case.config)
    elif case.config is not None:
        (config / "config.json").write_text(json.dumps(case.config, indent="\t"))
    for f in list(stubs.glob("store-*.json")) + [stubs / "calls.log"]:
        f.unlink(missing_ok=True)
    for helper, entries in case.stores.items():
        (stubs / f"store-docker-credential-{helper}.json").write_text(json.dumps(entries))
    env = dict(base_env, DOCKER_CONFIG=str(config), **case.env)
    full = list(argv)
    if case.engine:
        full += ["-H", f"unix://{engine.path}"]
    full += case.args
    before = len(engine.seen)
    engine.pulled = False
    if case.tty:
        p = on_terminal(full, env, case.tty)
    else:
        p = subprocess.run(full, env=env, input=case.stdin.encode(), capture_output=True, timeout=60, check=False)
    norm = lambda t: program_name(t.decode(errors="replace")).replace(str(cell), "{cell}")
    cfg = config / "config.json"
    stores = {f.name: json.loads(f.read_text()) for f in sorted(stubs.glob("store-*.json"))}
    return {
        "exit": p.returncode,
        "stdout": norm(p.stdout),
        "stderr": norm(p.stderr),
        "config": json_or_text(cfg.read_bytes()) if cfg.exists() else None,
        "config_text": cfg.read_bytes().decode(errors="replace") if cfg.exists() else None,
        "helper calls": (stubs / "calls.log").read_text() if (stubs / "calls.log").exists() else "",
        "stores": stores,
        "engine saw": engine.seen[before:],
    }


def json_or_text(data: bytes) -> object:
    """A config.json as JSON, or as its text when it is not JSON."""
    try:
        return json.loads(data)
    except ValueError:
        return data.decode(errors="replace")


def on_terminal(argv: list[str], env: dict, script: list) -> subprocess.CompletedProcess:
    """Runs argv with a pseudo-terminal as stdin, stdout and stderr, and
    answers each prompt once it has appeared."""
    import pty
    import select
    import time

    master, slave = pty.openpty()
    proc = subprocess.Popen(argv, env=env, stdin=slave, stdout=slave, stderr=slave, close_fds=True)
    os.close(slave)
    transcript = b""
    pending = list(script)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        ready, _, _ = select.select([master], [], [], 0.2)
        if ready:
            try:
                data = os.read(master, 65536)
            except OSError:
                break
            if not data:
                break
            transcript += data
        if pending and pending[0][0].encode() in transcript.split(b"\n")[-1]:
            os.write(master, pending.pop(0)[1].encode() + b"\r")
        if proc.poll() is not None and not ready:
            break
    proc.wait(timeout=10)
    os.close(master)
    return subprocess.CompletedProcess(argv, proc.returncode, transcript.replace(b"\r\n", b"\n"), b"")


def comparable(result: dict) -> dict:
    view = {k: v for k, v in result.items() if k != "config_text"}
    cfg = view["config"]
    if isinstance(cfg, dict) and cfg.get("auths") == {}:
        cfg = {k: v for k, v in cfg.items() if k != "auths"}
    view["config"] = cfg
    return view


def leaks(result: dict, stdin: str, args: list[str], typed: list) -> list[str]:
    found = []
    for secret in SECRETS:
        if secret not in stdin and secret not in args and secret not in [answer for _, answer in typed] and secret != "c4-identity-token":
            continue
        for stream in ("stdout", "stderr"):
            if secret in result[stream]:
                found.append(f"{secret!r} in {stream}")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--case", default="", help="only cases whose name matches this regular expression")
    parser.add_argument("--out", default="", help="write each case's results here")
    args = parser.parse_args()

    short = scratch.Short("c4cfg-")
    work = short.target
    stubs = work / "helpers"
    stubs.mkdir()
    for name in ("osxkeychain", "pass", "secretservice", "c4stub", "c4stub-broken"):
        helper = stubs / f"docker-credential-{name}"
        helper.write_text(STUB.format(python=sys.executable))
        helper.chmod(0o755)
    path = os.pathsep.join([str(stubs), "/usr/bin", "/bin", "/usr/sbin", "/sbin"])
    for entry in path.split(os.pathsep)[1:]:
        found = [n for n in os.listdir(entry) if n.startswith("docker-credential-")] if os.path.isdir(entry) else []
        if found:
            raise SystemExit(f"config.py: {entry} holds credential helpers ({', '.join(found)}); refusing to run")
    base_env = {"PATH": path, "HOME": str(work), "TMPDIR": str(short.path), "TZ": "UTC", "CTRS_SOCKET": "/tmp/c4-config-ctrs.sock", "NO_COLOR": "1"}
    version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, env=base_env, check=False).stdout
    if PINNED_DOCKER not in version:
        raise SystemExit(f"config.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
    engine = FakeEngine(short.path / "engine.sock")
    client = str(Path(args.client).resolve())
    out = Path(args.out) if args.out else None
    if out:
        shutil.rmtree(out, ignore_errors=True)
        out.mkdir(parents=True)
    passed = failed = 0
    for i, case in enumerate(c for c in cases() if re.search(args.case, c.name)):
        docker = run_cell([args.docker], case, work / f"{i}-docker", stubs, engine, base_env)
        ours = run_cell([client, "client"], case, work / f"{i}-client", stubs, engine, base_env)
        problems = leaks(ours, case.stdin, case.args, case.tty)
        if case.intentional:
            if case.name == "login keeps unknown keys":
                kept = isinstance(ours["config"], dict) and ours["config"].get("x-c4-custom") == case.config["x-c4-custom"] and ours["config"]["auths"].get("other.test") == case.config["auths"]["other.test"]
                dropped = isinstance(docker["config"], dict) and "x-c4-custom" not in docker["config"]
                if not (kept and dropped):
                    problems.append("expected ctrs client to keep x-c4-custom and the other entry, and Docker to drop them")
                rest = dict(comparable(ours), config=None), dict(comparable(docker), config=None)
                if rest[0] != rest[1]:
                    problems.append("differs beyond config.json")
            elif case.name == "context show after use":
                if ours["stdout"] != "default\n" or docker["stdout"] != "c4ctx\n":
                    problems.append(f"expected default and c4ctx, got {ours['stdout']!r} and {docker['stdout']!r}")
            elif case.intentional == USE_NOTE:
                if ours["stderr"] != docker["stderr"] + USE_NOTE or dict(comparable(ours), stderr="") != dict(comparable(docker), stderr=""):
                    problems.append("expected Docker's output and effects, and one more stderr line saying ctrs client does not follow currentContext")
            elif case.name == "context ls default endpoint":
                if "default unix:///tmp/c4-config-ctrs.sock" not in ours["stdout"] or "default unix:///var/run/docker.sock" not in docker["stdout"]:
                    problems.append(f"default endpoints: {ours['stdout']!r} and {docker['stdout']!r}")
        elif case.default_endpoint:
            swap = lambda r: dict(comparable(r), stdout=re.sub(" {2,}", "  ", r["stdout"].replace("unix:///tmp/c4-config-ctrs.sock", "unix:///var/run/docker.sock")))
            if swap(docker) != swap(ours):
                problems.append(f"stdout: docker {docker['stdout']!r} / ctrs client {ours['stdout']!r}")
        elif comparable(docker) != comparable(ours):
            for key in comparable(docker):
                if comparable(docker)[key] != comparable(ours)[key]:
                    problems.append(f"{key}: docker {comparable(docker)[key]!r} / ctrs client {comparable(ours)[key]!r}")
        status = "intentional" if (case.intentional or case.default_endpoint) and not problems else ("pass" if not problems else "FAIL")
        passed += not problems
        failed += bool(problems)
        print(f"{case.name:45} {status}", flush=True)
        for p in problems:
            print(f"    {p}")
        if out:
            (out / f"{i:03d}.json").write_text(json.dumps({"case": case.name, "docker": docker, "client": ours, "problems": problems}, indent=1))
    print(f"config.py: {passed} pass, {failed} fail ({version.strip()})")
    short.close()
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
