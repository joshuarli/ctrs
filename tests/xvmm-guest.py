"""Boot a trusted ctrs-init under XVMM on a disposable copy of a guest disk."""
import argparse
from collections.abc import Callable
import ctypes
import json
import os
from pathlib import Path
import select
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time


def receive(stream: socket.socket) -> tuple[int, bytes]:
    header = stream.recv(4, socket.MSG_WAITALL)
    if len(header) != 4:
        raise EOFError('guest closed before a frame')
    size, = struct.unpack('<I', header)
    if not 2 <= size <= 65536:
        raise ValueError(f'unexpected frame size {size}')
    body = stream.recv(size, socket.MSG_WAITALL)
    if len(body) != size:
        raise EOFError('short guest frame')
    return int.from_bytes(body[:2], 'little'), body[2:]


def handshake(stream: socket.socket, protocol: int) -> None:
    stream.settimeout(10)
    kind, payload = receive(stream)
    if kind != 1 or len(payload) != 34:
        raise ValueError(f'expected Hello, received {kind}: {payload[:256]!r}')
    version, start, ready, total, available = struct.unpack('<HQQQQ', payload)
    if version != protocol or start > ready or not 0 < available <= total:
        raise ValueError('invalid guest Hello')
    print(f'Hello protocol={version} memory={total} KiB', flush=True)
    nonce = os.urandom(8)
    stream.sendall(struct.pack('<IH', 10, 2) + nonce)
    if receive(stream) != (3, nonce):
        raise ValueError('expected matching Pong')
    print('Pong matched', flush=True)
    stream.sendall(struct.pack('<IH', 2, 4))


def docker_trial(args: argparse.Namespace, config: Path, sockets: Path, branch: str = '') -> None:
    root = config.parent.resolve()
    sock = sockets / 'docker.sock'
    binary = str(args.engine.resolve())
    (sockets / '.s').mkdir()
    env = {
        'PATH': os.environ['PATH'], 'HOME': str(sockets), 'TMPDIR': str(root),
        'CTRS_SOCKET': str(sock), 'CTRS_DATA_DIR': str(root / 'data'),
        'CTRS_STATE_DIR': str(root / 'state'), 'DOCKER_CONFIG': str(root / 'docker'),
        'CTRS_XVMM_CONFIG': str(config.resolve()), 'CTRS_XVMM_SOURCE': str(args.xvmm.resolve() / 'src'),
        'CTRS_XVMM_RUNTIME': str(args.runtime.resolve()), 'CTRS_CPUS': '1', 'CTRS_MEMORY_MIB': '1024',
    }
    image = args.image
    docker = ['docker', '--host', f'unix://{sock}']

    def call(*command: str) -> str:
        return subprocess.check_output(command, env=env, text=True, timeout=120).strip()

    with subprocess.Popen([binary, 'daemon'], env=env, start_new_session=True) as engine:
        try:
            deadline = time.monotonic() + 20
            while not sock.exists():
                if engine.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError('daemon failed to start')
                time.sleep(0.05)
            if not branch:
                print(call(*docker, 'pull', image), flush=True)
            else:
                check_branch(docker, call, image, root, branch)
                return
            source = root / 'src'
            source.mkdir()
            (source / 'input').write_text('workspace-proof\n')
            volume = call(binary, 'workspace', 'import', image, str(source))
            container = call(*docker, 'create', '--network=none', '-v', f'{volume}:/src:ro',
                             '-v', 'cache:/cache', image, 'sh', '-ec',
                             'cat /src/input > /cache/value && ! touch /src/denied')
            call(*docker, 'start', container)
            if call(*docker, 'wait', container) != '0':
                raise RuntimeError(call(*docker, 'logs', container))
            call(*docker, 'rm', container)
            if call(*docker, 'run', '--rm', '--network=none', '-v', 'cache:/cache:ro',
                    image, 'cat', '/cache/value') != 'workspace-proof':
                raise RuntimeError('cache did not preserve the workspace content')
            print('Docker API, read-only workspace and persistent cache passed', flush=True)
            if args.worker:
                worker = call(binary, 'workspace', 'import', image, str(args.worker.resolve()))
                (root / 'worker').write_text(worker)
        except Exception:
            console = root / 'data/vm-console.log'
            if console.exists():
                with console.open('rb') as log:
                    log.seek(max(0, console.stat().st_size - 1200))
                    print(log.read().decode(errors='replace'), flush=True)
            raise
        finally:
            if engine.poll() is None:
                engine.terminate()
                try:
                    engine.wait(timeout=25)
                except subprocess.TimeoutExpired:
                    os.killpg(engine.pid, signal.SIGKILL)
                    raise
            if engine.returncode:
                raise RuntimeError(f'daemon exited with {engine.returncode}')


