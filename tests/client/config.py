#!/usr/bin/env python3
"""Credentials, contexts and configuration: `ctrs client` against the
pinned Docker CLI, with no engine (lanes C4 and C7).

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
helper calls and stores, what the engine received, every file of the
context store (type, mode and contents) and every file the command left
in its working directory. A case may first run Docker CLI commands as
setup, run on a pseudo-terminal of a given width, and read the import
archives the run makes with Python's tarfile and zipfile. Cases marked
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
USE_NOTE = "ctrs client: this sets the Docker CLI's current context; ctrs client itself selects an engine only with --context, -H, DOCKER_HOST or DOCKER_CONTEXT\n"
# The Docker CLI the cases' setup steps run; main sets it.
ORACLE = "docker"
REGISTRY = "registry.c4.test:5000"
SECRETS = ("good", "token", "c4-identity-token", "c4-wrong")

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
        if path == "/images/json":
            data = (FIXTURES / "images.json").read_bytes()
            return f"HTTP/1.1 200 OK\r\n{head}Content-Type: application/json\r\nContent-Length: {len(data)}\r\n\r\n".encode() + data
        if path == "/images/search":
            data = json.dumps([{"name": "c4/app", "description": "c7 search", "star_count": 1, "is_official": False}]).encode()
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
    # Run on a terminal with no prompts to answer.
    terminal: bool = False
    # The terminal's width in columns; 0 leaves it unset (0 x 0).
    columns: int = 0
    # Docker CLI commands run in the cell before the case, as the oracle,
    # with the cell's configuration and working directory.
    setup: list = field(default_factory=list)
    # For an intentional case: the declared property, given (docker,
    # ctrs client) results; it returns the problems it finds.
    check: object = None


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
             intentional="ctrs client keeps keys Docker does not know and every other entry as it was; Docker rewrites config.json from its Go type and drops them", check=kept_unknown_keys),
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
    for label, config, stores, term in [
        ("docker hub", {"auths": {hub: {"auth": good}, REGISTRY: other}}, {}, "c4/app"),
        ("docker.io term", {"auths": {hub: {"auth": good}}}, {}, "docker.io/c4/app"),
        ("registry", {"auths": {REGISTRY: {"auth": good}, hub: other}}, {}, f"{REGISTRY}/c4/app"),
        ("localhost", {"auths": {"localhost": {"auth": good}}}, {}, "localhost/c4"),
        ("credsStore", {"credsStore": "c4stub"}, {"c4stub": {hub: {"ServerURL": hub, "Username": "c4user", "Secret": "good"}}}, "c4/app"),
        ("broken helper", {"credsStore": "c4stub-broken"}, {}, "c4/app"),
        ("no credentials", {}, {}, "c4/app"),
    ]:
        c.append(Case(f"search {label}", ["search", term], config=config, stores=stores))
    c.append(Case("search DOCKER_AUTH_CONFIG", ["search", "c4/app"], config={}, env={"DOCKER_AUTH_CONFIG": json.dumps({"auths": {hub: {"auth": good}}})}))
    color = {"NO_COLOR": ""}
    for label, args, env, columns in [
        ("in color", ["images"], color, 120),
        ("NO_COLOR", ["images"], {"NO_COLOR": "1"}, 120),
        ("narrow", ["images"], color, 50),
        ("very narrow", ["images"], color, 30),
        ("unknown size", ["images"], color, 0),
        ("expanded", ["images", "--tree"], color, 100),
    ]:
        c.append(Case(f"images tree on a terminal {label}", args, env=env, terminal=True, columns=columns))
    c += [
        Case("login note in color", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": good}}}, env=color, terminal=True),
        Case("login note NO_COLOR", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": good}}}, env={"NO_COLOR": "1"}, terminal=True),
        Case("login note not a terminal", ["login", REGISTRY], config={"auths": {REGISTRY: {"auth": good}}}, env=color),
        Case("login DOCKER_AUTH_CONFIG warning in color", ["login", REGISTRY, "-u", "c4user", "-p", "good"], config={}, env=dict(color, DOCKER_AUTH_CONFIG=json.dumps({"auths": {"x.test": {"auth": good}}})), terminal=True),
        Case("login PAT note in color", ["login", "-u", "c4user"], config={}, env=color, tty=[("Password: ", "good")]),
        Case("login PAT note NO_COLOR", ["login", "-u", "c4user"], config={}, tty=[("Password: ", "good")]),
        Case("push platform note in color", ["push", "--platform", "linux/arm64", f"{REGISTRY}/c4/app:1"], config={}, env=color, terminal=True),
        Case("push platform note NO_COLOR", ["push", "--platform", "linux/arm64", f"{REGISTRY}/c4/app:1"], config={}, env={"NO_COLOR": "x"}, terminal=True),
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
    for label, text in [
        ("string field", b'{"psFormat": 1}'),
        ("map field", b'{"auths": []}'),
        ("auth entry field", b'{"auths": {"' + REGISTRY.encode() + b'": {"auth": 1}}}'),
        ("auths stay undecoded", b'{"auths": {"' + REGISTRY.encode() + b'": {"auth": "' + good.encode() + b'"}}, "psFormat": 2}'),
        ("before an undecodable auth", b'{"auths": {"' + REGISTRY.encode() + b'": {"auth": "!!!"}}, "credHelpers": {"x": 1}}'),
        ("list item", b'{"cliPluginsExtraDirs": ["/c8", 1]}'),
        ("index-like key", b'{"auths": {"123": 1}}'),
        ("key in another case", b'{"PSFORMAT": true}'),
        ("plugin config", b'{"aliases": 3, "plugins": {"x": {"y": 1}}}'),
        ("proxies", b'{"proxies": {"default": {"httpProxy": 1}}}'),
        ("the first of two", b'{"credsStore": 1.5, "psFormat": []}'),
    ]:
        c.append(Case(f"config type {label}", ["pull", "-q", ref], config=text))
    pull, reg, stub = ["pull", "-q", f"{REGISTRY}/c4/app:1"], REGISTRY.encode(), {"c4stub": {REGISTRY: {"ServerURL": REGISTRY, "Username": "c4user", "Secret": "good"}}}
    c += [
        Case("config keys auths in another case", pull, config={"AUTHS": {REGISTRY: {"AUTH": good}}}),
        Case("config keys auths members merge", pull, config=b'{"auths": {"other.test": {"auth": "eDp5"}}, "Auths": {"' + reg + b'": {"auth": "' + good.encode() + b'"}}}'),
        Case("config keys credsStore in another case", pull, config={"CredsStore": "c4stub"}, stores=stub),
        Case("config keys credHelpers in another case", pull, config={"CREDHELPERS": {REGISTRY: "c4stub"}}, stores=stub),
        Case("config keys DOCKER_AUTH_CONFIG in another case", pull, config={}, env={"DOCKER_AUTH_CONFIG": json.dumps({"AUTHS": {REGISTRY: {"AUTH": good}}})}),
        Case("config keys imagesFormat in another case", ["images"], config={"IMAGESFORMAT": "{{.Repository}}"}),
        Case("config keys the last member wins", ["images"], config=b'{"imagesFormat": "A{{.ID}}", "IMAGESFORMAT": "B{{.ID}}", "imagesFormat": "C{{.ID}}"}'),
        Case("config keys null keeps a string", ["images"], config=b'{"imagesFormat": "A{{.ID}}", "ImagesFormat": null}'),
        Case("config keys Unicode case folding", ["images"], config='{"image\u017fFormat": "S{{.ID}}"}'.encode()),
        Case("config keys delimiters count", ["images"], config={"images_format": "{{.ID}}"}),
        Case("config keys a mistyped repeated member", ["images"], config=b'{"imagesFormat": 1, "imagesFormat": "B{{.ID}}"}'),
        Case("config keys logout from auths in another case", ["logout", REGISTRY], config={"AUTHS": {REGISTRY: {"auth": good}}}),
        Case("config keys logout from merged auths", ["logout", REGISTRY], config=b'{"auths": {"other.test": {"auth": "eDp5"}}, "Auths": {"' + reg + b'": {"AUTH": "' + good.encode() + b'"}}}'),
        Case("config keys login into auths in another case", ["login", REGISTRY, "-u", "c4user", "--password-stdin"], config={"AUTHS": {"other.test": other}}, stdin="good\n"),
    ]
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
        if config == "endpoint":
            c.append(Case(name, args, env=env, engine=False, contexts=True, default_endpoint=True))
        elif name in ("context use", "context use default", "context use DOCKER_HOST"):
            c.append(Case(name, args, config=config, env=env, engine=False, contexts=True, intentional="ctrs client adds one line saying it does not follow currentContext", check=use_note))
        else:
            c.append(Case(name, args, config=config, env=env, engine=False, contexts=True))
    c += [
        Case("context ls default endpoint", ["context", "ls", "--format", "{{.Name}} {{.DockerEndpoint}}"], engine=False, contexts=True,
             intentional="the default context's endpoint is the ctrs socket, where Docker's is /var/run/docker.sock",
             check=lambda d, o: [] if "default unix:///tmp/c4-config-ctrs.sock" in o["stdout"] and "default unix:///var/run/docker.sock" in d["stdout"] else [f"default endpoints: {o['stdout']!r} and {d['stdout']!r}"]),
    ]
    return c + context_cases()


def kept_unknown_keys(d: dict, o: dict) -> list[str]:
    custom, entry = {"b": [1, 2]}, {"auth": base64.b64encode(b"x:y").decode(), "email": "c4@example.com"}
    problems = []
    kept = isinstance(o["config"], dict) and o["config"].get("x-c4-custom") == custom and o["config"]["auths"].get("other.test") == entry
    dropped = isinstance(d["config"], dict) and "x-c4-custom" not in d["config"]
    if not (kept and dropped):
        problems.append("expected ctrs client to keep x-c4-custom and the other entry, and Docker to drop them")
    if dict(comparable(o), config=None) != dict(comparable(d), config=None):
        problems.append("differs beyond config.json")
    return problems


def use_note(d: dict, o: dict) -> list[str]:
    """Docker's output and effects, and one more stderr line saying ctrs
    client does not follow currentContext."""
    if o["stderr"] != d["stderr"] + USE_NOTE or dict(comparable(o), stderr="") != dict(comparable(d), stderr=""):
        return ["expected Docker's output and effects, and one more stderr line saying ctrs client does not follow currentContext"]
    return []


def ignores_current_context(d: dict, o: dict) -> list[str]:
    """ctrs client selects no engine by currentContext (C1's precedence,
    docs/decisions.md): with no option or variable selecting one it uses the
    ctrs socket, where the Docker CLI uses the context currentContext
    names."""
    problems = []
    if o["exit"] != 1 or "failed to connect to the docker API at unix:///tmp/c4-config-ctrs.sock;" not in o["stderr"]:
        problems.append(f"ctrs client should use the ctrs socket: exit {o['exit']} {o['stderr']!r}")
    if o["engine saw"]:
        problems.append(f"ctrs client reached the context's engine: {o['engine saw']!r}")
    if (d["exit"], d["stderr"]) == (o["exit"], o["stderr"]):
        problems.append("the Docker CLI did the same; the case no longer shows the difference")
    return problems


def refused_endpoint(d: dict, o: dict) -> list[str]:
    """ctrs client refuses to write a context whose endpoint is not a Unix
    socket and leaves the store as it was; the Docker CLI writes it."""
    problems = []
    if o["exit"] != 1 or "endpoints are not supported, only unix:// sockets" not in o["stderr"]:
        problems.append(f"ctrs client should refuse: exit {o['exit']} {o['stderr']!r}")
    if d["exit"] != 0:
        problems.append(f"the Docker CLI should succeed: exit {d['exit']} {d['stderr']!r}")
    if o["contexts"] != o["contexts before"]:
        problems.append("ctrs client changed the context store")
    return problems


def nothing_left(d: dict, o: dict) -> list[str]:
    """A failed command leaves nothing in ctrs client's store or working
    directory; the Docker CLI's leaves what it wrote before the failure.
    Exit status and messages are Docker's."""
    problems = []
    if (d["exit"], d["stdout"], d["stderr"]) != (o["exit"], o["stdout"], o["stderr"]):
        problems.append(f"output differs: docker {(d['exit'], d['stderr'])!r} / ctrs client {(o['exit'], o['stderr'])!r}")
    if o["contexts"] != o["contexts before"] or o["files"] != {}:
        problems.append(f"ctrs client left {o['files']!r} and a changed store")
    if d["contexts"] == d["contexts before"] and d["files"] == {}:
        problems.append("the Docker CLI left nothing either; the case no longer shows the difference")
    return problems


