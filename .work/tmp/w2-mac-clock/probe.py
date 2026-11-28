import concurrent.futures
import ctypes
import importlib.util
import json
import time
from pathlib import Path

spec = importlib.util.spec_from_file_location(
    "w2", Path.cwd() / "bench/native/fixtures/w2/v3.py"
)
fixture = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixture)

class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]

lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
lib.mach_timebase_info.argtypes = [ctypes.POINTER(Timebase)]
lib.mach_timebase_info.restype = ctypes.c_int
lib.mach_absolute_time.argtypes = []
lib.mach_absolute_time.restype = ctypes.c_uint64
lib.mach_wait_until.argtypes = [ctypes.c_uint64]
lib.mach_wait_until.restype = ctypes.c_int
timebase = Timebase()
if lib.mach_timebase_info(ctypes.byref(timebase)) or not (
    timebase.numer and timebase.denom
):
    raise RuntimeError("mach_timebase_info failed")

def wait_mach(deadline):
    while (delay := deadline - time.monotonic_ns()) > 0:
        ticks = (delay * timebase.denom + timebase.numer - 1) // timebase.numer
        result = lib.mach_wait_until(lib.mach_absolute_time() + ticks)
        if result:
            raise RuntimeError(f"mach_wait_until returned {result}")

def run_worker(wait, first, worker):
    cpu_start = time.thread_time_ns()
    delays = []
    for slot in range(worker, 10000, 4):
        deadline = first + slot * 2_000_000
        wait(deadline)
        delays.append(time.monotonic_ns() - deadline)
    return delays, time.thread_time_ns() - cpu_start

def run_trial(pair, kind, wait):
    first = time.monotonic_ns() + 500_000_000
    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        futures = [pool.submit(run_worker, wait, first, n) for n in range(4)]
        results = [future.result() for future in futures]
    delays = [delay for worker_delays, _ in results for delay in worker_delays]
    assert len(delays) == 10000 and min(delays) >= 0
    print(json.dumps({
        "pair": pair, "kind": kind, "slots": len(delays),
        "late_by_worker": [sum(delay > 10_000_000 for delay in sub) for sub, _ in results],
        "max_lag_ns": max(delays),
        "thread_cpu_ns": sum(cpu for _, cpu in results),
        "timebase": [timebase.numer, timebase.denom],
    }), flush=True)

def wait_kqueue(deadline):
    fixture._wait_until_kqueue(deadline / 1_000_000_000)

kqueue = ("kqueue", wait_kqueue)
mach = ("mach", wait_mach)
for pair, waiters in enumerate(((kqueue, mach), (mach, kqueue)), start=1):
    for kind, wait in waiters:
        run_trial(pair, kind, wait)
