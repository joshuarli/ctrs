#!/usr/bin/env python3
"""Testcontainers qualification against the engine named by DOCKER_HOST.

Runs testcontainers-python (pinned in testcontainers/requirements.txt) in a
python container on the engine, with the engine's socket mounted at
/var/run/docker.sock as a CI job would. The workload checks Postgres and
Redis modules end to end, a user network alias, exec and logs; this driver
then checks that Ryuk reaps the container the workload leaked on purpose,
and every other container of the session, once the workload exits, and
that its label-scoped prune leaves the images it did not label alone.

Usage: DOCKER_HOST=unix:///path/to.sock tests/ecosystem/testcontainers.py
TMPDIR must be visible to the engine at the same path. The workload runs
with Testcontainers' defaults; TESTCONTAINERS_HOST_OVERRIDE, when set, is
passed through for diagnosis (a pass with it is not a pass of the default).
"""
import os
import re
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'lib'))
from qualify import ALPINE, REDIS, Suite, docker, eventually, run_main  # noqa: E402

PYTHON = os.environ.get('QUALIFY_PYTHON', 'public.ecr.aws/docker/library/python:3.12-slim')
POSTGRES = os.environ.get('QUALIFY_POSTGRES', 'public.ecr.aws/docker/library/postgres:17-alpine')
SETUP = ('pip install -q --disable-pip-version-check --root-user-action=ignore -r requirements.txt'
         ' && pip freeze | grep -iE "^(testcontainers|docker|redis|psycopg)=" && python workload.py')


def session_containers(session: str) -> list[str]:
    r = docker('ps', '-aq', '--filter', f'label=org.testcontainers.session-id={session}')
    return r.out.split() if r.ok else [f'listing failed: {r!r}']


def main() -> int:
    s = Suite('testcontainers')
    s.identities()
    work = s.scratch / 'workload'
    shutil.copytree(Path(__file__).resolve().parent / 'testcontainers', work)
    runner = f'{s.prefix}-tc-runner'
    session = ''
    try:
        override = os.environ.get('TESTCONTAINERS_HOST_OVERRIDE', '')
        if override:
            print(f'  TESTCONTAINERS_HOST_OVERRIDE={override} (diagnostic run, not the default configuration)')
        r = docker('run', '--name', runner, '-v', '/var/run/docker.sock:/var/run/docker.sock', '-v', f'{work}:{work}', '-w', str(work),
                   '-e', f'QUALIFY_ALPINE={ALPINE}', '-e', f'QUALIFY_REDIS={REDIS}', '-e', f'QUALIFY_POSTGRES={POSTGRES}',
                   *(['-e', f'TESTCONTAINERS_HOST_OVERRIDE={override}'] if override else []),
                   PYTHON, 'sh', '-c', SETUP, timeout=1200)
        s.section('workload')
        for line in r.out.splitlines():
            print(f'  {line}')
        for verdict, name in re.findall(r'^(PASS|FAIL) ([\w-]+)', r.out, re.M):
            s.check(name, verdict == 'PASS', 'see the workload output above')
        s.check('workload-exit', r.ok, repr(r))
        found = re.search(r'^session (\S+)', r.out, re.M)
        leaked = re.search(r'^leaked (\S+)', r.out, re.M)
        session = found.group(1) if found else ''
        s.section('ryuk')
        if s.check('ryuk-leak-recorded', session and leaked, 'no session or leaked container reported'):
            reaped = eventually(lambda: not session_containers(session), 120, interval=2)
            s.check('ryuk-reaps-session', reaped, f'still there after 120 s: {session_containers(session)}')
            gone = [i for i in (ALPINE, REDIS, POSTGRES, PYTHON) if docker('image', 'inspect', i).code != 0]
            s.check('ryuk-prune-keeps-unlabelled-images', not gone, f'removed by the session prune: {gone}')
    finally:
        docker('rm', '-f', runner)
        if session:
            left = session_containers(session)
            if left and not left[0].startswith('listing failed'):
                docker('rm', '-f', *left)
    return s.finish()


if __name__ == '__main__':
    sys.exit(run_main(main))
