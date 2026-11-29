#!/usr/bin/env python3
"""A clean installation of ctrs and the pinned plugins, then a workflow
through `ctrs client` alone, with no Docker executable reachable.

Install: CTRS_BIN goes into a fresh, empty home the way docs/install.md
("Installing the client and its plugins") says: `ctrs` and a new
`ctrs-client -> ctrs` link in ~/.local/bin, and the pinned Compose v5.5.0 and
buildx v0.39.0 release binaries, fetched from their GitHub releases with curl
and checked with the platform's sha256 tool, in ~/.docker/cli-plugins.

Candidate environment: every candidate command gets that home (a short
link in /tmp to the scratch directory, so the engine's default socket path
fits macOS's limit), a long TMPDIR, LANG=C and a PATH of the sentinel
directory, ~/.local/bin, the stub credential helper's directory and the
system directories. Nothing else is inherited: the client finds ENGINE at
the default ~/.local/share/ctrs/run/docker.sock, a link to it, as it would
an engine started in that home. A `docker` sentinel that records its call
and fails is first on PATH and beside the installed ctrs.
Each candidate runs as `ctrs client ...`, found on that PATH as a user types it.
  macOS: each candidate runs under sandbox-exec with a profile that refuses
  every exec except the installed ctrs, the two installed plugins, the stub
  helper and the sentinels (with /bin/bash allowed only as their
  interpreter), refuses every other executable named docker, connections
  to /var/run/docker.sock and OrbStack's sockets, and any read or write of
  the user's ~/.docker, ~/.orbstack, ~/.local/share/ctrs and keychains. The
  profile is the proof: the kernel enforces it on every exec. Its reports,
  which `log stream` records, are the record, and the kernel drops some of
  them, so the macOS record is partial; the helper and the sentinels log
  each of their own runs.
  Linux: each candidate runs under strace, which records every execve and
  clone, so the record is complete; the harness refuses to run where a file
  named docker, dockerd, containerd, docker-init or docker-proxy exists, or
  /var/run/docker.sock does.

Audit: every exec that ran must be the installed ctrs, a pinned plugin
(its digest checked again at the end) or the stub helper. A sentinel call,
an attempt to run any `docker`, an exec the client itself was refused, or
a refused socket connection, read or write fails the run; a third-party
plugin refused another program (buildx runs git when the build context is
in a git repository, as the scratch directory is) is listed, not failed.
On Linux the trace must also hold every launch and as many helper runs as
the helper logged.

Environment:
  CTRS_BIN       the ctrs binary to install
  ENGINE         unix:///path of a running private ctrs engine
  ORACLE_DOCKER  measure only: the Docker CLI 29.10.0, measured beside
                 ctrs client on the same fake engine (optional)
  TMPDIR         scratch root (default .work/tmp)

Usage: tests/client/clean_install.py [STEP...]
       tests/client/clean_install.py --list
       tests/client/clean_install.py measure
`measure` needs no engine: it times client commands against
tests/client/fake_engine.py, which answers from fixtures at once, so the
numbers are the client's and not an engine's.
Exits 0 when every selected step passes and the audit holds, 1 otherwise,
2 on usage errors.
"""
import base64
import hashlib
import io
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import tarfile
import threading
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

import plugins_build
import scratch
from plugins_build import Fail

HERE = Path(__file__).resolve().parent
IMAGE = 'public.ecr.aws/docker/library/alpine:3.22'
REGISTRY_IMAGE = 'public.ecr.aws/docker/library/registry:2'
REGISTRY_USER, REGISTRY_PASSWORD = 'ci', 'ci-throwaway-pw'
HTPASSWD = 'ci:$2y$05$OPXJnU7aKg/WKCUQy53Quu/4mzB9wkpEKbcRgZWatnS4BWoDMPuWK\n'
HELPER = 'cistub'
SYSTEM_PATH = '/usr/bin:/bin:/usr/sbin:/sbin'
MACOS = sys.platform == 'darwin'

SENTINEL = '''#!{shell}
printf '%s %s\\n' "$0" "$*" >> "{log}"
echo "docker sentinel: no docker executable may run here" >&2
exit 127
'''

# docker-credential-helpers' protocol: the action is the argument, the
# request is stdin, the answer is stdout. Builtins only, so it runs nothing.
STUB_HELPER = '''#!{shell}
printf '%s %s %s\\n' "$$" "$PPID" "$1" >> "{log}"
input=
while IFS= read -r line || [ -n "$line" ]; do input="$input$line"; done
case "$1" in
store) printf '%s' "$input" > "{store}" ;;
get)
  stored=
  [ -s "{store}" ] && while IFS= read -r line || [ -n "$line" ]; do stored="$stored$line"; done < "{store}"
  if [ -n "$stored" ]; then printf '%s' "$stored"; else echo 'credentials not found in native keychain'; exit 1; fi ;;
erase) : > "{store}" ;;
list) printf '{{}}' ;;
*) exit 1 ;;
esac
'''

DOCKERFILE = f'''FROM {IMAGE}
ARG MARK
RUN echo "built-$MARK" > /built
CMD ["cat", "/built"]
'''

WEB_DOCKERFILE = f'''FROM {IMAGE}
ARG MARK
RUN echo "built-$MARK" > /built
HEALTHCHECK --interval=1s --timeout=2s --retries=90 CMD test -f /tmp/ready
'''

SLOW_DOCKERFILE = f'''FROM {IMAGE}
ARG MARK
RUN echo "slow-$MARK" && sleep 600
'''


def compose_file(image: str, mark: str) -> str:
    services = {
        'web': {
            'build': {'context': '.', 'args': {'MARK': mark}},
            'image': image,
            'command': ['sh', '-c', f'echo web-{mark} > /data/mark; echo web-ready; touch /tmp/ready; exec sleep 3600'],
            'volumes': ['data:/data'],
            'networks': ['backend'],
        },
        'worker': {
            'image': IMAGE,
            'depends_on': {'web': {'condition': 'service_healthy'}},
            'command': ['sh', '-c', 'cat /data/mark; echo worker-up; exec sleep 3600'],
            'volumes': ['data:/data:ro'],
            'networks': ['backend'],
        },
    }
    return json.dumps({'services': services, 'volumes': {'data': {}}, 'networks': {'backend': {}}}, indent=1)


