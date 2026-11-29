#!/usr/bin/env python3
"""First builds through ctrs client with the real Compose and buildx, and no
docker executable.

Each case runs under ctrs client (the candidate) and under the pinned Docker
CLI (the oracle), with fresh, separate configurations whose only plugin
directory is PLUGINS, against the engine at ENGINE. The harness checks each
result itself through the Engine API: the image is there, and a container
made from it prints what the build wrote. Run it once against ctrs and once
against the reference engine for the four cells.

The candidate runs in a Docker-free environment: ctrs is a copy beside its
`ctrs-client` link and a `docker` that fails and records its call, another
such `docker` is first on PATH, PATH has nothing else but /usr/bin, /bin,
/usr/sbin and /sbin, and nothing selects an endpoint, so the client uses
CTRS_SOCKET. Its TMPDIR is the scratch directory, longer than the Docker
CLI's cancellation socket allows on macOS (CTRS-41).

The installed-entrypoint case needs neither an engine nor the oracle: it
runs the `ctrs-client` beside CTRS_BIN itself, as `cargo xtask host` or
an installation leaves it, with only the pinned plugins installed.

Environment:
  CTRS_BIN       the ctrs binary under test
  ORACLE_DOCKER  the Docker CLI 29.10.0 executable (not needed for
                 installed-entrypoint alone)
  PLUGINS        a directory holding the pinned docker-buildx and docker-compose
  ENGINE         unix:///path or tcp://127.0.0.1:PORT; a TCP engine is
                 reached through a Unix relay this harness runs (not needed
                 for installed-entrypoint alone)
  TMPDIR         scratch root (default .work/tmp)

Usage: tests/client/plugins_build.py [CASE...]
       tests/client/plugins_build.py --list
Exits 0 when every selected case passes, 1 otherwise, 2 on usage errors.
"""
import hashlib
import http.client
import json
import os
import platform
import pty
import select
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
import urllib.parse
from pathlib import Path

import scratch

ORACLE_VERSION = '29.10.0'
BASE = os.environ.get('QUALIFY_ALPINE', 'public.ecr.aws/docker/library/alpine:3.22')
# Compose v5.5.0 and buildx v0.39.0 release binaries: compose's from its
# checksums.txt, buildx's from the release asset digest (its checksums.txt
# lists no darwin binaries).
PINS = {
    ('Darwin', 'arm64'): {
        'docker-buildx': '0190e4b9c85510974290f9a597e86c4d8200be782aeaa3df7d756ab4423d6b2d',
        'docker-compose': '6777710e5a5db5709e5f4b5985844e74b73cc1a6123e3a6690b6ababf2deaf51',
    },
    ('Linux', 'aarch64'): {
        'docker-buildx': '722cdcdfdd6f3fb943fa1ba75102d057feb18ba72aab93b1b0a8cf2b2b48a25f',
        'docker-compose': 'ff42489f5a9b879d5d117c5ffea6defc27390b3286da8ad52cbc9c6ab5df590e',
    },
}
RELEASES = {
    ('Darwin', 'arm64'): {
        'docker-buildx': 'https://github.com/docker/buildx/releases/download/v0.39.0/buildx-v0.39.0.darwin-arm64',
        'docker-compose': 'https://github.com/docker/compose/releases/download/v5.5.0/docker-compose-darwin-aarch64',
    },
    ('Linux', 'aarch64'): {
        'docker-buildx': 'https://github.com/docker/buildx/releases/download/v0.39.0/buildx-v0.39.0.linux-arm64',
        'docker-compose': 'https://github.com/docker/compose/releases/download/v5.5.0/docker-compose-linux-aarch64',
    },
}

SENTINEL = '''#!/bin/sh
printf '%s %s\\n' "$0" "$*" >> "{log}"
echo "docker sentinel: no docker executable may run here" >&2
exit 127
'''

# Logs each launch of a plugin, then becomes the pinned binary with the same
# arguments; the audit case puts these in the plugin directory instead.
AUDIT_WRAPPER = '''#!/bin/sh
printf '%s\\n' "$$ $PPID ${{DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND:-}} ${{DOCKER_CLI_PLUGIN_SOCKET:+socket}} ${{DOCKER_HOST:-}} $*" >> "{log}"
exec "{real}" "$@"
'''

DOCKERFILE = f'''FROM {BASE}
ARG MARK
RUN echo "built-$MARK" > /built
CMD ["cat", "/built"]
'''

