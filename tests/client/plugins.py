#!/usr/bin/env python3
"""Plugin hosting without an engine: ctrs client against the Docker CLI.

Each case puts stub plugins in a fresh configuration, runs one command line
under the pinned Docker CLI and under ctrs client's `ctrs-client`
entrypoint, and compares what the plugin saw (arguments, working
directory, environment, standard streams, the cancellation socket) and
what the client did (exit status, stderr, signals). Cases marked ctrs-only
check ctrs's own contract: the entrypoint, the default endpoint, and a
cancellation socket under a TMPDIR too long for the Docker CLI's.

ctrs runs from a copy of CTRS_BIN in a scratch bin directory, beside a
`ctrs-client` link and a `docker` that fails and records its call; another
such `docker` is first on PATH. A case fails if either is ever called.

Environment:
  CTRS_BIN       the ctrs binary under test
  ORACLE_DOCKER  the Docker CLI 29.10.0 executable
  TMPDIR         scratch root (default .work/tmp); each case's TMPDIR is a
                 short /tmp name for a directory there (tests/client/scratch.py)

Usage: CTRS_BIN=target/debug/ctrs ORACLE_DOCKER=/path/to/docker-29.10.0 tests/client/plugins.py [CASE...]
       tests/client/plugins.py --list
Exits 0 when every selected case passes, 1 otherwise, 2 on usage errors.
"""
import hashlib
import json
import os
import pty
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

import scratch

ORACLE_VERSION = '29.10.0'
GOOD = '{"SchemaVersion":"0.1.0","Vendor":"probe"}'
BUILDX = '{"SchemaVersion":"0.1.0","Vendor":"probe","Version":"v0.39.0"}'
SOCKET_SHAPE = re.compile(r'^(/.+/docker_cli_[0-9a-f]{32}|@docker_cli_[0-9a-f]{32})$')

STUB = r'''
import json, os, signal, socket, sys, time
me = os.path.abspath(sys.argv[0])
if sys.argv[1:2] == ['docker-cli-plugin-metadata']:
    if META is None:
        sys.exit(3)
    sys.stdout.write(META)
    sys.exit(0)
log = open(os.environ['STUB_LOG'], 'a', buffering=1)
def note(**kw):
    kw['t'] = time.monotonic()
    log.write(json.dumps(kw) + '\n')
env = {k: v for k, v in os.environ.items() if k.startswith(('DOCKER_', 'BUILDX_', 'OTEL_')) or k == 'DEBUG'}
if sys.argv[2:3] == ['docker-cli-plugin-hooks']:
    name = os.path.basename(me)[len('docker-'):]
    note(event='hook', plugin=sys.argv[1], request=sys.argv[3], reexec=env.get('DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND'))
    sys.stdout.write(os.environ.get('STUB_HOOK_' + name.upper(), ''))
    sys.exit(int(os.environ.get('STUB_HOOK_EXIT', '0')))
note(event='start', path=me, argv=sys.argv[1:], cwd=os.getcwd(), env=env, pid=os.getpid(), pgid=os.getpgid(0))
mode = os.environ.get('STUB_MODE', '')
if mode == 'echo':
    data = sys.stdin.buffer.read()
    sys.stdout.buffer.write(data)
    sys.stdout.flush()
    sys.stderr.write('stub stderr\n')
    sys.exit(0)
if mode == 'selfkill':
    os.kill(os.getpid(), signal.SIGKILL)
if mode in ('cancel', 'stubborn', 'tty'):
    interrupted = []
    def got(sig, frame):
        note(event='signal', sig=sig)
        interrupted.append(sig)
    if mode != 'cancel':
        signal.signal(signal.SIGINT, got)
        signal.signal(signal.SIGTERM, got)
    addr = os.environ.get('DOCKER_CLI_PLUGIN_SOCKET')
    if not addr:
        note(event='nosocket')
        time.sleep(30)
        note(event='timeout')
        sys.exit(0)
    s = socket.socket(socket.AF_UNIX)
    s.connect('\0' + addr[1:] if addr.startswith('@') else addr)
    note(event='connected')
    if mode == 'tty':
        deadline = time.monotonic() + 30
        while not interrupted and time.monotonic() < deadline:
            time.sleep(0.05)
        s.settimeout(1.5)
        try:
            if not s.recv(1):
                note(event='eof')
        except socket.timeout:
            pass
        sys.exit(130)
    s.settimeout(30)
    try:
        while s.recv(1):
            pass
        note(event='eof')
    except socket.timeout:
        note(event='timeout')
    if mode == 'stubborn':
        time.sleep(60)
    sys.exit(130)
sys.exit(int(os.environ.get('STUB_EXIT', '0')))
'''

SENTINEL = '''#!/bin/sh
printf '%s %s\\n' "$0" "$*" >> "{log}"
echo "docker sentinel: no docker executable may run here" >&2
exit 127
'''


class Fail(Exception):
    pass


class World:
    """The scratch layout every case shares: the ctrs install, sentinels and a short TMPDIR."""

    def __init__(self, ctrs_bin: Path, oracle: Path):
        self.root = scratch.make('plugins-')
        self.oracle = oracle
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        shutil.copy2(ctrs_bin, self.bin / 'ctrs')
        (self.bin / 'ctrs-client').symlink_to('ctrs')
        self.client = self.bin / 'ctrs-client'
        self.sentinel_log = self.root / 'sentinel.log'
        self.sentinel_log.write_text('')
        self.sentinels = self.root / 'sentinel'
        self.sentinels.mkdir()
        for d in (self.bin, self.sentinels):
            p = d / 'docker'
            p.write_text(SENTINEL.format(log=self.sentinel_log))
            p.chmod(0o755)
        self.stub = self.root / 'stub.py'
        self.stub.write_text(STUB)
        self.short = scratch.Short('c2p')
        self.short_tmp = self.short.path

    def close(self) -> None:
        self.short.close()
        shutil.rmtree(self.root, ignore_errors=True)