class Api(plugins_build.Engine):
    """The harness's Engine API client; it checks effects and is never the candidate."""

    def get(self, url: str) -> dict | list | None:
        status, body = self.request('GET', url)
        if status == 404:
            return None
        if status != 200:
            raise Fail(f'GET {url}: {status} {body[:300]!r}')
        return json.loads(body)

    def container(self, name: str) -> dict | None:
        return self.get(f'/containers/{name}/json')

    def network(self, name: str) -> dict | None:
        return self.get(f'/networks/{name}')

    def volume(self, name: str) -> dict | None:
        return self.get(f'/volumes/{name}')

    def file(self, name: str, path: str) -> bytes:
        status, body = self.request('GET', f'/containers/{name}/archive?path={path}')
        if status != 200:
            raise Fail(f'archive {name}:{path}: {status} {body[:300]!r}')
        with tarfile.open(fileobj=io.BytesIO(body)) as tar:
            member = tar.next()
            data = tar.extractfile(member) if member else None
            if data is None:
                raise Fail(f'archive {name}:{path} holds no file')
            return data.read()

    def logs(self, name: str) -> tuple[str, str]:
        raw = self.request('GET', f'/containers/{name}/logs?stdout=1&stderr=1')[1]
        out, err = b'', b''
        while len(raw) >= 8:
            size = int.from_bytes(raw[4:8], 'big')
            if raw[0] == 2:
                err += raw[8:8 + size]
            else:
                out += raw[8:8 + size]
            raw = raw[8 + size:]
        return out.decode(errors='replace'), err.decode(errors='replace')

    def remove(self, kind: str, name: str) -> None:
        """Removes what a step made and left; one that is gone already is fine."""
        query = {'containers': '?force=1&v=1', 'images': '?force=1'}.get(kind, '')
        status, body = self.request('DELETE', f'/{kind}/{name}{query}')
        if status not in (200, 204, 404):
            print(f'cleanup: DELETE /{kind}/{name}: {status} {body[:200]!r}', file=sys.stderr)


@dataclass
class Result:
    code: int
    out: str
    err: str


@dataclass
class Launch:
    pid: int
    label: str
    trace: Path | None


@dataclass
class Exec:
    launch: str
    pid: int
    spawner: str
    path: str
    ran: bool
    why: str


class World:
    def __init__(self, ctrs_bin: Path, engine: Path):
        self.key = (platform.system(), platform.machine())
        self.id = secrets.token_hex(3)
        self.short = scratch.Short('ci')
        self.root = self.short.target
        self.home = self.short.path / 'home'
        self.home.mkdir()
        self.ctrs_bin = ctrs_bin
        self.socket = engine
        self.api = Api(engine)
        self.bin = self.home / '.local' / 'bin'
        self.config = self.home / '.docker'
        self.plugins = self.config / 'cli-plugins'
        self.work = self.root / 'work'
        self.tmp = self.root / 'tmp-long-enough-that-a-socket-path-under-it-passes-the-macos-limit'
        self.helpers = self.root / 'helpers'
        self.sentinels = self.root / 'sentinel'
        for d in (self.work, self.tmp, self.helpers, self.sentinels):
            d.mkdir()
        self.sentinel_log = self.root / 'sentinel.log'
        self.helper_log = self.root / 'helper.log'
        self.helper_store = self.root / 'helper-store.json'
        for f in (self.sentinel_log, self.helper_log, self.helper_store):
            f.write_text('')
        self.launches: list[Launch] = []
        self.background: list[Background] = []
        self.created: list[tuple[str, str]] = []
        self.profile = self.root / 'candidate.sb'
        self.traces = self.root / 'traces'
        self.log_stream: subprocess.Popen | None = None
        self.log_file = self.root / 'sandbox.ndjson'
        self.names = {k: f'ci{self.id}-{k}' for k in ('web', 'reg', 'net', 'vol', 'proj')}
        self.build_tag = f'ci{self.id}/build:1'
        self.buildx_tag = f'ci{self.id}/buildx:1'
        self.compose_tag = f'ci{self.id}/web:1'
        self.registry_port = free_port()
        self.registry = f'localhost:{self.registry_port}'
        self.pushed = f'{self.registry}/ci{self.id}/app:1'
        self.buildx_pushed = f'{self.registry}/ci{self.id}/bx:1'

    def own(self, kind: str, name: str) -> None:
        self.created.append((kind, name))

    def close(self) -> None:
        for b in self.background:
            if b.p.poll() is None:
                b.finish(0)
        try:
            self.created += [('containers', c['Id']) for c in self.api.containers(f'com.docker.compose.project={self.names["proj"]}')]
        except OSError as e:
            print(f'cleanup: listing the project\'s containers: {e}', file=sys.stderr)
        for kind, name in reversed(self.created):
            try:
                self.api.remove(kind, name)
            except OSError as e:
                print(f'cleanup: {kind} {name}: {e}', file=sys.stderr)
        if self.log_stream:
            self.log_stream.terminate()
            self.log_stream.wait()
        self.short.close()


def free_port() -> int:
    with socket.socket() as s:
        s.bind(('127.0.0.1', 0))
        return s.getsockname()[1]


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


# --- installation --------------------------------------------------------------

def install(w: World) -> None:
    """docs/install.md's steps, in a home that holds nothing before them."""
    if any(w.home.iterdir()):
        raise Fail(f'{w.home} is not empty')
    env = {'HOME': str(w.home), 'PATH': SYSTEM_PATH, 'LANG': 'C'}
    releases = plugins_build.RELEASES[w.key]
    pins = plugins_build.PINS[w.key]
    fetch: list[tuple[list[str], Path]] = [
        (['mkdir', '-p', str(w.bin), str(w.plugins)], w.home),
        (['cp', str(w.ctrs_bin), str(w.bin / 'ctrs')], w.home),
        (['ln', '-sf', 'ctrs', str(w.bin / 'ctrs-client')], w.home),
        *((['curl', '-fsSLo', name, url], w.plugins) for name, url in sorted(releases.items())),
    ]
    check: list[tuple[list[str], Path]] = [
        (['sha256sum', '-c', 'SHA256SUMS'], w.plugins),
        (['rm', 'SHA256SUMS'], w.plugins),
        (['chmod', '+x', *sorted(pins)], w.plugins),
    ]

    def perform(steps: list[tuple[list[str], Path]]) -> None:
        for argv, cwd in steps:
            p = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=600)
            if p.returncode != 0:
                raise Fail(f'install step {" ".join(argv)}: exit {p.returncode}: {p.stdout}{p.stderr}')

    perform(fetch)
    (w.plugins / 'SHA256SUMS').write_text(''.join(f'{pins[name]}  {name}\n' for name in sorted(pins)))
    perform(check)
    installed = sorted(str(p.relative_to(w.home)) for p in w.home.rglob('*') if not p.is_dir())
    want = ['.docker/cli-plugins/docker-buildx', '.docker/cli-plugins/docker-compose', '.local/bin/ctrs', '.local/bin/ctrs-client']
    if installed != want:
        raise Fail(f'the install left {installed}, want {want}')
    print(f'installed into {w.home}:')
    for rel in installed:
        p = w.home / rel
        print(f'  {rel} -> {os.readlink(p)}' if p.is_symlink() else f'  {rel}  sha256 {sha256(p)}')