HEALTHY = f'''FROM {BASE}
ARG MARK
RUN echo "built-$MARK" > /built
HEALTHCHECK --interval=1s --timeout=2s --retries=60 CMD test -f /tmp/ready
CMD ["sh", "-c", "touch /tmp/ready; exec sleep 3600"]
'''

SLOW = f'''FROM {BASE}
ARG MARK
RUN echo "slow-$MARK" && sleep 600
'''


class Fail(Exception):
    pass


class Skip(Exception):
    pass


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path: str, timeout: float):
        super().__init__('localhost', timeout=timeout)
        self.unix_path = path

    def connect(self) -> None:
        s = socket.socket(socket.AF_UNIX)
        s.settimeout(self.timeout)
        s.connect(self.unix_path)
        self.sock = s


def docker_on_linux() -> list[str]:
    """Every Docker program or socket on this host."""
    found = []
    for top in ('/bin', '/sbin', '/usr', '/opt', '/root', '/home', '/etc', '/var', '/lib', '/srv', '/mnt', '/tmp', '/run'):
        for dirpath, _, files in os.walk(top):
            found += [os.path.join(dirpath, f) for f in files if f in ('docker', 'dockerd', 'containerd', 'docker-init', 'docker-proxy')]
    found += [p for p in ('/var/run/docker.sock', '/run/docker.sock') if os.path.lexists(p)]
    return found


class Engine:
    """The harness's own Engine API client: it checks results; it is not a candidate."""

    def __init__(self, path: Path):
        self.path = path

    def request(self, method: str, url: str, body: object = None, timeout: float = 300) -> tuple[int, bytes]:
        conn = UnixHTTP(str(self.path), timeout)
        try:
            data = None if body is None else json.dumps(body).encode()
            conn.request(method, '/v1.47' + url, body=data, headers={'Content-Type': 'application/json'} if data else {})
            r = conn.getresponse()
            return r.status, r.read()
        finally:
            conn.close()

    def version(self) -> dict:
        return json.loads(self.request('GET', '/version')[1])

    def image(self, ref: str) -> dict | None:
        status, body = self.request('GET', f'/images/{ref}/json')
        return json.loads(body) if status == 200 else None

    def run(self, image: str, cmd: list[str] | None = None) -> tuple[int, str]:
        spec: dict = {'Image': image}
        if cmd:
            spec['Cmd'] = cmd
        status, body = self.request('POST', '/containers/create', spec)
        if status != 201:
            raise Fail(f'create from {image}: {status} {body[:300]!r}')
        cid = json.loads(body)['Id']
        try:
            status, body = self.request('POST', f'/containers/{cid}/start')
            if status not in (204, 304):
                raise Fail(f'start {image}: {status} {body[:300]!r}')
            code = json.loads(self.request('POST', f'/containers/{cid}/wait')[1])['StatusCode']
            raw = self.request('GET', f'/containers/{cid}/logs?stdout=1&stderr=1')[1]
            out = b''
            while len(raw) >= 8:
                size = int.from_bytes(raw[4:8], 'big')
                out += raw[8:8 + size]
                raw = raw[8 + size:]
            return code, out.decode(errors='replace')
        finally:
            self.request('DELETE', f'/containers/{cid}?force=1&v=1')

    def containers(self, label: str) -> list[dict]:
        filters = urllib.parse.quote(json.dumps({'label': [label]}))
        return json.loads(self.request('GET', f'/containers/json?all=1&filters={filters}')[1])

    def inspect(self, cid: str) -> dict:
        return json.loads(self.request('GET', f'/containers/{cid}/json')[1])

    def remove_image(self, ref: str) -> None:
        self.request('DELETE', f'/images/{ref}?force=1')


class Relay:
    """A Unix socket that carries each connection to a TCP engine, both
    directions and each half-close, for clients that speak only Unix sockets."""

    def __init__(self, path: Path, host: str, port: int):
        self.path, self.target = path, (host, port)
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(str(path))
        self.server.listen(64)
        self.server.settimeout(0.2)
        self.stop = threading.Event()
        self.pumps: list[threading.Thread] = []
        self.thread = threading.Thread(target=self.serve)
        self.thread.start()

    def serve(self) -> None:
        while not self.stop.is_set():
            try:
                a, _ = self.server.accept()
            except socket.timeout:
                continue
            try:
                b = socket.create_connection(self.target)
            except OSError:
                a.close()
                continue
            for src, dst in ((a, b), (b, a)):
                t = threading.Thread(target=self.pump, args=(src, dst))
                t.start()
                self.pumps.append(t)
            self.pumps = [t for t in self.pumps if t.is_alive()]

    def pump(self, src: socket.socket, dst: socket.socket) -> None:
        try:
            while not self.stop.is_set():
                r, _, _ = select.select([src], [], [], 0.2)
                if not r:
                    continue
                data = src.recv(65536)
                if not data:
                    dst.shutdown(socket.SHUT_WR)
                    return
                dst.sendall(data)
        except OSError:
            for s in (src, dst):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

    def close(self) -> None:
        self.stop.set()
        self.thread.join()
        for t in self.pumps:
            t.join()
        self.server.close()
        self.path.unlink(missing_ok=True)


