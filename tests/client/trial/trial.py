#!/usr/bin/env python3
"""Owner-project trial of `ctrs client` (campaign step C5, lane C5b).

    tests/client/trial/trial.py --ctrs unix://CTRS_SOCKET --reference unix://REFERENCE_SOCKET \
        [--client target/release/ctrs] [--docker /opt/homebrew/bin/docker] \
        [--work .work/trial] [--sources ~/repos] [--project NAME]... \
        [--cell ctrs|reference]... [--rev NAME=REV]... [--engine-control CELL=COMMAND]...

It runs on Apple silicon macOS and on arm64 Linux. Each project in
PROJECTS is cloned with `git clone --local` from SOURCES/NAME (--sources,
default ~/repos) and checked out at its pinned revision (or --rev), once
per cell, and its own Docker workflow runs in that clone. The cells:

  ctrs       `ctrs client` (--client) against a private ctrs engine (--ctrs)
  reference  the Docker CLI 29.10.0 (--docker) against Docker Engine 29.5.2
             (--reference)

The project's scripts find the cell's client as `docker`, a shim first on
PATH that execs `CLIENT client` or the Docker CLI, as an alias would. Each
cell has its own HOME, a DOCKER_CONFIG holding an empty config.json and
the pinned Compose v5.5.0 and buildx v0.39.0 (tests/client/plugins_build.py
PINS, the same bytes in both cells), a short TMPDIR (tests/client/scratch.py),
DOCKER_HOST naming its engine, and LANG=C; nothing else is inherited. On
macOS every step runs under a sandbox-exec profile that refuses any
executable named docker but the cell's own, every docker-credential-*
helper, /var/run/docker.sock and OrbStack's sockets, reads and writes of
the user's ~/.docker, ~/.orbstack and ~/.local/share/ctrs, and writes to
the keychains. So the ctrs cell cannot run a Docker CLI or reach another
engine. On Linux the steps run as they are, and the ctrs cell runs only
on a host with no Docker program or socket (plugins_build.docker_on_linux,
the cell's own shim aside), so the two cells run on two hosts, each with
--cell and the endpoint of its own engine only, and the second run
compares with the first's results copied into its WORK/results.

The reference engine runs in a devbox on the ctrs engine (README.md); a bind
mount's source must exist inside it at the same path, so the devbox mounts
--work at its own path.

The lifecycle project has no repository; its steps run in a directory of
the cell's own. It leaves containers under every restart policy, a named
volume, a network with a fixed address, a published port, a Compose
project and three client streams (`logs -f`, `wait`, `events`), then has
the cell's engine stopped, started and restarted, and compares what
survives and what the client says while the engine is down. Its engine
steps run the cell's --engine-control COMMAND through /bin/sh with the
action (stop, start or restart) as $1, in the harness's own environment
and outside the sandbox, then wait up to ENGINE_WAIT seconds until the
engine answers again, or for stop no longer answers.

Compared, per step: the exit status and the facts the step names, read
through the Engine API of the cell's engine (image config, tags, layer
count), from files the step leaves (image archives, built binaries) and
from its output, with the clone, the cell's home, its engine's socket,
sha256 digests, absolute times and the addresses Go prints for pointers
normalized. Wall time is recorded, not compared. Raw
outputs and facts go to WORK/results/PROJECT/STEP/CELL/, the comparison
to WORK/results.json, and the table to stdout. A cell's facts from an earlier run are compared
when --cell runs only the other one. Exits 0 when every step's facts
agree, 1 otherwise, 2 on usage errors.
"""

import argparse
import hashlib
import http.client
import json
import os
import platform
import pwd
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import time
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))

import plugins_build
import run as four_cell
import scratch

REPO = HERE.parents[2]
REFERENCE_ENGINE = '29.5.2'
PLATFORMS = (('Darwin', 'arm64'), ('Linux', 'aarch64'))
MACOS = platform.system() == 'Darwin'
SYSTEM_PATH = '/usr/bin:/bin:/usr/sbin:/sbin'
USER_HOME = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
CELLS = ('ctrs', 'reference')
DIGEST = re.compile(r'sha256:[0-9a-f]{64}')
CONFIG_FIELDS = ('Entrypoint', 'Cmd', 'Env', 'WorkingDir', 'User', 'StopSignal', 'ExposedPorts',
                 'Volumes', 'Labels', 'Healthcheck', 'Shell', 'OnBuild')
ELF_MACHINES = {62: 'x86-64', 183: 'aarch64'}
STOP_GRACE = 15.0
ENGINE_WAIT = 180.0