class Case:
    """One case's configuration, plugin directories and stub log."""

    def __init__(self, world: World, name: str):
        self.world = world
        self.dir = world.root / 'cases' / name
        self.cfg = self.dir / 'cfg'
        self.extra = self.dir / 'extra'
        self.home = self.dir / 'home'
        for d in (self.cfg / 'cli-plugins', self.extra, self.home, self.dir / 'state'):
            d.mkdir(parents=True)
        self.config({})
        self.log = self.dir / 'stub.jsonl'

    def config(self, extra: dict) -> None:
        (self.cfg / 'config.json').write_text(json.dumps({'cliPluginsExtraDirs': [str(self.extra)], **extra}))

    def plugin(self, where: Path, name: str, meta: str | None = GOOD) -> Path:
        path = where / f'docker-{name}'
        path.write_text(f'#!{sys.executable}\nMETA = {meta!r}\nexec(open({str(self.world.stub)!r}).read())\n')
        path.chmod(0o755)
        return path

    def env(self, **extra: str) -> dict[str, str]:
        env = {
            'HOME': str(self.home),
            'PATH': f'{self.world.sentinels}:/usr/bin:/bin:/usr/sbin:/sbin',
            'DOCKER_CONFIG': str(self.cfg),
            'TMPDIR': str(self.world.short_tmp),
            'DOCKER_HOST': f'unix://{self.dir}/absent.sock',
            'CTRS_STATE_DIR': str(self.dir / 'state'),
            'STUB_LOG': str(self.log),
            'LANG': 'C',
        }
        env.update(extra)
        return {k: v for k, v in env.items() if v is not None}

    def records(self) -> list[dict]:
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text().splitlines() if line.strip()]

    def argv(self, which: str, args: list[str]) -> list[str]:
        return [str(self.world.oracle if which == 'docker' else self.world.client), *args]

    def run(self, which: str, args: list[str], env: dict[str, str], cwd: Path | None = None, stdin: bytes = b'', timeout: float = 60):
        self.log.unlink(missing_ok=True)
        p = subprocess.run(self.argv(which, args), env=env, cwd=cwd or self.dir, input=stdin, capture_output=True, timeout=timeout)
        return p.returncode, p.stdout, p.stderr.decode(errors='replace'), self.records()

    def start(self, which: str, args: list[str], env: dict[str, str]) -> subprocess.Popen:
        self.log.unlink(missing_ok=True)
        return subprocess.Popen(self.argv(which, args), env=env, cwd=self.dir, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    def wait_for(self, event: str, seconds: float = 20) -> list[dict]:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            records = self.records()
            if any(r['event'] == event for r in records):
                return records
            time.sleep(0.05)
        raise Fail(f'the stub never recorded {event!r}: {self.records()}')


def program_neutral(text: str, which: str) -> str:
    """Docker's and ctrs's messages name their own program; nothing else may differ."""
    return text if which == 'docker' else text.replace('ctrs-client', 'docker')


def seen(which: str, world: World, record: dict) -> dict:
    """What the plugin saw, with each client's own path and socket name checked and taken out."""
    env = dict(record['env'])
    want = str(world.oracle) if which == 'docker' else str(world.client)
    if env.pop('DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND', None) != want:
        raise Fail(f'{which}: DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND is {record["env"].get("DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND")!r}, want {want!r}')
    sock = env.pop('DOCKER_CLI_PLUGIN_SOCKET', None)
    env['socket'] = 'none' if sock is None else ('ok' if SOCKET_SHAPE.match(sock) else sock)
    return {'path': record['path'], 'argv': record['argv'], 'cwd': record['cwd'], 'env': env}


def same(name: str, docker: object, ctrs: object) -> None:
    if docker != ctrs:
        raise Fail(f'{name} differs\n  docker: {docker!r}\n  ctrs:   {ctrs!r}')


def both(case: Case, args: list[str], env: dict[str, str] | None = None, cwd: Path | None = None, stdin: bytes = b'') -> dict:
    """Runs the command under each client and requires the same exit, stderr and plugin view."""
    out = {}
    for which in ('docker', 'ctrs'):
        code, stdout, stderr, records = case.run(which, args, env or case.env(), cwd=cwd, stdin=stdin)
        starts = [seen(which, case.world, r) for r in records if r['event'] == 'start']
        out[which] = {'code': code, 'stdout': stdout, 'stderr': program_neutral(stderr, which), 'plugin': starts}
    for key in ('code', 'stdout', 'stderr', 'plugin'):
        same(key, out['docker'][key], out['ctrs'][key])
    return out['ctrs']


def ran(result: dict, path: Path) -> None:
    if [p['path'] for p in result['plugin']] != [str(path)]:
        raise Fail(f'want {path} to run once, ran {[p["path"] for p in result["plugin"]]}')


# --- discovery and invocation -------------------------------------------------

def case_precedence(c: Case) -> None:
    ours = c.plugin(c.extra, 'probe')
    c.plugin(c.cfg / 'cli-plugins', 'probe')
    ran(both(c, ['probe']), ours)


def case_config_dir(c: Case) -> None:
    mine = c.plugin(c.cfg / 'cli-plugins', 'probe')
    ran(both(c, ['probe']), mine)


def case_config_flag(c: Case) -> None:
    other = c.dir / 'other'
    (other / 'cli-plugins').mkdir(parents=True)
    (other / 'config.json').write_text('{}')
    theirs = c.plugin(other / 'cli-plugins', 'probe')
    c.plugin(c.extra, 'probe')
    r = both(c, ['--config', str(other), 'probe', 'x'])
    ran(r, theirs)
    same('argv', ['--config', str(other), 'probe', 'x'], r['plugin'][0]['argv'])


def case_invalid_shadows(c: Case) -> None:
    c.plugin(c.extra, 'probe', '{"SchemaVersion":"0.1.0"}')
    c.plugin(c.cfg / 'cli-plugins', 'probe')
    r = both(c, ['probe'])
    same('exit', 1, r['code'])
    same('plugin runs', [], r['plugin'])


def case_broken_link_skipped(c: Case) -> None:
    (c.extra / 'docker-probe').symlink_to(c.dir / 'nowhere')
    mine = c.plugin(c.cfg / 'cli-plugins', 'probe')
    ran(both(c, ['probe']), mine)


def case_invalid_metadata(c: Case) -> None:
    where = c.cfg / 'cli-plugins'
    for name, meta in (('badjson', '{"SchemaVersion":'), ('two', '{"SchemaVersion":"2.0.0","Vendor":"x"}'), ('empty', '{"Vendor":"x"}'),
                       ('novendor', '{"SchemaVersion":"0.1.0"}'), ('words', '{"SchemaVersion":"abc","Vendor":"x"}'), ('fails', None)):
        c.plugin(where, name, meta)
    (where / 'docker-noexec').write_text('x')
    (where / 'docker-dir').mkdir()
    c.plugin(where, 'Upper')
    for name in ('badjson', 'two', 'empty', 'novendor', 'words', 'fails', 'noexec', 'dir', 'Upper', 'absent'):
        r = both(c, [name, 'arg'])
        same(f'{name} exit', 1, r['code'])
        same(f'{name} plugin runs', [], r['plugin'])


def case_builtin_name(c: Case) -> None:
    c.plugin(c.cfg / 'cli-plugins', 'wait')
    c.plugin(c.cfg / 'cli-plugins', 'version')
    for which in ('docker', 'ctrs'):
        for args in (['wait', 'x'], ['version']):
            _, _, _, records = c.run(which, args, c.env())
            same(f'{which} {args[0]} runs a plugin', [], records)


def case_globals_and_env(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    r = both(c, ['--config', str(c.cfg), '-D', '--log-level', 'warn', 'probe', 'a', '--b', '--', 'c'])
    p = r['plugin'][0]
    same('argv', ['--config', str(c.cfg), '-D', '--log-level', 'warn', 'probe', 'a', '--b', '--', 'c'], p['argv'])
    same('DEBUG', '1', p['env'].get('DEBUG'))
    same('socket', 'ok', p['env']['socket'])
    same('telemetry', 'docker.cli.cobra.command_path=docker%20probe', p['env']['OTEL_RESOURCE_ATTRIBUTES'])
    r = both(c, ['probe'], env=c.env(OTEL_RESOURCE_ATTRIBUTES=' a=b '))
    same('telemetry kept', 'a=b,docker.cli.cobra.command_path=docker%20probe', r['plugin'][0]['env']['OTEL_RESOURCE_ATTRIBUTES'])


def case_streams(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    data = os.urandom(1 << 20)
    r = both(c, ['probe'], env=c.env(STUB_MODE='echo'), stdin=data)
    same('stdout', True, r['stdout'] == data)
    same('stderr', 'stub stderr\n', r['stderr'])


def case_cwd(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    sub = c.dir / 'project' / 'sub'
    sub.mkdir(parents=True)
    same('cwd', str(sub), both(c, ['probe'], cwd=sub)['plugin'][0]['cwd'])


def case_exit_status(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    for code in ('0', '3', '125', '255'):
        same(f'exit {code}', int(code), both(c, ['probe'], env=c.env(STUB_EXIT=code))['code'])
    same('killed by a signal', 255, both(c, ['probe'], env=c.env(STUB_MODE='selfkill'))['code'])


# --- builder forwarding -------------------------------------------------------

def case_build_forwarding(c: Case) -> None:
    c.plugin(c.extra, 'buildx', BUILDX)
    for args, argv, builder, path in (
        (['build', '.'], ['buildx', 'build', '.'], 'default', 'docker'),
        (['image', 'build', '-t', 'x', '.'], ['buildx', 'build', '-t', 'x', '.'], 'default', 'docker%20image'),
        (['builder', 'prune', '-f'], ['buildx', 'prune', '-f'], 'default', 'docker%20builder'),
        (['bake', 'all'], ['buildx', 'bake', 'all'], 'default', 'docker'),
        (['--context', 'default', 'build', '.'], ['--context', 'default', 'buildx', 'build', '.'], 'default', 'docker'),
        (['build', '--builder', 'mine', '.'], ['buildx', 'build', '--builder', 'mine', '.'], None, 'docker'),
        (['build', '-t', 'x', '--builder', 'mine', '.'], ['buildx', 'build', '-t', 'x', '--builder', 'mine', '.'], 'default', 'docker'),
        (['buildx', 'build', '.'], ['buildx', 'build', '.'], None, 'docker%20buildx'),
    ):
        p = both(c, args)['plugin'][0]
        same(f'{args} argv', argv, p['argv'])
        same(f'{args} BUILDX_BUILDER', builder, p['env'].get('BUILDX_BUILDER'))
        same(f'{args} telemetry', f'docker.cli.cobra.command_path={path}', p['env']['OTEL_RESOURCE_ATTRIBUTES'])
    same('the user\'s BUILDX_BUILDER', 'theirs', both(c, ['build', '.'], env=c.env(BUILDX_BUILDER='theirs'))['plugin'][0]['env']['BUILDX_BUILDER'])
    same('DOCKER_BUILDKIT=1', 'default', both(c, ['build', '.'], env=c.env(DOCKER_BUILDKIT='1'))['plugin'][0]['env']['BUILDX_BUILDER'])
    c.config({'aliases': {'builder': 'buildx'}})
    p = both(c, ['build', '.'])['plugin'][0]
    same('alias argv', ['buildx', 'build', '.'], p['argv'])
    same('alias BUILDX_BUILDER', None, p['env'].get('BUILDX_BUILDER'))


def case_build_refusals(c: Case) -> None:
    c.plugin(c.extra, 'buildx', BUILDX)
    for env, args in (({'DOCKER_BUILDKIT': 'maybe'}, ['build', '.']), ({'DOCKER_BUILDKIT': 'maybe'}, ['probe'])):
        r = both(c, args, env=c.env(**env))
        same(f'{env} exit', 1, r['code'])
    for config in ({'aliases': {'foo': 'bar'}}, {'aliases': {'builder': 'image'}}):
        c.config(config)
        same(f'{config} exit', 1, both(c, ['build', '.'])['code'])
    c.config({})
    (c.extra / 'docker-buildx').unlink()
    same('bake without buildx', 1, noted(c, ['bake'], c.env()))
    same('DOCKER_BUILDKIT=1 without buildx', 1, noted(c, ['build', '.'], c.env(DOCKER_BUILDKIT='1')))
    for env in ({}, {'DOCKER_BUILDKIT': '0'}):
        for which in ('docker', 'ctrs'):
            code, _, stderr, records = c.run(which, ['build', '.'], c.env(**env))
            if code == 0 or records or not stderr.startswith('DEPRECATED: The legacy builder is deprecated'):
                raise Fail(f'{which} {env}: want the legacy-builder warning and a failure, got {code}: {stderr!r}')
    _, _, docker, _ = c.run('docker', ['build', '.'], c.env())
    _, _, ctrs, _ = c.run('ctrs', ['build', '.'], c.env())
    warning = docker[:docker.index(BUILDX_DOCS) + len(BUILDX_DOCS)]
    same('the legacy-builder warning, then the install note', warning + '\n' + INSTALL_NOTE + '\n\n', program_neutral(ctrs, 'ctrs')[:len(warning) + len(INSTALL_NOTE) + 3])
    _, _, ctrs, _ = c.run('ctrs', ['build', '.'], c.env(DOCKER_BUILDKIT='0'))
    if INSTALL_NOTE in program_neutral(ctrs, 'ctrs'):
        raise Fail(f'DOCKER_BUILDKIT=0 names no missing plugin, yet the note is there: {ctrs!r}')


# The line ctrs client adds wherever Docker sends a user without buildx or
# Compose to Docker's documentation or calls the plugin's command unknown
# (a declared difference: docs/decisions.md, lane C8), as program_neutral
# leaves it.
BUILDX_DOCS = 'https://docs.docker.com/go/buildx/'
INSTALL_NOTE = 'docker: to install buildx and Compose for ctrs, follow "Installing the client plugins" in ctrs\'s docs/install.md'


def noted(c: Case, args: list[str], env: dict[str, str]) -> int:
    """Declared difference: Docker's exit status and stderr, with the install
    note after Docker's words; no plugin runs."""
    docker = c.run('docker', args, env)
    ctrs = c.run('ctrs', args, env)
    same(f'{args} exit', docker[0], ctrs[0])
    same(f'{args} stderr', docker[2].rstrip('\n') + '\n' + INSTALL_NOTE + '\n', program_neutral(ctrs[2], 'ctrs'))
    same(f'{args} plugin runs', [], docker[3] + ctrs[3])
    return ctrs[0]


def case_missing_plugins_name_the_install_steps(c: Case) -> None:
    """Declared difference. Without buildx or Compose, Docker's words, then
    one line naming ctrs's installation steps; other unknown commands stay
    Docker's alone."""
    c.plugin(c.extra, 'probe')
    for args in (['compose', 'up'], ['buildx', 'ls'], ['--context', 'default', 'compose', 'version'], ['bake', 'all']):
        same(f'{args} exit', 1, noted(c, args, c.env()))
    same('another unknown command', 1, both(c, ['nosuch'])['code'])
    c.config({'aliases': {'builder': 'probe'}})
    (c.extra / 'docker-probe').unlink()
    same('a builder alias without its plugin', 1, noted(c, ['build', '.'], c.env()))


# --- signals and exit propagation ---------------------------------------------

def interrupted(c: Case, which: str, sig: int, count: int, mode: str = 'cancel', env: dict[str, str] | None = None) -> tuple[int, str, list[dict]]:
    p = c.start(which, ['probe'], env or c.env(STUB_MODE=mode))
    try:
        c.wait_for('connected')
        for _ in range(count):
            p.send_signal(sig)
            time.sleep(0.3)
        _, err = p.communicate(timeout=20)
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
    return p.returncode, program_neutral(err.decode(errors='replace'), which), c.records()


def case_sigint_cancels(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    for sig in (signal.SIGINT, signal.SIGTERM):
        got = {}
        for which in ('docker', 'ctrs'):
            code, err, records = interrupted(c, which, sig, 1)
            got[which] = (code, err, [r['event'] for r in records])
        same(f'{sig.name}', got['docker'], got['ctrs'])
        same(f'{sig.name} cancels', (130, '', ['start', 'connected', 'eof']), got['ctrs'])


def case_third_signal_kills(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    got = {}
    for which in ('docker', 'ctrs'):
        code, err, records = interrupted(c, which, signal.SIGINT, 3, mode='stubborn')
        got[which] = (code, err, [r['event'] for r in records if r['event'] != 'signal'])
    same('three signals', got['docker'], got['ctrs'])
    same('forced', (1, 'got 3 SIGTERM/SIGINTs, forcefully exiting\n', ['start', 'connected', 'eof']), got['ctrs'])


def case_parent_killed(c: Case) -> None:
    c.plugin(c.extra, 'probe')
    for which in ('docker', 'ctrs'):
        p = c.start(which, ['probe'], c.env(STUB_MODE='cancel'))
        c.wait_for('connected')
        p.kill()
        p.wait()
        c.wait_for('eof', seconds=10)


def case_terminal(c: Case) -> None:
    """In a terminal ^C reaches the plugin from the kernel; the socket stays open."""
    c.plugin(c.extra, 'probe')
    got = {}
    for which in ('docker', 'ctrs'):
        c.log.unlink(missing_ok=True)
        pid, fd = pty.fork()
        if pid == 0:
            env = c.env(STUB_MODE='tty')
            os.chdir(c.dir)
            os.execve(c.argv(which, ['probe'])[0], c.argv(which, ['probe']), env)
        try:
            c.wait_for('connected')
            os.write(fd, b'\x03')
            deadline = time.monotonic() + 20
            status = None
            while time.monotonic() < deadline:
                r, _, _ = select.select([fd], [], [], 0.2)
                if r:
                    try:
                        os.read(fd, 4096)
                    except OSError:
                        pass
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    break
            else:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
                raise Fail(f'{which} did not exit after ^C')
        finally:
            os.close(fd)
        events = [r['event'] for r in c.records()]
        got[which] = (os.waitstatus_to_exitcode(status), events)
    same('terminal ^C', got['docker'], got['ctrs'])
    same('terminal ^C reaches the plugin', (130, ['start', 'connected', 'signal']), got['ctrs'])


def case_long_tmpdir(c: Case) -> None:
    """ctrs-only. Docker CLI's socket fails past 104 bytes (CTRS-41); ctrs's must not."""
    c.plugin(c.extra, 'probe')
    long_tmp = c.dir / ('t' * 40) / ('u' * 40)
    long_tmp.mkdir(parents=True)
    env = c.env(STUB_MODE='cancel', TMPDIR=str(long_tmp))
    code, err, records = interrupted(c, 'ctrs', signal.SIGINT, 1, env=env)
    same('ctrs under a long TMPDIR', (130, '', ['start', 'connected', 'eof']), (code, err, [r['event'] for r in records]))
    p = c.start('docker', ['probe'], env)
    try:
        records = c.wait_for('nosocket')
        print(f'    oracle under a {len(str(long_tmp))}-byte TMPDIR: {[r["event"] for r in records]} (the plugin cannot be cancelled: CTRS-41)')
    finally:
        p.kill()
        p.wait()
        for r in c.records():
            if r['event'] == 'start':
                os.kill(r['pid'], signal.SIGKILL)


# --- reentry and endpoint -------------------------------------------------------

class FakeEngine:
    """A Unix socket that answers a ping as an engine does, and any other
    connection with what it read, once the client has closed its sending half."""

    def __init__(self, path: Path):
        self.path = path
        self.server = socket.socket(socket.AF_UNIX)
        self.server.bind(str(path))
        self.server.listen(8)
        self.server.settimeout(0.2)
        self.stop = threading.Event()
        self.connections: list[threading.Thread] = []
        self.thread = threading.Thread(target=self.serve)
        self.thread.start()

    def serve(self) -> None:
        while not self.stop.is_set():
            try:
                conn, _ = self.server.accept()
            except socket.timeout:
                continue
            t = threading.Thread(target=self.answer, args=(conn,))
            t.start()
            self.connections.append(t)

    def answer(self, conn: socket.socket) -> None:
        with conn:
            conn.settimeout(10)
            data = b''
            try:
                while chunk := conn.recv(65536):
                    data += chunk
                    if data.startswith((b'GET /', b'HEAD /')) and b'\r\n\r\n' in data:
                        body = b'' if data.startswith(b'HEAD') else b'OK'
                        conn.sendall(b'HTTP/1.1 200 OK\r\nApi-Version: 1.47\r\nContent-Length: 2\r\n\r\n' + body)
                        return
                conn.sendall(b'echo:' + data)
            except OSError:
                pass

    def close(self) -> None:
        self.stop.set()
        self.thread.join()
        for t in self.connections:
            t.join()
        self.server.close()
        self.path.unlink(missing_ok=True)


def relay(c: Case, args: list[str], env: dict[str, str], payload: bytes) -> dict:
    """dial-stdio under each client: the same exit and bytes. The Docker CLI
    logs `error while CloseRead` when macOS refuses to shut down a socket
    the engine already closed; ctrs prints nothing then."""
    got = {}
    for which in ('docker', 'ctrs'):
        code, stdout, stderr, _ = c.run(which, args, env, stdin=payload)
        got[which] = (code, stdout)
        if which == 'ctrs' and stderr:
            raise Fail(f'ctrs dial-stdio wrote to stderr: {stderr!r}')
        if which == 'docker' and stderr and 'error while CloseRead' not in stderr:
            raise Fail(f'docker dial-stdio wrote to stderr: {stderr!r}')
    same(f'{args} relay', got['docker'], got['ctrs'])
    return {'code': got['ctrs'][0], 'stdout': got['ctrs'][1]}


def case_dial_stdio(c: Case) -> None:
    engine = FakeEngine(c.world.short_tmp / 'dial-e.sock')
    try:
        payload = b'raw bytes\n' + os.urandom(200000)
        for args in (['-H', f'unix://{engine.path}', 'system', 'dial-stdio'], ['--config', str(c.cfg), '--host', f'unix://{engine.path}', 'system', 'dial-stdio']):
            r = relay(c, args, c.env(), payload)
            same(f'{args} bytes', (0, True), (r['code'], r['stdout'] == b'echo:' + payload))
        r = relay(c, ['system', 'dial-stdio'], c.env(DOCKER_HOST=f'unix://{engine.path}'), b'x')
        same('DOCKER_HOST', (0, b'echo:x'), (r['code'], r['stdout']))
    finally:
        engine.close()
    r = both(c, ['-H', f'unix://{c.world.short_tmp}/dial-absent.sock', 'system', 'dial-stdio'])
    same('no engine', 1, r['code'])
    same('arguments refused', 1, both(c, ['system', 'dial-stdio', 'extra'])['code'])


def case_socket_path_limits(c: Case) -> None:
    """A path that fills sun_path fails to dial (Go's EINVAL); a longer one
    fails when the client is made, before anything is printed."""
    limit = 104 if sys.platform == 'darwin' else 108
    prefix = f'{c.world.short_tmp}/'
    for length in (limit, limit + 1):
        path = prefix + 'p' * (length - len(prefix) - len('.sock')) + '.sock'
        for args, env in (
            (['-H', f'unix://{path}', 'system', 'dial-stdio'], c.env()),
            (['system', 'dial-stdio'], c.env(DOCKER_HOST=f'unix://{path}')),
            (['-H', f'unix://{path}', 'ps'], c.env()),
        ):
            same(f'{length}-byte path {args}', 1, both(c, args, env)['code'])


def case_entrypoint(c: Case) -> None:
    """ctrs-only. The entrypoint is the client by name, from any terminal, by any path."""
    c.plugin(c.extra, 'probe')
    client = c.world.client
    bare = {k: v for k, v in c.env().items() if k in ('HOME', 'PATH', 'DOCKER_CONFIG', 'TMPDIR', 'DOCKER_HOST', 'STUB_LOG')}
    for label, argv, env, cwd in (
        ('another terminal', [str(client), 'probe'], bare, c.home),
        ('relative path', ['../../bin/ctrs-client', 'probe'], bare, c.dir),
        ('from PATH', ['ctrs-client', 'probe'], dict(bare, PATH=f'{c.world.sentinels}:{c.world.bin}:/usr/bin:/bin'), c.home),
    ):
        c.log.unlink(missing_ok=True)
        p = subprocess.run(argv, env=env, cwd=cwd, capture_output=True, timeout=30)
        starts = [r for r in c.records() if r['event'] == 'start']
        if p.returncode != 0 or len(starts) != 1:
            raise Fail(f'{label}: exit {p.returncode}, {p.stderr.decode(errors="replace")!r}, records {starts}')
        same(f'{label} reentry', str(client), starts[0]['env']['DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND'])
    c.log.unlink(missing_ok=True)
    p = subprocess.run([str(c.world.bin / 'ctrs'), 'client', 'probe'], env=c.env(), cwd=c.dir, capture_output=True, timeout=30)
    starts = [r for r in c.records() if r['event'] == 'start']
    same('ctrs client reentry', (0, [str(client)]), (p.returncode, [r['env']['DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND'] for r in starts]))
    for native in (['run', 'alpine'], ['ps'], ['compose', 'ls'], ['system', 'df']):
        p = subprocess.run([str(client), *native], env=c.env(), cwd=c.dir, capture_output=True, timeout=30)
        if p.returncode == 0:
            raise Fail(f'{native}: want the native refusal, got success: {p.stdout!r}')
    lone = c.dir / 'lone'
    lone.mkdir()
    shutil.copy2(c.world.bin / 'ctrs', lone / 'ctrs')
    c.log.unlink(missing_ok=True)
    p = subprocess.run([str(lone / 'ctrs'), 'client', 'probe'], env=c.env(), cwd=c.dir, capture_output=True, timeout=30)
    err = p.stderr.decode(errors='replace')
    same('no entrypoint', (1, [], True), (p.returncode, c.records(), 'ctrs-client' in err and 'missing' in err))


def case_default_endpoint(c: Case) -> None:
    """ctrs-only. With nothing selected, plugins get the ctrs socket the client chose."""
    c.plugin(c.extra, 'probe')
    c.plugin(c.extra, 'buildx', BUILDX)
    sock = c.dir / 'ctrs.sock'
    for args in (['probe'], ['build', '.']):
        _, _, _, records = c.run('ctrs', args, c.env(DOCKER_HOST=None, CTRS_SOCKET=str(sock)))
        same(f'{args} DOCKER_HOST', f'unix://{sock}', records[0]['env'].get('DOCKER_HOST'))
    _, _, _, records = c.run('ctrs', ['-H', f'unix://{c.dir}/x.sock', 'probe'], c.env(DOCKER_HOST=None, CTRS_SOCKET=str(sock)))
    same('-H stays the plugin\'s to read', None, records[0]['env'].get('DOCKER_HOST'))
    c.config({'currentContext': 'default'})
    _, _, _, records = c.run('ctrs', ['probe'], c.env(DOCKER_HOST=None, CTRS_SOCKET=str(sock)))
    same('currentContext default', f'unix://{sock}', records[0]['env'].get('DOCKER_HOST'))


def case_current_context(c: Case) -> None:
    """A context currentContext names is the plugin's to read, as in Docker: neither client sets DOCKER_HOST."""
    c.plugin(c.extra, 'probe')
    meta = c.cfg / 'contexts' / 'meta' / hashlib.sha256(b'c10ctx').hexdigest()
    meta.mkdir(parents=True)
    (meta / 'meta.json').write_text(json.dumps({'Name': 'c10ctx', 'Metadata': {}, 'Endpoints': {'docker': {'Host': f'unix://{c.dir}/c10ctx.sock', 'SkipTLSVerify': False}}}))
    c.config({'currentContext': 'c10ctx'})
    r = both(c, ['probe'], env=c.env(DOCKER_HOST=None, CTRS_SOCKET=str(c.dir / 'ctrs.sock')))
    same('DOCKER_HOST', None, r['plugin'][0]['env'].get('DOCKER_HOST'))


# --- listing -----------------------------------------------------------------

LISTED = '{"SchemaVersion":"0.1.0","Vendor":"Probe Inc.","Version":"v1.2","ShortDescription":"Probe things","URL":"https://probe.test","Features":{"hooks":true,"n":1}}'


def listed_plugins(c: Case) -> None:
    """Valid, shadowed, invalid, hidden, builtin-named, numbered and long-named
    plugins, and a broken link, which only debugging lists."""
    where = c.cfg / 'cli-plugins'
    c.plugin(c.extra, 'probe', LISTED)
    c.plugin(where, 'probe')
    c.plugin(where, 'novendor', '{"SchemaVersion":"0.1.0"}')
    c.plugin(where, 'quiet', '{"SchemaVersion":"0.1.0","Vendor":"q","Hidden":true}')
    c.plugin(where, 'quietbad', '{"SchemaVersion":"0.1.0","Hidden":true}')
    for name in ('a10', 'a9', 'a09', 'wait'):
        c.plugin(where, name)
    c.plugin(where, 'averyverylongname', '{"SchemaVersion":"0.1.0","Vendor":"x","ShortDescription":"long one"}')
    (where / 'docker-gone').symlink_to(c.dir / 'nowhere')


def outputs(c: Case, args: list[str]) -> dict:
    """Each client's exit, stdout and stderr, with an engine socket no one
    listens on whose path is short enough for macOS."""
    out = {}
    env = c.env(DOCKER_HOST=f'unix://{c.world.short_tmp}/absent.sock')
    for which in ('docker', 'ctrs'):
        code, stdout, stderr, _ = c.run(which, args, env)
        out[which] = (code, stdout.decode(errors='replace'), program_neutral(stderr, which))
    return out


def case_info_lists_plugins(c: Case) -> None:
    listed_plugins(c)
    for args in (['info'], ['-D', 'info']):
        out = outputs(c, args)
        for which in out:
            code, stdout, stderr = out[which]
            client = stdout.split('\nServer:')[0]
            out[which] = (code, client[client.index(' Debug Mode:'):], stderr)
        same(f'{args}', out['docker'], out['ctrs'])
    for template in ('{{json .ClientInfo.Plugins}}', '{{range .ClientInfo.Plugins}}{{.Name}}|{{.Err}}|{{.ShadowedPaths}}|{{.Hidden}}|{{.Features}}|{{.Metadata}}{{"\\n"}}{{end}}'):
        out = outputs(c, ['info', '--format', template])
        same(template, out['docker'], out['ctrs'])


def case_help_lists_plugins(c: Case) -> None:
    listed_plugins(c)
    for args in (['--help'], ['-D', '--help'], ['help']):
        out = outputs(c, args)
        for which in out:
            code, stdout, stderr = out[which]
            lines = stdout.splitlines()
            start = lines.index('Invalid Plugins:') if 'Invalid Plugins:' in lines else len(lines)
            invalid = lines[start:lines.index('', start) if '' in lines[start:] else len(lines)]
            plugins = sorted(line for line in lines if re.match(r'^  \S+\*', line) or line.startswith('  run '))
            out[which] = (code, plugins, invalid, stderr)
        same(f'{args}', out['docker'], out['ctrs'])


# --- hooks --------------------------------------------------------------------

def on_terminal(c: Case, which: str, args: list[str], env: dict[str, str]) -> tuple[int, str, str, list[dict]]:
    """Runs a client with stdout on a terminal and stderr on a pipe: its
    exit, stdout, stderr and the hook requests the plugins received, by
    plugin, since Go ranges over config.json's plugins map."""
    c.log.unlink(missing_ok=True)
    main, sub = os.openpty()
    p = subprocess.Popen(c.argv(which, args), env=env, cwd=c.dir, stdin=subprocess.DEVNULL, stdout=sub, stderr=subprocess.PIPE)
    os.close(sub)
    out = b''
    while True:
        r, _, _ = select.select([main], [], [], 0.2)
        if r:
            try:
                chunk = os.read(main, 65536)
            except OSError:
                chunk = b''
            if not chunk:
                break
            out += chunk
        elif p.poll() is not None:
            break
    err = p.stderr.read().decode(errors='replace')
    code = p.wait(timeout=60)
    os.close(main)
    hooks = [{k: v for k, v in r.items() if k not in ('t',)} for r in c.records() if r['event'] == 'hook']
    for h in hooks:
        want = str(c.world.oracle) if which == 'docker' else str(c.world.client)
        if h.pop('reexec') != want:
            raise Fail(f'{which}: the hook saw another DOCKER_CLI_PLUGIN_ORIGINAL_CLI_COMMAND than the client')
    return code, out.decode(errors='replace').replace('\r\n', '\n'), program_neutral(err, which), sorted(hooks, key=lambda h: h['plugin'])


def case_hooks(c: Case) -> None:
    """features.hooks and the hook protocol: which plugins are asked, with
    what, and what is printed, on a terminal and off it."""
    c.plugin(c.extra, 'probe')
    c.plugin(c.extra, 'other')
    c.plugin(c.extra, 'probe2', '{"SchemaVersion":"0.1.0"}')
    hooks = {'probe': {'hooks': 'context ls,context inspect', 'error-hooks': 'context rm'}, 'other': {'hooks': 'context'}, 'probe2': {'hooks': 'context ls'}, 'absent': {'hooks': 'context ls'}}
    next_steps = json.dumps({'Type': 0, 'Template': 'Ran {{command}} with {{flagValue "format"}} {{flagValue "quiet"}}\n{{if .Name}}named {{.Name}}{{end}}'})
    generic = json.dumps({'Type': 1, 'Template': 'plain words'})
    answers = {'STUB_HOOK_PROBE': next_steps, 'STUB_HOOK_OTHER': generic, 'STUB_HOOK_PROBE2': generic}
    runs = [
        ('enabled', {'features': {'hooks': 'true'}, 'plugins': hooks}, {}, ['context', 'ls', '-q', '--format', '{{.Name}}']),
        ('disabled', {'plugins': hooks}, {}, ['context', 'ls', '-q']),
        ('DOCKER_CLI_HOOKS over the file', {'features': {'hooks': 'true'}, 'plugins': hooks}, {'DOCKER_CLI_HOOKS': 'false'}, ['context', 'ls', '-q']),
        ('DOCKER_CLI_HINTS', {'plugins': hooks}, {'DOCKER_CLI_HINTS': '1'}, ['context', 'ls', '--format', '{{.Name}}']),
        ('features not a boolean', {'features': {'hooks': 'yes'}, 'plugins': hooks}, {}, ['context', 'ls', '-q']),
        ('an error and its hook', {'features': {'hooks': 'true'}, 'plugins': hooks}, {}, ['context', 'rm', 'c12-nope']),
        ('argument values', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'context inspect'}}}, {'STUB_HOOK_PROBE': json.dumps({'Type': 0, 'Template': '{{argValue 0}} {{arg . 0}} {{flag . "format"}}'})}, ['context', 'inspect', 'default', '--format', '{{.Name}}']),
        ('a missing argument', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'context ls'}}}, {'STUB_HOOK_PROBE': json.dumps({'Type': 0, 'Template': '{{argValue 3}}'})}, ['context', 'ls', '-q']),
        ('an unknown type', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'context ls'}}}, {'STUB_HOOK_PROBE': json.dumps({'Type': 7, 'Template': 'x'})}, ['context', 'ls', '-q']),
        ('too many lines', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'context ls'}}}, {'STUB_HOOK_PROBE': json.dumps({'Type': 0, 'Template': 'a\n' * 11})}, ['context', 'ls', '-q']),
        ('a failing hook', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'context ls'}}}, {'STUB_HOOK_EXIT': '3'}, ['-D', 'context', 'ls', '-q']),
        ('a plugin command', {'features': {'hooks': 'true'}, 'plugins': {'other': {'hooks': 'probe sub'}}}, {}, ['probe', 'sub', '--flag', '-x', 'value']),
        ('a client that cannot be made', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'ps', 'error-hooks': 'ps'}}}, {}, ['-H', 'tcp://a:b:c', 'ps']),
        ('TLS files that cannot be read', {'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': 'ps', 'error-hooks': 'ps'}}}, {'DOCKER_CERT_PATH': '/nonexistent'}, ['--tls', 'ps']),
    ]
    for label, config, extra, args in runs:
        c.config(config)
        got = {}
        for which in ('docker', 'ctrs'):
            env = c.env(**{**answers, **extra})
            code, out, err, asked = on_terminal(c, which, args, env)
            err = re.sub(r'time="[^"]*"', 'time="<time>"', err)
            got[which] = (code, out, err, asked)
        same(label, got['docker'], got['ctrs'])
    c.config({'features': {'hooks': 'true'}, 'plugins': hooks})
    for which in ('docker', 'ctrs'):
        _, _, _, records = c.run(which, ['context', 'ls', '-q'], c.env(**answers))
        same(f'{which} off a terminal asks no plugin', [], [r for r in records if r['event'] == 'hook'])


