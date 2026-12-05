import os
import pathlib
import signal
import socket
import subprocess
import sys
import time

mode = sys.argv[1]
sock = "/probe/engine.sock"
env = dict(os.environ, HOME="/probe", CTRS_STATE_DIR="/probe/state", CTRS_DATA_DIR="/probe/data", CTRS_SOCKET=sock, PATH="/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
with open("/probe/daemon.log", "wb") as log:
    proc = subprocess.Popen(["/qual-bin/ctrs", "daemon"], env=env, stdout=log, stderr=log)

    def deadline_wait(fn, duration=8):
        end = time.monotonic() + duration
        while time.monotonic() < end:
            value = fn()
            if value: return value
            if proc.poll() is not None: raise RuntimeError(f"daemon exited {proc.returncode}")
            time.sleep(0.02)
        raise RuntimeError("deadline expired")

    def api_threads():
        out = {}
        for p in pathlib.Path(f"/proc/{proc.pid}/task").iterdir():
            try:
                if (p / "comm").read_text().strip() == "ctrs-api":
                    out[int(p.name)] = (p / "wchan").read_text().strip()
            except FileNotFoundError: pass
        return out

    def children():
        out = {}
        for p in pathlib.Path("/proc").iterdir():
            if not p.name.isdigit(): continue
            try:
                status = (p / "status").read_text().splitlines()
                ppid = next(x for x in status if x.startswith("PPid:"))
                if int(ppid.split()[1]) == proc.pid:
                    out[int(p.name)] = (p / "comm").read_text().strip()
            except (FileNotFoundError, ProcessLookupError, StopIteration): pass
        return out

    def ping():
        if not os.path.exists(sock): return False
        try:
            s = socket.socket(socket.AF_UNIX); s.settimeout(1); s.connect(sock)
            s.sendall(b"GET /_ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            answer = s.recv(1024); s.close()
            return answer.startswith(b"HTTP/1.1 200")
        except OSError: return False

    try:
        deadline_wait(ping)
        deadline_wait(lambda: not api_threads())
        for fmt, codec in [("bz2", "bzip2"), ("xz", "xz"), ("zst", "zstd")]:
            body = pathlib.Path(f"/qual-fixtures/copy.tar.{fmt}").read_bytes()
            before = set(api_threads())
            s = socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect(sock)
            s.sendall(b"POST /v1.47/images/create?fromSrc=-&repo=stall HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n" + body[:20])
            def blocked(before=before, codec=codec):
                added = {tid: wait for tid, wait in api_threads().items() if tid not in before}
                names = children()
                if mode == "baseline" and codec not in names.values(): return None
                if mode == "candidate" and any(x in names.values() for x in ("bzip2", "xz", "zstd")): raise RuntimeError(f"unexpected codec child {names}")
                return added if any("unix" in w or "sock" in w for w in added.values()) else None
            active = deadline_wait(blocked)
            child_snapshot = children()
            print(f"STALLED {mode} {fmt} api_threads={active} children={child_snapshot}", flush=True)
            s.shutdown(socket.SHUT_RDWR); s.close()
            deadline_wait(lambda active=active: all(tid not in api_threads() for tid in active))
            deadline_wait(lambda: not any(name in ("bzip2", "xz", "zstd") for name in children().values()))
            if not deadline_wait(ping): raise RuntimeError("ping failed")
            deadline_wait(lambda: not api_threads())
            print(f"CLOSED {mode} {fmt} api_threads_released=true codec_children_reaped=true ping=ok", flush=True)
        body = pathlib.Path("/qual-fixtures/copy.tar.xz").read_bytes()
        before = set(api_threads())
        s = socket.socket(socket.AF_UNIX); s.settimeout(3); s.connect(sock)
        s.sendall(b"PUT /v1.47/containers/does-not-exist/archive?path=/ HTTP/1.1\r\nHost: localhost\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n" + body[:20])
        try:
            answer = s.recv(1024)
            print(f"EARLY_REFUSAL {mode} response={answer.splitlines()[0].decode() if answer else 'closed'}", flush=True)
        except TimeoutError:
            print(f"EARLY_REFUSAL {mode} response=still_waiting_at_3s", flush=True)
        finally:
            s.shutdown(socket.SHUT_RDWR); s.close()
        deadline_wait(lambda: not (set(api_threads()) - before))
        deadline_wait(lambda: not any(name in ("bzip2", "xz", "zstd") for name in children().values()))
        if not deadline_wait(ping): raise RuntimeError("ping failed")
        print(f"EARLY_REFUSAL_CLEANUP {mode} released=true ping=ok", flush=True)
    finally:
        proc.send_signal(signal.SIGTERM)
        try: proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill(); proc.wait(); print("daemon cleanup timed out", file=sys.stderr)