class Usage(Exception):
    pass


@dataclass
class Run:
    code: int | None
    out: str
    err: str
    seconds: float


@dataclass
class Ctx:
    cell: 'Cell'
    clone: Path
    art: Path
    run: Run

    def normalized(self, text: str) -> str:
        text = text.replace(str(self.clone), '<clone>').replace(str(self.cell.home), '<home>').replace(str(self.cell.endpoint), '<socket>')
        text = four_cell.TIMESTAMP.sub('<time>', four_cell.GO_POINTER.sub('0xADDRESS', DIGEST.sub('sha256:<digest>', text)))
        return four_cell.program_name(text)


Facts = Callable[[Ctx], dict[str, object]]


@dataclass(frozen=True)
class Step:
    name: str
    command: str
    facts: tuple[Facts, ...] = ()
    timeout: float = 3600


@dataclass(frozen=True)
class EngineStep:
    """The cell's engine stopped, started or restarted by its
    --engine-control command, outside the cell; then the harness waits
    until the engine answers, or no longer does."""
    name: str
    action: str
    facts: tuple[Facts, ...] = ()


@dataclass(frozen=True)
class Project:
    name: str
    # None: no repository; the steps run in a directory of the cell's own.
    revision: str | None
    steps: tuple[Step | EngineStep, ...]


def stdout(ctx: Ctx) -> dict[str, object]:
    return {'stdout': ctx.normalized(ctx.run.out)}


def stderr(ctx: Ctx) -> dict[str, object]:
    return {'stderr': ctx.normalized(ctx.run.err)}


def image(ref: str) -> Facts:
    def facts(ctx: Ctx) -> dict[str, object]:
        found = ctx.cell.engine.image(ref)
        if found is None:
            return {f'image {ref}': 'missing'}
        config = found.get('Config') or {}
        return {
            **{f'image.{k}': found.get(k) for k in ('Architecture', 'Os', 'Variant')},
            **{f'image.Config.{k}': config.get(k) for k in CONFIG_FIELDS},
            'image.RepoTags': sorted(found.get('RepoTags') or []),
            'image.RootFS.Layers': len((found.get('RootFS') or {}).get('Layers') or []),
        }
    return facts


def iidfile_names(ref: str) -> Facts:
    def facts(ctx: Ctx) -> dict[str, object]:
        path = ctx.art / 'iid'
        if not path.is_file():
            return {'iidfile': 'missing'}
        found = ctx.cell.engine.image(path.read_text().strip())
        return {'iidfile names the tagged image': found is not None and ref in (found.get('RepoTags') or [])}
    return facts


def metadata_keys(ctx: Ctx) -> dict[str, object]:
    path = ctx.art / 'metadata.json'
    return {'metadata-file keys': sorted(json.loads(path.read_text())) if path.is_file() else 'missing'}


def elf(rel: str) -> Facts:
    def facts(ctx: Ctx) -> dict[str, object]:
        path = ctx.clone / rel
        if not path.is_file():
            return {rel: 'missing'}
        with path.open('rb') as f:
            head = f.read(20)
        if head[:4] != b'\x7fELF':
            return {rel: 'not ELF'}
        machine = int.from_bytes(head[18:20], 'little')
        return {f'{rel} ELF machine': ELF_MACHINES.get(machine, machine)}
    return facts


def archive(rel: str) -> Facts:
    def facts(ctx: Ctx) -> dict[str, object]:
        path = ctx.clone / rel
        if not path.is_file():
            return {rel: 'missing'}
        with tarfile.open(path) as tar:
            members = {m.name: m for m in tar.getmembers() if m.isfile()}

            def read(name: str) -> bytes:
                return tar.extractfile(members[name]).read()

            def intact(name: str) -> bool:
                digest = hashlib.sha256()
                with tar.extractfile(members[name]) as f:
                    for chunk in iter(lambda: f.read(1 << 20), b''):
                        digest.update(chunk)
                return digest.hexdigest() == name.rsplit('/', 1)[1]

            blobs = [n for n in members if n.startswith('blobs/sha256/')]
            manifest = json.loads(read('manifest.json'))
            config = json.loads(read(manifest[0]['Config']))
            index = json.loads(read('index.json'))
            return {
                'archive files': sorted(n for n in members if not n.startswith('blobs/')),
                'archive blobs intact': all(intact(n) for n in blobs),
                'archive RepoTags': [m.get('RepoTags') for m in manifest],
                'archive layers': [len(m.get('Layers') or []) for m in manifest],
                'archive config': {k: (config.get('config') or {}).get(k) for k in ('Entrypoint', 'Cmd', 'Env', 'User', 'WorkingDir')},
                'archive platform': f"{config.get('os')}/{config.get('architecture')}",
                'archive index annotations': [m.get('annotations') for m in index.get('manifests') or []],
            }
    return facts


