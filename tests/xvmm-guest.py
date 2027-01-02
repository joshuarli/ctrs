"""Boot a trusted ctrs-init under XVMM on a disposable copy of a guest disk."""
import argparse
import json
import os
from pathlib import Path
import select
import shutil
import socket
import struct
import subprocess
import tempfile
import time


def receive(stream: socket.socket) -> tuple[int, bytes]:
    header = stream.recv(4, socket.MSG_WAITALL)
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
        config.write_text(json.dumps({
            'boot-source': {'kernel_image_path': str(args.kernel.resolve()),
                            'initrd_path': str(args.initrd.resolve()),
                            'boot_args': 'console=ttyS0 reboot=k panic=1 pci=off rdinit=/init'},
            'drives': [{'drive_id': 'data', 'path_on_host': str(disk.resolve()),
                        'is_root_device': False, 'is_read_only': False}],
            'machine-config': {'vcpu_count': 1, 'mem_size_mib': 512},
            'vsock': {'guest_cid': 3, 'uds_path': str(base)},
        }))
        source = args.xvmm.resolve() / 'src'
        with subprocess.Popen([args.runtime.resolve(), source / 'main.xsh', '--',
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
    run(parser.parse_args())
