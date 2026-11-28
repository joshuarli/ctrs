#!/usr/bin/env python3
"""Compose qualification matrix: the real Compose client against one engine.

Each case checks the effect an operation must have, not that it returned:
health and job ordering, exit codes, recreation, scaling, profiles, file
secrets and configs, develop.watch, external resources and persistence,
interruption and engine restart, and the host-boundary contracts (API
readiness, stream close and error propagation, bind-source identity,
build-result locality, recovery truthfulness, scoped cleanup).

Environment:
  DOCKER_HOST     the engine under test (required; never a docker context)
  TMPDIR          scratch root; bind sources live here, so the engine must
                  see it at the same path
  ENGINE_STOP     command that stops the engine and returns when it is down
  ENGINE_START    command that starts it and returns when the API answers
  ENGINE_READY_PROBE
                  command run while ENGINE_START runs; prints
                  "ready-contract ok|FAIL ..." (default: tests/lib/api_ready.py
                  against DOCKER_HOST)
Without ENGINE_STOP/ENGINE_START the restart cases are skipped.

Usage: DOCKER_HOST=unix:///path/to.sock tests/compose.py [CASE...]
"""
import os
import re
import signal
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent / 'lib'))
from qualify import (ALPINE, REDIS, REPO, Background, Result, Suite, docker, eventually, inspect,  # noqa: E402
                     project_resources, run_main, shell, untruthful)

STOP = os.environ.get('ENGINE_STOP', '')
START = os.environ.get('ENGINE_START', '')
PROBE = os.environ.get('ENGINE_READY_PROBE', '')

HEALTHY_DOCKERFILE = '''ARG BASE
FROM ${BASE}
COPY marker /marker
RUN echo "built-$(cat /marker)" > /built
HEALTHCHECK --interval=1s --timeout=2s --retries=60 CMD test -f /tmp/ready
CMD ["sh", "-c", "sleep 3; touch /tmp/ready; exec sleep 3600"]
'''


class Compose:
    def __init__(self, suite: Suite, case: str, files: dict[str, str]):
        self.suite = suite
        self.project = f'{suite.prefix}-{case}'
        self.dir = suite.scratch / case
        for rel, text in files.items():
            suite.write(f'{case}/{rel}', text)

    def __call__(self, *args: str, timeout: float = 180, env: dict[str, str] | None = None,
                 stdin: bytes | None = None) -> Result:
        return docker('compose', '-p', self.project, *args, cwd=self.dir, timeout=timeout, env=env, stdin=stdin)

    def background(self, *args: str, log: str, env: dict[str, str] | None = None) -> Background:
        return Background(['docker', 'compose', '-p', self.project, *args], self.dir / log, cwd=self.dir, env=env)

    def ids(self, service: str = '', all_states: bool = True) -> list[str]:
        args = ['ps', '-q'] + (['-a'] if all_states else []) + ([service] if service else [])
        r = self(*args)
        return r.out.split() if r.ok else []

    def one(self, service: str) -> str:
        ids = self.ids(service)
        return ids[0] if len(ids) == 1 else ''

    def exec(self, service: str, *cmd: str, timeout: float = 60) -> Result:
        return self('exec', '-T', service, *cmd, timeout=timeout)

    def down(self) -> Result:
        return self('down', '-v', '--remove-orphans', '-t', '1', timeout=180)


def state(cid: str) -> dict:
    info = inspect(cid)
    return info['State'] if info else {}


def image_id(ref: str) -> str:
    r = docker('image', 'inspect', '-f', '{{.Id}}', ref)
    return r.out.strip() if r.ok else ''


def restartable() -> bool:
    return bool(STOP and START)


def restart_engine(s: Suite, name: str) -> bool:
    """Stops and starts the engine; checks the readiness contract on the way up."""
    r = shell(STOP, timeout=180)
    if not s.check(f'{name}-engine-stopped', r.ok, repr(r)):
        return False
    probe_result: list[Result] = []
    command = PROBE or f'python3 {REPO}/tests/lib/api_ready.py {os.environ["DOCKER_HOST"]} 240'
    probe = threading.Thread(target=lambda: probe_result.append(shell(command, timeout=300)))
    probe.start()
    try:
        started = shell(START, timeout=300)
    finally:
        probe.join(320)
    s.check(f'{name}-engine-started', started.ok, repr(started))
    seen = probe_result[0] if probe_result else Result(124, 'readiness probe did not finish')
    print(f'  {name}: {seen.out.strip()}')
    s.check(f'{name}-api-ready-contract', 'ready-contract ok' in seen.out, repr(seen))
    return started.ok


