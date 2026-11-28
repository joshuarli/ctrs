import concurrent.futures
import ctypes
import importlib.util
import json
import math
from pathlib import Path
import sys
import time

CONTROL_NS = int(sys.argv[1])
source = Path(sys.argv[2])
spec = importlib.util.spec_from_file_location('rate', source)
rate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rate)


def timer_slack():
    if not sys.platform.startswith('linux'):
        return None
    call = ctypes.CDLL(None, use_errno=True).prctl
    call.argtypes = [ctypes.c_int, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong]
    call.restype = ctypes.c_int
    if CONTROL_NS and call(29, CONTROL_NS, 0, 0, 0):
        raise OSError(ctypes.get_errno(), 'PR_SET_TIMERSLACK')
    value = call(30, 0, 0, 0, 0)
    if value < 0:
        raise OSError(ctypes.get_errno(), 'PR_GET_TIMERSLACK')
    return value


start = time.monotonic() + .25


def worker(wid):
    slack = timer_slack()
    lags = []
    for slot in range(wid, 10000, 16):
        due = start + slot / 500
        rate._wait_until(due)
        lags.append(1000 * (time.monotonic() - due))
    return slack, lags


with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
    workers = list(pool.map(worker, range(16)))
values = sorted(value for _, lags in workers for value in lags)
assert len(values) == 10000 and values[0] >= 0 and all(math.isfinite(value) for value in values)
print(json.dumps({'timer_slack_ns': sorted(set(slack for slack, _ in workers)),
                  'samples': len(values), 'p99_ms': rate.pct(values, .99),
                  'maximum_ms': values[-1], 'late': sum(value > 10 for value in values),
                  'lag_between_9_and_11ms': sum(9 <= value < 11 for value in values)}))