# Native command paths whose flags case_hook_flag_defaults asks for.
HOOK_COMMANDS = [
    'attach', 'commit', 'cp', 'create', 'diff', 'events', 'exec', 'export', 'history', 'images', 'import', 'info', 'inspect', 'kill', 'load', 'login',
    'logout', 'logs', 'pause', 'port', 'ps', 'pull', 'push', 'rename', 'restart', 'rm', 'rmi', 'run', 'save', 'search', 'start', 'stats', 'stop', 'tag',
    'top', 'unpause', 'update', 'version', 'wait', 'container ls', 'container prune', 'context create', 'context export', 'context import',
    'context inspect', 'context ls', 'context rm', 'context show', 'context update', 'context use', 'image ls', 'image prune', 'image inspect',
    'manifest annotate', 'manifest create', 'manifest inspect', 'manifest push', 'manifest rm', 'network connect', 'network create',
    'network disconnect', 'network inspect', 'network ls', 'network prune', 'network rm', 'system df', 'system events', 'system info', 'system prune',
    'volume create', 'volume inspect', 'volume ls', 'volume prune', 'volume rm',
]


def docker_flags(c: Case, words: list[str]) -> list[str]:
    """The long flags the pinned Docker CLI's help lists for a command."""
    _, out, _, _ = c.run('docker', [*words, '--help'], c.env())
    return re.findall(r'^ {2}(?:-\w, | {4})--([a-z0-9-]+)', out.decode(), re.M)