def build_wait(s: Suite) -> None:
    s.section('up --build --wait, build-result locality')
    c = Compose(s, 'bw', {
        'marker': 'one\n',
        'Dockerfile': HEALTHY_DOCKERFILE,
        'compose.yaml': f'''services:
  api:
    build:
      context: .
      args: {{BASE: "{ALPINE}"}}
    image: {s.prefix}-bw-api:1
    stop_grace_period: 1s
''',
    })
    s.expect_ok('build-wait-up', c('up', '--build', '--wait', '-d', timeout=420))
    cid = c.one('api')
    st = state(cid)
    s.check('build-wait-healthy-on-return', st.get('Health', {}).get('Status') == 'healthy' and st.get('Running'), st)
    built = image_id(f'{s.prefix}-bw-api:1')
    info = inspect(cid) or {}
    s.check('build-result-in-local-store', built and info.get('Image') == built,
            f'image {built!r}, container image {info.get("Image")!r}')
    s.expect_out('build-context-content', 'built-one', c.exec('api', 'cat', '/built'))
    (c.dir / 'marker').write_text('two\n')
    s.expect_ok('build-wait-rebuild', c('up', '--build', '--wait', '-d', timeout=420))
    cid2 = c.one('api')
    s.check('rebuild-recreates', cid2 and cid2 != cid, f'{cid} -> {cid2}')
    s.expect_out('rebuild-new-content', 'built-two', c.exec('api', 'cat', '/built'))
    s.check('rebuild-new-image', image_id(f'{s.prefix}-bw-api:1') not in ('', built), 'image id unchanged')
    s.expect_ok('build-local-image-no-pull', c('up', '-d', '--no-build', '--pull', 'never', '--wait'))
    c('stop', '-t', '1')
    tagless = Compose(s, 'tagless', {
        'base/Dockerfile': f'FROM {ALPINE}\nRUN echo from-base > /base\n',
        'derived/Dockerfile': 'ARG BASE\nFROM ${BASE}\nRUN cat /base > /derived\n',
        'compose.yaml': '''services:
  base:
    build: ./base
    command: [sleep, "3600"]
    stop_grace_period: 1s
''',
    })
    s.expect_ok('build-default-name', tagless('build', timeout=420))
    default_name = f'{tagless.project}-base'
    s.check('build-default-name-normalized', image_id(f'{default_name}:latest') != '',
            docker('image', 'inspect', '-f', '{{.RepoTags}}', default_name))
    s.expect_ok('build-from-local-default-name', docker('build', '--build-arg', f'BASE={default_name}', '-t', f'{s.prefix}-derived:1',
                                                      str(tagless.dir / 'derived'), timeout=420))
    tagless.down()
    docker('rmi', f'{default_name}', f'{default_name}:latest', f'{s.prefix}-derived:1')


def wait_unhealthy(s: Suite) -> None:
    s.section('up --wait on an unhealthy service')
    c = Compose(s, 'sick', {'compose.yaml': f'''services:
  sick:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    healthcheck: {{test: ["CMD", "false"], interval: 1s, timeout: 1s, retries: 2}}
'''})
    s.expect_failure('wait-unhealthy-fails', c('up', '-d', '--wait', '--wait-timeout', '60', timeout=120), 'unhealthy')
    s.expect_equal('wait-unhealthy-status', 'unhealthy', state(c.one('sick')).get('Health', {}).get('Status'))
    c.down()


def dependencies(s: Suite) -> None:
    s.section('depends_on: service_healthy and service_completed_successfully')
    files = {'compose.yaml': f'''services:
  db:
    image: {ALPINE}
    command: ["sh", "-c", "sleep 2; echo ready > /shared/ready; exec sleep 3600"]
    stop_grace_period: 1s
    volumes: [shared:/shared]
    healthcheck: {{test: ["CMD", "test", "-f", "/shared/ready"], interval: 1s, retries: 60}}
  migrate:
    image: {ALPINE}
    command: ["sh", "-c", "test -f /shared/ready && echo migrated > /shared/migrated && exit ${{MIGRATE_EXIT:-0}}"]
    volumes: [shared:/shared]
    depends_on: {{db: {{condition: service_healthy}}}}
  app:
    image: {ALPINE}
    command: ["sh", "-c", "cat /shared/ready /shared/migrated > /shared/app-saw; exec sleep 3600"]
    stop_grace_period: 1s
    volumes: [shared:/shared]
    depends_on:
      db: {{condition: service_healthy}}
      migrate: {{condition: service_completed_successfully}}
volumes: {{shared: {{}}}}
'''}
    c = Compose(s, 'deps', files)
    s.expect_ok('deps-up', c('up', '-d', timeout=180))
    s.expect_out('deps-order-observed', 'ready\nmigrated', c.exec('app', 'cat', '/shared/app-saw'))
    s.expect_equal('deps-job-exit-0', 0, state(c.one('migrate')).get('ExitCode'))
    c.down()

    bad = Compose(s, 'depsfail', files)
    r = bad('up', '-d', timeout=180, env={'MIGRATE_EXIT': '3'})
    s.expect_failure('deps-failed-job-fails-up', r, 'exit 3')
    s.expect_equal('deps-failed-job-dependent-not-started', 'created', state(bad.one('app')).get('Status'))
    bad.down()

    sick = Compose(s, 'depssick', {'compose.yaml': f'''services:
  db:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    healthcheck: {{test: ["CMD", "false"], interval: 1s, timeout: 1s, retries: 2}}
  app:
    image: {ALPINE}
    command: [sleep, "3600"]
    depends_on: {{db: {{condition: service_healthy}}}}
'''})
    s.expect_failure('deps-unhealthy-fails-up', sick('up', '-d', timeout=180), 'unhealthy')
    s.expect_equal('deps-unhealthy-dependent-not-started', 'created', state(sick.one('app')).get('Status'))
    sick.down()