class World:
    def __init__(self):
        self.run_id = f'{os.getpid()}'
        self.root = scratch.make('plugins-build-')
        self.scratch = scratch.Short('c2b')
        self.short = self.scratch.path
        self.oracle = Path(os.environ.get('ORACLE_DOCKER', 'docker-oracle-not-given'))
        self.plugins = Path(os.environ['PLUGINS']).resolve()
        self.relay = None
        engine = os.environ.get('ENGINE', '')
        if engine.startswith('unix://'):
            self.socket = Path(engine[len('unix://'):])
        elif engine.startswith('tcp://'):
            host, port = engine[len('tcp://'):].rsplit(':', 1)
            self.socket = self.short / 'engine.sock'
            self.relay = Relay(self.socket, host, int(port))
        elif engine:
            raise SystemExit('ENGINE must be unix:///path or tcp://host:port')
        else:
            self.socket = self.root / 'no-engine.sock'
        self.engine = Engine(self.socket) if engine else None
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        shutil.copy2(os.environ['CTRS_BIN'], self.bin / 'ctrs')
        (self.bin / 'ctrs-client').symlink_to('ctrs')
        self.client = self.bin / 'ctrs-client'
        self.sentinel_log = self.root / 'sentinel.log'
        self.sentinel_log.write_text('')
        self.sentinels = self.root / 'sentinel'
        self.sentinels.mkdir()
        for d in (self.bin, self.sentinels):
            (d / 'docker').write_text(SENTINEL.format(log=self.sentinel_log))
            (d / 'docker').chmod(0o755)
        self.images: list[str] = []
        self.long_tmp = self.root / 'tmp'
        self.long_tmp.mkdir()

    def close(self) -> None:
        for ref in self.images if self.engine else []:
            self.engine.remove_image(ref)
        if self.relay:
            self.relay.close()
        self.scratch.close()
        shutil.rmtree(self.root, ignore_errors=True)


class Client:
    """One client's fresh configuration and environment for one case."""

    def __init__(self, world: World, case: str, which: str, plugins: Path | None = None):
        self.world, self.which = world, which
        self.dir = world.root / case / which
        self.cfg, self.home = self.dir / 'cfg', self.dir / 'home'
        for d in (self.cfg, self.home, self.dir / 'state'):
            d.mkdir(parents=True)
        (self.cfg / 'config.json').write_text(json.dumps({'cliPluginsExtraDirs': [str(plugins or world.plugins)]}))
        self.tag = f'c2fb-{which}-{case}:{world.run_id}'.lower()
        world.images.append(self.tag)

    def env(self, **extra: str) -> dict[str, str]:
        w = self.world
        if self.which == 'ctrs':
            env = {'HOME': str(self.home), 'PATH': f'{w.sentinels}:/usr/bin:/bin:/usr/sbin:/sbin', 'DOCKER_CONFIG': str(self.cfg),
                   'CTRS_SOCKET': str(w.socket), 'CTRS_STATE_DIR': str(self.dir / 'state'), 'TMPDIR': str(w.long_tmp), 'LANG': 'C'}
        else:
            env = {'HOME': str(self.home), 'PATH': '/usr/bin:/bin:/usr/sbin:/sbin', 'DOCKER_CONFIG': str(self.cfg),
                   'DOCKER_HOST': f'unix://{w.socket}', 'TMPDIR': str(w.short), 'LANG': 'C'}
        env.update(extra)
        return env

    def argv(self, args: list[str]) -> list[str]:
        return [str(self.world.oracle if self.which == 'docker' else self.world.client), *args]

    def run(self, args: list[str], cwd: Path, timeout: float = 600, stdin: bytes | None = None, env: dict[str, str] | None = None) -> tuple[int, str]:
        p = subprocess.run(self.argv(args), cwd=cwd, env=env or self.env(), input=stdin, capture_output=True, timeout=timeout)
        return p.returncode, (p.stdout + p.stderr).decode(errors='replace')

    def must(self, args: list[str], cwd: Path, **kw) -> str:
        code, out = self.run(args, cwd, **kw)
        if code != 0:
            raise Fail(f'{self.which} {" ".join(args)}: exit {code}\n{out[-2500:]}')
        return out


