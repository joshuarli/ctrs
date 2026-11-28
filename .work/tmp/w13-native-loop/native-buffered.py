import concurrent.futures
import hashlib
import json
import os
import socket
import sys
import time

CHUNK = 1024 * 1024
SEED = 'w13-v1-seed-2026'


def prepare(path, size):
    digest = hashlib.sha256()
    with open(path, 'wb') as f:
        for offset in range(0, size, CHUNK):
            block = hashlib.shake_256((SEED + ':' + str(offset // CHUNK)).encode()).digest(min(CHUNK, size - offset))
            f.write(block)
            digest.update(block)
    return digest.hexdigest()


def line(sock):
    data = bytearray()
    while not data.endswith(b'\n'):
        byte = sock.recv(1)
        if not byte or len(data) >= 4096:
            raise ValueError('incomplete or oversized header')
        data.extend(byte)
    return json.loads(data)


def send(sock, path, ident, size, digest):
    sock.sendall((json.dumps({'id': ident, 'bytes': size, 'sha256': digest}) + '\n').encode())
    with open(path, 'rb') as artifact:
        artifact_size = os.fstat(artifact.fileno()).st_size
        if artifact_size <= 0:
            raise ValueError('empty artifact')
        remaining = size
        while remaining:
            request = min(artifact_size, remaining)
            copied = sock.sendfile(artifact, offset=0, count=request)
            if copied != request:
                raise ValueError(f'short sendfile: {copied} of {request} bytes')
            remaining -= copied
    sock.shutdown(socket.SHUT_WR)


def read_cyclic(f, count):
    data = f.read(count)
    while len(data) < count:
        f.seek(0)
        more = f.read(count - len(data))
        if not more:
            break
        data += more
    return data


import ctypes

class _ReceiverMetrics(ctypes.Structure):
    _fields_ = [("bytes", ctypes.c_uint64), ("first", ctypes.c_double),
                ("maximum_gap", ctypes.c_double), ("stalls", ctypes.c_uint64)]

_native_receive = ctypes.CDLL(os.environ["W13_RECEIVER_DYLIB"]).receive_exact
_native_receive.argtypes = (
    ctypes.c_int, ctypes.c_int, ctypes.c_size_t, ctypes.c_uint64,
    ctypes.c_size_t, ctypes.c_int, ctypes.POINTER(_ReceiverMetrics),
)
_native_receive.restype = ctypes.c_int


def receive(sock, ident, size, digest, expected_path):
    start = time.monotonic()
    metrics = _ReceiverMetrics()
    first = None
    error = None
    try:
        if line(sock) != {"id": ident, "bytes": size, "sha256": digest}:
            raise ValueError("header mismatch")
        with open(expected_path, "rb") as expected:
            length = os.fstat(expected.fileno()).st_size
            timeout = sock.gettimeout()
            if not timeout or timeout < 0:
                raise ValueError("native receiver requires a socket timeout")
            body_start = time.monotonic()
            status = _native_receive(sock.fileno(), expected.fileno(), length,
                                     size, CHUNK, round(timeout * 1000), ctypes.byref(metrics))
        if metrics.bytes:
            first = body_start - start + metrics.first
        if status:
            raise OSError(status, os.strerror(status))
    except Exception as exc:
        error = f"{type(exc).__name__}: {exc}"
    return {"id": ident, "bytes": metrics.bytes, "sha256": digest if error is None else None,
            "seconds": time.monotonic() - start, "first_byte_seconds": first,
            "stall_count": metrics.stalls, "longest_gap_seconds": metrics.maximum_gap,
            "error": error}


import os
import socket
from contextlib import contextmanager


def _set_transfer_buffers(sock):
    if os.environ["W13_BUFFER_VARIANT"] == "tuned":
        for option in (socket.SO_SNDBUF, socket.SO_RCVBUF):
            sock.setsockopt(socket.SOL_SOCKET, option, CHUNK)
            if sock.getsockopt(socket.SOL_SOCKET, option) < CHUNK:
                raise ValueError("kernel did not admit the requested transfer buffer")


@contextmanager
def _transfer_connection(address):
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        _set_transfer_buffers(sock)
        sock.settimeout(120)
        sock.connect(address)
        yield sock


class _TransferListener(socket.socket):
    def __enter__(self):
        try:
            _set_transfer_buffers(self)
            return super().__enter__()
        except BaseException:
            self.close()
            raise


def serve(bind, port, direction, count, path, size, digest, output):
    results = []
    with _TransferListener() as listener:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        listener.bind((bind, port)); listener.listen(count); listener.settimeout(120)
        def handle(conn):
            with conn:
                conn.settimeout(120)
                request = line(conn)
                ident = request['id']
                if direction == 'upload':
                    result = receive(conn, ident, size, digest, path)
                    try:
                        conn.sendall((json.dumps(result) + '\n').encode())
                    except OSError as exc:
                        result['ack_error'] = f'{type(exc).__name__}: {exc}'
                    return result
                try:
                    send(conn, path, ident, size, digest)
                    return {'id': ident}
                except OSError as exc:
                    return {'id': ident, 'error': f'{type(exc).__name__}: {exc}'}
        with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
            futures = []
            for _ in range(count):
                try:
                    futures.append(pool.submit(handle, listener.accept()[0]))
                except socket.timeout:
                    break
            for future in futures:
                try:
                    results.append(future.result())
                except Exception as exc:
                    results.append({'id': 'unknown', 'bytes': None,
                                    'error': f'{type(exc).__name__}: {exc}'})
    with open(output, 'w') as f:
        json.dump(results, f)


def client(host, port, direction, count, path, size, digest):
    def stream(i):
        ident = str(i)
        started = time.monotonic()
        try:
            with _transfer_connection((host, port)) as sock:
                sock.settimeout(120)
                sock.sendall((json.dumps({'id': ident}) + '\n').encode())
                if direction == 'upload':
                    send(sock, path, ident, size, digest)
                    return line(sock)
                return receive(sock, ident, size, digest, path)
        except Exception as exc:
            return {'id': ident, 'bytes': None, 'seconds': time.monotonic() - started,
                    'error': f'{type(exc).__name__}: {exc}'}
    start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
        results = list(pool.map(stream, range(count)))
    return {'seconds': time.monotonic() - start, 'streams': results}


if __name__ == '__main__':
    mode, *args = sys.argv[1:]
    if mode == 'prepare':
        print(prepare(args[0], int(args[1])))
    elif mode == 'server':
        serve(args[0], int(args[1]), args[2], int(args[3]), args[4], int(args[5]), args[6], args[7])
    elif mode == 'client':
        print(json.dumps(client(args[0], int(args[1]), args[2], int(args[3]), args[4], int(args[5]), args[6])))