def exit_codes(s: Suite) -> None:
    s.section('exit-code propagation')
    c = Compose(s, 'exits', {'compose.yaml': f'''services:
  server:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
  job:
    image: {ALPINE}
    command: ["sh", "-c", "sleep 2; echo job-done; exit 7"]
'''})
    r = c('up', '--exit-code-from', 'job', timeout=180)
    s.expect_code('exit-code-from', 7, r)
    s.expect_equal('exit-code-from-stops-others', 'exited', state(c.one('server')).get('Status'))
    c.down()
    r = c('up', '--abort-on-container-exit', timeout=180)
    s.expect_code('abort-on-container-exit-code', 7, r)
    s.expect_equal('abort-on-container-exit-stops-others', 'exited', state(c.one('server')).get('Status'))
    since = str(int(time.time()) - 1)
    s.expect_code('run-rm-exit-code', 7, c('run', '--rm', 'job', timeout=120))
    time.sleep(1)
    events = docker('events', '--since', since, '--until', str(int(time.time()) + 1), '--filter', 'event=die',
                    '--filter', f'label=com.docker.compose.project={c.project}', '--format',
                    '{{.Actor.Attributes.exitCode}}', timeout=30)
    s.expect_out('run-die-event-exit-code', '7', events)
    s.expect_out('run-stdin-full-duplex', '3', c('run', '--rm', '-T', 'job', 'wc', '-l', stdin=b'a\nb\nc\n'))
    c.down()


def recreate(s: Suite) -> None:
    s.section('recreate and no-recreate on a config change')
    c = Compose(s, 'recreate', {'compose.yaml': f'''services:
  changed:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    environment: {{VERSION: "${{V}}"}}
  steady:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
'''})
    s.expect_ok('recreate-up', c('up', '-d', env={'V': '1'}))
    a1, b1 = c.one('changed'), c.one('steady')
    s.expect_ok('no-recreate-up', c('up', '-d', '--no-recreate', env={'V': '2'}))
    s.expect_equal('no-recreate-keeps-container', a1, c.one('changed'))
    s.expect_out('no-recreate-keeps-config', 'VERSION=1', c.exec('changed', 'env'))
    s.expect_ok('recreate-on-change-up', c('up', '-d', env={'V': '2'}))
    a2 = c.one('changed')
    s.check('recreate-on-change-new-container', a2 and a2 != a1, f'{a1} -> {a2}')
    s.expect_out('recreate-on-change-new-config', 'VERSION=2', c.exec('changed', 'env'))
    s.expect_equal('recreate-unchanged-service-kept', b1, c.one('steady'))
    s.expect_ok('force-recreate-up', c('up', '-d', '--force-recreate', 'steady', env={'V': '2'}))
    b2 = c.one('steady')
    s.check('force-recreate-new-container', b2 and b2 != b1, f'{b1} -> {b2}')
    c.down()


def scale(s: Suite) -> None:
    s.section('--scale')
    c = Compose(s, 'scale', {'compose.yaml': f'''services:
  web:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
  probe:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
'''})
    s.expect_ok('scale-up-3', c('up', '-d', '--scale', 'web=3'))
    ids = c.ids('web', all_states=False)
    s.expect_equal('scale-3-running', 3, len(ids))
    ips = set()
    for cid in ids:
        for net in ((inspect(cid) or {}).get('NetworkSettings', {}).get('Networks') or {}).values():
            if net.get('IPAddress'):
                ips.add(net['IPAddress'])
    lookup = c.exec('probe', 'nslookup', 'web')
    answers = set(re.findall(r'^Address:\s*(\d+\.\d+\.\d+\.\d+)\s*$', lookup.out, re.M))
    s.check('scale-dns-every-replica', len(ips) == 3 and answers == ips, f'container IPs {sorted(ips)}, DNS {sorted(answers)}; {lookup!r}')
    s.expect_ok('scale-down-1', c('up', '-d', '--scale', 'web=1'))
    left = c.ids('web')
    s.check('scale-down-removes', len(left) == 1 and left[0] in ids and all(inspect(i) is None for i in ids if i not in left),
            f'before {ids}, after {left}')
    c.down()


