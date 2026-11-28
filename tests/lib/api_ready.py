"""The engine API readiness contract, as a probe run while an engine starts.

A socket that accepts a connection must already serve the API: /_ping,
/version and /info each answer 200 on the first connection that gets
through, and /version and /info are JSON. A connection that is refused or
finds no socket file is "not up yet" and is retried; one that is accepted
and then reset, closed or left unanswered is a failure.

Usage: python3 api_ready.py ENDPOINT [SECONDS]   (unix:///path or tcp://host:port)
Prints one line, "ready-contract ok ..." or "ready-contract FAIL ...", and
exits 0 or 1. Run it before the engine starts; it waits up to SECONDS
(default 120) for the first accepted connection.
"""
import json
import socket
import sys
import time

NOT_UP = (FileNotFoundError, ConnectionRefusedError)


def connect(endpoint: str, timeout: float) -> socket.socket:
    if endpoint.startswith('unix://'):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        address: object = endpoint[len('unix://'):]
    elif endpoint.startswith('tcp://'):
        host, port = endpoint[len('tcp://'):].rsplit(':', 1)
        s = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        address = (host, int(port))
    else:
        raise ValueError(f'unsupported endpoint {endpoint!r}')
    s.settimeout(timeout)
    try:
        s.connect(address)
    except BaseException:
        s.close()
        raise
    return s


def get(s: socket.socket, path: str) -> tuple[int, bytes]:
    s.sendall(f'GET {path} HTTP/1.1\r\nHost: engine\r\n\r\n'.encode())
    f = s.makefile('rb')
    status_line = f.readline().split()
    if len(status_line) < 2 or not status_line[1].isdigit():
        raise ConnectionError(f'no HTTP status line: {status_line!r}')
    headers = {}
    while True:
        line = f.readline()
        if line in (b'\r\n', b'\n', b''):
            break
        key, _, value = line.partition(b':')
        headers[key.strip().lower()] = value.strip()
    if b'chunked' in headers.get(b'transfer-encoding', b'').lower():
        body = b''
        while True:
            size = int(f.readline().split(b';')[0].strip(), 16)
            if size == 0:
                break
            body += f.read(size)
            f.read(2)
    else:
        body = f.read(int(headers.get(b'content-length', b'0')))
    return int(status_line[1]), body


def probe(endpoint: str, seconds: float) -> tuple[bool, str]:
    deadline = time.monotonic() + seconds
    started = time.monotonic()
    while True:
        try:
            first = connect(endpoint, 10)
            break
        except NOT_UP:
            if time.monotonic() >= deadline:
                return False, f'no connection accepted within {seconds:.0f}s'
            time.sleep(0.05)
    accepted = time.monotonic() - started
    answers = []
    for i, path in enumerate(('/_ping', '/version', '/info')):
        try:
            s = first if i == 0 else connect(endpoint, 10)
            with s:
                status, body = get(s, path)
        except (OSError, ConnectionError) as e:
            return False, f'{path} on an accepted connection failed after {accepted:.2f}s: {e!r}'
        if status != 200:
            return False, f'{path} answered {status} on an accepted connection: {body[:200]!r}'
        if path != '/_ping':
            try:
                json.loads(body)
            except ValueError:
                return False, f'{path} answered 200 with a body that is not JSON: {body[:200]!r}'
        answers.append(f'{path} 200')
    return True, f'first connection after {accepted:.2f}s; ' + ', '.join(answers)


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3):
        print('usage: api_ready.py ENDPOINT [SECONDS]', file=sys.stderr)
        return 2
    ok, detail = probe(argv[1], float(argv[2]) if len(argv) == 3 else 120)
    print(f'ready-contract {"ok" if ok else "FAIL"} {detail}', flush=True)
    return 0 if ok else 1


if __name__ == '__main__':
    sys.exit(main(sys.argv))