def config_kept(d: dict, o: dict) -> list[str]:
    """Removing the current context in use by DOCKER_CONTEXT or --context
    rewrites Docker's config.json, clearing currentContext whatever it
    names; ctrs client clears it only when it names the removed context."""
    problems = []
    if (d["exit"], d["stdout"], d["stderr"], d["contexts"]) != (o["exit"], o["stdout"], o["stderr"], o["contexts"]):
        problems.append("output or store differs")
    if o["config_text"] != o["config before"]:
        problems.append(f"ctrs client rewrote config.json: {o['config_text']!r}")
    if d["config_text"] == d["config before"]:
        problems.append("the Docker CLI kept config.json too; the case no longer shows the difference")
    return problems


def context_cases() -> list[Case]:
    """Lane C7: context create, export, import, rm and update, and
    currentContext: reported by the context commands as Docker reports it,
    never selecting the endpoint (C1). Each cell starts from the c4ctx
    context; `{fixtures}` is tests/client/fixtures and `{archives}` the
    import archives this run makes (`make_archives`)."""
    host = {"DOCKER_HOST": "unix:///tmp/c7-config-host.sock"}
    tls = ["context", "create", "c7tls", "--docker", "host=unix:///tmp/c7-tls.sock,ca={fixtures}/c7-ca.pem,cert={fixtures}/c7-cert.pem,key={fixtures}/c7-key.pem,skip-tls-verify=true"]
    c = []

    def add(name: str, *args: str, **kw) -> None:
        c.append(Case(name, list(args), engine=kw.pop("engine", False), contexts=True, **kw))

    for command in ("create", "export", "import", "rm", "update"):
        add(f"context {command} help", "context", command, "--help")
    add("context create", "context", "create", "c7a", "--description", "a <b>&", "--docker", "host=unix:///tmp/c7.sock")
    add("context create exists", "context", "create", "c4ctx", "--docker", "host=unix:///tmp/c7.sock")
    add("context create reserved", "context", "create", "default", "--docker", "host=unix:///tmp/c7.sock")
    add("context create invalid name", "context", "create", "Bad!", "--docker", "host=unix:///tmp/c7.sock")
    add("context create no argument", "context", "create")
    add("context create unknown key", "context", "create", "c7b", "--docker", "host=unix:///tmp/c7.sock,bogus=1")
    add("context create bad bool", "context", "create", "c7b", "--docker", "host=unix:///tmp/c7.sock,skip-tls-verify=maybe")
    add("context create missing ca", "context", "create", "c7b", "--docker", "host=unix:///tmp/c7.sock,ca=/nonexistent/c7-ca.pem")
    add("context create docker and from", "context", "create", "c7b", "--docker", "host=unix:///tmp/c7.sock", "--from", "c4ctx")
    add("context create docker no value", "context", "create", "c7b", "--docker", "nokey")
    add("context create docker bad csv", "context", "create", "c7b", "--docker", 'host="unix:///tmp/c7.sock",ca=')
    add("context create empty unix host", "context", "create", "c7b", "--docker", "host=unix://")
    add("context create host without scheme", "context", "create", "c7b", "--docker", "host=/tmp/c7.sock")
    add("context create empty host", "context", "create", "c7b", "--docker", "host=")
    add("context create docker twice", "context", "create", "c7b", "--docker", "host=unix:///tmp/c7.sock", "--docker", "skip-tls-verify=1")
    add("context create docker from", "context", "create", "c7b", "--docker", "from=c4ctx", "--description", "copied")
    add("context create docker from missing", "context", "create", "c7b", "--docker", "from=c7-nosuch")
    add("context create from", "context", "create", "c7b", "--from", "c4ctx", "--description", "from c4ctx")
    add("context create from tls", "context", "create", "c7b", "--from", "c7tls", setup=[tls])
    add("context create from missing", "context", "create", "c7b", "--from", "c7-nosuch")
    add("context create from current", "context", "create", "c7b", env=host)
    add("context create from host flag", "-H", "unix:///tmp/c7-flag.sock", "context", "create", "c7b")
    add("context create from current context", "context", "create", "c7b", config={"currentContext": "c4ctx"})
    add("context create tls", *tls)
    add("context create tcp", "context", "create", "c7tcp", "--docker", "host=tcp://192.0.2.1:2375", intentional="ctrs client writes no context it cannot use", check=refused_endpoint)
    add("context create from tcp", "context", "create", "c7b", "--from", "c7tcp", setup=[["context", "create", "c7tcp", "--docker", "host=tcp://192.0.2.1:2375"]], intentional="ctrs client writes no context it cannot use", check=refused_endpoint)

    add("context export", "context", "export", "c4ctx")
    add("context export stdout", "context", "export", "c4ctx", "-")
    add("context export file", "context", "export", "c4ctx", "c7.tar")
    add("context export tls", "context", "export", "c7tls", "-", setup=[tls])
    add("context export default", "context", "export", "default", "-", env=host)
    add("context export exists", "context", "export", "c4ctx", "c7.tar", setup=[["context", "export", "c4ctx", "c7.tar"]])
    add("context export missing", "context", "export", "c7-nosuch", intentional="no empty archive is left after a failed export", check=nothing_left)
    add("context export missing to stdout", "context", "export", "c7-nosuch", "-")
    add("context export invalid name", "context", "export", "Bad!")
    add("context export bad directory", "context", "export", "c4ctx", "/nonexistent/c7.tar")
    add("context export no argument", "context", "export")
    add("context export tcp", "context", "export", "c7tcp", "-", setup=[["context", "create", "c7tcp", "--docker", "host=tcp://192.0.2.1:2375"]])

    add("context import", "context", "import", "c7i", "c4.dockercontext", setup=[["context", "export", "c4ctx", "c4.dockercontext"]])
    add("context import tls", "context", "import", "c7i", "tls.tar", setup=[tls, ["context", "export", "c7tls", "tls.tar"]])
    add("context import stdin", "context", "import", "c7i", "-", stdin="@archives/ok.tar")
    add("context import exists", "context", "import", "c4ctx", "{archives}/ok.tar")
    add("context import reserved", "context", "import", "default", "{archives}/ok.tar")
    add("context import missing file", "context", "import", "c7i", "c7-nosuch.tar")
    add("context import not a tar", "context", "import", "c7i", "{fixtures}/notatar.txt")
    add("context import short stdin", "context", "import", "c7i", "-", stdin="hi\n")
    add("context import empty stdin", "context", "import", "c7i", "-")
    add("context import random", "context", "import", "c7i", "{archives}/random.bin")
    add("context import untyped", "context", "import", "c7i", "{archives}/ok.tar")
    add("context import pax", "context", "import", "c7i", "{archives}/pax.tar")
    add("context import zip", "context", "import", "c7i", "{archives}/ok.zip")
    add("context import stored zip", "context", "import", "c7i", "{archives}/stored.zip")
    add("context import bzip2 zip", "context", "import", "c7i", "{archives}/bzip2.zip")
    add("context import bad zip", "context", "import", "c7i", "{archives}/bad.zip")
    add("context import no metadata", "context", "import", "c7i", "{archives}/nometa.tar")
    add("context import bad json", "context", "import", "c7i", "{archives}/badjson.tar")
    add("context import array json", "context", "import", "c7i", "{archives}/arrayjson.tar")
    add("context import endpoints string", "context", "import", "c7i", "{archives}/epstring.tar")
    add("context import truncated", "context", "import", "c7i", "{archives}/truncated.tar")
    for bad in ("badpath", "dotdot", "shallow"):
        add(f"context import {bad}", "context", "import", "c7i", f"{{archives}}/{bad}.tar", intentional="a failed import leaves no half-imported context", check=nothing_left)
    add("context import tcp", "context", "import", "c7i", "{archives}/tcp.tar", intentional="ctrs client writes no context it cannot use", check=refused_endpoint)

    add("context rm", "context", "rm", "c4ctx")
    add("context remove alias", "context", "remove", "c4ctx")
    add("context rm several", "context", "rm", "c4ctx", "c4ctx", "c7-nosuch", "default")
    add("context rm no argument", "context", "rm")
    add("context rm force missing", "context", "rm", "-f", "c7-nosuch")
    add("context rm tls", "context", "rm", "c7tls", setup=[tls])
    add("context rm current", "context", "rm", "c4ctx", config={"currentContext": "c4ctx"})
    add("context rm current forced", "context", "rm", "-f", "c4ctx", config={"currentContext": "c4ctx", "psFormat": "{{.ID}}"})
    add("context rm DOCKER_CONTEXT", "context", "rm", "c4ctx", env={"DOCKER_CONTEXT": "c4ctx"})
    add("context rm DOCKER_CONTEXT forced", "context", "rm", "-f", "c4ctx", env={"DOCKER_CONTEXT": "c4ctx"}, config={"currentContext": "c4ctx"})
    add("context rm DOCKER_CONTEXT forced keeps config", "context", "rm", "-f", "c4ctx", env={"DOCKER_CONTEXT": "c4ctx"}, config={"psFormat": "{{.ID}}"}, intentional="config.json is written only when currentContext names the removed context", check=config_kept)

    add("context update description", "context", "update", "c4ctx", "--description", "new <one>")
    add("context update host", "context", "update", "c4ctx", "--docker", "host=unix:///tmp/c7-new.sock")
    add("context update tls", "context", "update", "c7tls", "--docker", "host=unix:///tmp/c7-new.sock", setup=[tls])
    add("context update keeps tls", "context", "update", "c7tls", "--description", "kept", setup=[tls])
    add("context update missing", "context", "update", "c7-nosuch", "--description", "x")
    add("context update reserved", "context", "update", "default", "--description", "x")
    add("context update unknown key", "context", "update", "c4ctx", "--docker", "bogus=1")
    add("context update no argument", "context", "update")
    add("context update tcp", "context", "update", "c4ctx", "--docker", "host=tcp://192.0.2.1:2375", intentional="ctrs client writes no context it cannot use", check=refused_endpoint)
    add("context inspect tls", "context", "inspect", "c7tls", setup=[tls])
    add("context inspect normalized", "context", "inspect", "c7i", setup=[["context", "import", "c7i", "{archives}/ok.tar"]])

    current = {"currentContext": "c7eng"}
    add("currentContext selects the engine", "pull", "-q", f"{REGISTRY}/c4/app:1", config=current, intentional="ctrs client does not select an engine by currentContext (C1); the Docker CLI does", check=ignores_current_context)
    add("currentContext show", "context", "show", config={"currentContext": "c4ctx"})
    add("currentContext ls", "context", "ls", config={"currentContext": "c4ctx"}, default_endpoint=True)
    add("currentContext inspect", "context", "inspect", "-f", "{{.Name}}", config={"currentContext": "c4ctx"})
    add("currentContext missing", "pull", "-q", f"{REGISTRY}/c4/app:1", config={"currentContext": "c7-nosuch"}, intentional="ctrs client does not select an engine by currentContext (C1); the Docker CLI does", check=ignores_current_context)
    add("currentContext DOCKER_CONTEXT first", "pull", "-q", f"{REGISTRY}/c4/app:1", config={"currentContext": "c7-nosuch"}, env={"DOCKER_CONTEXT": "c7eng"})
    add("currentContext DOCKER_HOST first", "context", "show", config=current, env=host)
    add("currentContext host flag first", "-H", "unix:///tmp/c7-flag.sock", "context", "show", config=current)
    add("currentContext default", "context", "show", config={"currentContext": "default"})
    add("context use then show", "context", "show", setup=[["context", "use", "c4ctx"]])
    add("context ls host flag", "-H", "unix:///tmp/c7-flag.sock", "context", "ls")
    return c


