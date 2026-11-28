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


