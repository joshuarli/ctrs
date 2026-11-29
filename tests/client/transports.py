#!/usr/bin/env python3
"""Engine endpoints over TCP, TLS and ssh without an engine: `ctrs client`
against the pinned Docker CLI, case by case (lane C13, CTRS-67).

    tests/client/transports.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--case REGEX]

The engine is fake_engine.py on a Unix socket, logging each request with
its Host header. In front of it, on 127.0.0.1: a plain TCP relay; three
TLS listeners (tlsrelay/, Go's crypto/tls as dockerd's `--tlsverify`
listener serves it) with a server certificate a throwaway CA signed for
127.0.0.1 and localhost, one taking any client, one requiring a client
certificate that CA signed, and one requiring it over TLS 1.2 at most; a
TLS listener whose certificate names only c13.invalid, and three whose
certificates have no subject alternative names, their common names
127.0.0.1, localhost and another name; a server that
answers TLS with an HTTP 400, one that answers with an SSH banner, and a
closed port. `ssh` on PATH is a stub that logs its arguments and whether
it leads its own session, then relays its standard input and output to
the engine, or fails as an ssh without a route or a remote without
`docker` does, or exits 0 at once.

Each case runs once with each client in a fresh configuration directory,
after setup steps the Docker CLI runs there (contexts with TLS material).
Compared: exit status, stdout, stderr (logrus's clock read as <time>, and
without the `error while CloseRead … socket is not connected` line Docker
logs on macOS when dial-stdio's engine has closed, lane C2's declared
difference),
every ssh invocation's arguments, and every request the engine received
with its Host header. Plugin cases also compare what a stub plugin saw:
its arguments and its DOCKER_ environment. Exits 0 when every case
matched, 1 otherwise.
"""

import argparse
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path

import scratch
import testca

PINNED_DOCKER = "29.10.0"
HERE = Path(__file__).resolve().parent
TIME = re.compile(r'time="[^"]+"')
# Docker on macOS logs this when it shuts down the reading half of a
# connection the engine already closed (lane C2's declared difference).
CLOSE_READ = re.compile(r'time="[^"]+" level=error msg="error while CloseRead \(stream to stdout\): [^"]*socket is not connected"\n')

SSH_STUB = r'''#!{python} -I
import json, os, socket, sys, threading
with open(os.environ["C13_SSH_LOG"], "a") as log:
    log.write(json.dumps({{"argv": sys.argv[1:], "session": os.getsid(0) == os.getpid()}}) + "\n")
mode = os.environ.get("C13_SSH_MODE", "relay")
if mode == "noremote":
    sys.stderr.write("sh: docker: not found\n")
    sys.exit(127)
if mode == "refused":
    sys.stderr.write("ssh: connect to host h port 22: Connection refused\r\n")
    sys.exit(255)
if mode == "clean":
    sys.exit(0)
engine = socket.socket(socket.AF_UNIX)
engine.connect(os.environ["C13_SSH_SOCKET"])
def upload():
    while True:
        data = os.read(0, 65536)
        if not data:
            engine.shutdown(socket.SHUT_WR)
            return
        engine.sendall(data)
threading.Thread(target=upload, daemon=True).start()
while True:
    data = engine.recv(65536)
    if not data:
        break
    os.write(1, data)
'''

PLUGIN_STUB = r'''#!{python} -I
import json, os, sys
if sys.argv[1:2] == ["docker-cli-plugin-metadata"]:
    print('{{"SchemaVersion":"0.1.0","Vendor":"c13"}}')
    sys.exit(0)
env = {{k: v for k, v in os.environ.items() if k.startswith("DOCKER_") and k not in ("DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND", "DOCKER_CLI_PLUGIN_SOCKET", "DOCKER_CONFIG")}}
with open(os.environ["C13_PLUGIN_LOG"], "a") as log:
    log.write(json.dumps({{"argv": sys.argv[1:], "env": env}}) + "\n")
'''


class Server:
    """A loopback TCP listener whose connections `handle` serves, each on
    its own thread; closing stops accepting and joins them."""

    def __init__(self, handle) -> None:
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.handle = handle
        self.threads: list[threading.Thread] = []
        self.accepter = threading.Thread(target=self.accept, daemon=True)
        self.accepter.start()

    def accept(self) -> None:
        while True:
            try:
                conn, _ = self.listener.accept()
            except OSError:
                return
            t = threading.Thread(target=self.serve, args=(conn,), daemon=True)
            self.threads.append(t)
            t.start()

    def serve(self, conn: socket.socket) -> None:
        with conn:
            try:
                self.handle(conn)
            except OSError:
                pass

    def close(self) -> None:
        self.listener.close()
        self.accepter.join(timeout=5)
        for t in self.threads:
            t.join(timeout=5)