def tags(ref: str) -> Facts:
    def facts(ctx: Ctx) -> dict[str, object]:
        found = ctx.cell.engine.image(ref)
        return {f'image {ref} tags': 'missing' if found is None else sorted(found.get('RepoTags') or [])}
    return facts


def containers(label: str) -> Facts:
    """Each labelled container's state, restart policy and restart count,
    by name."""
    def facts(ctx: Ctx) -> dict[str, object]:
        found = {}
        for c in ctx.cell.engine.containers(label):
            i = ctx.cell.engine.inspect(c['Id'])
            state = i.get('State') or {}
            found[i['Name'].lstrip('/')] = {'Status': state.get('Status'), 'ExitCode': state.get('ExitCode'), 'RestartCount': i.get('RestartCount'),
                                            'RestartPolicy': ((i.get('HostConfig') or {}).get('RestartPolicy') or {}).get('Name')}
        return {'containers': dict(sorted(found.items()))}
    return facts


KACHE_TAG = 'kache-builder:aarch64-unknown-linux-musl'
KACHE_RUN = f'docker run --rm --init -e CI -v "$PWD:/kache" -w /kache {KACHE_TAG}'
TINYLAND_TAG = 'bctl/ref-alpine-tinyland:latest'
BCTL_TAG = 'bctl/ref-alpine-chromium:latest'
BCTL_ARCHIVE = '.work/images/ref-alpine-chromium.tar'

LC_IMAGE = 'c11lc/alpine:1'
LC_LABEL = 'c11.lifecycle=1'
LC_PORT = 47181


def lc_loop(code: int) -> str:
    """A program that says it started, then ends with CODE on SIGTERM."""
    return f"sh -c 'echo started; trap \"exit {code}\" TERM; while :; do sleep 1; done'"


LC_SHOW = 'show() { echo "== $*"; "$@" 2>&1; echo "-- exit $?"; }; '
LC_STATE = LC_SHOW + '; '.join([
    f"show sh -c \"docker ps -a --filter label={LC_LABEL} --format '{{{{.Names}}}} {{{{.State}}}}' | sort\"",
    f'show docker run --rm -v lc-data:/data {LC_IMAGE} cat /data/f',
    "show docker network inspect lc-net --format '{{range .IPAM.Config}}{{.Subnet}}{{end}}'",
    "show docker inspect lc-unless --format '{{(index .NetworkSettings.Networks \"lc-net\").IPAddress}}'",
    'show docker port lc-unless',
    'show docker logs lc-always',
    "show docker compose -p lc ps --format '{{.Service}} {{.State}}'",
    f"show sh -c \"docker volume ls --filter label={LC_LABEL} --format '{{{{.Name}}}}'; docker network ls --filter label={LC_LABEL} --format '{{{{.Name}}}}'\"",
    "show sh -c \"sleep 1; docker events --since \\$(cat streams/t0) --until \\$(date +%s) --filter container=lc-always --format '{{.Action}}'\"",
])
LC_COMPOSE = f'''services:
  app:
    image: {LC_IMAGE}
    command: ["sh", "-c", "echo started; trap 'exit 0' TERM; while :; do sleep 1; done"]
    restart: unless-stopped
    labels: ["{LC_LABEL}"]
    volumes: ["cache:/cache"]
volumes:
  cache: {{}}
'''
LC_STREAMS = ('logs', 'wait', 'events')