def profiles(s: Suite) -> None:
    s.section('profiles')
    c = Compose(s, 'profiles', {'compose.yaml': f'''services:
  base:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
  debug:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    profiles: [debug]
'''})
    service = lambda name: docker('ps', '-aq', '--filter', f'label=com.docker.compose.project={c.project}',
                                  '--filter', f'label=com.docker.compose.service={name}').out.split()
    s.expect_ok('profiles-up-default', c('up', '-d'))
    s.check('profiles-inactive-not-created', len(service('base')) == 1 and not service('debug'),
            f'base {service("base")}, debug {service("debug")}')
    s.expect_ok('profiles-up-with-profile', c('--profile', 'debug', 'up', '-d'))
    debug = service('debug')
    s.check('profiles-active-running', len(debug) == 1 and state(debug[0]).get('Running'), debug)
    c('--profile', 'debug', 'down', '-v', '-t', '1')


def secrets_configs(s: Suite) -> None:
    s.section('file secrets and configs')
    c = Compose(s, 'secrets', {'compose.yaml': f'''services:
  app:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    secrets: [token]
    configs:
      - source: appconf
        target: /etc/app.conf
secrets:
  token: {{file: ./secret.txt}}
configs:
  appconf: {{file: ./app.conf}}
'''})
    s.write('secrets/secret.txt', 's3cret\n', mode=0o600)
    s.write('secrets/app.conf', 'conf-v1\n', mode=0o644)
    s.expect_ok('secrets-file-up', c('up', '-d'))
    s.expect_out('secret-file-content', 's3cret', c.exec('app', 'cat', '/run/secrets/token'))
    s.expect_failure('secret-file-read-only', c.exec('app', 'sh', '-c', 'echo x > /run/secrets/token'))
    s.expect_out('config-file-content', 'conf-v1', c.exec('app', 'cat', '/etc/app.conf'))
    s.expect_failure('config-file-read-only', c.exec('app', 'sh', '-c', 'echo x > /etc/app.conf'))
    s.write('secrets/app.conf', 'conf-v2\n')
    s.check('config-file-live-edit', eventually(lambda: 'conf-v2' in c.exec('app', 'cat', '/etc/app.conf').out, 10),
            c.exec('app', 'cat', '/etc/app.conf'))
    modes = c.exec('app', 'stat', '-c', '%n %a %u:%g', '/run/secrets/token', '/etc/app.conf')
    print('  file modes: ' + ' | '.join(modes.out.strip().splitlines()))
    c.down()

    injected = Compose(s, 'injected', {'compose.yaml': f'''services:
  app:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    secrets: [envtoken]
    configs:
      - source: inline
        target: /etc/inline.conf
        mode: 0440
secrets:
  envtoken: {{environment: D3_TOKEN}}
configs:
  inline: {{content: "inline-v1"}}
'''})
    s.expect_ok('secrets-injected-up', injected('up', '-d', env={'D3_TOKEN': 'from-env'}))
    s.expect_out('secret-env-content', 'from-env', injected.exec('app', 'cat', '/run/secrets/envtoken'))
    s.expect_out('config-content-inline', 'inline-v1', injected.exec('app', 'cat', '/etc/inline.conf'))
    s.expect_out('config-content-mode', '440', injected.exec('app', 'stat', '-c', '%a', '/etc/inline.conf'))
    modes = injected.exec('app', 'stat', '-c', '%n %a %u:%g', '/run/secrets/envtoken', '/etc/inline.conf')
    print('  injected modes: ' + ' | '.join(modes.out.strip().splitlines()))
    injected.down()