def relay_to(path: str):
    """A handler that copies the connection both ways to the Unix socket
    `path`, closing each sending half as its source ends."""

    def pump(src: socket.socket, dst: socket.socket) -> None:
        try:
            while data := src.recv(65536):
                dst.sendall(data)
        except OSError:
            pass
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    def handle(conn: socket.socket) -> None:
        upstream = socket.socket(socket.AF_UNIX)
        upstream.connect(path)
        with upstream:
            back = threading.Thread(target=pump, args=(upstream, conn), daemon=True)
            back.start()
            pump(conn, upstream)
            back.join(timeout=30)

    return handle


def answer_with(data: bytes):
    """A handler that reads what the client sends first and answers `data`."""

    def handle(conn: socket.socket) -> None:
        conn.settimeout(5)
        conn.recv(65536)
        conn.sendall(data)

    return handle


@dataclass
class Case:
    name: str
    args: list[str]
    env: dict[str, str] = field(default_factory=dict)
    path: str = "stub"
    setup: list[list[str]] = field(default_factory=list)
    stdin: bytes | None = None
    plugin: bool = False


def cases() -> list[Case]:
    c: list[Case] = []
    add = lambda name, *args, **kw: c.append(Case(name, list(args), **kw))
    verify = ["--tlsverify", "--tlscacert", "{certs}/c13ca.crt"]
    client = ["--tlscert", "{certs}/client.crt", "--tlskey", "{certs}/client.key"]
    fmt = ["--format", "{{.Names}}"]
    add("tcp plain", "-H", "tcp://{plain}", "ps", *fmt)
    add("tcp plain version", "-H", "tcp://{plain}", "version", "--format", "{{.Server.APIVersion}}")
    add("tcp no scheme", "-H", "{plain}", "ps", *fmt)
    add("tcp refused", "-H", "tcp://{closed}", "ps")
    add("tcp refused version", "-H", "tcp://{closed}", "version", "--format", "{{.Server.Version}}")
    add("tcp default port refused", "-H", "tcp://", "ps")
    add("tcp unknown host", "-H", "tcp://nosuch.invalid", "ps")
    add("tcp port out of range", "-H", "tcp://127.0.0.1:99999", "ps")
    add("tcp bad port", "-H", "tcp://a:b:c", "ps")
    add("tcp ipv6 without port", "-H", "tcp://[::1]", "ps")
    add("tcp bad escape", "-H", "tcp://h%zz", "ps")
    add("tcp nested scheme", "-H", "tcp://127.0.0.1:1tcp://x", "ps")
    add("tcp in DOCKER_HOST", "ps", *fmt, env={"DOCKER_HOST": "tcp://{plain}"})
    add("tcp plain to a TLS port", "-H", "tcp://{tls}", "ps")
    add("tls skip verify", "--tls", "--tlscacert", "{certs}/c13other.crt", "-H", "tcp://{tls}", "ps", *fmt)
    add("tls verify", *verify, "-H", "tcp://{tls}", "ps", *fmt)
    add("tls verify version", *verify, "-H", "tcp://{tls}", "version", "--format", "{{.Client.APIVersion}} {{.Server.APIVersion}}")
    add("tls verify localhost", *verify, "-H", "tcp://localhost:{tls_port}", "ps", *fmt)
    add("tls unknown authority", "--tlsverify", "--tlscacert", "{certs}/c13other.crt", "-H", "tcp://{tls}", "ps")
    add("tls certificate for another name", *verify, "-H", "tcp://{wrongname}", "ps")
    add("tls certificate for another name by name", *verify, "-H", "tcp://localhost:{wrongname_port}", "ps")
    add("tls without the client certificate", *verify, "-H", "tcp://{mtls}", "ps")
    add("tls 1.2 without the client certificate", *verify, "-H", "tcp://{mtls12}", "ps")
    add("tls SAN-less certificate for the address", *verify, "-H", "tcp://{sanless_ip}", "ps")
    add("tls SAN-less certificate for the name", *verify, "-H", "tcp://localhost:{sanless_name_port}", "ps")
    add("tls SAN-less certificate by address", *verify, "-H", "tcp://{sanless_name}", "ps")
    add("tls SAN-less certificate for another name", *verify, "-H", "tcp://localhost:{sanless_other_port}", "ps")
    add("tls client certificate", *verify, *client, "-H", "tcp://{mtls}", "ps", *fmt)
    add("tls 1.2 client certificate", *verify, *client, "-H", "tcp://{mtls12}", "ps", *fmt)
    add("tls client certificate of another CA", *verify, "--tlscert", "{certs}/otherclient.crt", "--tlskey", "{certs}/otherclient.key", "-H", "tcp://{mtls}", "ps")
    add("tls 1.2 client certificate of another CA", *verify, "--tlscert", "{certs}/otherclient.crt", "--tlskey", "{certs}/otherclient.key", "-H", "tcp://{mtls12}", "ps")
    add("tls to an HTTP server", "--tls", "--tlscacert", "{certs}/c13ca.crt", "-H", "tcp://{http400}", "ps")
    add("tls to an ssh banner", "--tls", "--tlscacert", "{certs}/c13ca.crt", "-H", "tcp://{banner}", "ps")
    add("tls DOCKER_CERT_PATH and DOCKER_TLS_VERIFY", "ps", *fmt, env={"DOCKER_TLS_VERIFY": "1", "DOCKER_CERT_PATH": "{certpath}", "DOCKER_HOST": "tcp://{mtls}"})
    add("tls DOCKER_TLS_VERIFY=0 still verifies", "-H", "tcp://{mtls}", "ps", *fmt, env={"DOCKER_TLS_VERIFY": "0", "DOCKER_CERT_PATH": "{certpath}"})
    add("tls DOCKER_TLS", "-H", "tcp://{tls}", "ps", *fmt, env={"DOCKER_TLS": "1", "DOCKER_CERT_PATH": "{certpath}"})
    add("tls --tlsverify=false skips verification", "--tlsverify=false", "-H", "tcp://{tls}", "ps", *fmt, env={"DOCKER_CERT_PATH": "{certpath}"})
    add("tls --tls=false over DOCKER_TLS", "--tls=false", "-H", "tcp://{tls}", "ps", env={"DOCKER_TLS": "1"})
    add("tls default files missing", "--tls", "-H", "tcp://{tls}", "ps")
    add("tls on a unix socket reads the files", "--tls", "-H", "unix://{engine}", "ps")
    add("tls on a unix socket ignores them", "--tlsverify", "--tlscacert", "{certs}/client.key", "-H", "unix://{engine}", "ps", *fmt)
    add("tls --config does not move the files", "--config", "{certpath}", "--tls", "-H", "tcp://{tls}", "ps")
    add("tls empty host is the TLS default", "--tls", "-H", "", "ps", env={"DOCKER_CERT_PATH": "{certpath}"})
    add("tls no CA file skips nothing", "--tls", "--tlscacert", "", "-H", "tcp://{tls}", "ps", *fmt, env={"DOCKER_CERT_PATH": "/nonexistent"})
    add("tls no files at all is plain HTTP", "--tlsverify", "--tlscacert", "", "-H", "tcp://{tls}", "ps", env={"DOCKER_CERT_PATH": "/nonexistent"})
    add("tls missing certificate file", *verify, "--tlscert", "/nonexistent.crt", "-H", "tcp://{tls}", "ps")
    add("tls missing key file", *verify, "--tlskey", "/nonexistent.key", "-H", "tcp://{tls}", "ps")
    add("tls CA that is no certificate", "--tlsverify", "--tlscacert", "{certs}/client.key", "-H", "tcp://{tls}", "ps")
    add("tls CA that is a directory", "--tlsverify", "--tlscacert", "{certs}", "-H", "tcp://{tls}", "ps")
    add("tls key of another certificate", *verify, "--tlscert", "{certs}/client.crt", "--tlskey", "{certs}/server.key", "-H", "tcp://{tls}", "ps")
    add("tls certificate as the key", *verify, "--tlscert", "{certs}/client.crt", "--tlskey", "{certs}/client.crt", "-H", "tcp://{tls}", "ps")
    add("tls key as the certificate", *verify, "--tlscert", "{certs}/client.key", "--tlskey", "{certs}/client.key", "-H", "tcp://{tls}", "ps")
    add("tls key that is no PEM", *verify, "--tlscert", "{certs}/client.crt", "--tlskey", "{certs}/c13ca.ext", "-H", "tcp://{tls}", "ps")
    add("tls encrypted key", *verify, "--tlscert", "{certs}/client.crt", "--tlskey", "{certs}/encrypted.key", "-H", "tcp://{tls}", "ps")
    tls_context = ["context", "create", "c13tls", "--docker", "host=tcp://{mtls},ca={certs}/c13ca.crt,cert={certs}/client.crt,key={certs}/client.key"]
    add("context with TLS material", "--context", "c13tls", "ps", *fmt, setup=[tls_context])
    add("context with TLS material in DOCKER_CONTEXT", "ps", *fmt, env={"DOCKER_CONTEXT": "c13tls"}, setup=[tls_context])
    add("context TLS ignores the TLS flags", "--context", "c13tls", "--tlsverify", "--tlscacert", "{certs}/c13other.crt", "ps", *fmt, setup=[tls_context])
    add("context skip-tls-verify", "--context", "c13skip", "ps", *fmt, setup=[["context", "create", "c13skip", "--docker", "host=tcp://{tls},skip-tls-verify=true"]])
    add("context CA alone", "--context", "c13ca", "ps", *fmt, setup=[["context", "create", "c13ca", "--docker", "host=tcp://{mtls},ca={certs}/c13ca.crt"]])
    add("context plain tcp", "--context", "c13tcp", "ps", *fmt, setup=[["context", "create", "c13tcp", "--docker", "host=tcp://{plain}"]])
    add("context use then tcp", "ps", *fmt, setup=[["context", "create", "c13cur", "--docker", "host=tcp://{plain}"], ["context", "use", "c13cur"]])
    add("ssh", "-H", "ssh://docker@127.0.0.1:2222", "ps", *fmt)
    add("ssh version", "-H", "ssh://docker@127.0.0.1:2222", "version", "--format", "{{.Server.APIVersion}}")
    add("ssh socket path", "-H", "ssh://127.0.0.1/var/run/c13.sock", "ps", *fmt)
    add("ssh socket path to quote", "-H", "ssh://h:22/a b", "ps", *fmt)
    add("ssh socket path with a quote", "-H", "ssh://h/'q", "ps", *fmt)
    add("ssh ipv6", "-H", "ssh://[::1]:22/p$x", "ps", *fmt)
    add("ssh escaped user", "-H", "ssh://u%20x@h/", "ps", *fmt)
    add("ssh in DOCKER_HOST", "ps", *fmt, env={"DOCKER_HOST": "ssh://c13@h"})
    add("ssh context", "--context", "c13ssh", "ps", *fmt, setup=[["context", "create", "c13ssh", "--docker", "host=ssh://c13@h:2200/var/run/c13.sock"]])
    add("ssh ignores TLS options", "--tlsverify", "--tlscacert", "{certs}/client.key", "-H", "ssh://h", "ps", *fmt)
    add("ssh remote without docker", "-H", "ssh://u@h", "ps", env={"C13_SSH_MODE": "noremote"})
    add("ssh host refused", "-H", "ssh://u@h", "ps", env={"C13_SSH_MODE": "refused"})
    add("ssh remote closes", "-H", "ssh://u@h", "ps", env={"C13_SSH_MODE": "clean"})
    add("ssh remote without docker debug", "-D", "-H", "ssh://u@h", "ps", env={"C13_SSH_MODE": "noremote"})
    add("ssh not on PATH", "-H", "ssh://u@h", "ps", path="nossh")
    add("ssh password", "-H", "ssh://u:pw@h", "ps")
    add("ssh query", "-H", "ssh://h?x=1", "ps")
    add("ssh fragment", "-H", "ssh://h#frag", "ps")
    add("ssh no host", "-H", "ssh://", "ps")
    add("ssh user without host", "-H", "ssh://u@:22", "ps")
    add("ssh bad port", "-H", "ssh://h:abc", "ps")
    request = b"GET /_ping HTTP/1.1\r\nHost: c13\r\nConnection: close\r\n\r\n"
    add("dial-stdio over tcp", "-H", "tcp://{plain}", "system", "dial-stdio", stdin=request)
    add("dial-stdio over tls", *verify, *client, "-H", "tcp://{mtls}", "system", "dial-stdio", stdin=request)
    add("dial-stdio over ssh", "-H", "ssh://h", "system", "dial-stdio", stdin=request)
    add("dial-stdio refused", "-H", "tcp://{closed}", "system", "dial-stdio", stdin=b"")
    add("dial-stdio without ssh", "-H", "ssh://h", "system", "dial-stdio", stdin=b"", path="nossh")
    add("plugin over tcp", "-H", "tcp://{plain}", "c13probe", "ps", plugin=True)
    add("plugin over tls", *verify, *client, "-H", "tcp://{mtls}", "c13probe", "ps", plugin=True, env={"DOCKER_TLS_VERIFY": "1"})
    add("plugin over ssh", "-H", "ssh://u@h", "c13probe", "ps", plugin=True)
    add("plugin over a tls context", "--context", "c13tls", "c13probe", "ps", plugin=True, setup=[tls_context])
    return c


