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


