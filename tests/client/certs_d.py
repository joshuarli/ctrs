#!/usr/bin/env python3
"""A registry's certificate directory: `ctrs client` and the pinned Docker
CLI, compared request by request (lane C12, CTRS-148).

    tests/client/certs_d.py --docker DOCKER --client CTRS [--case REGEX]

Docker CLI 29.10.0 reads `/etc/docker/certs.d/HOST:PORT` for a secure
registry (under rootlesskit on Linux, `docker/certs.d` in
`$XDG_CONFIG_HOME`): every `.crt` is trusted besides the system's roots,
and every `.cert` with its `.key` is offered as a client certificate. On
macOS it reads only the root-owned `/etc/docker/certs.d` and trusts no
test CA, so this runs on Linux as root, as in a container:

    docker run --rm -v "$PWD:$PWD" -w "$PWD" alpine:3.22 sh -c \\
        'apk add -q python3 openssl && python3 tests/client/certs_d.py \\
        --docker /path/to/linux/docker --client target/aarch64-unknown-linux-musl/release/ctrs'

The registry is manifest_auth.py's fake token registry over HTTPS on
localhost, with a certificate a throwaway CA signs, on two ports: one
that asks for no client certificate and one that requires a certificate
the client CA signs. Each case writes its certificate directory before
each cell and removes it after. Compared: exit status, stdout, stderr
(the client's name, the cell's directory, logrus's clock and Go's pointer addresses
normalized),
the manifest store and every request the registry received. Further
certificates, each signed by the same CA, are expired, not yet valid,
for other names or for other addresses, for Go's `x509` words (the
current time Go prints in them reads as <now>). Exits 0 when every case
matched, 1 otherwise.
"""

import argparse
import base64
import json
import os
import re
import shutil
import signal
import ssl
import subprocess
import sys
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import manifest_auth
import scratch
import testca

PINNED_DOCKER = "29.10.0"
SYSTEM_CERTS_D = Path("/etc/docker/certs.d")


@dataclass
class Case:
    name: str
    args: list[str]
    # Files of the certificate directory, by name: a key of `pem` or text.
    files: dict[str, str] = field(default_factory=dict)
    # The host[:port] the directory is named for, as a template of the
    # registry ports (tls, mtls, other and the certificate ports).
    named: str = ""
    rootless: bool = False
    config: dict = field(default_factory=dict)
    setup: list[list[str]] = field(default_factory=list)
    stdin: str = ""