def watch(s: Suite) -> None:
    s.section('develop.watch: sync, sync+restart, rebuild')
    image = f'{s.prefix}-watch-dev:1'
    c = Compose(s, 'watch', {
        'Dockerfile': 'ARG BASE\nFROM ${BASE}\nCOPY src /app/src\nCOPY conf /app/conf\nCOPY build.txt /app/build.txt\nCMD ["sleep", "3600"]\n',
        'src/a.txt': 'v1\n',
        'src/b.txt': 'keep-until-deleted\n',
        'conf/app.conf': 'c1\n',
        'build.txt': 'b1\n',
        'compose.yaml': f'''services:
  dev:
    build:
      context: .
      args: {{BASE: "{ALPINE}"}}
    image: {image}
    stop_grace_period: 1s
    develop:
      watch:
        - action: sync
          path: ./src
          target: /app/src
        - action: sync+restart
          path: ./conf
          target: /app/conf
        - action: rebuild
          path: ./build.txt
''',
    })
    if not s.expect_ok('watch-up', c('up', '-d', '--build', '--wait', timeout=420)):
        c.down()
        return
    w = c.background('watch', '--no-up', log='watch.log')
    try:
        armed = eventually(lambda: w.proc.poll() is not None or 'atch enabled' in w.text(), 60)
        if not s.check('watch-armed', w.proc.poll() is None and armed, w.text()):
            return
        time.sleep(2)
        cat = lambda path: c.exec('dev', 'cat', path).out.strip()
        (c.dir / 'src/a.txt').write_text('v2\n')
        s.check('watch-sync-edit', eventually(lambda: cat('/app/src/a.txt') == 'v2', 30), cat('/app/src/a.txt'))
        tmp = c.dir / 'src/.a.txt.d3tmp'
        tmp.write_text('v3\n')
        os.replace(tmp, c.dir / 'src/a.txt')
        s.check('watch-sync-atomic-save', eventually(lambda: cat('/app/src/a.txt') == 'v3', 30), cat('/app/src/a.txt'))
        burst = c.dir / 'src/burst'
        burst.mkdir()
        for i in range(200):
            (burst / f'f{i}').write_text(f'{i}\n')
        count = lambda: c.exec('dev', 'sh', '-c', 'ls /app/src/burst | wc -l; cat /app/src/burst/f199').out.split()
        s.check('watch-sync-burst', eventually(lambda: count() == ['200', '199'], 60), count())
        (c.dir / 'src/b.txt').unlink()
        gone = lambda: not c.exec('dev', 'test', '-e', '/app/src/b.txt').ok
        s.check('watch-sync-delete', eventually(gone, 30), 'b.txt still in the container')
        cid = c.one('dev')
        started = state(cid).get('StartedAt')
        (c.dir / 'conf/app.conf').write_text('c2\n')
        restarted = lambda: c.one('dev') == cid and state(cid).get('StartedAt') != started and cat('/app/conf/app.conf') == 'c2'
        s.check('watch-sync-restart', eventually(restarted, 60),
                f'id {cid} -> {c.one("dev")}, started {started} -> {state(cid).get("StartedAt")}, conf {cat("/app/conf/app.conf")!r}')
        built = image_id(image)
        (c.dir / 'build.txt').write_text('b2\n')
        rebuilt = lambda: c.one('dev') not in ('', cid) and cat('/app/build.txt') == 'b2'
        s.check('watch-rebuild', eventually(rebuilt, 180), f'id {cid} -> {c.one("dev")}, build.txt {cat("/app/build.txt")!r}')
        s.check('watch-rebuild-new-image', image_id(image) not in ('', built), 'image unchanged')
        s.check('watch-still-running', w.proc.poll() is None, w.text())
    finally:
        w.stop()
        c.down()