def write(dir: Path, files: dict[str, str]) -> Path:
    for rel, text in files.items():
        (dir / rel).parent.mkdir(parents=True, exist_ok=True)
        (dir / rel).write_text(text)
    return dir


def built_with(c: Client, out: str, builder: str, driver: str) -> None:
    want = f'building with "{builder}" instance using {driver} driver'
    if want not in out:
        raise Fail(f'{c.which}: want {want!r} in: {out[-1200:]}')


def check_image(world: World, ref: str, mark: str) -> None:
    if world.engine.image(ref) is None:
        raise Fail(f'{ref} is not in the engine')
    code, out = world.engine.run(ref)
    if (code, out.strip()) != (0, f'built-{mark}'):
        raise Fail(f'{ref} ran exit {code}: {out!r}, want built-{mark}')


def clients(world: World, case: str, plugins: Path | None = None) -> list[Client]:
    return [Client(world, case, which, plugins) for which in ('docker', 'ctrs')]


# --- first builds ------------------------------------------------------------

def case_build(world: World) -> None:
    for c in clients(world, 'build'):
        ctx = write(c.dir / 'ctx', {'Dockerfile': DOCKERFILE})
        out = c.must(['build', '--progress', 'plain', '--build-arg', f'MARK={c.which}', '-t', c.tag, '.'], ctx)
        built_with(c, out, 'default', 'docker')
        check_image(world, c.tag, c.which)
        made = list((c.cfg / 'buildx' / 'instances').glob('*')) if (c.cfg / 'buildx' / 'instances').exists() else []
        if made:
            raise Fail(f'{c.which}: a plain build made builders {made}')


def case_buildx_build(world: World) -> None:
    for c in clients(world, 'buildx-build'):
        ctx = write(c.dir / 'ctx', {'Dockerfile': DOCKERFILE})
        out = c.must(['buildx', 'build', '--progress', 'plain', '--build-arg', f'MARK={c.which}', '-t', c.tag, '.'], ctx)
        built_with(c, out, 'default', 'docker')
        check_image(world, c.tag, c.which)


def case_stdin_dockerfile(world: World) -> None:
    for c in clients(world, 'stdin-dockerfile'):
        ctx = write(c.dir / 'ctx', {'marker': 'x'})
        c.must(['buildx', 'build', '--build-arg', f'MARK={c.which}', '-t', c.tag, '-f', '-', '.'], ctx, stdin=DOCKERFILE.encode())
        check_image(world, c.tag, c.which)


def compose_project(c: Client, dockerfile: str, healthy: bool = False) -> tuple[Path, str]:
    project = f'c2fb{c.which}{c.world.run_id}{"up" if healthy else ""}'
    service = {'build': {'context': '.', 'args': {'MARK': c.which}}, 'image': c.tag}
    return write(c.dir / 'project', {'Dockerfile': dockerfile, 'compose.yaml': json.dumps({'services': {'app': service}})}), project


def case_compose_build(world: World) -> None:
    for c in clients(world, 'compose-build'):
        project, name = compose_project(c, DOCKERFILE)
        out = c.must(['compose', '-p', name, 'build'], project)
        if 'requires buildx' in out:
            raise Fail(f'{c.which}: Compose did not find buildx: {out[-800:]}')
        check_image(world, c.tag, c.which)


def case_compose_up(world: World) -> None:
    for c in clients(world, 'compose-up'):
        project, name = compose_project(c, HEALTHY, healthy=True)
        try:
            c.must(['compose', '-p', name, 'up', '--build', '--wait', '--wait-timeout', '180'], project)
            found = world.engine.containers(f'com.docker.compose.project={name}')
            states = [(world.engine.inspect(x['Id'])['State'].get('Health', {}).get('Status'), x['State']) for x in found]
            if states != [('healthy', 'running')]:
                raise Fail(f'{c.which}: project containers {states}')
            code, out = world.engine.run(c.tag, ['cat', '/built'])
            if (code, out.strip()) != (0, f'built-{c.which}'):
                raise Fail(f'{c.which}: {c.tag} holds {out!r}')
        finally:
            c.run(['compose', '-p', name, 'down', '-v', '-t', '1'], project)
        if world.engine.containers(f'com.docker.compose.project={name}'):
            raise Fail(f'{c.which}: compose down left containers')


