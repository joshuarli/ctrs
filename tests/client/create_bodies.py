#!/usr/bin/env python3
"""The request `create` sends, by the pinned Docker CLI and by ctrs client.

    tests/client/create_bodies.py [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [CASE-REGEX]

A fake engine on a Unix socket answers the ping as a Linux engine at API
1.47 (1.56 for the cases named "umask ...", the first API that has `--umask`) and records each `POST /containers/create`: its query and its JSON
body. Each case runs `create OPTIONS IMAGE [ARGS]` (IMAGE alpine:3.22
unless the case names one) under both clients
with the same environment and working directory, then compares the exit
status, stdout, stderr, the query, and the body. Declared normalization:
fields whose value is Go's zero value (false, 0, "", null, [] and {}) are
left out on both sides, since the engine reads a missing field as that
zero value, and `Env` and `HostConfig.Binds` compare as sets, since
Docker orders the `-e` and `-v` values by Go map iteration. Exits 0 when every case agrees.
"""

import argparse
import json
import os
import re
import socket
import subprocess
import sys
import threading
from pathlib import Path

import scratch

CASES = [
    ("plain", []),
    ("command and entrypoint", ["--entrypoint", "/bin/sh", "--", "-c", "echo hi"]),
    ("empty entrypoint", ["--entrypoint="]),
    ("env and files", ["-e", "A=1", "-e", "A=2", "-e", "FROM_CLIENT", "-e", "UNSET_ONE", "--env-file", "{dir}/env", "-l", "x=y", "--label-file", "{dir}/labels"]),
    ("identity and dirs", ["-u", "1000:1000", "-w", "/srv", "-h", "box", "--domainname", "example.org", "--name", "c3body", "--group-add", "audio", "--group-add", "10"]),
    ("terminal and attach", ["-it", "-a", "stdout", "-a", "STDERR"]),
    ("stdin only", ["-i"]),
    ("ports", ["-p", "8080:80", "-p", "127.0.0.1:53:53/udp", "-p", "[::1]:9000-9001:9000-9001", "-p", "443", "--expose", "7000-7002/udp", "-P"]),
    ("long publish", ["--publish", "target=80,published=8081,protocol=udp"]),
    ("volumes and binds", ["-v", "/anon", "-v", "named:/data:ro", "-v", "./rel:/rel", "-v", "/abs:/abs:rw,z", "--tmpfs", "/t:size=1m,mode=1777", "--tmpfs", "/u", "--volumes-from", "other:ro", "--volume-driver", "local"]),
    ("mounts", ["--mount", "type=bind,src=./m,dst=/m,readonly,bind-propagation=rslave", "--mount", "type=volume,source=v,target=/v,volume-nocopy,volume-label=a=b,volume-opt=o=1,volume-driver=local,volume-subpath=sub", "--mount", "type=tmpfs,dst=/tm,tmpfs-size=64k,tmpfs-mode=700"]),
    ("memory and cpu", ["-m", "256m", "--memory-reservation", "128m", "--memory-swap", "-1", "--memory-swappiness", "10", "--kernel-memory", "4m", "--cpus", "0.5", "-c", "100", "--cpu-period", "100000", "--cpu-quota", "50000", "--cpuset-cpus", "0-1", "--cpuset-mems", "0", "--cpu-rt-period", "1000", "--cpu-rt-runtime", "500"]),
    ("limits", ["--pids-limit", "-1", "--ulimit", "nofile=1024:2048", "--ulimit", "nproc=10", "--ulimit", "nofile=4096", "--shm-size", "1g", "--oom-kill-disable", "--oom-score-adj", "-500", "--blkio-weight", "300"]),
    ("blkio weight devices", ["--blkio-weight-device", "/dev/sda:100", "--blkio-weight-device", "/dev/sdb:0"]),
    ("device throttles", ["--device-read-bps", "/dev/sda:1mb", "--device-write-bps", "/dev/sda:1024", "--device-read-iops", "/dev/sda:100", "--device-write-iops", "/dev/sdb:5"]),
    ("weight device out of range", ["--blkio-weight-device", "/dev/sda:5"]),
    ("weight device path", ["--blkio-weight-device", "sda:100"]),
    ("weight device format", ["--blkio-weight-device", "/dev/sda"]),
    ("throttle bad rate", ["--device-read-bps", "/dev/sda:x"]),
    ("throttle bad iops", ["--device-write-iops", "/dev/sda:-1"]),
    ("gpus all", ["--gpus", "all"]),
    ("gpus fields", ["--gpus", 'count=2,driver=nvidia,"capabilities=compute,utility","options=a=b,c"']),
    ("gpus devices", ["--gpus", '"device=0,1"', "--gpus", "3"]),
    ("gpus bad count", ["--gpus", "count=x"]),
    ("gpus unknown key", ["--gpus", "bogus=1"]),
    ("gpus repeated key", ["--gpus", "count=1,count=2"]),
    ("gpus empty", ["--gpus", ""]),
    ("gpus empty options", ["--gpus", "options="]),
    ("cdi devices", ["--device", "vendor.com/class=name:0", "--device", "/dev/null", "--device", "v/c=n"]),
    ("not a cdi name", ["--device", "vendor.com/cl ass=name"]),
    ("seccomp profile keeps its order", ["--security-opt", "seccomp={dir}/seccomp-order.json"]),
    ("seccomp profile not json", ["--security-opt", "seccomp={dir}/seccomp-bad.json"]),
    ("security", ["--privileged", "--cap-add", "NET_ADMIN", "--cap-drop", "ALL", "--security-opt", "no-new-privileges", "--security-opt", "label=disable", "--security-opt", "apparmor:unconfined", "--security-opt", "seccomp={dir}/seccomp.json", "--security-opt", "systempaths=unconfined", "--read-only"]),
    ("namespaces", ["--pid", "host", "--ipc", "shareable", "--uts", "host", "--userns", "host", "--cgroupns", "private", "--cgroup-parent", "/x", "--isolation", "default", "--runtime", "runc"]),
    ("network default options", ["--dns", "1.1.1.1", "--dns", " 8.8.8.8", "--dns-search", "example.com", "--dns-option", "ndots:2", "--dns-opt", "use-vc", "--add-host", "h:10.0.0.1", "--add-host", "g=host-gateway", "--mac-address", "92:d0:c6:0a:29:33"]),
    ("user network", ["--network", "mynet", "--network-alias", "a1", "--ip", "172.20.0.5", "--ip6", "2001:db8::5", "--link", "other:alias", "--link-local-ip", "169.254.1.1"]),
    ("network advanced", ["--network", "name=n1,alias=x,driver-opt=k=v", "--network", "n2"]),
    ("host network", ["--net", "host"]),
    ("health", ["--health-cmd", "true", "--health-interval", "1m30s", "--health-timeout", "5s", "--health-retries", "3", "--health-start-period", "2s", "--health-start-interval", "500ms"]),
    ("no healthcheck", ["--no-healthcheck"]),
    ("lifecycle", ["--restart", "on-failure:3", "--stop-signal", "SIGUSR1", "--stop-timeout", "7", "--init", "--rm=false", "--cidfile", "{dir}/cid"]),
    ("init false", ["--init=false"]),
    ("logging", ["--log-driver", "json-file", "--log-opt", "max-size=1m", "--log-opt", "max-file=2"]),
    ("sysctls annotations storage", ["--sysctl", "net.ipv4.ip_forward=1", "--annotation", "a=b", "--storage-opt", "size=1G", "--device", "/dev/fuse", "--device", "/dev/sda:/dev/xvda:r", "--device-cgroup-rule", "c 1:3 mr"]),
    ("platform and pull", ["--platform", "linux/arm64", "--pull", "never"]),
    ("rm and restart conflict", ["--rm", "--restart", "always"]),
    ("bad restart", ["--restart", "on-failure:x"]),
    ("bad port", ["-p", "80/bogus"]),
    ("bad mount", ["--mount", "type=bind,bogus=1"]),
    ("bad env", ["-e", "=x"]),
    ("bad swappiness", ["--memory-swappiness", "101"]),
    ("bad attach", ["-a", "nope"]),
    ("bad ulimit", ["--ulimit", "nofile=2:1"]),
    ("missing env file", ["--env-file", "{dir}/missing"]),
    ("bad mac", ["--mac-address", "zz"]),
    ("health conflict", ["--no-healthcheck", "--health-cmd", "x"]),
    ("bad pid mode", ["--pid", "bogus"]),
    ("windows-only flag", ["--cpu-count", "2"]),
    ("umask above the api", ["--umask", "022"]),
    ("umask 0", ["--umask", "0"]),
    ("umask 0777", ["--umask", "0777"]),
    ("umask 01000", ["--umask", "01000"]),
    ("umask 07777", ["--umask", "07777"]),
    ("umask 0177777", ["--umask", "0177777"]),
    ("umask 0200000", ["--umask", "0200000"]),
    ("umask empty", ["--umask", ""]),
    ("umask not octal", ["--umask", "089"]),
    ("umask negative", ["--umask", "-1"]),
    ("umask signed", ["--umask", "+7"]),
    ("umask prefixed", ["--umask", "0o17"]),
    ("umask hex", ["--umask", "0x1ff"]),
    ("umask underscore", ["--umask", "0_7"]),
    ("umask 32 bits", ["--umask", "037777777777"]),
    ("umask above 32 bits", ["--umask", "040000000000"]),
    ("umask above 64 bits", ["--umask", "0777777777777777777777777"]),
    ("umask repeated", ["--umask", "077", "--umask", "01000"]),
    ("size exponent and suffix case", ["-m", "1e3k", "--shm-size", "10Kb"]),
    ("bad size suffix", ["-m", "10X"]),
    ("bad long size suffix", ["--memory-reservation", "10XXXX"]),
    ("size out of range", ["-m", "1e400"]),
    ("cpus as a fraction", ["--cpus", "1/2"]),
    ("cpus with an exponent", ["--cpus", "1e-1"]),
    ("cpus with trailing zeros", ["--cpus", "0.5000000000000000000000000000000000"]),
    ("blkio weight in hex", ["--blkio-weight", "0x10"]),
    ("uppercase reference", [], "Alpine"),
    ("invalid reference", [], "a..b"),
    ("image id", [], "f" * 64),
    ("digest", [], "sha256:" + "f" * 64),
    ("short digest is a tag", [], "sha256:" + "f" * 40),
    ("reference with tag and digest", [], "localhost:5000/app:1@sha256:" + "f" * 64),
]


