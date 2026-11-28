"""Shared harness for the engine qualification suites.

The suites drive real clients (the docker CLI, Compose, Testcontainers, the
Dev Containers CLI) against the engine named by DOCKER_HOST and check each
operation's observable effect. They never pick an endpoint themselves: an
unset DOCKER_HOST is refused, DOCKER_CONTEXT is removed, and every resource
a suite creates carries its run prefix, so cleanup never reaches the
user's own.
"""
import json
import os
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]

ALPINE = os.environ.get('QUALIFY_ALPINE', 'public.ecr.aws/docker/library/alpine:3.22')
REDIS = os.environ.get('QUALIFY_REDIS', 'public.ecr.aws/docker/library/redis:7-alpine')


def client_env() -> dict[str, str]:
    if not os.environ.get('DOCKER_HOST'):
        raise SystemExit('set DOCKER_HOST to the engine under test; the suites never use a docker context')
    env = dict(os.environ)
    env.pop('DOCKER_CONTEXT', None)
    env.pop('DOCKER_DEFAULT_PLATFORM', None)
    return env


ENV: dict[str, str] = {}


class Result:
    def __init__(self, code: int, out: str):
        self.code = code
        self.out = out

    @property
    def ok(self) -> bool:
        return self.code == 0

    def __repr__(self) -> str:
        return f'exit {self.code}: {self.out.strip()[-900:]}'


