import ctypes
import mmap


_memcmp = ctypes.CDLL(None).memcmp
_memcmp.argtypes = (ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t)
_memcmp.restype = ctypes.c_int


def receive(sock, ident, size, digest, expected_path):
    start = time.monotonic()
    total = 0
    gaps = []
    first = None
    error = None
    exact = True
    buffer = bytearray(CHUNK)
    try:
        if line(sock) != {'id': ident, 'bytes': size, 'sha256': digest}:
            raise ValueError('header mismatch')
        last = time.monotonic()
        with open(expected_path, 'rb') as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_COPY) as expected:
            length = len(expected)
            position = 0
            buffer_ptr = ctypes.addressof(ctypes.c_char.from_buffer(buffer))
            expected_ptr = ctypes.addressof(ctypes.c_char.from_buffer(expected))
            while count := sock.recv_into(buffer):
                now = time.monotonic()
                if first is None:
                    first = now - start
                gaps.append(now - last)
                last = now
                total += count
                if total > size:
                    raise ValueError('excess bytes')
                consumed = 0
                while consumed < count:
                    part = min(count - consumed, length - position)
                    # The caller owns the unchanged artifact. Both ranges stay in live buffers.
                    if _memcmp(buffer_ptr + consumed, expected_ptr + position, part):
                        exact = False
                    consumed += part
                    position = (position + part) % length
        if total != size or not exact:
            raise ValueError('byte count or content mismatch')
    except Exception as exc:
        error = f'{type(exc).__name__}: {exc}'
        if 'last' in locals():
            gaps.append(time.monotonic() - last)
    return {'id': ident, 'bytes': total, 'sha256': digest if error is None else None,
            'seconds': time.monotonic() - start, 'first_byte_seconds': first,
            'stall_count': sum(gap >= 1 for gap in gaps), 'longest_gap_seconds': max(gaps, default=0), 'error': error}