def arm(w: World) -> None:
    """The engine's socket where an engine started in this home makes it, the
    traps and the helper, added after the install."""
    default = w.home / '.local' / 'share' / 'ctrs' / 'run' / 'docker.sock'
    default.parent.mkdir(parents=True)
    default.symlink_to(w.socket)
    # macOS's /bin/sh re-executes bash or dash, which the profile would then
    # have to allow as programs; /bin/bash runs a script as its interpreter only.
    shell = '/bin/bash' if MACOS else '/bin/sh'
    for d in (w.sentinels, w.bin):
        (d / 'docker').write_text(SENTINEL.format(shell=shell, log=w.sentinel_log))
        (d / 'docker').chmod(0o755)
    helper = w.helpers / f'docker-credential-{HELPER}'
    helper.write_text(STUB_HELPER.format(shell=shell, log=w.helper_log, store=w.helper_store))
    helper.chmod(0o755)
    if MACOS:
        w.profile.write_text(profile(w))
        w.log_stream = subprocess.Popen(
            ['/usr/bin/log', 'stream', '--style', 'ndjson', '--predicate', 'process == "kernel" AND eventMessage BEGINSWITH "Sandbox: "'],
            stdout=w.log_file.open('w'), stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 15
        while 'Filtering the log data' not in w.log_file.read_text():
            if time.monotonic() > deadline or w.log_stream.poll() is not None:
                raise Fail(f'log stream did not start: {w.log_file.read_text()[:500]}')
            time.sleep(0.1)
    else:
        w.traces.mkdir()


def allowed_execs(w: World) -> dict[str, str]:
    """Each executable the candidate may run, by real path, and what it is."""
    return {
        str((w.bin / 'ctrs').resolve()): 'installed ctrs',
        str((w.plugins / 'docker-compose').resolve()): 'pinned plugin docker-compose',
        str((w.plugins / 'docker-buildx').resolve()): 'pinned plugin docker-buildx',
        str((w.helpers / f'docker-credential-{HELPER}').resolve()): 'declared credential helper',
    }


def profile(w: World) -> str:
    home = Path(os.path.expanduser('~')).resolve()
    allowed = ' '.join(f'(literal "{p}")' for p in allowed_execs(w))
    sentinels = ' '.join(f'(literal "{(d / "docker").resolve()}")' for d in (w.sentinels, w.bin))
    private = ' '.join(f'(subpath "{home / d}")' for d in ('.docker', '.orbstack', '.local/share/ctrs', 'Library/Keychains'))
    return f'''(version 1)
(allow default)
(deny process-exec*)
(allow process-exec* (with report) {allowed})
(allow process-exec-interpreter (literal "/bin/bash"))
(deny process-exec* (regex #"/docker$"))
(allow process-exec* (with report) {sentinels})
(deny network-outbound (literal "/var/run/docker.sock") (literal "/private/var/run/docker.sock") (subpath "{home}/.orbstack") (subpath "/Applications/OrbStack.app"))
(deny file-read* file-write* {private})
'''


def docker_on_linux() -> list[str]:
    """Every Docker program or socket on this host."""
    found = []
    for top in ('/bin', '/sbin', '/usr', '/opt', '/root', '/home', '/etc', '/var', '/lib', '/srv', '/mnt', '/tmp', '/run'):
        for dirpath, _, files in os.walk(top):
            found += [os.path.join(dirpath, f) for f in files if f in ('docker', 'dockerd', 'containerd', 'docker-init', 'docker-proxy')]
    found += [p for p in ('/var/run/docker.sock', '/run/docker.sock') if os.path.lexists(p)]
    return found


# --- the candidate ---------------------------------------------------------------

def env(w: World) -> dict[str, str]:
    return {'HOME': str(w.home), 'PATH': f'{w.sentinels}:{w.bin}:{w.helpers}:{SYSTEM_PATH}', 'TMPDIR': str(w.tmp), 'LANG': 'C'}


def wrap(w: World, argv: list[str]) -> tuple[list[str], Path | None]:
    if MACOS:
        return ['/usr/bin/sandbox-exec', '-f', str(w.profile), *argv], None
    trace = w.traces / f'L{len(w.launches)}'
    return ['strace', '-f', '-ff', '-qq', '--seccomp-bpf', '-e', 'trace=execve,execveat,clone,clone3,fork,vfork', '-e', 'signal=none', '-s', '4096', '-o', str(trace), *argv], trace


def argv_of(w: World, args: list[str], entry: str) -> list[str]:
    return ['ctrs-client', *args] if entry == 'ctrs-client' else ['ctrs', 'client', *args]


def run(w: World, args: list[str], cwd: Path | None = None, stdin: bytes | None = None, timeout: float = 600, entry: str = 'ctrs') -> Result:
    label = ' '.join(argv_of(w, args, entry)[1 if entry == 'ctrs' else 0:])
    argv, trace = wrap(w, argv_of(w, args, entry))
    p = subprocess.Popen(argv, cwd=cwd or w.work, env=env(w), stdin=subprocess.PIPE if stdin is not None else subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    w.launches.append(Launch(p.pid, label, trace))
    try:
        out, err = p.communicate(stdin, timeout=timeout)
    except subprocess.TimeoutExpired:
        stop(p)
        p.communicate()
        raise Fail(f'{label}: still running after {timeout} s')
    except BaseException:
        stop(p)
        raise
    return Result(p.returncode, out.decode(errors='replace'), err.decode(errors='replace'))


def must(w: World, args: list[str], code: int = 0, **kw) -> Result:
    r = run(w, args, **kw)
    if r.code != code:
        raise Fail(f'ctrs client {" ".join(args)}: exit {r.code}, want {code}\nstdout: {r.out[-1500:]}\nstderr: {r.err[-1500:]}')
    return r


class Background:
    """A candidate command whose output is read as it comes, to be interrupted."""

    def __init__(self, w: World, args: list[str], cwd: Path | None = None):
        argv, trace = wrap(w, argv_of(w, args, 'ctrs'))
        self.p = subprocess.Popen(argv, cwd=cwd or w.work, env=env(w), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        w.launches.append(Launch(self.p.pid, ' '.join(['client', *args]), trace))
        w.background.append(self)
        self.out = b''
        self.reader = threading.Thread(target=self.read)
        self.reader.start()

    def read(self) -> None:
        while chunk := self.p.stdout.read1(65536):
            self.out += chunk

    def client_pid(self) -> int:
        """The client's own pid: sandbox-exec becomes the client, strace starts it as its child."""
        if MACOS:
            return self.p.pid
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            kids = children(self.p.pid)
            if kids:
                return kids[0]
            time.sleep(0.05)
        raise Fail('strace started no client')

    def wait_for(self, text: bytes, seconds: float) -> None:
        deadline = time.monotonic() + seconds
        while text not in self.out:
            if time.monotonic() > deadline or self.p.poll() is not None:
                self.finish(0)
                raise Fail(f'never saw {text!r}: {self.out[-1500:].decode(errors="replace")}')
            time.sleep(0.1)

    def finish(self, seconds: float) -> int | None:
        try:
            code = self.p.wait(seconds)
        except subprocess.TimeoutExpired:
            code = None
            stop(self.p)
        self.reader.join()
        return code


def stop(p: subprocess.Popen) -> None:
    """Kills a candidate and everything it started, before strace can leave its
    tracees running."""
    for pid in [*descendants(p.pid), p.pid]:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    p.wait()


def table() -> list[tuple[int, int]]:
    if MACOS:
        out = subprocess.run(['ps', '-A', '-o', 'pid=,ppid='], capture_output=True, text=True, check=True).stdout
        return [(int(a), int(b)) for a, b in (line.split() for line in out.splitlines())]
    rows = []
    for d in os.listdir('/proc'):
        if d.isdigit():
            try:
                stat = Path(f'/proc/{d}/stat').read_text()
            except OSError:
                continue
            rows.append((int(d), int(stat.rsplit(')', 1)[1].split()[1])))
    return rows


def children(pid: int) -> list[int]:
    return sorted(p for p, pp in table() if pp == pid)


def descendants(pid: int) -> list[int]:
    rows, found, todo = table(), [], [pid]
    while todo:
        parent = todo.pop()
        kids = [p for p, pp in rows if pp == parent]
        found += kids
        todo += kids
    return found


# --- the workflow -----------------------------------------------------------------

STEPS: dict[str, Callable[[World], None]] = {}


def step(fn: Callable[[World], None]) -> Callable[[World], None]:
    STEPS[fn.__name__.rstrip('_').replace('_', '-')] = fn
    return fn


def expect(what: str, got: object, want: object) -> None:
    if got != want:
        raise Fail(f'{what}: got {got!r}, want {want!r}')


def write(dir: Path, files: dict[str, str | bytes]) -> Path:
    dir.mkdir(parents=True, exist_ok=True)
    for rel, data in files.items():
        (dir / rel).parent.mkdir(parents=True, exist_ok=True)
        (dir / rel).write_bytes(data.encode() if isinstance(data, str) else data)
    return dir


def ran(w: World, image: str, want: str) -> None:
    code, out = w.api.run(image)
    expect(f'a container of {image} (exit, output)', (code, out.strip()), (0, want))


@step
def engine(w: World) -> None:
    v = w.api.version()
    want = f'{v["Version"]} {v["ApiVersion"]}'
    for entry in ('ctrs', 'ctrs-client'):
        r = must(w, ['version', '--format', '{{.Server.Version}} {{.Server.APIVersion}}'], entry=entry)
        expect(f'{entry} version', r.out.strip(), want)
    r = must(w, ['info', '--format', '{{.ServerVersion}} {{.OSType}}'])
    expect('info', r.out.strip(), f'{v["Version"]} linux')


@step
def pull(w: World) -> None:
    for ref in (IMAGE, REGISTRY_IMAGE):
        r = must(w, ['pull', ref])
        if 'Status: ' not in r.out or ref not in r.out:
            raise Fail(f'pull {ref} printed: {r.out[-800:]}')
        found = w.api.image(ref)
        if found is None or ref not in found.get('RepoTags', []):
            raise Fail(f'{ref} is not in the engine after the pull: {found and found.get("RepoTags")}')


@step
def run_and_ps(w: World) -> None:
    r = must(w, ['run', '--rm', IMAGE, 'sh', '-c', 'echo out; echo err >&2; exit 3'], code=3)
    expect('run --rm (stdout, stderr)', (r.out, r.err), ('out\n', 'err\n'))
    web = w.names['web']
    w.own('containers', web)
    r = must(w, ['run', '-d', '--name', web, '--label', f'ci.run={w.id}', IMAGE, 'sh', '-c', 'echo started; exec sleep 3600'])
    found = w.api.container(web)
    if found is None:
        raise Fail(f'{web} does not exist')
    expect('run -d printed the container ID', r.out.strip(), found['Id'])
    expect(f'{web} running', found['State']['Running'], True)
    r = must(w, ['ps', '--filter', f'label=ci.run={w.id}', '--format', '{{.Names}} {{.State}} {{.Image}}'])
    expect('ps', r.out, f'{web} running {IMAGE}\n')


@step
def exec_(w: World) -> None:
    web = w.names['web']
    r = must(w, ['exec', web, 'sh', '-c', 'echo hello > /tmp/exec.txt && cat /tmp/exec.txt'])
    expect('exec output', r.out, 'hello\n')
    expect('the file exec wrote', w.api.file(web, '/tmp/exec.txt'), b'hello\n')
    must(w, ['exec', web, 'sh', '-c', 'exit 5'], code=5)
    data = secrets.token_bytes(256 * 1024)
    must(w, ['exec', '-i', web, 'sh', '-c', 'cat > /tmp/stdin.bin'], stdin=data)
    expect('the bytes exec -i carried', sha256_bytes(w.api.file(web, '/tmp/stdin.bin')), sha256_bytes(data))


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


@step
def lifecycle(w: World) -> None:
    web = w.names['web']
    must(w, ['stop', '-t', '1', web])
    state = w.api.container(web)['State']
    expect(f'{web} after stop (running, exit)', (state['Running'], state['ExitCode']), (False, 137))
    must(w, ['start', web])
    expect(f'{web} running after start', w.api.container(web)['State']['Running'], True)
    must(w, ['restart', '-t', '1', web])
    expect(f'{web} running after restart', w.api.container(web)['State']['Running'], True)
    must(w, ['kill', '-s', 'KILL', web])
    r = must(w, ['wait', web])
    expect('wait after kill', r.out, '137\n')
    must(w, ['start', web])
    expect(f'{web} running', w.api.container(web)['State']['Running'], True)
    r = must(w, ['exec', '-w', '/tmp', '-e', 'CI_MARK=lifecycle', web, 'sh', '-c', 'pwd; echo "$CI_MARK"'])
    expect('exec -w -e', r.out, '/tmp\nlifecycle\n')


@step
def bind_mount(w: World) -> None:
    src = write(w.work / 'bind', {'in.txt': f'from-host-{w.id}\n'})
    r = must(w, ['run', '--rm', '-v', f'{src}:/mnt', IMAGE, 'sh', '-c', 'cat /mnt/in.txt; echo from-container > /mnt/out.txt'])
    expect('the host file a container read', r.out, f'from-host-{w.id}\n')
    expect('the file a container wrote to the host', (src / 'out.txt').read_text(), 'from-container\n')


@step
def logs(w: World) -> None:
    web = w.names['web']
    r = must(w, ['logs', web])
    expect('logs', (r.out, r.err), w.api.logs(web))
    expect('logs', r.out, 'started\n' * r.out.count('started'))
    if r.out.count('started') < 4:
        raise Fail(f'logs after four starts: {r.out!r}')
    r = must(w, ['logs', '--tail', '1', '-t', web])
    if not re.fullmatch(r'\d{4}-\d\d-\d\dT[0-9:.]+Z started\n', r.out):
        raise Fail(f'logs -t: {r.out!r}')


@step
def cp(w: World) -> None:
    web = w.names['web']
    data = secrets.token_bytes(1024 * 1024)
    src = write(w.work / 'cp-up', {'up.bin': data, 'nested/note.txt': 'note\n'})
    must(w, ['cp', str(src), f'{web}:/tmp/'])
    expect('the file cp put in', sha256_bytes(w.api.file(web, '/tmp/cp-up/up.bin')), sha256_bytes(data))
    expect('the nested file cp put in', w.api.file(web, '/tmp/cp-up/nested/note.txt'), b'note\n')
    down = w.work / 'cp-down'
    down.mkdir()
    must(w, ['cp', f'{web}:/tmp/stdin.bin', str(down / 'stdin.bin')])
    expect('the file cp took out', sha256(down / 'stdin.bin'), sha256_bytes(w.api.file(web, '/tmp/stdin.bin')))
    must(w, ['cp', f'{web}:/tmp/cp-up', str(down)])
    expect('the directory cp took out', sha256(down / 'cp-up' / 'up.bin'), sha256_bytes(data))


@step
def build(w: World) -> None:
    ctx = write(w.work / 'build', {'Dockerfile': DOCKERFILE})
    w.own('images', w.build_tag)
    r = must(w, ['build', '--progress', 'plain', '--build-arg', 'MARK=build', '-t', w.build_tag, '.'], cwd=ctx)
    built_with(r, 'default', 'docker')
    ran(w, w.build_tag, 'built-build')
    r = must(w, ['run', '--rm', w.build_tag])
    expect('run of the built image', r.out, 'built-build\n')
    instances = w.config / 'buildx' / 'instances'
    if instances.exists() and any(instances.iterdir()):
        raise Fail(f'a plain build made builders: {list(instances.iterdir())}')


def built_with(r: Result, builder: str, driver: str) -> None:
    want = f'building with "{builder}" instance using {driver} driver'
    if want not in r.out + r.err:
        raise Fail(f'want {want!r} in: {(r.out + r.err)[-1200:]}')


@step
def buildx_build(w: World) -> None:
    ctx = write(w.work / 'buildx', {'Dockerfile': DOCKERFILE})
    w.own('images', w.buildx_tag)
    r = must(w, ['buildx', 'build', '--load', '--progress', 'plain', '--build-arg', 'MARK=buildx', '-t', w.buildx_tag, '.'], cwd=ctx)
    built_with(r, 'default', 'docker')
    ran(w, w.buildx_tag, 'built-buildx')


def project_containers(w: World) -> dict[str, dict]:
    found = w.api.containers(f'com.docker.compose.project={w.names["proj"]}')
    return {c['Labels']['com.docker.compose.service']: w.api.inspect(c['Id']) for c in found}


@step
def compose_up(w: World) -> None:
    proj = w.names['proj']
    mark = f'compose{w.id}'
    ctx = write(w.work / 'compose', {'Dockerfile': WEB_DOCKERFILE, 'compose.yaml': compose_file(w.compose_tag, mark)})
    w.own('images', w.compose_tag)
    w.own('volumes', f'{proj}_data')
    w.own('networks', f'{proj}_backend')
    must(w, ['compose', '-p', proj, 'up', '--build', '--wait', '--wait-timeout', '180'], cwd=ctx)
    found = project_containers(w)
    for c in found.values():
        w.own('containers', c['Id'])
    states = {s: (c['State']['Status'], c['State'].get('Health', {}).get('Status')) for s, c in found.items()}
    expect('the project containers', states, {'web': ('running', 'healthy'), 'worker': ('running', None)})
    for name in (f'{proj}_data',):
        if w.api.volume(name) is None:
            raise Fail(f'volume {name} is missing')
    net = w.api.network(f'{proj}_backend')
    if net is None:
        raise Fail(f'network {proj}_backend is missing')
    for s, c in found.items():
        if f'{proj}_backend' not in c['NetworkSettings']['Networks']:
            raise Fail(f'{s} is not on {proj}_backend: {list(c["NetworkSettings"]["Networks"])}')
    expect('the volume web wrote', w.api.file(found['web']['Id'], '/data/mark'), f'web-{mark}\n'.encode())
    code, out = w.api.run(w.compose_tag, ['cat', '/built'])
    expect('the image compose built', (code, out.strip()), (0, f'built-{mark}'))
    deadline = time.monotonic() + 30
    while 'worker-up' not in w.api.logs(found['worker']['Id'])[0] and time.monotonic() < deadline:
        time.sleep(0.5)
    expect('worker logs', w.api.logs(found['worker']['Id'])[0], f'web-{mark}\nworker-up\n')


@step
def compose_ps_logs(w: World) -> None:
    proj = w.names['proj']
    ctx = w.work / 'compose'
    r = must(w, ['compose', '-p', proj, 'ps', '--format', '{{.Service}} {{.State}} {{.Health}}'], cwd=ctx)
    expect('compose ps', sorted(r.out.splitlines()), ['web running healthy', 'worker running '])
    r = must(w, ['compose', '-p', proj, 'logs', '--no-color', 'worker'], cwd=ctx)
    lines = [line.split('|', 1)[1].strip() for line in r.out.splitlines() if '|' in line]
    expect('compose logs worker', lines, [f'web-compose{w.id}', 'worker-up'])
    r = must(w, ['compose', '-p', proj, 'logs', '--no-color'], cwd=ctx)
    if 'web-ready' not in r.out or 'worker-up' not in r.out:
        raise Fail(f'compose logs: {r.out[-800:]}')
    r = must(w, ['compose', '-p', proj, 'exec', '-T', 'web', 'cat', '/built', '/data/mark'], cwd=ctx)
    expect('compose exec', r.out, f'built-compose{w.id}\nweb-compose{w.id}\n')
    r = must(w, ['compose', '-p', proj, 'run', '--rm', '-T', '--no-deps', 'worker', 'cat', '/data/mark'], cwd=ctx)
    expect('compose run', r.out, f'web-compose{w.id}\n')
    expect('project services after compose run --rm', sorted(project_containers(w)), ['web', 'worker'])


@step
def compose_down(w: World) -> None:
    proj = w.names['proj']
    must(w, ['compose', '-p', proj, 'down', '-v', '-t', '1'], cwd=w.work / 'compose')
    expect('project containers after down', project_containers(w), {})
    expect(f'volume {proj}_data after down -v', w.api.volume(f'{proj}_data'), None)
    expect(f'network {proj}_backend after down', w.api.network(f'{proj}_backend'), None)


def registry_get(w: World, path: str) -> tuple[int, bytes]:
    req = urllib.request.Request(f'http://127.0.0.1:{w.registry_port}{path}', headers={'Accept': 'application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json'})
    req.add_header('Authorization', 'Basic ' + base64.b64encode(f'{REGISTRY_USER}:{REGISTRY_PASSWORD}'.encode()).decode())
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.read()


def helper_calls(w: World) -> list[str]:
    return [line.split()[2] for line in w.helper_log.read_text().splitlines()]


@step
def registry(w: World) -> None:
    reg = w.names['reg']
    w.own('containers', reg)
    must(w, ['create', '--name', reg, '-p', f'127.0.0.1:{w.registry_port}:5000', '-e', 'REGISTRY_AUTH=htpasswd', '-e', 'REGISTRY_AUTH_HTPASSWD_REALM=ci',
             '-e', 'REGISTRY_AUTH_HTPASSWD_PATH=/auth/htpasswd', REGISTRY_IMAGE])
    auth = write(w.work / 'auth', {'htpasswd': HTPASSWD})
    must(w, ['cp', str(auth), f'{reg}:/'])
    must(w, ['start', reg])
    deadline = time.monotonic() + 60
    while True:
        try:
            with socket.create_connection(('127.0.0.1', w.registry_port), timeout=2):
                pass
            if registry_get(w, '/v2/')[0] == 200:
                break
        except OSError:
            pass
        if time.monotonic() > deadline:
            raise Fail(f'the registry at {w.registry} did not answer: {w.api.logs(reg)}')
        time.sleep(0.5)
    (w.config / 'config.json').write_text(json.dumps({'credsStore': HELPER}))
    r = must(w, ['login', w.registry, '-u', REGISTRY_USER, '--password-stdin'], stdin=f'{REGISTRY_PASSWORD}\n'.encode())
    if 'Login Succeeded' not in r.out:
        raise Fail(f'login printed {r.out!r} {r.err!r}')
    stored = json.loads(w.helper_store.read_text())
    expect('the credentials the helper stored', (stored.get('ServerURL'), stored.get('Username'), stored.get('Secret')), (w.registry, REGISTRY_USER, REGISTRY_PASSWORD))
    if REGISTRY_PASSWORD in (w.config / 'config.json').read_text() or REGISTRY_PASSWORD in r.out + r.err:
        raise Fail('the password reached config.json or the output')
    w.own('images', w.pushed)
    must(w, ['tag', w.build_tag, w.pushed])
    must(w, ['push', w.pushed])
    status, body = registry_get(w, f'/v2/ci{w.id}/app/tags/list')
    expect('the registry tags', (status, json.loads(body).get('tags') if status == 200 else body), (200, ['1']))
    must(w, ['rmi', w.pushed])
    expect(f'{w.pushed} after rmi', w.api.image(w.pushed), None)
    must(w, ['pull', w.pushed])
    if w.api.image(w.pushed) is None:
        raise Fail(f'{w.pushed} is not in the engine after the pull')
    ran(w, w.pushed, 'built-build')


@step
def buildx_push(w: World) -> None:
    """buildx reads the credentials login stored through the same helper."""
    ctx = write(w.work / 'push', {'Dockerfile': DOCKERFILE})
    w.own('images', w.buildx_pushed)
    before = len(helper_calls(w))
    must(w, ['buildx', 'build', '--push', '--progress', 'plain', '--build-arg', 'MARK=pushed', '-t', w.buildx_pushed, '.'], cwd=ctx)
    status, body = registry_get(w, f'/v2/ci{w.id}/bx/tags/list')
    expect('the tags buildx pushed', (status, json.loads(body).get('tags') if status == 200 else body), (200, ['1']))
    if 'get' not in helper_calls(w)[before:]:
        raise Fail(f'buildx did not ask the helper: {helper_calls(w)[before:]}')
    must(w, ['pull', w.buildx_pushed])
    ran(w, w.buildx_pushed, 'built-pushed')


@step
def logout(w: World) -> None:
    must(w, ['logout', w.registry])
    expect('the helper store after logout', w.helper_store.read_text(), '')
    calls = helper_calls(w)
    for action in ('store', 'get', 'erase'):
        if action not in calls:
            raise Fail(f'the helper was never asked to {action}: {calls}')


@step
def save_load(w: World) -> None:
    archive = w.work / 'image.tar'
    must(w, ['save', '-o', str(archive), w.buildx_tag])
    with tarfile.open(archive) as tar:
        names = tar.getnames()
    if 'manifest.json' not in names:
        raise Fail(f'save wrote no manifest.json: {names[:20]}')
    must(w, ['rmi', w.buildx_tag])
    expect(f'{w.buildx_tag} after rmi', w.api.image(w.buildx_tag), None)
    r = must(w, ['load', '-i', str(archive)])
    expect('load', r.out.strip().splitlines()[-1], f'Loaded image: {w.buildx_tag}')
    ran(w, w.buildx_tag, 'built-buildx')
    piped = must(w, ['save', w.buildx_tag]).out
    if not piped:
        raise Fail('save to stdout wrote nothing')


@step
def network(w: World) -> None:
    net, web = w.names['net'], w.names['web']
    w.own('networks', net)
    r = must(w, ['network', 'create', '--label', f'ci.run={w.id}', net])
    found = w.api.network(net)
    if found is None:
        raise Fail(f'network {net} does not exist')
    expect('network create printed the ID', r.out.strip(), found['Id'])
    expect(f'{net} driver', found['Driver'], 'bridge')
    must(w, ['network', 'connect', net, web])
    if net not in w.api.container(web)['NetworkSettings']['Networks']:
        raise Fail(f'{web} is not on {net} after connect')
    r = must(w, ['network', 'inspect', '--format', '{{range .Containers}}{{.Name}}{{end}}', net])
    expect('network inspect', r.out.strip(), web)
    r = must(w, ['network', 'ls', '--filter', f'label=ci.run={w.id}', '--format', '{{.Name}} {{.Driver}}'])
    expect('network ls', r.out, f'{net} bridge\n')
    must(w, ['network', 'disconnect', net, web])
    if net in w.api.container(web)['NetworkSettings']['Networks']:
        raise Fail(f'{web} is still on {net} after disconnect')
    must(w, ['network', 'rm', net])
    expect(f'network {net} after rm', w.api.network(net), None)


@step
def volume(w: World) -> None:
    vol = w.names['vol']
    w.own('volumes', vol)
    r = must(w, ['volume', 'create', '--label', f'ci.run={w.id}', vol])
    expect('volume create', r.out, f'{vol}\n')
    if w.api.volume(vol) is None:
        raise Fail(f'volume {vol} does not exist')
    must(w, ['run', '--rm', '-v', f'{vol}:/data', IMAGE, 'sh', '-c', 'echo persisted > /data/f'])
    r = must(w, ['run', '--rm', '-v', f'{vol}:/data:ro', IMAGE, 'cat', '/data/f'])
    expect('the volume read back', r.out, 'persisted\n')
    r = must(w, ['volume', 'ls', '-q', '--filter', f'label=ci.run={w.id}'])
    expect('volume ls', r.out, f'{vol}\n')
    r = must(w, ['volume', 'inspect', '--format', '{{.Name}} {{.Driver}}', vol])
    expect('volume inspect', r.out, f'{vol} local\n')
    must(w, ['volume', 'rm', vol])
    expect(f'volume {vol} after rm', w.api.volume(vol), None)


@step
def interrupt_build(w: World) -> None:
    ctx = write(w.work / 'slow', {'Dockerfile': SLOW_DOCKERFILE})
    tag = f'ci{w.id}/slow:1'
    w.own('images', tag)
    b = Background(w, ['build', '--progress', 'plain', '--build-arg', f'MARK={time.time_ns()}', '-t', tag, '.'], cwd=ctx)
    b.wait_for(b'slow-', 300)
    client = b.client_pid()
    plugins = descendants(client)
    os.kill(client, signal.SIGINT)
    code = b.finish(60)
    expect('build exit after SIGINT', code, 130)
    deadline = time.monotonic() + 15
    while set(plugins) & {p for p, _ in table()} and time.monotonic() < deadline:
        time.sleep(0.2)
    left = set(plugins) & {p for p, _ in table()}
    if left:
        raise Fail(f'processes of the interrupted build still run: {sorted(left)}')
    expect(f'{tag} after the interrupted build', w.api.image(tag), None)


@step
def interrupt_logs(w: World) -> None:
    web = w.names['web']
    b = Background(w, ['logs', '-f', web])
    b.wait_for(b'started\n', 30)
    os.kill(b.client_pid(), signal.SIGINT)
    expect('logs -f exit after SIGINT', b.finish(15), 130)
    expect(f'{web} running after the interrupted logs -f', w.api.container(web)['State']['Running'], True)


@step
def remove(w: World) -> None:
    web, reg = w.names['web'], w.names['reg']
    r = must(w, ['rm', '-f', web, reg])
    expect('rm -f', sorted(r.out.split()), sorted([web, reg]))
    for name in (web, reg):
        expect(f'{name} after rm', w.api.container(name), None)
    tags = [w.build_tag, w.buildx_tag, w.compose_tag] + [t for t in (w.pushed, w.buildx_pushed) if w.api.image(t)]
    must(w, ['rmi', *tags])
    for tag in tags:
        expect(f'{tag} after rmi', w.api.image(tag), None)


# --- the audit ---------------------------------------------------------------------

SANDBOX = re.compile(r'^Sandbox: (?P<name>.+)\((?P<pid>\d+)\) (?P<verdict>allow|deny\(\d+\)) (?P<op>\S+)(?: (?P<path>.*))?$')
STRACE_EXEC = re.compile(r'^(?:execve|execveat)\((?:[^,]+, )?"(?P<path>(?:[^"\\]|\\.)*)".* = (?:0|-1 (?P<errno>[A-Z0-9]+).*)$')
STRACE_FORK = re.compile(r'^(?:clone3?|fork|vfork)\(.*\) = (?P<child>\d+)$')
# p_comm, which the kernel cuts to 16 bytes.
CANDIDATE_NAMES = ('ctrs', 'ctrs-client', 'docker-compose', 'docker-buildx', 'docker-credentia', 'docker', 'bash', 'sandbox-exec')


def audit(w: World) -> list[str]:
    """Prints each recorded exec and returns the violations among them."""
    declared = allowed_execs(w)
    execs, problems = sandbox_record(w) if MACOS else strace_record(w)
    ran: dict[tuple[str, str], int] = {}
    refused: dict[tuple[str, str, str], int] = {}
    for e in execs:
        if e.ran:
            if e.path not in declared:
                problems.append(f'{e.spawner}({e.pid}) ran {e.path}, which is none of the installed programs ({e.launch})')
            ran[(e.path, e.spawner)] = ran.get((e.path, e.spawner), 0) + 1
            continue
        refused[(e.path, e.spawner, e.why)] = refused.get((e.path, e.spawner, e.why), 0) + 1
        if os.path.basename(e.path) == 'docker':
            problems.append(f'{e.spawner}({e.pid}) tried to run {e.path} ({e.launch})')
        elif e.why != 'ENOENT' and e.spawner in ('ctrs', 'ctrs-client', 'sandbox-exec', 'harness'):
            problems.append(f'the client {e.spawner}({e.pid}) tried to run {e.path}: {e.why} ({e.launch})')
    for name, digest in plugins_build.PINS[w.key].items():
        if sha256(w.plugins / name) != digest:
            problems.append(f'{name} changed: {sha256(w.plugins / name)}')
    if sha256(w.bin / 'ctrs') != sha256(w.ctrs_bin):
        problems.append('the installed ctrs changed')
    if w.sentinel_log.read_text():
        problems.append(f'a docker sentinel was called: {w.sentinel_log.read_text()}')
    helper_runs = len(w.helper_log.read_text().splitlines())
    recorded = sum(n for (path, _), n in ran.items() if declared.get(path) == 'declared credential helper')
    if not MACOS and recorded != helper_runs:
        problems.append(f'the trace holds {recorded} runs of the helper, which logged {helper_runs}')
    print(f'audit: {len(w.launches)} launches by the harness; {sum(ran.values())} execs recorded, {recorded} of them the helper, which logged {helper_runs} runs of its own')
    for (path, spawner), n in sorted(ran.items()):
        print(f'  {n:4}  {declared.get(path, "UNDECLARED")}: {path} (run by {spawner})')
    for (path, spawner, why), n in sorted(refused.items()):
        print(f'  {n:4}  not run ({why}): {path} (tried by {spawner})')
    return problems


def sandbox_record(w: World) -> tuple[list[Exec], list[str]]:
    """The kernel's reports. It enforces the profile on every exec, but its
    reports of allowed execs can be dropped, so the record proves only what it
    holds; the profile itself is what keeps anything else from running."""
    time.sleep(2)
    if w.log_stream is None:
        raise Fail('log stream is not running')
    w.log_stream.terminate()
    w.log_stream.wait()
    w.log_stream = None
    events = []
    for line in w.log_file.read_text().splitlines():
        if line.startswith('{'):
            m = SANDBOX.match(json.loads(line).get('eventMessage', ''))
            if m:
                events.append(m)
    launch_of = {l.pid: l.label for l in w.launches}
    declared = allowed_execs(w)
    ours = set(launch_of) | {int(m['pid']) for m in events if m['op'] == 'process-exec*' and m['path'] in declared}
    execs, problems = [], []
    for m in events:
        pid, path = int(m['pid']), m['path'] or ''
        if not (pid in ours or m['name'] in CANDIDATE_NAMES or path.startswith(str(w.root)) or os.path.basename(path) == 'docker'):
            continue
        allowed = m['verdict'] == 'allow'
        if m['op'] == 'process-exec*':
            execs.append(Exec(launch_of.get(pid, ''), pid, m['name'], path, allowed, '' if allowed else 'refused'))
        elif not allowed:
            problems.append(f'refused: {m["name"]}({pid}) {m["op"]} {path}')
    reported = {e.pid for e in execs if e.ran and e.spawner == 'sandbox-exec'}
    print(f'kernel reports: {sum(1 for l in w.launches if l.pid in reported)} of the {len(w.launches)} launches reported')
    return execs, problems


def strace_record(w: World) -> tuple[list[Exec], list[str]]:
    execs, problems = [], []
    for launch in w.launches:
        if launch.trace is None:
            raise Fail(f'{launch.label} ran without strace')
        files = {int(f.suffix[1:]): f.read_text().splitlines() for f in launch.trace.parent.glob(launch.trace.name + '.*')}
        if not files:
            problems.append(f'no trace of {launch.label}')
            continue
        parent: dict[int, int] = {}
        calls: dict[int, list[tuple[str, str]]] = {}
        for pid, lines in files.items():
            for line in lines:
                if m := STRACE_FORK.match(line):
                    parent[int(m['child'])] = pid
                elif m := STRACE_EXEC.match(line):
                    calls.setdefault(pid, []).append((m['path'].encode().decode('unicode_escape'), m['errno'] or ''))

        def program(pid: int) -> str:
            done = [path for path, errno in calls.get(pid, []) if not errno]
            if done:
                return os.path.realpath(done[-1])
            return program(parent[pid]) if pid in parent else 'harness'

        for pid, attempts in calls.items():
            spawner = program(parent[pid]) if pid in parent else 'harness'
            for path, errno in attempts:
                real = os.path.realpath(path) if not errno else path
                execs.append(Exec(launch.label, pid, os.path.basename(spawner), real, not errno, errno))
                if not errno:
                    spawner = real
        if not any(e.launch == launch.label and e.ran and e.spawner == 'harness' for e in execs):
            problems.append(f'the trace of {launch.label} records no start')
    return execs, problems


# --- measurement ----------------------------------------------------------------------

MEASURED = [['--version'], ['version'], ['ps', '-a'], ['images'], ['inspect', 'web']]


def measure() -> int:
    short = scratch.Short('ci-measure-')
    sock = short.path / 'engine.sock'
    engine = subprocess.Popen([sys.executable, str(HERE / 'fake_engine.py'), str(sock)])
    try:
        deadline = time.monotonic() + 10
        while not sock.exists():
            if time.monotonic() > deadline:
                raise Fail('the fake engine did not start')
            time.sleep(0.05)
        work = short.target / 'cfg'
        work.mkdir()
        clients = {'ctrs client': [str(Path(os.environ['CTRS_BIN']).resolve()), 'client']}
        if os.environ.get('ORACLE_DOCKER'):
            clients['Docker CLI'] = [os.environ['ORACLE_DOCKER']]
        e = {'HOME': str(short.target), 'PATH': SYSTEM_PATH, 'DOCKER_CONFIG': str(work), 'DOCKER_HOST': f'unix://{sock}', 'TMPDIR': str(short.path), 'LANG': 'C'}
        rounds = 30
        samples: dict[tuple[str, str], list[tuple[float, float, int]]] = {}
        load = os.getloadavg()
        for _ in range(rounds):
            for name, argv in clients.items():
                for args in MEASURED:
                    samples.setdefault((name, ' '.join(args)), []).append(timed([*argv, *args], e, short.target))
        print(f'{rounds} interleaved rounds against tests/client/fake_engine.py; load average {load[0]:.1f} before, {os.getloadavg()[0]:.1f} after; {platform.system()} {platform.machine()}')
        print(f'{"client":12} {"command":12} {"wall median":>12} {"wall p90":>10} {"cpu median":>11} {"peak RSS max":>13}')
        for (name, cmd), rows in samples.items():
            walls = sorted(r[0] for r in rows)
            print(f'{name:12} {cmd:12} {statistics.median(walls) * 1000:9.1f} ms {walls[int(len(walls) * 0.9) - 1] * 1000:7.1f} ms {statistics.median(r[1] for r in rows) * 1000:8.1f} ms {max(r[2] for r in rows) / 1048576:9.1f} MiB')
    finally:
        engine.terminate()
        engine.wait()
        short.close()
    return 0


def timed(argv: list[str], e: dict[str, str], scratch_dir: Path) -> tuple[float, float, int]:
    """Wall seconds, CPU seconds and peak RSS in bytes of one run.

    Linux charges a child spawned from this process with this process's peak
    RSS (exec records the vfork'd parent's high-water mark), so there the peak
    comes from a second run under time(1), whose own child starts small."""
    start = time.perf_counter()
    p = subprocess.Popen(argv, env=e, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    _, status, usage = os.wait4(p.pid, 0)
    wall = time.perf_counter() - start
    err = p.stderr.read()
    p.stderr.close()
    p.returncode = os.waitstatus_to_exitcode(status)
    if p.returncode != 0:
        raise Fail(f'{" ".join(argv)}: exit {p.returncode}: {err.decode(errors="replace")}')
    if MACOS:
        return wall, usage.ru_utime + usage.ru_stime, usage.ru_maxrss
    out = scratch_dir / 'rss'
    subprocess.run(['time', '-f', '%M', '-o', str(out), *argv], env=e, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
    return wall, usage.ru_utime + usage.ru_stime, int(out.read_text().split()[-1]) * 1024


# --- main ------------------------------------------------------------------------------

def main() -> int:
    args = sys.argv[1:]
    if args == ['--list']:
        print('\n'.join(STEPS))
        return 0
    if args == ['measure']:
        if not os.environ.get('CTRS_BIN'):
            print(__doc__.strip(), file=sys.stderr)
            return 2
        try:
            return measure()
        except Fail as e:
            print(f'measure: {e}', file=sys.stderr)
            return 1
    unknown = [a for a in args if a not in STEPS]
    engine_url = os.environ.get('ENGINE', '')
    if unknown or not os.environ.get('CTRS_BIN') or not engine_url.startswith('unix://'):
        print(f'unknown step: {" ".join(unknown)} (see --list)' if unknown else __doc__.strip(), file=sys.stderr)
        return 2
    key = (platform.system(), platform.machine())
    if key not in plugins_build.PINS:
        print(f'no pinned plugins for {key[0]} {key[1]}', file=sys.stderr)
        return 2
    if MACOS:
        if not Path('/usr/bin/sandbox-exec').exists():
            print('sandbox-exec is missing', file=sys.stderr)
            return 2
    else:
        if shutil.which('strace') is None:
            print('strace is needed to record the candidate\'s execs', file=sys.stderr)
            return 2
        found = docker_on_linux()
        if found:
            print(f'Docker is installed here, so this is no clean installation: {found}', file=sys.stderr)
            return 2
    selected = args or list(STEPS)
    w = World(Path(os.environ['CTRS_BIN']).resolve(), Path(engine_url[len('unix://'):]))
    failed: list[str] = []
    problems: list[str] = []
    try:
        v = w.api.version()
        print(f'engine: {v.get("Platform", {}).get("Name")} {v.get("Version")} (API {v.get("ApiVersion")}, {v.get("Os")}/{v.get("Arch")}) at {engine_url}')
        print(f'platform: {key[0]} {key[1]}; scratch {w.root}')
        try:
            install(w)
            arm(w)
        except Fail as e:
            print(f'  FAIL install: {e}')
            return 1
        for name in selected:
            start = time.monotonic()
            try:
                STEPS[name](w)
                print(f'  ok   {name} ({time.monotonic() - start:.0f}s)', flush=True)
            except Fail as e:
                failed.append(name)
                print(f'  FAIL {name} ({time.monotonic() - start:.0f}s): {e}', flush=True)
        problems = audit(w)
        for p in problems:
            print(f'  AUDIT {p}')
    finally:
        w.close()
    print(f'{len(selected) - len(failed)} of {len(selected)} steps passed; audit {"failed" if problems else "holds"}')
    return 1 if failed or problems else 0


class Interrupted(BaseException):
    def __init__(self, signum: int):
        super().__init__(signum)
        self.signum = signum


def interrupted(signum: int, frame: object) -> None:
    raise Interrupted(signum)


if __name__ == '__main__':
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, interrupted)
    try:
        sys.exit(main())
    except Interrupted as e:
        print(f'clean_install.py: stopped by {signal.Signals(e.signum).name}; its candidates, objects and scratch are removed', file=sys.stderr)
        signal.signal(e.signum, signal.SIG_DFL)
        os.kill(os.getpid(), e.signum)