def persistence(s: Suite, bw_dir: Path) -> None:
    s.section('external resources, persistence, recovery and scoped cleanup')
    p = s.prefix
    ext_net, ext_vol, loose = f'{p}-ext-net', f'{p}-ext-vol', f'{p}-loose'
    bystander = f'{p}-bystander'
    s.expect_ok('setup-external-network', docker('network', 'create', ext_net))
    s.expect_ok('setup-external-volume', docker('volume', 'create', ext_vol))
    s.expect_ok('setup-loose-volume', docker('volume', 'create', loose))
    s.expect_ok('setup-external-marker', docker('run', '--rm', '-v', f'{ext_vol}:/v', ALPINE, 'sh', '-c', 'echo ext > /v/marker'))
    s.expect_ok('setup-bystander', docker('run', '-d', '--name', bystander, ALPINE, 'sleep', '3600'))
    other = Compose(s, 'other', {'compose.yaml': f'''services:
  store:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    volumes: [data:/data]
volumes: {{data: {{}}}}
'''})
    c = Compose(s, 'persist', {'compose.yaml': f'''services:
  store:
    image: {REDIS}
    command: ["redis-server", "--appendonly", "yes"]
    volumes: [data:/data, ext:/ext]
    networks: [default, ext]
    healthcheck: {{test: ["CMD", "redis-cli", "ping"], interval: 1s, retries: 60}}
  kept:
    image: {ALPINE}
    command: [sleep, "3600"]
    restart: unless-stopped
    stop_grace_period: 1s
  plain:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
volumes:
  data: {{}}
  ext: {{external: true, name: {ext_vol}}}
networks:
  ext: {{external: true, name: {ext_net}}}
'''})
    try:
        s.expect_ok('other-project-up', other('up', '-d'))
        s.expect_ok('persist-up', c('up', '-d', '--wait', timeout=240))
        nets = (inspect(c.one('store')) or {}).get('NetworkSettings', {}).get('Networks') or {}
        s.check('external-network-attached', ext_net in nets, sorted(nets))
        s.expect_out('external-volume-content', 'ext', c.exec('store', 'cat', '/ext/marker'))
        s.expect_out('volume-write', 'OK', c.exec('store', 'sh', '-c', 'redis-cli set k v1 && redis-cli save'))
        s.expect_ok('persist-down-keeps-volumes', c('down', '-t', '1'))
        s.expect_ok('persist-up-again', c('up', '-d', '--wait', timeout=240))
        s.expect_out('named-volume-survives-down', 'v1', c.exec('store', 'redis-cli', 'get', 'k'))
        if restartable():
            if restart_engine(s, 'persist'):
                everyone = c.ids() + other.ids() + [bystander]
                wrong = untruthful(everyone)
                s.check('recovery-truthful', not wrong, '\n'.join(wrong))
                kept = c.one('kept')
                s.check('recovery-restart-policy-honored', state(kept).get('Running') and docker('exec', kept, 'true').ok,
                        state(kept))
                s.expect_ok('persist-up-after-restart', c('up', '-d', '--wait', timeout=240))
                s.expect_out('named-volume-survives-engine-restart', 'v1', c.exec('store', 'redis-cli', 'get', 'k'))
                s.check('build-result-survives-engine-restart', image_id(f'{p}-bw-api:1') != '', 'image gone')
                rebuild = docker('compose', '-p', f'{p}-bw', 'build', '--progress', 'plain', cwd=bw_dir, timeout=420)
                cached = re.search(r'RUN echo "built-.*\n(?:.*\n){0,3}?.*CACHED', rebuild.out)
                s.check('build-cache-survives-engine-restart', rebuild.ok and cached, repr(rebuild))
        else:
            s.skip('engine restart persistence and recovery', 'ENGINE_STOP/ENGINE_START not set')
        s.expect_ok('persist-down-v', c.down())
        s.check('down-v-removes-project-volume', docker('volume', 'inspect', f'{c.project}_data').code != 0, 'project volume still there')
        s.expect_ok('down-v-keeps-external-network', docker('network', 'inspect', ext_net))
        s.expect_out('down-v-keeps-external-volume', 'ext', docker('run', '--rm', '-v', f'{ext_vol}:/v', ALPINE, 'cat', '/v/marker'))
        s.check('down-v-keeps-other-project', other.ids() and docker('volume', 'inspect', f'{other.project}_data').ok,
                f'other project containers {other.ids()}')
        s.check('down-v-keeps-bystander', inspect(bystander) is not None, 'bystander removed')
        s.expect_ok('down-v-keeps-loose-volume', docker('volume', 'inspect', loose))
        s.check('down-v-leaves-no-project-resources', not project_resources(c.project), project_resources(c.project))
    finally:
        c.down()
        other.down()
        docker('rm', '-f', bystander)
        docker('volume', 'rm', ext_vol, loose)
        docker('network', 'rm', ext_net)