def run(args: Sequence[str], timeout: float = 120, cwd: Path | None = None, stdin: bytes | None = None,
        env: Mapping[str, str] | None = None) -> Result:
    """Runs a command with stdout and stderr merged; a timeout is exit 124."""
    merged = dict(ENV)
    merged.update(env or {})
    try:
        p = subprocess.run(list(args), cwd=cwd, env=merged, input=stdin, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        out = (e.stdout or b'') + (e.stderr or b'')
        return Result(124, out.decode(errors='replace') + f'\n[timed out after {timeout}s]')
    return Result(p.returncode, (p.stdout + p.stderr).decode(errors='replace'))


def docker(*args: str, timeout: float = 120, cwd: Path | None = None, stdin: bytes | None = None,
           env: Mapping[str, str] | None = None) -> Result:
    return run(['docker', *args], timeout=timeout, cwd=cwd, stdin=stdin, env=env)


def shell(command: str, timeout: float = 300) -> Result:
    """An operator-supplied command such as ENGINE_STOP or ENGINE_START."""
    return run(['sh', '-c', command], timeout=timeout)


def inspect(ref: str) -> dict | None:
    r = docker('inspect', ref)
    if not r.ok:
        return None
    return json.loads(r.out)[0]


def eventually(predicate: Callable[[], object], seconds: float, interval: float = 0.5) -> object:
    deadline = time.monotonic() + seconds
    while True:
        value = predicate()
        if value or time.monotonic() >= deadline:
            return value
        time.sleep(interval)


class Background:
    """A client process the suite starts, owns and always stops."""

    def __init__(self, args: Sequence[str], log: Path, cwd: Path | None = None, env: Mapping[str, str] | None = None):
        merged = dict(ENV)
        merged.update(env or {})
        self.log = log
        self._out = log.open('wb')
        self.proc = subprocess.Popen(list(args), cwd=cwd, env=merged, stdout=self._out, stderr=subprocess.STDOUT,
                                     stdin=subprocess.DEVNULL, start_new_session=True)

    def text(self) -> str:
        return self.log.read_text(errors='replace')

    def signal(self, sig: int) -> None:
        if self.proc.poll() is None:
            os.killpg(self.proc.pid, sig)

    def wait(self, seconds: float) -> int | None:
        try:
            return self.proc.wait(seconds)
        except subprocess.TimeoutExpired:
            return None

    def stop(self) -> None:
        try:
            if self.proc.poll() is None:
                self.signal(signal.SIGTERM)
                if self.wait(15) is None:
                    self.signal(signal.SIGKILL)
                    self.proc.wait()
        finally:
            self._out.close()


class Suite:
    def __init__(self, name: str):
        ENV.clear()
        ENV.update(client_env())
        self.name = name
        self.passed = 0
        self.failed: list[str] = []
        self.skipped = 0
        self.prefix = f'd3q{os.getpid()}'
        scratch_root = Path(os.environ.get('TMPDIR') or REPO / '.work/tmp').resolve()
        scratch_root.mkdir(parents=True, exist_ok=True)
        self.scratch = Path(tempfile.mkdtemp(prefix=f'{name}-', dir=scratch_root)).resolve()

    def identities(self) -> None:
        print(f'== {self.name}: identities')
        for args in (
            ['version', '--format', 'client: docker {{.Client.Version}} (API {{.Client.APIVersion}}); '
             'server: {{.Server.Platform.Name}} {{.Server.Version}} (API {{.Server.APIVersion}}, {{.Server.Os}}/{{.Server.Arch}})'],
            ['info', '--format', 'engine: {{.OperatingSystem}}, kernel {{.KernelVersion}}, storage {{.Driver}} {{.DriverStatus}}, '
             '{{.NCPU}} CPUs, {{.MemTotal}} bytes'],
            ['compose', 'version'],
            ['buildx', 'version'],
        ):
            print('  ' + docker(*args).out.strip())
        print(f'  DOCKER_HOST={ENV["DOCKER_HOST"]}')
        print(f'  scratch={self.scratch}', flush=True)

    def section(self, title: str) -> None:
        print(f'\n== {title}', flush=True)

    def check(self, name: str, ok: object, detail: object = '') -> bool:
        if ok:
            self.passed += 1
        else:
            self.failed.append(name)
            print(f'  FAIL {name}')
            for line in str(detail).strip().splitlines()[-14:]:
                print(f'    {line}')
        sys.stdout.flush()
        return bool(ok)

    def expect_ok(self, name: str, result: Result) -> bool:
        return self.check(name, result.ok, repr(result))

    def expect_out(self, name: str, want: str, result: Result) -> bool:
        return self.check(name, result.ok and want in result.out, f'want {want!r}; {result!r}')

    def expect_equal(self, name: str, want: object, got: object) -> bool:
        return self.check(name, want == got, f'want {want!r}\ngot  {got!r}')

    def expect_code(self, name: str, want: int, result: Result) -> bool:
        return self.check(name, result.code == want, f'want exit {want}; {result!r}')

    def expect_failure(self, name: str, result: Result, mentions: str = '') -> bool:
        return self.check(name, result.code not in (0, 124) and mentions in result.out,
                          f'want a failure mentioning {mentions!r}; {result!r}')

    def skip(self, name: str, reason: str) -> None:
        self.skipped += 1
        print(f'  SKIP {name} ({reason})', flush=True)

    def write(self, rel: str, text: str, mode: int | None = None) -> Path:
        path = self.scratch / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        if mode is not None:
            path.chmod(mode)
        return path

    def finish(self) -> int:
        print(f'\n{self.passed} passed, {len(self.failed)} failed, {self.skipped} skipped')
        for name in self.failed:
            print(f'  failed: {name}')
        return 0 if not self.failed else 1


class Interrupted(BaseException):
    def __init__(self, signum: int):
        super().__init__(signum)
        self.signum = signum


def _interrupted(signum: int, _frame: object) -> None:
    raise Interrupted(signum)


def run_main(main: Callable[[], int]) -> int:
    """Runs a suite so that INT or TERM unwinds its cleanup, then dies by that signal."""
    signal.signal(signal.SIGINT, _interrupted)
    signal.signal(signal.SIGTERM, _interrupted)
    try:
        return main()
    except Interrupted as e:
        print(f'interrupted by signal {e.signum}; the resources this run created were removed', file=sys.stderr, flush=True)
        signal.signal(e.signum, signal.SIG_DFL)
        os.kill(os.getpid(), e.signum)
        raise


def project_resources(project: str) -> list[str]:
    """Containers, networks and volumes that carry a Compose project's label."""
    label = f'label=com.docker.compose.project={project}'
    found = []
    for kind, args in (('container', ['ps', '-aq', '--filter', label]),
                       ('network', ['network', 'ls', '-q', '--filter', label]),
                       ('volume', ['volume', 'ls', '-q', '--filter', label])):
        r = docker(*args)
        if not r.ok:
            found.append(f'{kind}: listing failed: {r!r}')
            continue
        found += [f'{kind} {line}' for line in r.out.split()]
    return found


def untruthful(container_ids: Sequence[str]) -> list[str]:
    """The containers whose reported Running state disagrees with an exec into them."""
    wrong = []
    for cid in container_ids:
        info = inspect(cid)
        if info is None:
            continue
        running = info['State']['Running']
        live = docker('exec', cid, 'true', timeout=30).ok
        if running != live:
            wrong.append(f'{info["Name"]}: reported running={running}, exec works={live}')
    return wrong