def hook_message(err: str) -> str:
    """The message lines a hook printed under What's next."""
    _, _, after = err.partition("What's next:")
    return after


def case_hook_flag_values(c: Case) -> None:
    """flagValue of a flag given more than once and of `run` and `create`'s
    own option types, as the pinned CLI and this client read pflag's
    Value.String after the command ran (lane C13, CTRS-189). No engine is
    needed: each command fails at its absent socket with its flags parsed.
    """
    c.plugin(c.extra, 'probe')
    runs = [
        ('run', ['run', '-l', 'a=b', '-l', 'c=d', '--memory', '1m', '--memory-reservation', '2g', '--shm-size', '1000', '--cpus', '1.5', '--cpu-shares', '010', '--health-interval', '90s', '--health-timeout', '1h2m', '--ip', '10.0.0.2', '--sysctl', 'net.ipv4.ip_forward=1', '--ulimit', 'nofile=1024:2048', '--ulimit', 'nproc=1:2', '--umask', '0022', '--mount', 'type=bind,src=/tmp,dst=/x', '--mount', 'type=volume,src=v,dst=/y', '--gpus', 'all', '--tmpfs', '/a', '--tmpfs', '/b', '--dns', '1.1.1.1', '--dns', '8.8.8.8', '--network', 'host', '--annotation', 'a=b', '--annotation', 'c=d', 'alpine'],
         ['label', 'memory', 'memory-reservation', 'shm-size', 'cpus', 'cpu-shares', 'health-interval', 'health-timeout', 'ip', 'sysctl', 'ulimit', 'umask', 'mount', 'gpus', 'tmpfs', 'dns', 'network', 'annotation']),
        ('create', ['create', '-l', 'a=b', '-l', 'c=d', '--memory', '3m', '--cpus', '0.5', 'alpine'], ['label', 'memory', 'cpus']),
        ('ps', ['ps', '--filter', 'status=running', '--filter', 'label=a', '--filter', 'name=x'], ['filter']),
        ('volume create', ['volume', 'create', '--label', 'a=b', '--opt', 'a=b', '--opt', 'c=d', 'v1'], ['label', 'opt']),
        ('image save', ['image', 'save', '--platform', 'linux/amd64', '--platform', 'linux/arm64', 'x'], ['platform']),
        ('context create', ['context', 'create', '--docker', 'host=tcp://1.2.3.4:2375', '--docker', 'ca=/x', 'c9'], ['docker']),
        ('network connect', ['network', 'connect', '--alias', 'a', '--alias', 'b', '--link-local-ip', '1.2.3.4', '--link-local-ip', '5.6.7.8', '--ip', '10.0.0.9', 'net1', 'c1'], ['alias', 'link-local-ip', 'ip']),
        ('network create', ['network', 'create', '--subnet', '10.1.0.0/16', '--subnet', '10.2.0.0/16', '--gateway', '10.1.0.1', '--gateway', '10.2.0.1', '--ip-range', '10.1.5.7/24', '--aux-address', 'a=1.2.3.4', 'net1'], ['subnet', 'gateway', 'ip-range', 'aux-address']),
    ]
    differ = []
    for hooks, argv, flags in runs:
        template = '|'.join(f'{f}={{{{flagValue "{f}"}}}}' for f in flags)
        c.config({'features': {'hooks': 'true'}, 'plugins': {'probe': {'hooks': hooks, 'error-hooks': hooks}}})
        env = c.env(STUB_HOOK_PROBE=json.dumps({'Type': 0, 'Template': template}), DOCKER_HOST=f'unix://{c.world.short_tmp}/absent.sock')
        got = {which: hook_message(on_terminal(c, which, argv, env)[2]).strip() for which in ('docker', 'ctrs')}
        if got['docker'] != got['ctrs']:
            differ.append(f'{hooks}:\n  docker: {got["docker"]!r}\n  ctrs:   {got["ctrs"]!r}')
    if differ:
        raise Fail('flagValue differs:\n' + '\n'.join(differ))