def check_branch(docker: list[str], call: Callable[..., str], image: str, root: Path, branch: str) -> None:
    worker = (root / 'worker').read_text()
    output = call(*docker, 'run', '--rm', '--pull=never', '--network=none',
                  '-v', f'{worker}:/src:ro', '-v', 'cache:/cache', image, 'sh', '-ec',
                  'test "$(cat /cache/value)" = workspace-proof && '
                  'test ! -e /cache/worker && test ! -e /sys/class/net/eth0 && '
                  'apk add --no-network /src/apks/*.apk >/dev/null && '
                  'gcc -O2 -Wall -Werror /src/su-exec.c -o /cache/worker && '
                  'test "$(/cache/worker 1234:1234 id -u)" = 1234 && '
                  'echo "$1" > /cache/value && cat /cache/value', 'worker', branch)
    if output != branch:
        raise RuntimeError(f'worker did not verify branch {branch}: {output!r}')
    print(f'branch {branch} compiled su-exec and verified uid 1234', flush=True)


def branch_trials(args: argparse.Namespace, root: Path, machine: dict) -> None:
    clone = ctypes.CDLL(None, use_errno=True).clonefile
    clone.argtypes = (ctypes.c_char_p, ctypes.c_char_p, ctypes.c_int)
    for branch in ('first', 'second'):
        with tempfile.TemporaryDirectory(dir=args.scratch) as dest, \
                tempfile.TemporaryDirectory(dir=Path.home() / '.s') as sockets:
            target = Path(dest).resolve()
            disk = target / 'data.img'
            if clone(os.fsencode(root / 'data.img'), os.fsencode(disk), 0):
                raise OSError(ctypes.get_errno(), 'clonefile failed')
            shutil.copytree(root / 'data', target / 'data')
            shutil.copyfile(root / 'worker', target / 'worker')
            machine['drives'][0]['path_on_host'] = str(disk)
            config = target / 'vm.json'
            config.write_text(json.dumps(machine))
            docker_trial(args, config, Path(sockets), branch)


def run(args: argparse.Namespace) -> None:
    if not args.disk.is_file() or args.disk.stat().st_size > 1 << 30:
        raise ValueError('use a disposable fixture disk up to 1 GiB')
    with tempfile.TemporaryDirectory(dir=Path.home() / '.s') as sockets, \
            tempfile.TemporaryDirectory(dir=args.scratch) as directory, \
            socket.socket(socket.AF_UNIX) as listener:
        base = Path(sockets) / 'v'
        listener.bind(f'{base}_1024')
        listener.listen(1)
        disk = Path(directory) / 'data.img'
        shutil.copyfile(args.disk, disk)
        config = Path(directory) / 'vm.json'
        machine = {
            'boot-source': {'kernel_image_path': str(args.kernel.resolve()),
                            'initrd_path': str(args.initrd.resolve()),
                            'boot_args': 'console=ttyS0 reboot=k panic=1 rdinit=/init' +
                                         (' ctrs.xvmm_reset=1' if args.pci else '')},
            'drives': [{'drive_id': 'data', 'path_on_host': str(disk.resolve()),
                        'is_root_device': False, 'is_read_only': False}],
            'machine-config': {'vcpu_count': 1, 'mem_size_mib': 1024 if args.engine else 512},
            'vsock': {'guest_cid': 3, 'uds_path': 'v' if args.engine else str(base)},
        }
        config.write_text(json.dumps(machine))
        if args.engine:
            docker_trial(args, config, Path(sockets))
            if args.worker:
                branch_trials(args, config.parent, machine)
            return
        source = args.xvmm.resolve() / 'src'
        with subprocess.Popen([args.runtime.resolve(), source / 'main.xsh', '--', *(['--enable-pci'] if args.pci else []),
                               '--no-api', '--config-file', config.resolve()],
                              stdin=subprocess.DEVNULL,
                              env={'XSH_MODULE_PATH': str(source), 'HOME': sockets,
                                   'TMPDIR': str(Path(directory).resolve()), 'PATH': '/usr/bin:/bin'}) as vm:
            try:
                deadline = time.monotonic() + 90
                while not select.select([listener], [], [], 0.25)[0]:
                    if vm.poll() is not None:
                        raise RuntimeError(f'XVMM exited before Hello ({vm.returncode})')
                    if time.monotonic() >= deadline:
                        raise TimeoutError('no guest connection')
                with listener.accept()[0] as stream:
                    handshake(stream, args.protocol)
                if vm.wait(timeout=15):
                    raise RuntimeError(f'XVMM failed at shutdown ({vm.returncode})')
            finally:
                if vm.poll() is None:
                    vm.kill()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ('runtime', 'xvmm', 'kernel', 'initrd', 'disk', 'scratch'):
        parser.add_argument(f'--{option}', required=True, type=Path)
    parser.add_argument('--protocol', required=True, type=int)
    parser.add_argument('--pci', action='store_true')
    parser.add_argument('--engine', type=Path)
    parser.add_argument('--image')
    parser.add_argument('--worker', type=Path, help='macOS directory containing su-exec.c and offline GCC APKs')
    options = parser.parse_args()
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    if options.engine and not options.image:
        options.image = 'alpine:3.21'
    if options.image and (not options.engine or options.image.startswith('-')):
        parser.error('--image needs a valid image reference and a trial engine')
    if options.worker and (not options.engine or os.uname().sysname != 'Darwin'):
        parser.error('--worker needs a trial engine and macOS clonefile')
    run(options)
