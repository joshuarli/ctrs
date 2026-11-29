"""Queries a container's logs over the Engine API at exact record times.

    log_query.py SOCKET CONTAINER QUERY   prints the last word of each line the
                                          query returns, or the status and error
                                          message; {tN}, {tN+1} and {tN-1} in
                                          QUERY are line N's time (plus or minus
                                          a nanosecond) as seconds.nanoseconds
    log_query.py SOCKET CONTAINER stamp N rfc3339|offset|unix
                                          prints line N's time in that form
    log_query.py SOCKET CONTAINER follow-until SECONDS
                                          follows the logs until SECONDS from
                                          now; prints how many lines came and
                                          how many of them are later than that
"""

import calendar
import http.client
import json
import re
import socket
import sys
import time

sock, container = sys.argv[1], sys.argv[2]


class Conn(http.client.HTTPConnection):
    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(sock)


def get(query: str) -> tuple[int, str | list[str]]:
    c = Conn("engine")
    c.request("GET", f"/v1.47/containers/{container}/logs?{query}")
    r = c.getresponse()
    body = r.read()
    if r.status != 200:
        return r.status, json.loads(body)["message"]
    lines, i = [], 0
    while i + 8 <= len(body):
        n = int.from_bytes(body[i + 4 : i + 8], "big")
        lines.append(body[i + 8 : i + 8 + n].decode().rstrip("\n"))
        i += 8 + n
    return r.status, lines


def nanos(stamp: str) -> int:
    day, frac = stamp.removesuffix("Z").split(".")
    secs = calendar.timegm(time.strptime(day, "%Y-%m-%dT%H:%M:%S"))
    return secs * 10**9 + int(frac.ljust(9, "0"))


def unix(ns: int) -> str:
    return f"{ns // 10**9}.{ns % 10**9:09d}"


if sys.argv[3] == "follow-until":
    until = time.time_ns() + int(float(sys.argv[4]) * 10**9)
    status, got = get(f"stdout=1&stderr=1&timestamps=1&follow=1&until={unix(until)}")
    if isinstance(got, str):
        sys.exit(f"logs: {status} {got}")
    late = [line for line in got if nanos(line.split(" ", 1)[0]) > until]
    print(f"{len(got) > 0} {len(late)}")
    sys.exit(0)

status, stamped = get("stdout=1&stderr=1&timestamps=1")
if status != 200 or isinstance(stamped, str):
    sys.exit(f"logs: {status} {stamped}")
stamps = [line.split(" ", 1)[0] for line in stamped]
times = [nanos(s) for s in stamps]

if sys.argv[3] == "stamp":
    n, form = int(sys.argv[4]), sys.argv[5]
    ns = times[n - 1]
    if form == "rfc3339":
        print(stamps[n - 1])
    elif form == "offset":
        day = time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(ns // 10**9 + 3600))
        print(f"{day}.{ns % 10**9:09d}+01:00")
    elif form == "unix":
        print(unix(ns))
    else:
        sys.exit(f"unknown stamp form {form}")
    sys.exit(0)


def at(m: re.Match[str]) -> str:
    return unix(times[int(m.group(1)) - 1] + int(m.group(2) or 0))


status, got = get(re.sub(r"\{t(\d+)([+-]\d+)?\}", at, sys.argv[3]))
if isinstance(got, str):
    print(f"{status} {got}")
else:
    print(" ".join(line.split()[-1] for line in got))
