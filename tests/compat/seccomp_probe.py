"""Syscalls whose arguments seccomp-deny.json filters on, as result/errno pairs."""

import ctypes
import socket

libc = ctypes.CDLL(None, use_errno=True)


def call(fn, *args):
    r = fn(*args)
    return "%d/%d" % (r, ctypes.get_errno() if r == -1 else 0)


def open_socket(kind):
    try:
        socket.socket(socket.AF_INET, kind).close()
        return "ok"
    except OSError as e:
        return "errno %d" % e.errno


print(
    call(libc.personality, 0x123),
    call(libc.personality, 0xFFFFFFFF),
    open_socket(socket.SOCK_DGRAM),
    open_socket(socket.SOCK_STREAM),
    call(libc.getpriority, 0, 100),
    call(libc.getpriority, 0, 0),
)