def interruption(s: Suite) -> None:
    s.section('client cancellation and engine restart during up')
    slow_compose = f'''services:
  slow:
    image: {ALPINE}
    command: ["sh", "-c", "sleep 15; touch /tmp/ok; exec sleep 3600"]
    stop_grace_period: 1s
    healthcheck: {{test: ["CMD", "test", "-f", "/tmp/ok"], interval: 1s, retries: 120}}
  after:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    depends_on: {{slow: {{condition: service_healthy}}}}
'''
    build = Compose(s, 'cancelbuild', {
        'Dockerfile': 'ARG BASE\nFROM ${BASE}\nARG SLEEP=0\nRUN sleep ${SLEEP} && echo slept-${SLEEP} > /slept\nCMD ["sleep", "3600"]\n',
        'compose.yaml': f'''services:
  svc:
    build:
      context: .
      args: {{BASE: "{ALPINE}", SLEEP: "${{SLEEP:-0}}"}}
    image: {s.prefix}-cancelbuild-svc:1
    stop_grace_period: 1s
''',
    })
    up = build.background('up', '--build', '-d', log='up.log', env={'SLEEP': '40'})
    try:
        eventually(lambda: 'sleep' in up.text() or up.proc.poll() is not None, 15)
        time.sleep(3)
        up.signal(signal.SIGINT)
        code = up.wait(60)
    finally:
        up.stop()
    s.check('cancel-build-client-exits', code not in (0, None), f'exit {code}\n{up.text()}')
    s.check('cancel-build-no-container', not build.ids(), build.ids())
    s.check('cancel-build-no-image', image_id(f'{s.prefix}-cancelbuild-svc:1') == '', 'image was created')
    s.expect_ok('cancel-build-then-build', build('up', '--build', '-d', env={'SLEEP': '1'}, timeout=420))
    s.expect_out('cancel-build-then-build-runs', 'slept-1', build.exec('svc', 'cat', '/slept'))
    build.down()
    s.check('cancel-build-cleaned', not project_resources(build.project), project_resources(build.project))

    for case, interrupt in (('cancelup', 'client'), ('restartup', 'engine')):
        if interrupt == 'engine' and not restartable():
            s.skip('engine restart during up', 'ENGINE_STOP/ENGINE_START not set')
            continue
        c = Compose(s, case, {'compose.yaml': slow_compose})
        up = c.background('up', '-d', '--wait', log='up.log')
        try:
            s.check(f'{case}-slow-started', eventually(lambda c=c: state(c.one('slow')).get('Running'), 60), up.text())
            if interrupt == 'client':
                up.signal(signal.SIGINT)
            else:
                restart_engine(s, case)
            code = up.wait(120)
        finally:
            up.stop()
        s.check(f'{case}-client-reports-failure', code not in (0, None), f'exit {code}\n{up.text()}')
        wrong = untruthful(c.ids())
        s.check(f'{case}-state-truthful', not wrong, '\n'.join(wrong))
        s.expect_ok(f'{case}-up-converges', c('up', '-d', '--wait', timeout=240))
        s.check(f'{case}-all-running', all(state(i).get('Running') for i in c.ids()) and len(c.ids()) == 2, c.ids())
        c.down()
        s.check(f'{case}-cleaned', not project_resources(c.project), project_resources(c.project))


def streams(s: Suite) -> None:
    s.section('stream, close and error propagation')
    c = Compose(s, 'streams', {
        'Dockerfile.bad': f'FROM {ALPINE}\nRUN echo failing-step && exit 9\n',
        'compose.yaml': f'''services:
  ticker:
    image: {ALPINE}
    command: ["sh", "-c", "for i in $$(seq 1 12); do echo tick-$$i; sleep 0.25; done"]
  broken:
    build: {{context: ., dockerfile: Dockerfile.bad}}
    image: {s.prefix}-streams-broken:1
  missing:
    image: {s.prefix}.invalid/none/such-image:1
''',
    })
    s.expect_ok('streams-create', c('create', 'ticker'))
    cid = c.one('ticker')
    docker('start', cid)
    follow = docker('logs', '-f', cid, timeout=60)
    ticks = re.findall(r'tick-(\d+)', follow.out)
    s.check('logs-follow-streams-to-exit', follow.ok and ticks == [str(i) for i in range(1, 13)], repr(follow))
    attach_id = docker('run', '-d', ALPINE, 'sh', '-c', 'sleep 2; echo bye; exit 5').out.strip()
    attached = docker('attach', attach_id, timeout=60)
    s.check('attach-exit-code', attached.code == 5 and 'bye' in attached.out, repr(attached))
    docker('rm', '-f', attach_id)
    s.expect_failure('build-error-propagates', c('build', 'broken', timeout=300), 'exit code: 9')
    s.expect_failure('pull-error-propagates', c('pull', 'missing', timeout=120))
    c.down()


