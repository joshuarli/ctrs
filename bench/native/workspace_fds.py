"""Measure open descriptors on a private macOS ctrs daemon and its disk owner."""
import argparse
import os
from pathlib import Path
import select
import signal
import subprocess
import sys
import tempfile
import uuid


GUEST = """
import os, sys
os.chdir('/probe')
for line in sys.stdin:
    n = int(line)
    for i in range(n):
        with open(str(i), 'ab'):
            pass
    for cycle in range(2):
        for _ in range(3):
            assert len(os.listdir('.')) == n
        files = [open(str(i), 'rb') for i in range(n)]
        print('opened', len(files), flush=True)
        assert input() == 'close'
        for f in files:
            f.close()
        print('closed', flush=True)
        assert input() == 'next'
"""


def owner(path: Path) -> int:
    pid, = subprocess.check_output(['lsof', '-nP', '-t', str(path)], text=True).split()
    return int(pid)


def count(pid: int) -> int:
    rows = subprocess.check_output(['lsof', '-nP', '-p', str(pid), '-Ff'], text=True)
    return sum(row.startswith('f') and row[1:].isdigit() for row in rows.splitlines())


def measure(root: Path, image: str, maximum: int) -> None:
    socket = root / 'probe.sock'
    disk = root / 'data/vm/data.img'
    daemon = int(Path(f'{socket}.pid').read_text().split()[0])
    vm = owner(disk)
    if count(vm) > 48:
        raise RuntimeError('start with a fresh private VM before the bind trial')
    docker = ['docker', '--host', f'unix://{socket}']
    os.environ.pop('DOCKER_CONTEXT', None)
    print('mount files cycle phase daemon vm', flush=True)
    with tempfile.TemporaryDirectory(dir=root) as directory:
        for kind, mount in [('volume', '/probe'), ('bind', f'{directory}:/probe')]:
            name = f'ctrs-fds-{uuid.uuid4().hex}'
            command = [*docker, 'run', '--pull=never', '--rm', '-i', '--network=none',
                       '--name', name, '-v', mount, image, 'python', '-c', GUEST]
            with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  text=True) as child:
                assert child.stdin and child.stdout
                try:
                    for n in (0, 1000, 10000, 100000):
                        if n > maximum or (kind == 'bind' and n > 1000):
                            break
                        print(n, file=child.stdin, flush=True)
                        for cycle in range(2):
                            for phase, reply in [(f'opened {n}', 'close'), ('closed', 'next')]:
                                if not select.select([child.stdout], [], [], 180)[0]:
                                    raise TimeoutError(phase)
                                line = child.stdout.readline().strip()
                                if line != phase or owner(disk) != vm:
                                    raise RuntimeError(f'unexpected response or VM change: {line!r}')
                                counts = count(daemon), count(vm)
                                print(kind, n, cycle, phase.split()[0], *counts, flush=True)
                                if max(counts) > 2048:
                                    raise RuntimeError('stop before exhausting host descriptors')
                                print(reply, file=child.stdin, flush=True)
                    child.stdin.close()
                    if child.wait(timeout=30):
                        raise RuntimeError('probe failed')
                finally:
                    if child.poll() is None:
                        try:
                            subprocess.run([*docker, 'rm', '-fv', name], timeout=30, check=True)
                        finally:
                            child.kill()
            print(kind, 0, '-', 'removed', count(daemon), count(vm), flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path)
    parser.add_argument('image')
    parser.add_argument('--maximum', type=int, choices=(1000, 10000, 100000), default=1000)
    args = parser.parse_args()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    measure(args.root.resolve(strict=True), args.image, args.maximum)