def expand(words: list[str], values: dict[str, str]) -> list[str]:
    out = []
    for w in words:
        for k, v in values.items():
            w = w.replace("{" + k + "}", v)
        out.append(w)
    return out


def run(argv: list[str], env: dict[str, str], stdin: bytes | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(argv, env=env, input=stdin if stdin is not None else b"", capture_output=True, timeout=120)


def read_log(path: Path) -> list:
    if not path.exists():
        return []
    lines = path.read_text().splitlines()
    path.unlink()
    return lines


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--case", default="")
    args = parser.parse_args()

    short = scratch.Short("c13tr-")
    work = short.path
    procs: list[subprocess.Popen] = []
    servers: list[Server] = []
    try:
        version = subprocess.run([args.docker, "--version"], capture_output=True, text=True, check=False).stdout
        if PINNED_DOCKER not in version:
            raise SystemExit(f"transports.py: {args.docker} is {version.strip()}, not Docker CLI {PINNED_DOCKER}")
        certs = work / "certs"
        certs.mkdir()
        ca = testca.authority(certs, "c13ca")
        other = testca.authority(certs, "c13other")
        testca.issue(certs, ca, "server", "c13 server", "serverAuth", ["127.0.0.1", "localhost"])
        testca.issue(certs, ca, "wrongname", "c13 wrong name", "serverAuth", ["c13.invalid"])
        testca.issue(certs, ca, "sanless-ip", "127.0.0.1", "serverAuth")
        testca.issue(certs, ca, "sanless-name", "localhost", "serverAuth")
        testca.issue(certs, ca, "sanless-other", "other.c13.test", "serverAuth")
        testca.issue(certs, ca, "client", "c13 client", "clientAuth")
        testca.issue(certs, other, "otherclient", "c13 other client", "clientAuth")
        subprocess.run(["openssl", "pkey", "-in", str(certs / "client.key"), "-traditional", "-aes128", "-passout", "pass:c13", "-out", str(certs / "encrypted.key")], check=True, capture_output=True)
        certpath = work / "certpath"
        certpath.mkdir()
        for src, dst in (("c13ca.crt", "ca.pem"), ("client.crt", "cert.pem"), ("client.key", "key.pem")):
            shutil.copy(certs / src, certpath / dst)

        relay = work / "tlsrelay"
        subprocess.run(["go", "build", "-o", str(relay), "."], cwd=HERE / "tlsrelay", check=True)
        engine = work / "e.sock"
        procs.append(subprocess.Popen([sys.executable, "-I", str(HERE / "fake_engine.py"), str(engine), "routes.txt", "1.47"], env=dict(os.environ, FAKE_ENGINE_LOG_HOST="1"), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        deadline = time.monotonic() + 10
        while not engine.exists():
            if procs[-1].poll() is not None or time.monotonic() > deadline:
                raise SystemExit("transports.py: fake_engine.py did not start")
            time.sleep(0.05)
        requests = Path(str(engine) + ".log")

        def tls_listener(cert: str, *extra: str) -> str:
            p = subprocess.Popen([str(relay), "-cert", str(certs / f"{cert}.crt"), "-key", str(certs / f"{cert}.key"), *extra, "-target", f"unix:{engine}"], stdout=subprocess.PIPE, text=True)
            procs.append(p)
            address = p.stdout.readline().strip()
            if not address:
                raise SystemExit(f"transports.py: tlsrelay for {cert} printed no address")
            return address

        values = {
            "engine": str(engine),
            "certs": str(certs),
            "certpath": str(certpath),
            "tls": tls_listener("server"),
            "mtls": tls_listener("server", "-clientca", str(certs / "c13ca.crt")),
            "mtls12": tls_listener("server", "-clientca", str(certs / "c13ca.crt"), "-maxtls12"),
            "wrongname": tls_listener("wrongname"),
            "sanless_ip": tls_listener("sanless-ip"),
            "sanless_name": tls_listener("sanless-name"),
            "sanless_other": tls_listener("sanless-other"),
        }
        for name, handler in (("plain", relay_to(str(engine))), ("http400", answer_with(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")), ("banner", answer_with(b"SSH-2.0-c13\r\n"))):
            s = Server(handler)
            servers.append(s)
            values[name] = f"127.0.0.1:{s.port}"
        closed = socket.create_server(("127.0.0.1", 0))
        values["closed"] = f"127.0.0.1:{closed.getsockname()[1]}"
        closed.close()
        values["tls_port"] = values["tls"].rsplit(":", 1)[1]
        for name in ("wrongname", "sanless_name", "sanless_other"):
            values[f"{name}_port"] = values[name].rsplit(":", 1)[1]

        bin_dir = work / "bin"
        bin_dir.mkdir()
        (bin_dir / "ssh").write_text(SSH_STUB.format(python=sys.executable))
        (bin_dir / "ssh").chmod(0o755)
        nossh = work / "nossh"
        nossh.mkdir()
        client_dir = work / "client"
        client_dir.mkdir()
        shutil.copy(Path(args.client).resolve(), client_dir / "ctrs")
        (client_dir / "ctrs-client").symlink_to("ctrs")
        ssh_log, plugin_log = work / "ssh.log", work / "plugin.log"
        base = {"HOME": str(work / "home"), "TZ": "UTC", "TMPDIR": str(work), "C13_SSH_LOG": str(ssh_log), "C13_SSH_SOCKET": str(engine), "C13_PLUGIN_LOG": str(plugin_log)}
        (work / "home").mkdir()

        selected = [c for c in cases() if re.search(args.case, c.name)]
        failed = 0
        for case in selected:
            seen = {}
            for who, argv in (("docker", [args.docker]), ("client", [str(client_dir / "ctrs"), "client"])):
                config = work / f"config-{who}"
                shutil.rmtree(config, ignore_errors=True)
                config.mkdir()
                values["config"] = str(config)
                path = os.pathsep.join([str(bin_dir if case.path == "stub" else nossh), "/usr/bin", "/bin", "/usr/sbin", "/sbin"])
                env = dict(base, PATH=path, DOCKER_CONFIG=str(config), **{k: expand([v], values)[0] for k, v in case.env.items()})
                if case.plugin:
                    (config / "cli-plugins").mkdir()
                    plugin = config / "cli-plugins" / "docker-c13probe"
                    plugin.write_text(PLUGIN_STUB.format(python=sys.executable))
                    plugin.chmod(0o755)
                for step in case.setup:
                    r = run([args.docker, *expand(step, values)], dict(env, C13_SSH_MODE="relay"))
                    if r.returncode != 0:
                        print(f"  setup {' '.join(step)}: {r.stderr.decode().strip()}", file=sys.stderr)
                for log in (ssh_log, plugin_log, requests):
                    log.unlink(missing_ok=True)
                requests.touch()
                r = run(argv + expand(case.args, values), env, case.stdin)
                seen[who] = {
                    "exit": r.returncode,
                    "stdout": r.stdout.decode(errors="replace").replace(str(config), "{config}"),
                    "stderr": TIME.sub('time="<time>"', CLOSE_READ.sub("", r.stderr.decode(errors="replace"))).replace(str(config), "{config}"),
                    "ssh": [json.loads(line) for line in read_log(ssh_log)],
                    "plugin": [json.loads(line) for line in read_log(plugin_log)],
                    "requests": read_log(requests),
                }
            ok = seen["docker"] == seen["client"]
            failed += not ok
            print(f"{case.name:50} {'pass' if ok else 'FAIL'}  exit={seen['docker']['exit']}", flush=True)
            if not ok:
                for key in seen["docker"]:
                    if seen["docker"][key] != seen["client"][key]:
                        print(f"    {key}:\n      docker: {seen['docker'][key]!r}\n      client: {seen['client'][key]!r}")
        print(f"{len(selected) - failed} of {len(selected)} cases match Docker CLI {PINNED_DOCKER}")
        return 1 if failed else 0
    finally:
        for s in servers:
            s.close()
        for p in procs:
            p.send_signal(signal.SIGTERM)
            p.wait(timeout=10)
        short.close()


if __name__ == "__main__":
    sys.exit(main())