def bind_identity(s: Suite) -> None:
    s.section('bind-source identity')
    real = s.scratch / 'bindreal'
    files = {'compose.yaml': '''services:
  app:
    image: %s
    command: [sleep, "3600"]
    stop_grace_period: 1s
    volumes:
      - ./data:/data
      - "./dir with space/ünï:/odd"
''' % ALPINE}
    c = Compose(s, 'bindreal', files)
    (real / 'data').mkdir(parents=True)
    (real / 'data/host-marker').write_text('from-host\n')
    (real / 'dir with space/ünï').mkdir(parents=True)
    (real / 'dir with space/ünï/odd-marker').write_text('odd-host\n')
    link = s.scratch / 'bindlink'
    link.symlink_to(real)
    r = docker('compose', '-p', c.project, '--project-directory', str(link), '-f', str(link / 'compose.yaml'), 'up', '-d', cwd=link,
               env={'PWD': str(link)})
    s.expect_ok('bind-symlinked-project-up', r)
    s.expect_out('bind-relative-read', 'from-host', c.exec('app', 'cat', '/data/host-marker'))
    c.exec('app', 'sh', '-c', 'echo from-container > /data/container-marker')
    s.check('bind-relative-write-lands-on-host', (real / 'data/container-marker').exists()
            and (real / 'data/container-marker').read_text() == 'from-container\n', 'not on the host')
    s.expect_out('bind-unicode-space-path', 'odd-host', c.exec('app', 'cat', '/odd/odd-marker'))
    direct = docker('run', '--rm', '-v', f'{link}/data:/d', ALPINE, 'cat', '/d/host-marker')
    s.expect_out('bind-through-symlink-cli', 'from-host', direct)
    c.down()

    missing = Compose(s, 'bindmissing', {'compose.yaml': f'''services:
  strict:
    image: {ALPINE}
    command: [sleep, "3600"]
    volumes:
      - type: bind
        source: ./absent-strict
        target: /m
        bind: {{create_host_path: false}}
'''})
    s.expect_failure('bind-missing-source-refused', missing('up', '-d'), 'does not exist')
    s.check('bind-missing-source-not-created', not (missing.dir / 'absent-strict').exists(), 'source was created')
    missing.down()
    create = Compose(s, 'bindcreate', {'compose.yaml': f'''services:
  made:
    image: {ALPINE}
    command: ["sh", "-c", "echo made > /m/inside; exec sleep 3600"]
    stop_grace_period: 1s
    volumes:
      - type: bind
        source: ./absent-create
        target: /m
        bind: {{create_host_path: true}}
'''})
    s.expect_ok('bind-create-host-path-up', create('up', '-d'))
    s.check('bind-create-host-path-made', eventually(lambda: (create.dir / 'absent-create/inside').exists(), 15),
            'no /m/inside on the host')
    create.down()


def volumes_from(s: Suite) -> None:
    s.section('volumes_from')
    c = Compose(s, 'volfrom', {'compose.yaml': f'''services:
  source:
    image: {ALPINE}
    command: ["sh", "-c", "echo shared > /shared/marker; exec sleep 3600"]
    stop_grace_period: 1s
    volumes: [shared:/shared]
  reader:
    image: {ALPINE}
    command: [sleep, "3600"]
    stop_grace_period: 1s
    volumes_from: [source]
    depends_on: [source]
volumes: {{shared: {{}}}}
'''})
    s.expect_ok('volumes-from-up', c('up', '-d'))
    time.sleep(1)
    s.expect_out('volumes-from-mounts', 'shared', c.exec('reader', 'cat', '/shared/marker'))
    c.down()


CASES = {
    'build_wait': build_wait,
    'wait_unhealthy': wait_unhealthy,
    'dependencies': dependencies,
    'exit_codes': exit_codes,
    'recreate': recreate,
    'scale': scale,
    'profiles': profiles,
    'secrets_configs': secrets_configs,
    'watch': watch,
    'streams': streams,
    'bind_identity': bind_identity,
    'volumes_from': volumes_from,
    'interruption': interruption,
}


def main(argv: list[str]) -> int:
    s = Suite('compose')
    unknown = [a for a in argv[1:] if a not in CASES and a != 'persistence']
    if unknown:
        print(f'unknown case(s): {unknown}; known: {sorted(CASES) + ["persistence"]}', file=sys.stderr)
        return 2
    s.identities()
    for image in (ALPINE, REDIS):
        if docker('image', 'inspect', image).code != 0:
            docker('pull', '-q', image, timeout=300)
    selected = argv[1:] or [*CASES, 'persistence']
    try:
        for name in selected:
            if name == 'persistence':
                if 'build_wait' not in selected:
                    build_wait(s)
                persistence(s, s.scratch / 'bw')
            else:
                CASES[name](s)
    finally:
        bw = s.scratch / 'bw'
        if bw.exists():
            docker('compose', '-p', f'{s.prefix}-bw', 'down', '-v', '--rmi', 'local', '-t', '1', cwd=bw)
        leftovers = docker('ps', '-a', '--filter', 'label=com.docker.compose.project', '--format',
                           '{{.Label "com.docker.compose.project"}} {{.ID}}').out.split('\n')
        mine = [line.split()[1] for line in leftovers if line.startswith(s.prefix)]
        if mine:
            docker('rm', '-f', *mine)
        images = docker('images', '--format', '{{.Repository}}:{{.Tag}}').out.split()
        mine_images = [i for i in images if i.startswith(s.prefix)]
        if mine_images:
            docker('rmi', '-f', *mine_images)
        for kind in ('network', 'volume'):
            names = docker(kind, 'ls', '--format', '{{.Name}}').out.split()
            mine_names = [n for n in names if n.startswith(s.prefix)]
            if mine_names:
                docker(kind, 'rm', *mine_names)
    return s.finish()


if __name__ == '__main__':
    sys.exit(run_main(lambda: main(sys.argv)))