def make_archives(directory: Path) -> None:
    """The archives the import cases read, made with Python's tarfile and
    zipfile, so neither client wrote them."""
    import io
    import tarfile
    import zipfile

    directory.mkdir(parents=True, exist_ok=True)
    meta = json.dumps({"Name": "orig", "Metadata": {"Description": "d <i>", "Z": 1.50, "A": [1, {"b": 2, "a": 1}]}, "Endpoints": {"docker": {"Host": "unix:///tmp/c7-imp.sock", "SkipTLSVerify": False, "Extra": 1}, "other": {"k": "v"}}}).encode()

    def tar(name: str, members: list, fmt: int = tarfile.USTAR_FORMAT) -> None:
        with tarfile.open(directory / name, "w", format=fmt) as t:
            for member, data, kind in members:
                info = tarfile.TarInfo(member)
                if kind == "dir":
                    info.type = tarfile.DIRTYPE
                    t.addfile(info)
                elif kind == "link":
                    info.type = tarfile.SYMTYPE
                    info.linkname = "meta.json"
                    t.addfile(info)
                else:
                    info.size = len(data)
                    t.addfile(info, io.BytesIO(data))

    tar("ok.tar", [("meta.json", meta, "file"), ("tls", b"", "dir"), ("tls/docker/ca.pem", b"CA\n", "file"), ("tls/docker/odd", b"ODD", "file"), ("tls/other/x", b"X", "file"), ("link", b"", "link")])
    tar("pax.tar", [("meta.json", meta, "file"), ("tls/docker/" + "n" * 120, b"LONG", "file")], tarfile.PAX_FORMAT)
    tar("badpath.tar", [("meta.json", meta, "file"), ("etc/passwd", b"x", "file")])
    tar("dotdot.tar", [("meta.json", meta, "file"), ("tls/../x", b"x", "file")])
    tar("shallow.tar", [("meta.json", meta, "file"), ("tls/ca.pem", b"x", "file")])
    tar("nometa.tar", [("tls/docker/ca.pem", b"x", "file")])
    tar("badjson.tar", [("meta.json", b"{bad", "file")])
    tar("arrayjson.tar", [("meta.json", b"[1]", "file")])
    tar("epstring.tar", [("meta.json", b'{"Endpoints":"x"}', "file")])
    tar("tcp.tar", [("meta.json", json.dumps({"Name": "t", "Endpoints": {"docker": {"Host": "tcp://192.0.2.1:2375"}}}).encode(), "file")])
    full = (directory / "ok.tar").read_bytes()
    (directory / "truncated.tar").write_bytes(full[:700])
    (directory / "random.bin").write_bytes(hashlib.sha512(b"c7").digest() * 16)
    with zipfile.ZipFile(directory / "ok.zip", "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("meta.json", meta)
        z.writestr("tls/docker/key.pem", b"KEY\n")
        z.writestr("tls/", b"")
    with zipfile.ZipFile(directory / "stored.zip", "w", zipfile.ZIP_STORED) as z:
        z.writestr("meta.json", meta)
    with zipfile.ZipFile(directory / "bzip2.zip", "w", zipfile.ZIP_BZIP2) as z:
        z.writestr("meta.json", meta)
    (directory / "bad.zip").write_bytes(b"PK\x03\x04" + b"\0" * 100)


def program_name(text: str) -> str:
    text = re.sub(r"^docker: ", "ctrs client: ", text, flags=re.M)
    text = text.replace("'docker ", "'ctrs client ").replace("Usage:  docker ", "Usage:  ctrs client ").replace("$ docker ", "$ ctrs client ")
    text = re.sub(r"^  docker (\S)", r"  ctrs client \1", text, flags=re.M)
    return text.replace(", docker ", ", ctrs client ")


def make_context(config: Path, name: str, host: str) -> None:
    meta = config / "contexts" / "meta" / hashlib.sha256(name.encode()).hexdigest()
    meta.mkdir(parents=True, exist_ok=True)
    (meta / "meta.json").write_text(json.dumps({"Name": name, "Metadata": {"Description": "c4 context"}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": False}}}))


FIXTURES = Path(__file__).resolve().parent / "fixtures"


def tree(root: Path) -> dict:
    """Every entry under root by relative path: its type and mode, a
    link's target and a file's contents."""
    out = {}
    if not root.exists():
        return out
    for path in sorted(root.rglob("*")):
        mode = oct(path.lstat().st_mode & 0o7777)
        if path.is_symlink():
            out[str(path.relative_to(root))] = ["link", os.readlink(path)]
        elif path.is_dir():
            out[str(path.relative_to(root))] = ["dir", mode]
        else:
            out[str(path.relative_to(root))] = ["file", mode, path.read_bytes().decode(errors="replace")]
    return out


def run_cell(argv: list[str], case: Case, cell: Path, stubs: Path, engine: FakeEngine, base_env: dict, archives: Path) -> dict:
    config = cell / "config"
    config.mkdir(parents=True)
    cwd = cell / "cwd"
    cwd.mkdir()
    if case.contexts:
        make_context(config, "c4ctx", "unix:///tmp/c4-config-ctx.sock")
        make_context(config, "c7eng", f"unix://{engine.path}")
    if isinstance(case.config, bytes):
        (config / "config.json").write_bytes(case.config)
    elif case.config is not None:
        (config / "config.json").write_text(json.dumps(case.config, indent="\t"))
    for f in list(stubs.glob("store-*.json")) + [stubs / "calls.log"]:
        f.unlink(missing_ok=True)
    for helper, entries in case.stores.items():
        (stubs / f"store-docker-credential-{helper}.json").write_text(json.dumps(entries))
    env = dict(base_env, DOCKER_CONFIG=str(config), **case.env)
    expand = lambda words: [w.replace("{fixtures}", str(FIXTURES)).replace("{archives}", str(archives)) for w in words]
    for step in case.setup:
        done = subprocess.run([ORACLE, *expand(step)], env=dict(base_env, DOCKER_CONFIG=str(config)), cwd=cwd, capture_output=True, timeout=60, check=False)
        if done.returncode != 0:
            raise SystemExit(f"config.py: setup {step} failed: {done.stderr.decode(errors='replace')}")
    cfg = config / "config.json"
    contexts_before = tree(config / "contexts")
    config_before = cfg.read_bytes().decode(errors="replace") if cfg.exists() else None
    full = list(argv)
    if case.engine:
        full += ["-H", f"unix://{engine.path}"]
    full += expand(case.args)
    before = len(engine.seen)
    engine.pulled = False
    stdin = (archives / case.stdin[len("@archives/"):]).read_bytes() if case.stdin.startswith("@archives/") else case.stdin.encode()
    if case.tty or case.terminal:
        p = on_terminal(full, env, case.tty, case.columns)
    else:
        p = subprocess.run(full, env=env, input=stdin, capture_output=True, timeout=60, check=False, cwd=cwd)
    norm = lambda t: program_name(t.decode(errors="replace")).replace(str(cell), "{cell}")
    stores = {f.name: json.loads(f.read_text()) for f in sorted(stubs.glob("store-*.json"))}
    return {
        "exit": p.returncode,
        "stdout": norm(p.stdout),
        "stderr": norm(p.stderr),
        "config": json_or_text(cfg.read_bytes()) if cfg.exists() else None,
        "config_text": cfg.read_bytes().decode(errors="replace") if cfg.exists() else None,
        "config before": config_before,
        "helper calls": (stubs / "calls.log").read_text() if (stubs / "calls.log").exists() else "",
        "stores": stores,
        "engine saw": engine.seen[before:],
        "contexts": tree(config / "contexts"),
        "contexts before": contexts_before,
        "files": tree(cwd),
    }


def json_or_text(data: bytes) -> object:
    """A config.json as JSON, or as its text when it is not JSON."""
    try:
        return json.loads(data)
    except ValueError:
        return data.decode(errors="replace")


def on_terminal(argv: list[str], env: dict, script: list, columns: int = 0) -> subprocess.CompletedProcess:
    """Runs argv with a pseudo-terminal as stdin, stdout and stderr, and
    answers each prompt once it has appeared."""
    import fcntl
    import pty
    import select
    import struct
    import termios
    import time

    master, slave = pty.openpty()
    if columns:
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, columns, 0, 0))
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
    view = {k: v for k, v in result.items() if k not in ("config_text", "config before", "contexts before")}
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
    global ORACLE
    ORACLE = args.docker
    archives = work / "archives"
    make_archives(archives)
    client = str(Path(args.client).resolve())
    out = Path(args.out) if args.out else None
    if out:
        shutil.rmtree(out, ignore_errors=True)
        out.mkdir(parents=True)
    passed = failed = 0
    for i, case in enumerate(c for c in cases() if re.search(args.case, c.name)):
        docker = run_cell([args.docker], case, work / f"{i}-docker", stubs, engine, base_env, archives)
        ours = run_cell([client, "client"], case, work / f"{i}-client", stubs, engine, base_env, archives)
        problems = leaks(ours, case.stdin, case.args, case.tty)
        if case.intentional:
            problems += case.check(docker, ours)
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