def cases() -> list[Case]:
    tls_app = "localhost:{tls}/c10/app:1"
    mtls_app = "localhost:{mtls}/c10/app:1"
    ca = {"ca.crt": "ca"}
    client = {"ca.crt": "ca", "client.cert": "client", "client.key": "client key"}
    creds = {"auths": {"localhost:{mtls}": {"auth": base64.b64encode(f"{manifest_auth.USER}:{manifest_auth.PASSWORD}".encode()).decode()}}}
    made = [["manifest", "create", "localhost:{mtls}/c10/list:1", mtls_app]]
    login = ["login", "-u", manifest_auth.USER, "--password-stdin"]
    return [
        Case("no directory", ["manifest", "inspect", tls_app]),
        Case("ca", ["manifest", "inspect", tls_app], ca, "localhost:{tls}"),
        Case("ca among other files", ["manifest", "inspect", tls_app], {"a.crt": "garbage", "ca.crt": "ca", "notes.txt": "garbage", "z.pem": "ca"}, "localhost:{tls}"),
        Case("ca for another port", ["manifest", "inspect", tls_app], ca, "localhost:{other}"),
        Case("ca that is not pem", ["manifest", "inspect", tls_app], {"ca.crt": "garbage"}, "localhost:{tls}"),
        Case("ca with insecure", ["manifest", "inspect", "--insecure", tls_app], ca, "localhost:{tls}"),
        Case("client certificate", ["manifest", "inspect", "-v", mtls_app], client, "localhost:{mtls}"),
        Case("client certificate not offered", ["manifest", "inspect", mtls_app], ca, "localhost:{mtls}"),
        Case("client certificate with insecure", ["manifest", "inspect", "--insecure", mtls_app], client, "localhost:{mtls}"),
        Case("client certificate for push", ["manifest", "push", "localhost:{mtls}/c10/list:1"], client, "localhost:{mtls}", config=creds, setup=made),
        Case("client certificate for push with insecure", ["manifest", "push", "--insecure", "localhost:{mtls}/c10/list:1"], client, "localhost:{mtls}", config=creds, setup=made),
        Case("client certificate chain and key in one file", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client", "client.key": "client key and client"}, "localhost:{mtls}"),
        Case("other client certificate first", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "a.cert": "stranger", "a.key": "stranger key", "client.cert": "client", "client.key": "client key"}, "localhost:{mtls}"),
        Case("key without certificate", ["manifest", "inspect", tls_app], {"ca.crt": "ca", "client.key": "client key"}, "localhost:{tls}"),
        Case("certificate without key", ["manifest", "inspect", tls_app], {"ca.crt": "ca", "client.cert": "client"}, "localhost:{tls}"),
        Case("key of another certificate", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client", "client.key": "stranger key"}, "localhost:{mtls}"),
        Case("key of another type", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client", "client.key": "rsa key"}, "localhost:{mtls}"),
        Case("certificate that is a key", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client key", "client.key": "client key"}, "localhost:{mtls}"),
        Case("key that is a certificate", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client", "client.key": "client"}, "localhost:{mtls}"),
        Case("certificate that is not pem", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "garbage", "client.key": "client key"}, "localhost:{mtls}"),
        Case("key that is not pem", ["manifest", "inspect", mtls_app], {"ca.crt": "ca", "client.cert": "client", "client.key": "garbage"}, "localhost:{mtls}"),
        Case("rootless directory", ["manifest", "inspect", tls_app], ca, "localhost:{tls}", rootless=True),
        Case("login with ca", [*login, "localhost:{tls}"], ca, "localhost:{tls}", stdin=manifest_auth.PASSWORD + "\n"),
        Case("login with client certificate", [*login, "localhost:{mtls}"], client, "localhost:{mtls}", stdin=manifest_auth.PASSWORD + "\n"),
        Case("login without ca", [*login, "localhost:{tls}"], stdin=manifest_auth.PASSWORD + "\n"),
        Case("certificate expired", ["manifest", "inspect", "localhost:{expired}/c10/app:1"], ca, "localhost:{expired}"),
        Case("certificate not yet valid", ["manifest", "inspect", "localhost:{future}/c10/app:1"], ca, "localhost:{future}"),
        Case("certificate for another name", ["manifest", "inspect", "localhost:{othername}/c10/app:1"], ca, "localhost:{othername}"),
        Case("certificate without IP names for an IP", ["manifest", "inspect", "127.0.0.1:{tls}/c10/app:1"], ca, "127.0.0.1:{tls}"),
        Case("certificate for another IP", ["manifest", "inspect", "127.0.0.1:{otherip}/c10/app:1"], ca, "127.0.0.1:{otherip}"),
        Case("certificate with no names", ["manifest", "inspect", "localhost:{nonames}/c10/app:1"], ca, "localhost:{nonames}"),
        Case("certificate naming the host only in its common name", ["manifest", "inspect", "localhost:{legacycn}/c10/app:1"], ca, "localhost:{legacycn}"),
        Case("certificate errors under insecure", ["manifest", "inspect", "--insecure", "localhost:{expired}/c10/app:1"], ca, "localhost:{expired}"),
    ]


def expand(text: str, values: dict[str, str]) -> str:
    for k, v in values.items():
        text = text.replace("{" + k + "}", v)
    return text


def neutral(raw: bytes, cell: Path) -> str:
    text = raw.decode(errors="replace").replace("ctrs client", "docker").replace(str(cell), "{cell}")
    text = re.sub(r'time="[^"]*"', 'time="<time>"', text)
    text = re.sub(r"current time \S+ is", "current time <now> is", text)
    return re.sub(r"0x[0-9a-f]{6,}", "0xADDRESS", text)


def run_cell(argv: list[str], case: Case, cell: Path, registry: manifest_auth.Registry, values: dict[str, str], pem: dict[str, str], docker: str) -> dict:
    cfg = cell / "config"
    cfg.mkdir(parents=True)
    (cfg / "config.json").write_text(expand(json.dumps(case.config), values))
    env = {"PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "HOME": str(cell), "DOCKER_CONFIG": str(cfg), "DOCKER_HOST": f"unix://{cell}/no-engine.sock", "TZ": "UTC", "NO_COLOR": "1"}
    certs_d = SYSTEM_CERTS_D
    if case.rootless:
        env.update({"ROOTLESSKIT_STATE_DIR": str(cell / "rootlesskit"), "XDG_CONFIG_HOME": str(cell / "xdg")})
        certs_d = cell / "xdg" / "docker" / "certs.d"
    shutil.rmtree(SYSTEM_CERTS_D, ignore_errors=True)
    registry.reset("")
    if case.named:
        host_dir = certs_d / expand(case.named, values)
        host_dir.mkdir(parents=True)
        for name, content in case.files.items():
            (host_dir / name).write_text("".join(pem.get(part, part) for part in content.split(" and ")))
    for step in case.setup:
        subprocess.run([docker, *[expand(a, values) for a in step]], env=env, capture_output=True, check=True, timeout=60)
    registry.reset("")
    try:
        p = subprocess.run(argv + [expand(a, values) for a in case.args], env=env, input=case.stdin.encode(), capture_output=True, timeout=120, check=False)
    finally:
        shutil.rmtree(SYSTEM_CERTS_D, ignore_errors=True)
    store = {str(f.relative_to(cfg)): f.read_text() for f in sorted((cfg / "manifests").rglob("*")) if f.is_file()} if (cfg / "manifests").exists() else {}
    return {"exit": p.returncode, "stdout": neutral(p.stdout, cell), "stderr": neutral(p.stderr, cell), "store": store, "requests": list(registry.log)}


def serve(registry: manifest_auth.Registry, tls: ssl.SSLContext, realm_port: int, servers: list[ThreadingHTTPServer]) -> int:
    server = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
    server.RequestHandlerClass = manifest_auth.handler(registry, realm_port or server.server_address[1])
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    servers.append(server)
    threading.Thread(target=lambda: server.serve_forever(poll_interval=0.2), daemon=True).start()
    return server.server_address[1]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", required=True, help="the Linux Docker CLI 29.10.0")
    parser.add_argument("--client", required=True, help="the ctrs binary under test, built for Linux")
    parser.add_argument("--case", default="", help="only cases whose name matches this regular expression")
    args = parser.parse_args()
    if sys.platform != "linux" or os.geteuid() != 0:
        raise SystemExit("certs_d.py: needs Linux as root, where Go reads a certificate directory a test can write (see --help)")
    if SYSTEM_CERTS_D.exists():
        raise SystemExit(f"certs_d.py: {SYSTEM_CERTS_D} exists; run in a container of your own, which the run may change")
    version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, check=False).stdout
    if f"version {PINNED_DOCKER}," not in version:
        raise SystemExit(f"certs_d.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
    client = str(Path(args.client).resolve())
    work = scratch.make("certs-d-")
    ca = testca.authority(work, "c12 registry CA")
    client_ca = testca.authority(work, "c12 client CA")
    cert, key = testca.issue(work, ca, "registry", "localhost", "serverAuth", ["localhost"])
    client_cert, client_key = testca.issue(work, client_ca, "client", "c12 client", "clientAuth")
    stranger_cert, stranger_key = testca.issue(work, ca, "stranger", "c12 stranger", "clientAuth")
    rsa_key = work / "rsa.key"
    subprocess.run(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt", "rsa_keygen_bits:2048", "-out", str(rsa_key)], check=True, capture_output=True)
    pem = {"ca": ca[0].read_text(), "client": client_cert.read_text(), "client key": client_key.read_text(), "stranger key": stranger_key.read_text(), "stranger": stranger_cert.read_text(), "rsa key": rsa_key.read_text()}
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(cert, key)
    mtls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    mtls.load_cert_chain(cert, key)
    mtls.verify_mode = ssl.CERT_REQUIRED
    mtls.load_verify_locations(client_ca[0])
    flawed = {
        "expired": testca.issue(work, ca, "expired", "localhost", "serverAuth", ["localhost"], ("20200101000000Z", "20200102000000Z")),
        "future": testca.issue(work, ca, "future", "localhost", "serverAuth", ["localhost"], ("20990101000000Z", "20990102000000Z")),
        "othername": testca.issue(work, ca, "othername", "registry.other.test", "serverAuth", ["registry.other.test", "other.test"]),
        "otherip": testca.issue(work, ca, "otherip", "10.0.0.1", "serverAuth", ["10.0.0.1", "10.0.0.2"]),
        "nonames": testca.issue(work, ca, "nonames", "elsewhere.test", "serverAuth"),
        "legacycn": testca.issue(work, ca, "legacycn", "localhost", "serverAuth"),
    }
    registry = manifest_auth.Registry()
    servers: list[ThreadingHTTPServer] = []
    passed = failed = 0
    try:
        plain = ThreadingHTTPServer(("127.0.0.1", 0), BaseHTTPRequestHandler)
        plain.RequestHandlerClass = manifest_auth.handler(registry, plain.server_address[1])
        servers.append(plain)
        threading.Thread(target=lambda: plain.serve_forever(poll_interval=0.2), daemon=True).start()
        realm = plain.server_address[1]
        values = {"tls": str(serve(registry, tls, realm, servers)), "mtls": str(serve(registry, mtls, realm, servers)), "other": "1"}
        for name, (flawed_cert, flawed_key) in flawed.items():
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(flawed_cert, flawed_key)
            values[name] = str(serve(registry, context, realm, servers))
        for i, case in enumerate(c for c in cases() if re.search(args.case, c.name)):
            docker = run_cell([args.docker], case, work / f"{i}-docker", registry, values, pem, args.docker)
            ours = run_cell([client, "client"], case, work / f"{i}-client", registry, values, pem, args.docker)
            problems = [f"{k}: docker {docker[k]!r}\n      ctrs client {ours[k]!r}" for k in docker if docker[k] != ours[k]]
            problems += [f"a secret reached the output: {s}" for s in manifest_auth.SECRETS if s in ours["stdout"] + ours["stderr"]]
            passed += not problems
            failed += bool(problems)
            print(f"{case.name:48} {'pass' if not problems else 'FAIL'} (exit {ours['exit']}, {len(ours['requests'])} requests)", flush=True)
            for p in problems:
                print(f"    {p}")
    finally:
        for server in servers:
            server.shutdown()
            server.server_close()
        shutil.rmtree(work, ignore_errors=True)
    print(f"certs_d.py: {passed} pass, {failed} fail ({version.strip()})")
    return 1 if failed else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("certs_d.py: interrupted", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