PROJECTS = (
    Project('kache', '29d42b811f9417f4788b08b7c2179cd0dff206b6', (
        Step('image', f'docker buildx build --platform linux/arm64 --load --iidfile {{art}}/iid '
                      f'--metadata-file {{art}}/metadata.json --tag {KACHE_TAG} --file Dockerfile .',
             (image(KACHE_TAG), iidfile_names(KACHE_TAG), metadata_keys), timeout=5400),
        Step('init', f"docker run --rm --init {KACHE_TAG} sh -c 'cat /proc/1/comm; test $$ != 1 && echo the shell is not pid 1'",
             (stdout, stderr)),
        Step('make-build', f"{KACHE_RUN} sh -ec 'make build'", (stdout, stderr)),
        Step('smoke', f"{KACHE_RUN} sh -ec 'MUSL_TARGET=aarch64-unknown-linux-musl MUSL_BUILD_MODE=test "
                      f"musl-cargo build --quiet -p kache --bin kache --bin kache-engine && target/debug/kache --version'",
             (stdout, elf('target/debug/kache'), elf('target/debug/kache-engine')), timeout=5400),
    )),
    Project('bctl', '1f441d1859036a57aa6096b6de08ecfcdd8e555e', (
        Step('build-tinyland', 'sh images/build.sh ref-alpine-tinyland', (stdout, stderr, image(TINYLAND_TAG)), timeout=5400),
        Step('build-chromium', 'sh images/build.sh ref-alpine-chromium',
             (stdout, stderr, image(BCTL_TAG), archive(BCTL_ARCHIVE)), timeout=5400),
        Step('run', f'docker run --rm {BCTL_TAG}', (stdout, stderr)),
        Step('check', f'docker run --rm {BCTL_TAG} check', (stdout, stderr)),
        Step('contents', f"docker run --rm --entrypoint /bin/sh {BCTL_TAG} -c "
                         f"'id browser; stat -c \"%A %U %n\" /usr/local/bin/* /usr/lib/libudev.so.1; chromium --version'",
             (stdout,)),
        Step('load', f'docker rmi {BCTL_TAG} && docker load -i {BCTL_ARCHIVE} && docker run --rm {BCTL_TAG} check',
             (stdout, stderr, image(BCTL_TAG))),
    )),
    Project('lifecycle', None, (
        Step('image', f'docker pull -q public.ecr.aws/docker/library/alpine:3.22 >/dev/null && docker tag public.ecr.aws/docker/library/alpine:3.22 {LC_IMAGE}',
             (tags(LC_IMAGE),)),
        Step('setup', '; '.join([
            'set -e',
            f'docker volume create --label {LC_LABEL} lc-data >/dev/null',
            f"docker run --rm -v lc-data:/data {LC_IMAGE} sh -c 'echo kept > /data/f'",
            f'docker network create --label {LC_LABEL} --subnet 10.252.71.0/24 lc-net >/dev/null',
            f'docker run -d --name lc-always --label {LC_LABEL} --restart always {LC_IMAGE} {lc_loop(0)} >/dev/null',
            f'docker run -d --name lc-unless --label {LC_LABEL} --restart unless-stopped --network lc-net --ip 10.252.71.10 '
            f'-v lc-data:/data -p 127.0.0.1:{LC_PORT}:8080 {LC_IMAGE} {lc_loop(0)} >/dev/null',
            f'docker run -d --name lc-unless-stopped --label {LC_LABEL} --restart unless-stopped {LC_IMAGE} {lc_loop(0)} >/dev/null',
            'docker stop -t 5 lc-unless-stopped >/dev/null',
            f'docker run -d --name lc-onfail --label {LC_LABEL} --restart on-failure:3 {LC_IMAGE} {lc_loop(7)} >/dev/null',
            f'docker run -d --name lc-no --label {LC_LABEL} {LC_IMAGE} {lc_loop(0)} >/dev/null',
            f'docker create --name lc-created --label {LC_LABEL} {LC_IMAGE} true >/dev/null',
            f"docker run --name lc-exited --label {LC_LABEL} {LC_IMAGE} sh -c 'exit 3' || [ $? = 3 ]",
        ]) + f"\ncat > compose.yaml <<'EOF'\n{LC_COMPOSE}EOF\ndocker compose -p lc up -d --wait > compose-up.out 2>&1",
             (stdout, stderr, containers(LC_LABEL))),
        Step('streams', 'mkdir -p streams || exit; date +%s > streams/t0; echo $$ > streams/group; '
                        '( docker logs -f lc-always > streams/logs.out 2> streams/logs.err; echo $? > streams/logs.exit ) & '
                        '( docker wait lc-no > streams/wait.out 2> streams/wait.err; echo $? > streams/wait.exit ) & '
                        "( docker events --filter container=lc-always --format '{{.Action}}' > streams/events.out 2> streams/events.err; echo $? > streams/events.exit ) & "
                        'sleep 3'),
        EngineStep('stop', 'stop'),
        Step('down-ps', 'docker ps', (stdout, stderr)),
        Step('down-run', f'docker run --rm {LC_IMAGE} true', (stdout, stderr)),
        Step('down-logs', 'docker logs lc-always', (stdout, stderr)),
        Step('down-info', "docker info --format '{{.ServerVersion}}'", (stdout, stderr)),
        Step('down-version', "docker version --format '{{.Server.Version}}'", (stdout, stderr)),
        Step('down-login', 'echo pw | docker login -u c11 --password-stdin 127.0.0.1:9', (stdout, stderr)),
        Step('down-buildx', 'docker buildx ls', (stdout, stderr)),
        Step('down-compose', 'docker compose -p lc ps', (stdout, stderr)),
        Step('down-streams', 'i=0; while [ $i -lt 60 ] && ! { [ -f streams/logs.exit ] && [ -f streams/wait.exit ] && [ -f streams/events.exit ]; }; do sleep 1; i=$((i + 1)); done; '
                             'kill -TERM -- "-$(cat streams/group)" 2>/dev/null || :; '
                             + ' '.join(f'echo "== {s} exit $(cat streams/{s}.exit)"; cat streams/{s}.out; echo "-- stderr"; cat streams/{s}.err;' for s in LC_STREAMS),
             (stdout,)),
        EngineStep('start', 'start', (containers(LC_LABEL),)),
        Step('after-start', LC_STATE, (stdout,)),
        Step('settled', 'sleep 10', (containers(LC_LABEL),)),
        EngineStep('restart', 'restart', (containers(LC_LABEL),)),
        Step('after-restart', 'sleep 10; ' + LC_STATE, (stdout, containers(LC_LABEL))),
        Step('cleanup', '; '.join([
            'docker compose -p lc down -v > compose-down.out 2>&1',
            f'docker rm -f $(docker ps -aq --filter label={LC_LABEL}) >/dev/null',
            'docker volume rm lc-data >/dev/null',
            'docker network rm lc-net >/dev/null',
            f'docker rmi {LC_IMAGE} >/dev/null',
        ])),
    )),
)


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as f:
        for chunk in iter(lambda: f.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


def write_json(path: Path, value: object) -> None:
    part = path.with_name(f'.{path.name}.part')
    try:
        part.write_text(json.dumps(value, indent=1) + '\n')
        part.replace(path)
    finally:
        part.unlink(missing_ok=True)


def install_plugins(dest: Path) -> Path:
    key = (platform.system(), platform.machine())
    pins, releases = plugins_build.PINS[key], plugins_build.RELEASES[key]
    dest.mkdir(parents=True, exist_ok=True)
    for name, pinned in sorted(pins.items()):
        path = dest / name
        if path.is_file() and sha256(path) == pinned:
            continue
        part = dest / f'.{name}.part'
        try:
            subprocess.run(['curl', '-fsSLo', str(part), releases[name]], check=True)
            if (got := sha256(part)) != pinned:
                raise SystemExit(f'{releases[name]}: sha256 {got}, pinned {pinned}')
            part.chmod(0o755)
            part.replace(path)
        finally:
            part.unlink(missing_ok=True)
    return dest


def profile(allowed: list[Path]) -> str:
    home = USER_HOME
    allow = ' '.join(f'(literal "{p}")' for p in allowed)
    # sandbox-exec applies the last rule that matches, so the cell's own
    # executables are allowed after every docker is refused.
    return f'''(version 1)
(allow default)
(deny process-exec* (regex #"/docker$") (regex #"/docker-credential-[^/]*$") (regex #"/(dockerd|containerd|docker-proxy|docker-init)$"))
(allow process-exec* {allow})
(deny network-outbound (literal "/var/run/docker.sock") (literal "/private/var/run/docker.sock") (subpath "{home}/.orbstack") (subpath "{home}/Library/Group Containers/HUAQ24HBR6.dev.orbstack"))
(deny file-read* file-write* (subpath "{home}/.docker") (subpath "{home}/.orbstack") (subpath "{home}/.local/share/ctrs"))
(deny file-write* (subpath "{home}/Library/Keychains"))
'''


class Cell:
    def __init__(self, name: str, endpoint: Path, argv: list[str], work: Path, plugins: Path):
        self.name = name
        self.endpoint = endpoint
        self.engine = plugins_build.Engine(endpoint)
        self.root = work / name
        self.home = self.root / 'home'
        self.config = self.home / '.docker'
        self.bin = self.root / 'bin'
        self.src = self.root / 'src'
        shutil.rmtree(self.root, ignore_errors=True)
        for d in (self.config / 'cli-plugins', self.bin, self.src):
            d.mkdir(parents=True)
        (self.config / 'config.json').write_text('{}\n')
        for plugin in sorted(plugins.iterdir()):
            shutil.copy2(plugin, self.config / 'cli-plugins' / plugin.name)
        shim = self.bin / 'docker'
        shim.write_text(f'#!/bin/sh\nexec {shlex.join(argv)} "$@"\n')
        shim.chmod(0o755)
        program = Path(argv[0])
        self.sandbox: list[str] = []
        if MACOS:
            sandbox = self.root / 'profile.sb'
            sandbox.write_text(profile(sorted({shim.resolve(), program, program.resolve()})))
            self.sandbox = ['/usr/bin/sandbox-exec', '-f', str(sandbox)]
        self.tmp = scratch.Short(f'c5b{name[:3]}')

    def env(self) -> dict[str, str]:
        return {
            'HOME': str(self.home),
            'PATH': f'{self.bin}:{SYSTEM_PATH}',
            'TMPDIR': str(self.tmp.path),
            'DOCKER_CONFIG': str(self.config),
            'DOCKER_HOST': f'unix://{self.endpoint}',
            'LANG': 'C',
        }

    def clone(self, sources: Path, project: str, revision: str) -> Path:
        dest = self.src / project
        subprocess.run(['git', 'clone', '--quiet', '--local', '--no-checkout', str(sources / project), str(dest)], check=True)
        subprocess.run(['git', '-C', str(dest), '-c', 'advice.detachedHead=false', 'checkout', '--quiet', '--detach', revision], check=True)
        return dest.resolve()

    def run(self, command: str, cwd: Path, art: Path, timeout: float) -> Run:
        start = time.monotonic()
        with (art / 'out').open('wb') as out, (art / 'err').open('wb') as err:
            p = subprocess.Popen([*self.sandbox, '/bin/sh', '-c', command],
                                 cwd=cwd, env=self.env(), stdin=subprocess.DEVNULL, stdout=out, stderr=err,
                                 start_new_session=True)
            try:
                code = p.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                code = None
            finally:
                if p.returncode is None:
                    stop(p)
        return Run(code, (art / 'out').read_text(errors='replace'), (art / 'err').read_text(errors='replace'),
                   round(time.monotonic() - start, 1))


    def answers(self) -> bool:
        try:
            self.engine.version()
            return True
        except (OSError, ValueError, http.client.HTTPException):
            return False

    def control(self, command: str, action: str, art: Path) -> Run:
        start = time.monotonic()
        with (art / 'out').open('wb') as out, (art / 'err').open('wb') as err:
            try:
                code: int | None = subprocess.run(['/bin/sh', '-c', command, 'engine-control', action], stdin=subprocess.DEVNULL,
                                                  stdout=out, stderr=err, timeout=ENGINE_WAIT, check=False).returncode
            except subprocess.TimeoutExpired:
                code = None
        deadline = time.monotonic() + ENGINE_WAIT
        while code is not None and self.answers() != (action != 'stop'):
            if time.monotonic() > deadline:
                code = None
            time.sleep(0.5)
        return Run(code, (art / 'out').read_text(errors='replace'), (art / 'err').read_text(errors='replace'),
                   round(time.monotonic() - start, 1))


def stop(p: subprocess.Popen) -> None:
    os.killpg(p.pid, signal.SIGINT)
    try:
        p.wait(timeout=STOP_GRACE)
    except subprocess.TimeoutExpired:
        pass
    finally:
        if p.returncode is None:
            os.killpg(p.pid, signal.SIGKILL)
            p.wait()


def run_cell(cell: Cell, sources: Path, project: Project, revision: str | None, results: Path, control: str | None) -> None:
    if revision is None:
        clone = cell.root / project.name
        clone.mkdir()
    else:
        clone = cell.clone(sources, project.name, revision)
    for step in project.steps:
        art = results / project.name / step.name / cell.name
        shutil.rmtree(art, ignore_errors=True)
        art.mkdir(parents=True)
        if isinstance(step, EngineStep):
            assert control is not None, 'main refuses engine steps without --engine-control'
            command = f'engine {step.action}'
            run = cell.control(control, step.action, art)
        else:
            command = step.command.replace('{art}', shlex.quote(str(art)))
            run = cell.run(command, clone, art, step.timeout)
        ctx = Ctx(cell, clone, art, run)
        facts: dict[str, object] = {'exit': 'timeout' if run.code is None else run.code}
        for fn in step.facts:
            try:
                facts |= fn(ctx)
            except Exception as e:
                facts[f'{getattr(fn, "__qualname__", fn)} failed'] = f'{type(e).__name__}: {e}'
        write_json(art / 'facts.json', {'command': command, 'seconds': run.seconds, 'facts': facts})
        print(f'{project.name}/{step.name} {cell.name}: exit {facts["exit"]} in {run.seconds} s', file=sys.stderr, flush=True)


def compare(projects: list[Project], results: Path) -> tuple[list[dict], bool]:
    rows, agree = [], True
    for project in projects:
        for step in project.steps:
            cells = {}
            for name in CELLS:
                path = results / project.name / step.name / name / 'facts.json'
                if path.is_file():
                    cells[name] = json.loads(path.read_text())
            row = {'project': project.name, 'step': step.name,
                   **{f'{name} exit': cells[name]['facts']['exit'] if name in cells else 'not run' for name in CELLS},
                   **{f'{name} s': cells[name]['seconds'] if name in cells else '' for name in CELLS}}
            if len(cells) < len(CELLS):
                row['result'], row['differences'] = 'incomplete', {}
                agree = False
            else:
                a, b = (cells[name]['facts'] for name in CELLS)
                row['differences'] = {k: {'ctrs': a.get(k), 'reference': b.get(k)} for k in sorted(a.keys() | b.keys()) if a.get(k) != b.get(k)}
                row['result'] = 'differs' if row['differences'] else 'same'
                agree &= not row['differences']
            rows.append(row)
    return rows, agree


def table(rows: list[dict]) -> str:
    lines = ['| Project | Step | ctrs exit | reference exit | ctrs s | reference s | Result | Differing facts |',
             '| --- | --- | --- | --- | --- | --- | --- | --- |']
    for r in rows:
        lines.append(f"| {r['project']} | {r['step']} | {r['ctrs exit']} | {r['reference exit']} | {r['ctrs s']} | "
                     f"{r['reference s']} | {r['result']} | {', '.join(r['differences']) or '—'} |")
    for r in rows:
        for key, values in r['differences'].items():
            lines.append(f"\n{r['project']}/{r['step']} {key}:\n  ctrs:      {json.dumps(values['ctrs'])[:2000]}\n  reference: {json.dumps(values['reference'])[:2000]}")
    return '\n'.join(lines)


def unix(endpoint: str) -> Path:
    if not endpoint.startswith('unix://'):
        raise Usage(f'{endpoint}: use unix://PATH')
    return Path(endpoint.removeprefix('unix://'))


def docker_version(docker: Path) -> str:
    out = subprocess.run([str(docker), '--version'], capture_output=True, text=True, check=True,
                         env={'PATH': SYSTEM_PATH, 'HOME': '/nonexistent'}).stdout
    match = re.match(r'Docker version (\S+),', out)
    if not match:
        raise Usage(f'{docker}: unexpected --version output {out!r}')
    return match.group(1)


def main() -> int:
    parser = argparse.ArgumentParser(description='Run the owner projects\' Docker workflows in the ctrs and reference cells.')
    parser.add_argument('--ctrs', help='unix:// endpoint of the private ctrs engine, for the ctrs cell')
    parser.add_argument('--reference', help='unix:// endpoint of the reference Docker Engine, for the reference cell')
    parser.add_argument('--client', default=str(REPO / 'target/release/ctrs'), help='the ctrs binary, with its ctrs-client link beside it')
    parser.add_argument('--docker', default='/opt/homebrew/bin/docker', help=f'the Docker CLI {plugins_build.ORACLE_VERSION}')
    parser.add_argument('--work', default=str(REPO / '.work/trial'), help='clones, homes and results; the devbox mounts it at this path')
    parser.add_argument('--sources', default=str(USER_HOME / 'repos'), help='the directory holding a checkout of each project, cloned with --local')
    parser.add_argument('--project', action='append', choices=[p.name for p in PROJECTS])
    parser.add_argument('--cell', action='append', choices=CELLS)
    parser.add_argument('--rev', action='append', default=[], metavar='NAME=REV')
    parser.add_argument('--engine-control', action='append', default=[], metavar='CELL=COMMAND',
                        help='a shell command that stops, starts or restarts the cell\'s engine, given the action as $1; the lifecycle project needs it')
    args = parser.parse_args()
    selected = [c for c in CELLS if not args.cell or c in args.cell]
    work = Path(args.work).resolve()
    try:
        if (platform.system(), platform.machine()) not in PLATFORMS:
            raise Usage('the trial runs on Apple silicon macOS and arm64 Linux, the platforms of the pinned plugins')
        given = {'ctrs': args.ctrs, 'reference': args.reference}
        if missing := [name for name in selected if not given[name]]:
            raise Usage(f'the {" and ".join(missing)} cell needs --{" and --".join(missing)}')
        endpoint = {name: unix(given[name]) for name in selected}
        revisions = dict(r.split('=', 1) for r in args.rev)
        if unknown := revisions.keys() - {p.name for p in PROJECTS}:
            raise Usage(f'--rev names no project: {", ".join(sorted(unknown))}')
        controls = dict(c.split('=', 1) for c in args.engine_control)
        if unknown := controls.keys() - set(CELLS):
            raise Usage(f'--engine-control names no cell: {", ".join(sorted(unknown))}')
        projects = [p for p in PROJECTS if not args.project or p.name in args.project]
        for project in projects:
            if any(isinstance(step, EngineStep) for step in project.steps) and (missing := [c for c in selected if c not in controls]):
                raise Usage(f'the {project.name} project stops and starts engines: give --engine-control for {", ".join(missing)}')
        client, docker = Path(args.client).resolve(), Path(args.docker)
        if 'reference' in selected and (version := docker_version(docker)) != plugins_build.ORACLE_VERSION:
            raise Usage(f'{docker} is Docker CLI {version}; the trial needs {plugins_build.ORACLE_VERSION}')
        if 'ctrs' in selected and not (client.parent / 'ctrs-client').exists():
            raise Usage(f'{client.parent / "ctrs-client"} is missing; `cargo xtask host` makes it')
        if not MACOS and 'ctrs' in selected and (found := [f for f in plugins_build.docker_on_linux() if not Path(f).is_relative_to(work / 'ctrs')]):
            raise Usage(f'Docker is on this host ({", ".join(found)}); on Linux the ctrs cell runs where it is not, and the reference cell on another host')
    except Usage as e:
        print(f'trial.py: {e}', file=sys.stderr)
        return 2
    engines = {}
    for name, path in endpoint.items():
        try:
            engines[name] = plugins_build.Engine(path).version()
        except OSError as e:
            print(f'trial.py: the {name} engine at unix://{path} does not answer: {e}', file=sys.stderr)
            return 1
    if 'ctrs' in engines and (engines['ctrs'].get('Platform') or {}).get('Name') != 'Ctrs':
        raise SystemExit(f'{args.ctrs} is not a ctrs engine: {engines["ctrs"].get("Platform")}')
    if 'reference' in engines and engines['reference'].get('Version') != REFERENCE_ENGINE:
        raise SystemExit(f'{args.reference} is Docker Engine {engines["reference"].get("Version")}; the trial needs {REFERENCE_ENGINE}')
    results = work / 'results'
    plugins = install_plugins(work / 'plugins')
    argv = {'ctrs': [str(client), 'client'], 'reference': [str(docker)]}
    cells = [Cell(name, endpoint[name], argv[name], work, plugins) for name in selected]
    try:
        for project in projects:
            for cell in cells:
                run_cell(cell, Path(args.sources), project, revisions.get(project.name, project.revision), results, controls.get(cell.name))
    finally:
        for cell in cells:
            cell.tmp.close()
    rows, agree = compare(projects, results)
    identity = {
        **({'client': {'path': str(client), 'sha256': sha256(client)}} if 'ctrs' in selected else {}),
        **({'docker': {'path': str(docker.resolve()), 'version': plugins_build.ORACLE_VERSION, 'sha256': sha256(docker.resolve())}} if 'reference' in selected else {}),
        'platform': f'{platform.system()} {platform.machine()} {platform.release()}',
        'plugins': {p.name: sha256(p) for p in sorted(plugins.iterdir())},
        'engines': {name: {k: v.get(k) for k in ('Version', 'ApiVersion', 'Os', 'Arch', 'KernelVersion')} for name, v in engines.items()},
        'projects': {p.name: revisions.get(p.name, p.revision) for p in projects},
    }
    write_json(work / 'results.json', {'identity': identity, 'steps': rows})
    print(table(rows))
    return 0 if agree else 1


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
        print(f'trial.py: stopped by {signal.Signals(e.signum).name}; the running step got SIGINT (SIGKILL after {STOP_GRACE:.0f} s), its clones and results are kept', file=sys.stderr)
        signal.signal(e.signum, signal.SIG_DFL)
        os.kill(os.getpid(), e.signum)
