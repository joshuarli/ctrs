from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import ctypes
import os
from pathlib import Path
import struct
import subprocess
import threading

root = Path(__file__).parent
data = root / 'data'
clone = root / 'clone'
layout = struct.Struct('=6IiIQIqq')
request = ctypes.create_string_buffer(
    struct.pack('=HH5I', 5, 0, 0x8200000a, 0, 0, 0x5, 0x8))
read = ctypes.CDLL('/usr/lib/libSystem.B.dylib', use_errno=True).fgetattrlist
read.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p, ctypes.c_size_t, ctypes.c_ulong]
read.restype = ctypes.c_int


def snapshot(fd):
    response = ctypes.create_string_buffer(layout.size)
    if read(fd, request, response, layout.size, 0x20):
        errno = ctypes.get_errno()
        raise OSError(errno, os.strerror(errno))
    length, common_mask, vol_mask, dir_mask, file_mask, ext_mask, _, kind, _, links, total, private = layout.unpack(response.raw)
    assert (length, common_mask, vol_mask, dir_mask, file_mask, ext_mask, kind, links) == (
        layout.size, 0x8200000a, 0, 0, 5, 8, 1, 1), layout.unpack(response.raw)
    return total, private


with data.open('xb') as f:
    f.write(b'a' * 2**20)
    f.flush()
    os.fsync(f.fileno())
    print('private', os.fstat(f.fileno()).st_blocks * 512, snapshot(f.fileno()))
    subprocess.run(['/bin/cp', '-c', data, clone], check=True)
    with clone.open('rb') as cloned:
        print('cloned', os.fstat(cloned.fileno()).st_blocks * 512, snapshot(cloned.fileno()))
    clone.unlink()
    print('unlinked clone', os.fstat(f.fileno()).st_blocks * 512, snapshot(f.fileno()))

    fresh = root / 'never-cloned'
    f.close()
with fresh.open('xb') as f:
    data = fresh
    signal = threading.Event()
    chunk = os.urandom(64 * 1024)

    def churn():
        signal.wait()
        for _ in range(200):
            os.ftruncate(f.fileno(), 2**20)
            for offset in range(2**20, 5 * 2**20, len(chunk)):
                os.pwrite(f.fileno(), chunk, offset)
            os.fsync(f.fileno())

    mismatches = Counter()
    with ThreadPoolExecutor(max_workers=1) as pool:
        task = pool.submit(churn)
        signal.set()
        count = 0
        while not task.done():
            ordinary = os.fstat(f.fileno()).st_blocks * 512
            total, private = snapshot(f.fileno())
            count += 1
            if ordinary != private:
                mismatches['separate_calls'] += 1
            if total != private:
                mismatches['single_call'] += 1
        task.result()
    settled = snapshot(f.fileno())
    assert settled[0] == settled[1]
    print('never-cloned file concurrent allocation and truncate', count, dict(mismatches), 'after join', settled)

    settled_mismatches = 0
    for _ in range(20):
        os.ftruncate(f.fileno(), 0)
        for offset in range(0, 2 * 2**20, len(chunk)):
            os.pwrite(f.fileno(), chunk, offset)
        os.fsync(f.fileno())
        total, private = snapshot(f.fileno())
        settled_mismatches += total != private
    print('after fsync with writer quiescent', settled_mismatches, '/ 20')

for file in (root / 'data', data):
    file.unlink()