def case_hook_flag_defaults(c: Case) -> None:
    """flagValue of every flag of each command, none of them given: the
    value pflag's Value.String gives after the command ran, its default
    or what the command set it to, as hooks see it after an error or a
    success without an engine."""
    c.plugin(c.extra, 'probe')
    differ = []
    for path in HOOK_COMMANDS:
        words = path.split()
        flags = docker_flags(c, words)
        template = '|'.join(f'{f}={{{{flagValue "{f}"}}}}' for f in flags)
        c.config({'features': {'hooks': 'true'}, 'psFormat': 'table {{.Names}}', 'plugins': {'probe': {'hooks': path, 'error-hooks': path}}})
        env = c.env(STUB_HOOK_PROBE=json.dumps({'Type': 0, 'Template': template}), DOCKER_HOST=f'unix://{c.world.short_tmp}/absent.sock')
        got = {which: hook_message(on_terminal(c, which, words, env)[2]).strip() for which in ('docker', 'ctrs')}
        if got['docker'] != got['ctrs']:
            docker, ctrs = (dict(w.split('=', 1) for w in got[which].removeprefix('\x1b[0m').strip().split('|') if '=' in w) for which in ('docker', 'ctrs'))
            wrong = {f: (docker.get(f), ctrs.get(f)) for f in flags if docker.get(f) != ctrs.get(f)}
            differ.append(f'{path}: {wrong if docker and ctrs else got}')
    if differ:
        raise Fail('flagValue differs (flag: (docker, ctrs)):\n  ' + '\n  '.join(differ))