def zeroless(v):
    if isinstance(v, dict):
        out = {k: zeroless(x) for k, x in v.items()}
        return {k: x for k, x in out.items() if x not in (None, False, 0, "", [], {})}
    if isinstance(v, list):
        return [zeroless(x) for x in v]
    return v


def normalized(body: bytes) -> object:
    try:
        v = json.loads(body)
    except ValueError:
        return body.decode(errors="replace")
    v = zeroless(v)
    if isinstance(v, dict) and "Env" in v:
        v["Env"] = sorted(v["Env"])
    if isinstance(v, dict) and "Binds" in v.get("HostConfig", {}):
        v["HostConfig"]["Binds"] = sorted(v["HostConfig"]["Binds"])
    return v


class Engine:
    def __init__(self, path: str):
        self.path, self.seen, self.api = path, [], "1.47"
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(path)
        self.server.listen(16)
        self.server.settimeout(0.2)
        self.stop = threading.Event()
        self.thread = threading.Thread(target=self.loop)
        self.thread.start()

    def loop(self) -> None:
        while not self.stop.is_set():
            try:
                c, _ = self.server.accept()
            except socket.timeout:
                continue
            self.serve(c)

    def serve(self, c: socket.socket) -> None:
        f = c.makefile("rb")
        with c:
            while True:
                line = f.readline()
                if not line:
                    return
                method, target, _ = line.decode().split(" ", 2)
                n = 0
                while True:
                    h = f.readline()
                    if h in (b"\r\n", b""):
                        break
                    k, _, v = h.decode().partition(":")
                    if k.lower() == "content-length":
                        n = int(v)
                body = f.read(n) if n else b""
                path = re.sub(r"^/v[0-9.]+", "", target.split("?")[0])
                if path == "/_ping":
                    c.sendall(b"HTTP/1.1 200 OK\r\nApi-Version: %s\r\nOstype: linux\r\nContent-Length: 0\r\n\r\n" % self.api.encode())
                    continue
                if method == "POST" and path == "/containers/create":
                    query = target.split("?", 1)[1] if "?" in target else ""
                    self.seen.append((query, body))
                    answer = b'{"Id":"0123456789ab0123456789ab0123456789ab0123456789ab0123456789ab","Warnings":["a warning"]}'
                    c.sendall(b"HTTP/1.1 201 Created\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % len(answer) + answer)
                    continue
                answer = b'{"message":"page not found"}'
                c.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: %d\r\n\r\n" % len(answer) + answer)

    def close(self) -> None:
        self.stop.set()
        self.thread.join()
        self.server.close()
        os.unlink(self.path)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("select", nargs="?", default="")
    args = parser.parse_args()
    client = str(Path(args.client).resolve())
    short = scratch.Short("c3bodies-")
    work = short.path
    (work / "env").write_text("FILE_VAR=1\nFROM_CLIENT\n# comment\n")
    (work / "labels").write_text("lf=1\n")
    (work / "seccomp.json").write_text('{ "defaultAction": "SCMP_ACT_ALLOW" }\n')
    (work / "seccomp-order.json").write_text('{\n "syscalls": [{"names": ["chmod"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1.0}],\n "defaultAction": "SCMP_ACT_ALLOW",\n "comment": "a<b & \\u00e9"\n}\n')
    (work / "seccomp-bad.json").write_text('{"defaultAction": "SCMP_ACT_ALLOW",}\n')
    engine = Engine(str(work / "e.sock"))
    env = {"HOME": str(work), "PATH": "/usr/bin:/bin", "DOCKER_CONFIG": str(work / "cfg"), "TZ": "UTC", "FROM_CLIENT": "c", "CTRS_SOCKET": "/nonexistent.sock"}
    failed = 0
    try:
        for name, flags, *image in CASES:
            image = image[0] if image else "alpine:3.22"
            if args.select and not re.search(args.select, name):
                continue
            flags = [f.replace("{dir}", str(work)) for f in flags]
            engine.api = "1.56" if name.startswith("umask ") else "1.47"
            results = []
            for argv in ([args.docker], [client, "client"]):
                for leftover in ("cid",):
                    (work / leftover).unlink(missing_ok=True)
                engine.seen.clear()
                p = subprocess.run([*argv, "-H", f"unix://{engine.path}", "create", *flags, image], env=env, cwd=work, capture_output=True, timeout=60)
                err = p.stderr.decode(errors="replace").replace("ctrs client", "docker").replace("Run 'docker create --help'", "Run 'docker create --help'")
                requests = [(q, normalized(b)) for q, b in engine.seen]
                results.append((p.returncode, p.stdout.decode(), err, requests))
            same = results[0] == results[1]
            failed += not same
            print(f"{'pass' if same else 'FAIL'}  {name}")
            if not same:
                for label, r in zip(("docker", "client"), results):
                    print(f"    {label}: exit {r[0]} out {r[1]!r} err {r[2]!r}")
                    for q, b in r[3]:
                        print(f"      query {q}\n      body {json.dumps(b, sort_keys=True)}")
    finally:
        engine.close()
        short.close()
    print(f"{failed} of the selected cases differ")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
