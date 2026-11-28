"""SysV shared memory and POSIX message queues through libc, as C programs use them."""

import ctypes
import sys

libc = ctypes.CDLL(None, use_errno=True)
libc.shmat.restype = ctypes.c_void_p
KEY = 0x5EED
QUEUE = b"/compat-q"


def sysv_make() -> None:
    shm = libc.shmget(KEY, 4096, 0o1666)
    addr = libc.shmat(shm, None, 0)
    ctypes.memmove(addr, b"sysv-hello\0", 11)
    print("made", shm >= 0)


def sysv_read() -> None:
    shm = libc.shmget(KEY, 0, 0)
    print(ctypes.string_at(libc.shmat(shm, None, 0)).decode() if shm >= 0 else "none")


def mq_send() -> None:
    queue = libc.mq_open(QUEUE, 0o102, 0o600, None)
    print("sent", libc.mq_send(queue, b"mq-hello", 8, 0))


def mq_recv() -> None:
    queue = libc.mq_open(QUEUE, 0)
    buf = ctypes.create_string_buffer(8192)
    n = libc.mq_receive(queue, buf, 8192, None) if queue >= 0 else -1
    print(buf.raw[:n].decode() if n > 0 else "none")


{"sysv-make": sysv_make, "sysv-read": sysv_read, "mq-send": mq_send, "mq-recv": mq_recv}[sys.argv[1]]()