CASES = {name[5:]: fn for name, fn in globals().items() if name.startswith('case_')}


def main() -> int:
    if sys.argv[1:] == ['--list']:
        print('\n'.join(CASES))
        return 0
    selected = sys.argv[1:] or list(CASES)
    unknown = [s for s in selected if s not in CASES]
    ctrs_bin, oracle = os.environ.get('CTRS_BIN'), os.environ.get('ORACLE_DOCKER')
    if unknown or not ctrs_bin or not oracle:
        print(__doc__.strip() if not unknown else f'unknown case: {" ".join(unknown)} (see --list)', file=sys.stderr)
        return 2
    version = subprocess.run([oracle, '--version'], capture_output=True, text=True).stdout
    if f'version {ORACLE_VERSION},' not in version:
        print(f'ORACLE_DOCKER is {version.strip()!r}, want Docker CLI {ORACLE_VERSION}', file=sys.stderr)
        return 2
    world = World(Path(ctrs_bin).resolve(), Path(oracle))
    print(f'oracle: {version.strip()} ({oracle}); ctrs: {ctrs_bin}; scratch: {world.root}')
    failed = []
    try:
        for name in selected:
            case = Case(world, name)
            try:
                CASES[name](case)
                calls = world.sentinel_log.read_text()
                if calls:
                    raise Fail(f'a docker executable was called: {calls}')
                print(f'  ok   {name}', flush=True)
            except (Fail, subprocess.TimeoutExpired, KeyError, IndexError) as e:
                failed.append(name)
                print(f'  FAIL {name}: {e}', flush=True)
                world.sentinel_log.write_text('')
    finally:
        world.close()
    print(f'{len(selected) - len(failed)} passed, {len(failed)} failed')
    return 1 if failed else 0


if __name__ == '__main__':
    sys.exit(main())