def case_managed_builder(world: World) -> None:
    """ctrs-only: `ctrs build-with ctrs` makes ctrs-build with no docker, and builds follow it."""
    if world.engine.version().get('Platform', {}).get('Name') != 'Ctrs':
        raise Skip('the managed builder is ctrs\'s')
    c = Client(world, 'managed-builder', 'ctrs')
    p = subprocess.run([str(world.bin / 'ctrs'), 'build-with', 'ctrs'], env=c.env(), cwd=c.dir, capture_output=True, timeout=300)
    out = (p.stdout + p.stderr).decode(errors='replace')
    instance = c.cfg / 'buildx' / 'instances' / 'ctrs-build'
    if p.returncode != 0 or not instance.is_file() or 'default-load' not in instance.read_text():
        raise Fail(f'ctrs build-with ctrs: exit {p.returncode}, instance {instance.is_file()}: {out[-1500:]}')
    ctx = write(c.dir / 'ctx', {'Dockerfile': DOCKERFILE})
    out = c.must(['build', '--progress', 'plain', '--build-arg', 'MARK=managed', '-t', c.tag, '.'], ctx)
    built_with(c, out, 'ctrs-build', 'docker-container')
    check_image(world, c.tag, 'managed')
    explicit = f'{c.tag}-explicit'
    world.images.append(explicit)
    out = c.must(['buildx', 'build', '--builder', 'ctrs-build', '--progress', 'plain', '--build-arg', 'MARK=explicit', '-t', explicit, '.'], ctx)
    built_with(c, out, 'ctrs-build', 'docker-container')
    check_image(world, explicit, 'explicit')
    p = subprocess.run([str(world.bin / 'ctrs'), 'build-with', 'docker'], env=c.env(), cwd=c.dir, capture_output=True, timeout=120)
    if p.returncode != 0 or 'builder' in json.loads((c.cfg / 'config.json').read_text()).get('aliases', {}):
        raise Fail(f'ctrs build-with docker did not give the builder back: {p.stdout!r} {p.stderr!r}')


def case_explicit_builder(world: World) -> None:
    for c in clients(world, 'explicit-builder'):
        name = f'c2fb{c.which}{world.run_id}'
        ctx = write(c.dir / 'ctx', {'Dockerfile': DOCKERFILE})
        try:
            c.must(['buildx', 'create', '--name', name, '--driver', 'docker-container'], ctx)
            out = c.must(['buildx', 'build', '--builder', name, '--load', '--progress', 'plain', '--build-arg', f'MARK={c.which}', '-t', c.tag, '.'], ctx)
            built_with(c, out, name, 'docker-container')
            check_image(world, c.tag, c.which)
        finally:
            c.run(['buildx', 'rm', '-f', name], ctx)


# --- reentry ----------------------------------------------------------------

def case_bake_reentry(world: World) -> None:
    """buildx prints the command to rerun with privileges; it runs in a fresh terminal."""
    for c in clients(world, 'bake-reentry'):
        write(c.dir / 'shared', {'Dockerfile': DOCKERFILE})
        project = write(c.dir / 'project', {'docker-bake.json': json.dumps({'target': {'app': {'context': '../shared', 'args': {'MARK': c.which}, 'tags': [c.tag], 'output': ['type=docker']}}})})
        code, out = c.run(['bake', 'app'], project)
        lines = out.splitlines()
        try:
            command = lines[lines.index('Your full command with requested privileges:') + 2].split()
        except (ValueError, IndexError):
            raise Fail(f'{c.which}: bake printed no command (exit {code}): {out[-1500:]}')
        if command[0] != str(world.oracle if c.which == 'docker' else world.client) or code == 0:
            raise Fail(f'{c.which}: bake asked to rerun {command[:2]} (exit {code})')
        fresh = {k: v for k, v in c.env().items() if k in ('HOME', 'PATH', 'DOCKER_CONFIG', 'CTRS_SOCKET', 'DOCKER_HOST', 'TMPDIR', 'LANG')}
        p = subprocess.run(command, cwd=project, env=fresh, capture_output=True, timeout=600)
        if p.returncode != 0:
            raise Fail(f'{c.which}: rerun {" ".join(command)}: exit {p.returncode}: {(p.stdout + p.stderr).decode(errors="replace")[-1500:]}')
        check_image(world, c.tag, c.which)


def processes() -> list[tuple[int, int, str]]:
    out = subprocess.run(['ps', '-A', '-o', 'pid=,ppid=,args='], capture_output=True, text=True).stdout
    rows = []
    for line in out.splitlines():
        parts = line.split(None, 2)
        if len(parts) >= 2:
            rows.append((int(parts[0]), int(parts[1]), parts[2] if len(parts) == 3 else ''))
    return rows


def case_dial_stdio(world: World) -> None:
    """A plugin told to reach the engine through the client runs `<entrypoint> <global flags> system dial-stdio`."""
    for c in clients(world, 'dial-stdio'):
        cli = str(world.oracle if c.which == 'docker' else world.client)
        flags = ['--config', str(c.cfg), '-H', f'unix://{world.socket}']
        env = c.env(DOCKER_CLI_PLUGIN_USE_DIAL_STDIO='1')
        out = c.must([*flags, 'compose', 'ls', '-a'], c.dir, env=env)
        p = subprocess.Popen(c.argv([*flags, 'compose', '-p', f'c2fbds{world.run_id}', 'events']), cwd=c.dir, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
        try:
            want = ' '.join([cli, *flags, 'system', 'dial-stdio'])
            deadline, seen = time.monotonic() + 30, None
            while time.monotonic() < deadline and seen is None:
                rows = processes()
                plugins = {pid for pid, ppid, _ in rows if ppid == p.pid}
                seen = next((args for pid, ppid, args in rows if ppid in plugins and args == want), None)
                time.sleep(0.2)
            if seen is None:
                raise Fail(f'{c.which}: no `{want}` under the compose plugin; compose ls said: {out[-500:]}')
        finally:
            p.send_signal(signal.SIGINT)
            try:
                p.wait(20)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()


# --- interruption ------------------------------------------------------------

class Build:
    """A slow build in the background, its output read as it comes."""

    def __init__(self, c: Client, args: list[str], cwd: Path, env: dict[str, str] | None = None):
        self.c = c
        self.p = subprocess.Popen(c.argv(args), cwd=cwd, env=env or c.env(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.out = b''
        self.plugins: list[int] = []
        self.reader = threading.Thread(target=self.read)
        self.reader.start()

    def read(self) -> None:
        while chunk := self.p.stdout.read1(65536):
            self.out += chunk

    def wait_for(self, text: bytes, seconds: float = 300) -> None:
        deadline = time.monotonic() + seconds
        while text not in self.out:
            if time.monotonic() > deadline or self.p.poll() is not None:
                self.finish(0)
                raise Fail(f'{self.c.which}: never saw {text!r}: {self.out[-1500:].decode(errors="replace")}')
            time.sleep(0.1)
        self.plugins = [pid for pid, ppid, _ in processes() if ppid == self.p.pid]

    def finish(self, seconds: float) -> int | None:
        """The client's exit, or None after `seconds`; then neither it nor
        its plugins run any more, so nothing holds the output pipe."""
        try:
            code = self.p.wait(seconds)
        except subprocess.TimeoutExpired:
            code = None
            self.p.kill()
            self.p.wait()
        if code is None or not gone(self.plugins, 10):
            for pid in self.plugins:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
        self.reader.join()
        return code


def slow_build(c: Client, mark: str, env: dict[str, str] | None = None) -> Build:
    ctx = write(c.dir / f'slow-{mark}', {'Dockerfile': SLOW})
    b = Build(c, ['buildx', 'build', '--progress', 'plain', '--build-arg', f'MARK={mark}{time.time_ns()}', '.'], ctx, env)
    b.wait_for(b'slow-')
    return b


def gone(pids: list[int], seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if not any(p for p, _, _ in processes() if p in pids):
            return True
        time.sleep(0.2)
    return False


def case_cancel_sigint(world: World) -> None:
    """SIGINT to the client alone, not its group, as a supervisor sends it; stdout is a pipe."""
    for c in clients(world, 'cancel-sigint'):
        b = slow_build(c, 'int')
        b.p.send_signal(signal.SIGINT)
        code = b.finish(60)
        if code != 130:
            raise Fail(f'{c.which}: exit {code} after SIGINT: {b.out[-800:].decode(errors="replace")}')


def case_cancel_parent_killed(world: World) -> None:
    """The client killed outright: buildx sees its socket close and cancels."""
    for c in clients(world, 'cancel-parent'):
        b = slow_build(c, 'kill')
        b.p.kill()
        b.p.wait()
        stopped = gone(b.plugins, 60)
        b.finish(0)
        if not b.plugins or not stopped:
            raise Fail(f'{c.which}: buildx {b.plugins} still ran 60 s after its client was killed')


def case_cancel_terminal(world: World) -> None:
    """^C in a terminal reaches buildx from the kernel; the client returns its exit."""
    for c in clients(world, 'cancel-terminal'):
        ctx = write(c.dir / 'slow', {'Dockerfile': SLOW})
        argv = c.argv(['buildx', 'build', '--progress', 'plain', '--build-arg', f'MARK=tty{time.time_ns()}', '.'])
        pid, fd = pty.fork()
        if pid == 0:
            os.chdir(ctx)
            os.execve(argv[0], argv, c.env())
        out, status = b'', None
        try:
            deadline = time.monotonic() + 300
            sent = False
            while time.monotonic() < deadline:
                r, _, _ = select.select([fd], [], [], 0.2)
                if r:
                    try:
                        out += os.read(fd, 65536)
                    except OSError:
                        pass
                if not sent and b'slow-' in out:
                    os.write(fd, b'\x03')
                    sent, deadline = True, time.monotonic() + 60
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    break
            else:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                raise Fail(f'{c.which}: no exit after ^C: {out[-800:].decode(errors="replace")}')
        finally:
            os.close(fd)
        code = os.waitstatus_to_exitcode(status)
        if code != 130:
            raise Fail(f'{c.which}: exit {code} after ^C: {out[-800:].decode(errors="replace")}')


def case_compose_cancel(world: World) -> None:
    """SIGINT to the client alone during a Compose build: Compose stops its
    bake, and both clients exit with the same status."""
    codes = {}
    for c in clients(world, 'compose-cancel'):
        project, name = compose_project(c, SLOW.replace('$MARK', f'$MARK{time.time_ns()}'))
        b = Build(c, ['compose', '-p', name, '--progress', 'plain', 'build'], project)
        b.wait_for(b'slow-')
        b.p.send_signal(signal.SIGINT)
        codes[c.which] = b.finish(60)
        if codes[c.which] is None:
            raise Fail(f'{c.which}: compose build still ran 60 s after SIGINT: {b.out[-800:].decode(errors="replace")}')
    if codes['docker'] != codes['ctrs']:
        raise Fail(f'exit after SIGINT: docker {codes["docker"]}, ctrs {codes["ctrs"]}')
    print(f'    both exit {codes["ctrs"]}')


def case_long_tmpdir_oracle(world: World) -> None:
    """Records the oracle under the candidate's long TMPDIR (CTRS-41); fails only if ctrs does too."""
    c = Client(world, 'long-tmpdir', 'docker')
    b = slow_build(c, 'long', env=c.env(TMPDIR=str(world.long_tmp)))
    b.p.send_signal(signal.SIGINT)
    code = b.finish(15)
    print(f'    oracle with a {len(str(world.long_tmp))}-byte TMPDIR: {"still running 15 s after SIGINT" if code is None else f"exit {code}"}')


# --- provenance ----------------------------------------------------------------

def case_audit(world: World) -> None:
    """Every plugin launch in a nested Compose build, logged: which binary, by whom, with what."""
    audit = world.root / 'audit-plugins'
    audit.mkdir()
    log = world.root / 'audit.log'
    for name in ('docker-buildx', 'docker-compose'):
        (audit / name).write_text(AUDIT_WRAPPER.format(log=log, real=world.plugins / name))
        (audit / name).chmod(0o755)
    c = Client(world, 'audit', 'ctrs', plugins=audit)
    project, name = compose_project(c, HEALTHY, healthy=True)
    log.write_text('')
    try:
        c.must(['compose', '-p', name, 'up', '--build', '--wait'], project)
    finally:
        c.run(['compose', '-p', name, 'down', '-v', '-t', '1'], project)
    launches = [line.split(' ', 5) for line in log.read_text().splitlines()]
    run = [entry for entry in launches if 'docker-cli-plugin-metadata' not in entry[-1]]
    compose = [entry for entry in run if entry[-1].startswith(f'compose -p {name} up ')]
    bake = [entry for entry in run if entry[-1].startswith('bake ')]
    print(f'    {len(launches)} plugin launches; compose {len(compose)}, bake {len(bake)}')
    for entry in run:
        print(f'      {" ".join(entry)[:220]}')
    if len(compose) != 1 or compose[0][2] != str(world.client) or compose[0][3] != 'socket':
        raise Fail(f'want one compose run by ctrs-client with a socket: {compose}')
    if len(bake) != 1 or bake[0][1] != compose[0][0] or '--file - --progress rawjson' not in bake[0][-1]:
        raise Fail(f'want one bake run by that compose: {bake}')
    if bake[0][2] or bake[0][4] != f'unix://{world.socket}':
        raise Fail(f'bake should run standalone against the client\'s engine: {bake[0]}')


# --- installation --------------------------------------------------------------

def case_installed_entrypoint(world: World) -> None:
    """CTRS_BIN where `cargo xtask host` or an installation put it, with the `ctrs-client` beside it, runs Compose with only the pinned plugins installed: as `ctrs client`, and as `ctrs-client` by its path and from PATH."""
    ctrs = Path(os.environ['CTRS_BIN']).absolute()
    base = world.root / 'installed'
    plugins = base / 'cfg' / 'cli-plugins'
    plugins.mkdir(parents=True)
    (base / 'home').mkdir()
    for name in PINS[(platform.system(), platform.machine())]:
        (plugins / name).symlink_to(world.plugins / name)
    system = '/usr/bin:/bin:/usr/sbin:/sbin'
    env = {'HOME': str(base / 'home'), 'DOCKER_CONFIG': str(base / 'cfg'), 'CTRS_SOCKET': str(base / 'absent.sock'), 'TMPDIR': str(world.long_tmp), 'LANG': 'C'}
    for argv, path in (([str(ctrs), 'client'], f'{world.sentinels}:{system}'), ([str(ctrs.parent / 'ctrs-client')], f'{world.sentinels}:{system}'), (['ctrs-client'], f'{world.sentinels}:{ctrs.parent}:{system}')):
        p = subprocess.run([*argv, 'compose', 'version'], cwd=base / 'home', env=dict(env, PATH=path), stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        got = (p.returncode, p.stdout.decode(errors='replace'), p.stderr.decode(errors='replace'))
        if got != (0, 'Docker Compose version v5.5.0\n', ''):
            raise Fail(f'{" ".join(argv)} compose version: {got}')


STANDALONE = {'installed-entrypoint'}

CASES = {name[5:].replace('_', '-'): fn for name, fn in globals().items() if name.startswith('case_')}


def main() -> int:
    if sys.argv[1:] == ['--list']:
        print('\n'.join(CASES))
        return 0
    selected = sys.argv[1:] or list(CASES)
    standalone = not set(selected) - STANDALONE
    needed = ('CTRS_BIN', 'PLUGINS') + (() if standalone else ('ORACLE_DOCKER', 'ENGINE'))
    missing = [v for v in needed if not os.environ.get(v)]
    unknown = [s for s in selected if s not in CASES]
    if missing or unknown:
        print(f'unknown case: {" ".join(unknown)} (see --list)' if unknown else __doc__.strip(), file=sys.stderr)
        return 2
    version = '' if standalone else subprocess.run([os.environ['ORACLE_DOCKER'], '--version'], capture_output=True, text=True).stdout
    if not standalone and f'version {ORACLE_VERSION},' not in version:
        print(f'ORACLE_DOCKER is {version.strip()!r}, want Docker CLI {ORACLE_VERSION}', file=sys.stderr)
        return 2
    pins = PINS.get((platform.system(), platform.machine()))
    if pins is None:
        print(f'no pinned plugin digests for {platform.system()} {platform.machine()}', file=sys.stderr)
        return 2
    for name, digest in pins.items():
        got = hashlib.sha256((Path(os.environ['PLUGINS']) / name).read_bytes()).hexdigest()
        if got != digest:
            print(f'{name} in PLUGINS is {got}, want the pinned {digest}', file=sys.stderr)
            return 2
    world = World()
    if world.engine:
        v = world.engine.version()
        print(f'engine: {v.get("Platform", {}).get("Name")} {v.get("Version")} (API {v.get("ApiVersion")}) at {os.environ["ENGINE"]}')
    print(f'oracle: {version.strip()}; plugins: {world.plugins} (pinned digests match); scratch: {world.root}')
    failed, skipped = [], []
    try:
        for name in selected:
            start = time.monotonic()
            try:
                CASES[name](world)
                calls = world.sentinel_log.read_text()
                if calls:
                    raise Fail(f'a docker executable was called: {calls}')
                print(f'  ok   {name} ({time.monotonic() - start:.0f}s)', flush=True)
            except Skip as e:
                skipped.append(name)
                print(f'  SKIP {name}: {e}', flush=True)
            except Exception as e:
                failed.append(name)
                print(f'  FAIL {name}: {type(e).__name__}: {e}', flush=True)
                world.sentinel_log.write_text('')
    finally:
        world.close()
    print(f'{len(selected) - len(failed) - len(skipped)} passed, {len(failed)} failed, {len(skipped)} skipped')
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
