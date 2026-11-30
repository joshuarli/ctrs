"""Container, stream and terminal cases for the four-cell runner (C3).

run.py imports this module: cases() lists the cases, and run_cell() runs
one cell of a case that needs more than arguments. Each cell starts from
its own state: the Docker CLI (the oracle, never the client under test)
runs the case's `before` commands against the cell's engine, then the
client runs, then `after` commands report the effect (container state,
files), which is compared with the other cells as stdout and stderr are.

Placeholders in arguments and commands: {local} is the cell's own working
directory (the case runs there; `local` files are made in it and its tree
after the case is an effect); {t0} is the Unix time before `before` ran.

PTY cases run the client on a pseudo-terminal it owns as its controlling
terminal, at 24 rows and 80 columns. A script of steps sends keys, waits
for output, resizes the terminal or sends signals. The transcript (with
CRLF read as LF) is the stdout compared, and whether the terminal's
attributes after the client exits equal those before it is an effect.

Declared normalizations, beyond run.py's: container IDs within one engine
when a case prints them (`ids`), and tar listings in place of raw archive
bytes when stdout is an archive (`stdout_tar`; the bytes are the engine's,
which differ between engines).
"""

import ctypes
import fcntl
import hashlib
import io
import os
import re
import select
import signal
import struct
import subprocess
import sys
import tarfile
import termios
import threading
import time
from collections.abc import Callable
from pathlib import Path
from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from run import Case, Run

IMAGE = "alpine:3.22"
def keep_rows(text: str, prefixes: tuple[str, ...]) -> str:
    """Each frame of a redrawn table with its header, the rows that begin
    with one of PREFIXES and the lines that only clear the screen."""
    kept = []
    for frame in text.split("\x1b[H"):
        lines = frame.split("\n")
        rows = [line for line in lines[1:] if line.startswith(prefixes) or not re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", line).strip()]
        kept.append("\n".join(lines[:1] + rows))
    return "\x1b[H".join(kept)


def frames(text: str) -> str:
    """A redrawn screen's distinct frames, in order."""
    out: list[str] = []
    for frame in text.split("\x1b[H"):
        if frame and (not out or out[-1] != frame):
            out.append(frame)
    return "\x1b[H".join(out)


RECENT = 24 * 3600


def recent(text: str) -> str:
    """Unix times within the last day read as <recent>: the fixture's own
    creation times, which differ from cell to cell."""
    now = time.time()
    return re.sub(r"\b1[6-9]\d{8}\b", lambda m: "<recent>" if abs(now - int(m.group())) < RECENT else m.group(), text)


def sh(name: str, script: str, *run_options: str) -> list[str]:
    """`docker run -d --name NAME OPTIONS alpine sh -c SCRIPT`."""
    return ["run", "-d", "--name", name, *run_options, IMAGE, "sh", "-c", script]


def rm(*names: str) -> list[str]:
    return ["rm", "-f", *names]


# A deterministic payload: every byte value, then a counter, so a dropped,
# repeated or reordered block shows.
PAYLOAD = bytes(range(256)) * 64 + b"".join(i.to_bytes(4, "big") for i in range(256 * 1024))

# Files a cp case makes in the container, with fixed modes and times.
TREE = (
    "mkdir -p /src/sub /src/empty && printf 'one\\n' > /src/a && printf 'two' > /src/sub/b"
    " && ln -s a /src/link && ln -s /src/sub /src/dirlink && ln /src/a /src/hard && chmod 4750 /src/sub/b && chmod 700 /src/empty"
    " && touch -d '2020-01-02 03:04:05' /src/a /src/sub/b /src/sub /src/empty /src && echo ready"
)


def cases(Case: "type[Case]") -> "list[Case]":
    c = []

    def add(name: str, *args: str, **kw) -> None:
        c.append(Case(name, list(args), kw.pop("env", {}), group="c3", **kw))

    for command in ["run", "create", "start", "stop", "restart", "kill", "wait", "rm", "exec", "attach", "logs", "events", "stats", "cp", "container run", "container rm", "system events"]:
        c.append(Case(f"c3 help {command}", [*command.split(), "--help"], {}, help=True, group="c3"))

    # run: exits, streams and arguments after the image.
    add("c3 run exit code and both streams", "run", "--rm", IMAGE, "sh", "-c", "echo out; echo err >&2; exit 3")
    add("c3 run exit 255", "run", "--rm", IMAGE, "sh", "-c", "exit 255")
    add("c3 run killed by signal", "run", "--rm", IMAGE, "sh", "-c", "kill -9 $$")
    add("c3 run missing executable 127", "run", "--rm", IMAGE, "c3-no-such-binary", ids=True)
    add("c3 run directory 126", "run", "--rm", IMAGE, "/etc", ids=True)
    add("c3 run not executable 126", "run", "--rm", IMAGE, "/etc/hosts", ids=True)
    add("c3 run missing image 125", "run", "--rm", "--pull", "never", "c3/no-such-image:1")
    add("c3 run bad pull option 125", "run", "--pull", "sometimes", IMAGE, "true")
    add("c3 run unknown flag 125", "run", "--c3-bogus", IMAGE)
    add("c3 run bad memory 125", "run", "-m", "lots", IMAGE)
    add("c3 run no image", "run")
    add("c3 run arguments after the image", "run", "--rm", IMAGE, "echo", "--help", "-h", "--rm", "--", "-d")
    add("c3 run image --help reaches the container", "run", "--rm", IMAGE, "--help", ids=True)
    add("c3 run attach stdout only", "run", "--rm", "-a", "stdout", IMAGE, "sh", "-c", "echo o; echo e >&2")
    add("c3 run attach and detach conflict", "run", "-d", "-a", "stdout", IMAGE, "true")
    add("c3 run tty without stdin", "run", "--rm", "-t", IMAGE, "sh", "-c", "printf 'a\\nb\\n'; exit 2")
    add("c3 run tty stdin not a terminal", "run", "--rm", "-it", IMAGE, "true", stdin=b"")
    add("c3 run stdin half-close", "run", "--rm", "-i", IMAGE, "sh", "-c", "cat; echo after-eof", stdin=b"line one\nline two")
    add("c3 run stdin binary integrity", "run", "--rm", "-i", IMAGE, "sha256sum", stdin=PAYLOAD)
    add("c3 run large stdout integrity", "run", "--rm", IMAGE, "sh", "-c", "head -c 8000000 /dev/zero | tr '\\0' x; echo; echo tail >&2")
    add("c3 run env workdir user and labels", "run", "--rm", "-e", "C3A=1", "-e", "C3B", "-w", "/tmp", "-u", "65534", "-l", "c3=yes", "--hostname", "c3host", IMAGE, "sh", "-c", "echo $C3A ${C3B:-unset}; pwd; id -u; hostname", env={"C3B": "from-client"})
    add("c3 run entrypoint override", "run", "--rm", "--entrypoint", "echo", IMAGE, "via", "entrypoint")
    add("c3 run detached prints the id", "run", "-d", "--name", "c3-detached", IMAGE, "sleep", "30", before=[rm("c3-detached")], after=[["inspect", "-f", "{{.State.Running}} {{.Name}} {{.Config.Tty}}", "c3-detached"], rm("c3-detached")], ids=True)
    add("c3 run name in use", "run", "--name", "c3-dup", IMAGE, "true", before=[rm("c3-dup"), ["create", "--name", "c3-dup", IMAGE, "true"]], after=[rm("c3-dup")], ids=True)
    add("c3 run rm removes the container", "run", "--rm", "--name", "c3-gone", IMAGE, "true", before=[rm("c3-gone")], after=[["ps", "-a", "--filter", "name=c3-gone", "--format", "{{.Names}}"]])
    add("c3 run publish expose and volumes", "run", "--name", "c3-opts", "-p", "127.0.0.1:{case_port}:80/tcp", "--expose", "7000-7001", "-v", "/c3vol", "--tmpfs", "/c3tmp:size=1m", "--restart", "no", "--init", "--read-only", IMAGE, "true",
        before=[rm("c3-opts")], after=[["inspect", "-f", "{{json .HostConfig.PortBindings}} {{json .Config.ExposedPorts}} {{json .Config.Volumes}} {{json .HostConfig.Tmpfs}} {{.HostConfig.Init}} {{.HostConfig.ReadonlyRootfs}}", "c3-opts"], rm("c3-opts")])
    add("c3 run resources", "run", "--name", "c3-res", "-m", "64m", "--memory-swap", "128m", "--cpus", "1.5", "--pids-limit", "50", "--cpu-shares", "512", "--ulimit", "nofile=1024:2048", "--shm-size", "8m", "--oom-score-adj", "100", IMAGE, "true",
        before=[rm("c3-res")], after=[["inspect", "-f", "{{.HostConfig.Memory}} {{.HostConfig.MemorySwap}} {{.HostConfig.NanoCpus}} {{.HostConfig.PidsLimit}} {{.HostConfig.CpuShares}} {{json .HostConfig.Ulimits}} {{.HostConfig.ShmSize}} {{.HostConfig.OomScoreAdj}}", "c3-res"], rm("c3-res")])
    add("c3 run refused flag", "run", "--gpus", "all", IMAGE, "true")

    # create, start, attach to start.
    add("c3 create then start -a", "start", "-a", "c3-created", before=[rm("c3-created"), ["create", "--name", "c3-created", IMAGE, "sh", "-c", "echo from-start; exit 6"]], after=[["inspect", "-f", "{{.State.ExitCode}}", "c3-created"], rm("c3-created")])
    add("c3 create prints the id", "create", "--name", "c3-made", "-e", "X=1", IMAGE, "echo", "hi", before=[rm("c3-made")], after=[["inspect", "-f", "{{.State.Status}} {{json .Config.Cmd}} {{json .Config.Env}}", "c3-made"], rm("c3-made")], ids=True)
    add("c3 start several and a missing one", "start", "c3-s1", "c3-missing", "c3-s2", before=[rm("c3-s1", "c3-s2"), ["create", "--name", "c3-s1", IMAGE, "sleep", "30"], ["create", "--name", "c3-s2", IMAGE, "sleep", "30"]], after=[["inspect", "-f", "{{.Name}} {{.State.Running}}", "c3-s1", "c3-s2"], rm("c3-s1", "c3-s2")])
    add("c3 start -i stdin", "start", "-ai", "c3-cat", stdin=b"to the started container\n", before=[rm("c3-cat"), ["create", "-i", "--name", "c3-cat", IMAGE, "cat"]], after=[rm("c3-cat")])

    # stop, restart, kill, wait, rm.
    add("c3 stop with timeout", "stop", "-t", "1", "c3-stop", "c3-missing", before=[rm("c3-stop"), sh("c3-stop", "trap '' TERM; sleep 60")], after=[["inspect", "-f", "{{.State.Status}} {{.State.ExitCode}}", "c3-stop"], rm("c3-stop")])
    add("c3 stop with signal", "stop", "-s", "USR1", "-t", "5", "c3-stopsig", before=[rm("c3-stopsig"), sh("c3-stopsig", "trap 'exit 42' USR1; while :; do sleep 0.1; done")], after=[["inspect", "-f", "{{.State.ExitCode}}", "c3-stopsig"], rm("c3-stopsig")])
    add("c3 stop time and timeout conflict", "stop", "--time", "1", "-t", "1", "c3-x")
    add("c3 stop deprecated time", "stop", "--time", "1", "c3-missing")
    add("c3 restart", "restart", "-t", "1", "c3-restart", before=[rm("c3-restart"), sh("c3-restart", "echo started; sleep 60")], after=[["logs", "c3-restart"], ["inspect", "-f", "{{.State.Running}} {{.RestartCount}}", "c3-restart"], rm("c3-restart")])
    add("c3 kill with signal", "kill", "-s", "TERM", "c3-kill", "c3-missing", before=[rm("c3-kill"), sh("c3-kill", "trap 'exit 9' TERM; while :; do sleep 0.1; done")], after=[["wait", "c3-kill"], rm("c3-kill")])
    add("c3 kill bad signal", "kill", "-s", "C3BOGUS", "c3-kills", before=[rm("c3-kills"), sh("c3-kills", "sleep 60")], after=[rm("c3-kills")])
    add("c3 wait several", "wait", "c3-w1", "c3-w2", "c3-missing", before=[rm("c3-w1", "c3-w2"), sh("c3-w1", "exit 3"), sh("c3-w2", "sleep 1; exit 4")], after=[rm("c3-w1", "c3-w2")])
    add("c3 rm running needs force", "rm", "c3-rmrun", before=[rm("c3-rmrun"), sh("c3-rmrun", "sleep 60")], after=[["inspect", "-f", "{{.State.Running}}", "c3-rmrun"], rm("c3-rmrun")], ids=True)
    add("c3 rm force and missing", "rm", "-f", "-v", "c3-rmf", "c3-missing", before=[rm("c3-rmf"), sh("c3-rmf", "sleep 60")], after=[["ps", "-a", "--filter", "name=c3-rmf", "--format", "{{.Names}}"]])
    add("c3 rm missing", "rm", "c3-missing")
    add("c3 container remove alias", "container", "remove", "c3-alias", before=[rm("c3-alias"), ["create", "--name", "c3-alias", IMAGE, "true"]])

    # logs.
    logs_before = [rm("c3-logs"), ["run", "--name", "c3-logs", IMAGE, "sh", "-c", "for i in 1 2 3 4 5; do echo out$i; sleep 0.05; echo err$i >&2; sleep 0.05; done"]]
    add("c3 logs both streams", "logs", "c3-logs", before=logs_before, after=[rm("c3-logs")])
    add("c3 logs tail", "logs", "-n", "2", "c3-logs", before=logs_before, after=[rm("c3-logs")])
    add("c3 logs follow exited", "logs", "-f", "c3-logs", before=logs_before, after=[rm("c3-logs")])
    add("c3 logs timestamps", "logs", "-t", "--tail", "1", "c3-logs", before=logs_before, after=[rm("c3-logs")], times=True)
    add("c3 logs since future", "logs", "--since", "2099-01-01T00:00:00Z", "c3-logs", before=logs_before, after=[rm("c3-logs")])
    add("c3 logs bad since", "logs", "--since", "yesterday", "c3-logs", before=logs_before, after=[rm("c3-logs")])
    add("c3 logs tty container", "logs", "c3-ttylogs", before=[rm("c3-ttylogs"), ["run", "-t", "--name", "c3-ttylogs", IMAGE, "sh", "-c", "echo tty-out; echo tty-err >&2"]], after=[rm("c3-ttylogs")])
    add("c3 logs missing", "logs", "c3-missing")
    add("c3 logs needs one argument", "logs")
    add("c3 logs follow until exit", "logs", "-f", "c3-follow", before=[rm("c3-follow"), sh("c3-follow", "sleep 2; echo late; sleep 1; echo later >&2")], after=[rm("c3-follow")])
    add("c3 logs follow interrupted", "logs", "-f", "c3-quiet", before=[rm("c3-quiet"), sh("c3-quiet", "echo first; sleep 60")], after=[rm("c3-quiet")], signals=[(2.0, "SIGINT")],
        note="oracle defect: Docker CLI 29.10.0 races its own cancellation; it exits 130 silently or 1 with 'use of closed network connection'")

    # exec.
    exec_before = [rm("c3-exec"), sh("c3-exec", "sleep 120")]
    add("c3 exec exit code", "exec", "c3-exec", "sh", "-c", "echo x; echo y >&2; exit 4", before=exec_before, after=[rm("c3-exec")])
    add("c3 exec stdin", "exec", "-i", "c3-exec", "sh", "-c", "cat; echo done", stdin=b"piped\n", before=exec_before, after=[rm("c3-exec")])
    add("c3 exec env workdir user", "exec", "-e", "C3E=2", "-w", "/tmp", "-u", "65534", "c3-exec", "sh", "-c", "echo $C3E; pwd; id -u", before=exec_before, after=[rm("c3-exec")])
    add("c3 exec detached", "exec", "-d", "c3-exec", "sh", "-c", "touch /tmp/c3-done", before=exec_before, after=[["exec", "c3-exec", "sh", "-c", "sleep 1; ls /tmp/c3-done"], rm("c3-exec")])
    add("c3 exec missing executable", "exec", "c3-exec", "c3-no-such-binary", before=exec_before, after=[rm("c3-exec")])
    add("c3 exec stopped container", "exec", "c3-stopped", "true", before=[rm("c3-stopped"), ["create", "--name", "c3-stopped", IMAGE, "true"]], after=[rm("c3-stopped")], ids=True)
    add("c3 exec arguments after the command", "exec", "c3-exec", "echo", "-i", "--help", "-t", before=exec_before, after=[rm("c3-exec")])
    add("c3 exec tty without terminal", "exec", "-t", "c3-exec", "sh", "-c", "echo tty", before=exec_before, after=[rm("c3-exec")])

    # attach.
    add("c3 attach until exit", "attach", "c3-att", before=[rm("c3-att"), sh("c3-att", "sleep 2; echo attached-out; echo attached-err >&2; exit 5")], after=[rm("c3-att")])
    add("c3 attach stopped", "attach", "c3-attstop", before=[rm("c3-attstop"), ["create", "--name", "c3-attstop", IMAGE, "true"]], after=[rm("c3-attstop")])
    add("c3 attach stdin", "attach", "c3-attin", stdin=b"typed\n", before=[rm("c3-attin"), ["run", "-d", "-i", "--name", "c3-attin", IMAGE, "sh", "-c", "read x; echo got:$x"]], after=[rm("c3-attin")])
    add("c3 attach sig-proxy", "attach", "c3-attsig", before=[rm("c3-attsig"), sh("c3-attsig", "trap 'echo trapped; exit 8' INT; while :; do sleep 0.1; done")], after=[rm("c3-attsig")], signals=[(2.0, "SIGINT")])

    # Signals through run.
    add("c3 run sig-proxy forwards", "run", "--rm", IMAGE, "sh", "-c", "trap 'echo trapped-int; exit 7' INT; echo ready; while :; do sleep 0.1; done", signals=[(3.0, "SIGINT")])
    add("c3 run sig-proxy term", "run", "--rm", IMAGE, "sh", "-c", "trap 'echo trapped-term; exit 9' TERM; echo ready; while :; do sleep 0.1; done", signals=[(3.0, "SIGTERM")])
    add("c3 run three interrupts force exit", "run", "--rm", "--name", "c3-force", IMAGE, "sh", "-c", "trap '' INT; echo ready; sleep 30", signals=[(3.0, "SIGINT"), (3.3, "SIGINT"), (3.6, "SIGINT")], before=[rm("c3-force")], after=[rm("c3-force")])
    add("c3 wait interrupted", "wait", "c3-waitint", before=[rm("c3-waitint"), sh("c3-waitint", "sleep 60")], after=[rm("c3-waitint")], signals=[(2.0, "SIGINT")])

    # events and stats.
    add("c3 events window", "events", "--since", "{t0}", "--until", "0s", "--filter", "container=c3-ev", "--format", "{{.Type}} {{.Action}} {{.Actor.Attributes.name}}",
        before=[["__sleep__", "1.2"], rm("c3-ev"), ["run", "--name", "c3-ev", IMAGE, "true"], rm("c3-ev"), ["__sleep__", "1.2"]])
    add("c3 events json shape", "events", "--since", "{t0}", "--until", "0s", "--filter", "container=c3-evj", "--filter", "event=start", "--format", "{{json .Actor.Attributes}} {{.Scope}}",
        before=[["__sleep__", "1.2"], rm("c3-evj"), ["run", "--name", "c3-evj", "-l", "c3=ev", IMAGE, "true"], rm("c3-evj"), ["__sleep__", "1.2"]])
    add("c3 events bad format", "events", "--format", "{{.Nope")
    add("c3 events bad filter", "events", "--filter", "nonsense")
    add("c3 stats no-stream", "stats", "--no-stream", "--format", "{{.Name}} {{.Container}}", "c3-stats", before=[rm("c3-stats"), sh("c3-stats", "sleep 60")], after=[rm("c3-stats")])
    add("c3 stats missing", "stats", "--no-stream", "c3-missing")
    add("c3 stats stream interrupted", "stats", "--format", "{{.Name}} {{.Container}}", "c3-sstream", before=[rm("c3-sstream"), sh("c3-sstream", "sleep 60")], after=[rm("c3-sstream")], signals=[(3.0, "SIGINT")], frames=True)
    add("c3 stats stream ends with its container", "stats", "--format", "{{.Name}}", "c3-sgone", before=[rm("c3-sgone"), sh("c3-sgone", "sleep 2")], after=[rm("c3-sgone")], frames=True, timeout=15,
        note="Docker never ends: the stopped container stays on the table with -- values")
    add("c3 events interrupted", "events", "--filter", "container=c3-none", signals=[(2.0, "SIGINT")])
    add("c3 stats fields", "stats", "--no-stream", "--no-trunc", "--format", "{{len .ID}} {{.Name}} {{.PIDs}}", "c3-stats", before=[rm("c3-stats"), sh("c3-stats", "sleep 60")], after=[rm("c3-stats")])

    # cp: both directions, archives on stdin and stdout, links and modes.
    cp_before = [rm("c3-cp"), sh("c3-cp", TREE + "; sleep 120"), ["exec", "c3-cp", "sh", "-c", "while ! test -e /src; do sleep 0.1; done; sleep 0.5"]]
    cp_after = [rm("c3-cp")]
    add("c3 cp file out", "cp", "c3-cp:/src/a", "{local}/a-copy", before=cp_before, after=cp_after, local={})
    add("c3 cp dir out", "cp", "c3-cp:/src", "{local}/tree", before=cp_before, after=cp_after, local={})
    add("c3 cp dir contents out", "cp", "c3-cp:/src/.", "{local}/existing", before=cp_before, after=cp_after, local={"existing/": None})
    add("c3 cp into existing dir", "cp", "c3-cp:/src/sub", "{local}/existing", before=cp_before, after=cp_after, local={"existing/": None})
    add("c3 cp follow link out", "cp", "-L", "c3-cp:/src/link", "{local}/followed", before=cp_before, after=cp_after, local={})
    add("c3 cp link not followed", "cp", "c3-cp:/src/link", "{local}/kept", before=cp_before, after=cp_after, local={})
    add("c3 cp archive to stdout", "cp", "c3-cp:/src", "-", before=cp_before, after=cp_after, stdout_tar=True, tar_times=True)
    add("c3 cp missing source", "cp", "c3-cp:/nope", "{local}/x", before=cp_before, after=cp_after, local={}, ids=True)
    add("c3 cp file onto dir", "cp", "c3-cp:/src", "{local}/file", before=cp_before, after=cp_after, local={"file": b"x"})
    add("c3 cp between containers", "cp", "c3-cp:/a", "c3-cp:/b")
    add("c3 cp no container", "cp", "a", "b")
    add("c3 cp file in", "cp", "{local}/in.txt", "c3-cp:/tmp/", before=cp_before, after=[["exec", "c3-cp", "stat", "-c", "%n %a %s %Y", "/tmp/in.txt"], *cp_after], local={"in.txt": (b"payload\n", 0o640)})
    add("c3 cp dir in", "cp", "{local}/dir", "c3-cp:/tmp/indir", before=cp_before, after=[["exec", "c3-cp", "sh", "-c", "cd /tmp/indir && find . | sort | while read f; do stat -c '%n %F %a %s %Y' \"$f\"; done; readlink ln"], *cp_after],
        local={"dir/": None, "dir/f": (b"f\n", 0o600), "dir/sub/": None, "dir/sub/g": (PAYLOAD[:70000], 0o755), "dir/ln": ("->", "f")})
    add("c3 cp dir in archive mode", "cp", "-a", "{local}/dir", "c3-cp:/tmp/adir", before=cp_before, after=[["exec", "c3-cp", "sh", "-c", "cd /tmp/adir && find . | sort | while read f; do stat -c '%n %a' \"$f\"; done"], *cp_after],
        local={"dir/": None, "dir/f": (b"f\n", 0o600)})
    add("c3 cp archive from stdin", "cp", "-", "c3-cp:/tmp", stdin=None, before=cp_before, after=[["exec", "c3-cp", "cat", "/tmp/from-stdin/x"], *cp_after], local={"__stdin_tar__": {"from-stdin/x": b"in the archive\n"}})
    add("c3 cp stdin to a file is refused", "cp", "-", "c3-cp:/src/a", stdin=b"", before=cp_before, after=cp_after)
    add("c3 cp missing local source", "cp", "{local}/nope", "c3-cp:/tmp", before=cp_before, after=cp_after, local={})

    # Bounded memory: the client's peak RSS while large archives and logs stream.
    big = [rm("c3-big"), sh("c3-big", "head -c 536870912 /dev/zero > /big; echo ready; sleep 300"), ["exec", "c3-big", "sh", "-c", "while ! test -s /big || test $(stat -c %s /big) -lt 536870912; do sleep 0.2; done"]]
    add("c3 cp large out bounded", "cp", "c3-big:/big", "{local}/big", before=big, after=[rm("c3-big")], local={}, rss_limit_mib=64, timeout=600)
    add("c3 cp large in bounded", "cp", "{local}/big", "c3-big:/tmp/big-in", before=big, after=[["exec", "c3-big", "stat", "-c", "%s", "/tmp/big-in"], rm("c3-big")], local={"big": ("zeros", 536870912)}, rss_limit_mib=64, timeout=600)
    add("c3 logs large bounded", "logs", "c3-biglogs", before=[rm("c3-biglogs"), ["run", "--name", "c3-biglogs", IMAGE, "sh", "-c", "head -c 268435456 /dev/zero | tr '\\0' 'y' | fold -w 1000"]], after=[rm("c3-biglogs")], rss_limit_mib=64, timeout=600)

    # Terminals.
    add("c3 pty run interactive shell", "run", "-it", "--rm", IMAGE, "sh", pty=[("expect", "# "), ("send", b"echo hi-there\r"), ("expect", "hi-there\r\n"), ("send", b"exit 3\r")])
    add("c3 pty run resize", "run", "-it", "--rm", IMAGE, "sh", "-c", "stty size; read x; stty size", pty=[("expect", "24 80"), ("resize", 40, 100), ("sleep", 1.0), ("send", b"\r"), ("expect", "40 100")])
    add("c3 pty run ctrl-c reaches the container", "run", "-it", "--rm", IMAGE, "sh", "-c", "trap 'echo got-int; exit 4' INT; echo ready; while :; do sleep 0.1; done", pty=[("expect", "ready"), ("send", b"\x03")])
    add("c3 pty run detach keys", "run", "-it", "--name", "c3-detach", IMAGE, "sh", pty=[("expect", "# "), ("send", b"\x10\x11")], before=[rm("c3-detach")], after=[["inspect", "-f", "{{.State.Running}}", "c3-detach"], rm("c3-detach")])
    add("c3 pty run custom detach keys", "run", "-it", "--detach-keys", "ctrl-x", "--name", "c3-detachx", IMAGE, "sh", pty=[("expect", "# "), ("send", b"\x18")], before=[rm("c3-detachx")], after=[["inspect", "-f", "{{.State.Running}}", "c3-detachx"], rm("c3-detachx")])
    add("c3 pty exec interactive", "exec", "-it", "c3-exec", "sh", "-c", "stty size; read x; echo read:$x", before=exec_before, after=[rm("c3-exec")], pty=[("expect", "24 80"), ("send", b"abc\r"), ("expect", "read:abc")])
    add("c3 pty attach detach", "attach", "c3-pattach", before=[rm("c3-pattach"), ["run", "-dit", "--name", "c3-pattach", IMAGE, "cat"]], after=[["inspect", "-f", "{{.State.Running}}", "c3-pattach"], rm("c3-pattach")], pty=[("sleep", 1.0), ("send", b"inside\r"), ("expect", "inside\r\ninside"), ("send", b"\x10\x11")])
    add("c3 pty exec detach keys", "exec", "-it", "c3-exec", "cat", before=exec_before, after=[["exec", "c3-exec", "true"], rm("c3-exec")], pty=[("sleep", 1.0), ("send", b"ab\r"), ("expect", "ab\r\nab"), ("send", b"\x10\x11")])
    add("c3 pty exec resize", "exec", "-it", "c3-exec", "sh", "-c", "stty size; read x; stty size", before=exec_before, after=[rm("c3-exec")], pty=[("expect", "24 80"), ("resize", 30, 90), ("sleep", 1.0), ("send", b"\r"), ("expect", "30 90")])
    add("c3 pty cp progress summary", "cp", "c3-cp:/src/a", "{local}/a-copy", before=cp_before, after=cp_after, local={}, pty=[("sleep", 0.5)])
    add("c3 pty start -ai", "start", "-ai", "c3-pstart", before=[rm("c3-pstart"), ["create", "-it", "--name", "c3-pstart", IMAGE, "sh", "-c", "read x; echo started:$x; exit 2"]], after=[rm("c3-pstart")], pty=[("sleep", 1.0), ("send", b"zz\r"), ("expect", "started:zz")])
    add("c3 pty raw mode restored after force exit", "run", "-it", "--rm", "--name", "c3-ptyforce", IMAGE, "sh", "-c", "echo ready; sleep 30", pty=[("expect", "ready"), ("signal", "SIGTERM"), ("sleep", 0.3), ("signal", "SIGTERM"), ("sleep", 0.3), ("signal", "SIGTERM")], before=[rm("c3-ptyforce")], after=[rm("c3-ptyforce")])
    add("c3 pty raw mode restored after hangup", "run", "-it", "--rm", "--sig-proxy=false", "--name", "c3-ptyhup", IMAGE, "sh", "-c", "echo ready; sleep 30", pty=[("expect", "ready"), ("signal", "SIGHUP")], before=[rm("c3-ptyhup")], after=[rm("c3-ptyhup")],
        note="oracle defect: Docker CLI 29.10.0 dies by SIGHUP with the terminal still raw; ctrs client restores it first and dies by the same signal")
    return c


def substitute(words: list[str], local: str, t0: int) -> list[str]:
    return [w.replace("{local}", local).replace("{t0}", str(t0)) for w in words]


def make_local(root: Path, spec: dict) -> bytes | None:
    """Makes the case's local files; returns an archive for stdin when the
    spec asks for one."""
    stdin = None
    for name, value in spec.items():
        if name == "__stdin_tar__":
            buf = io.BytesIO()
            with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as t:
                for member, data in value.items():
                    info = tarfile.TarInfo(member)
                    info.size, info.mode, info.mtime = len(data), 0o644, 1_600_000_000
                    t.addfile(info, io.BytesIO(data))
            stdin = buf.getvalue()
            continue
        path = root / name.rstrip("/")
        path.parent.mkdir(parents=True, exist_ok=True)
        if name.endswith("/"):
            path.mkdir(exist_ok=True)
        elif isinstance(value, tuple) and value[0] == "->":
            os.symlink(value[1], path)
        elif isinstance(value, tuple) and value[0] == "zeros":
            with open(path, "wb") as f:
                f.truncate(value[1])
        elif isinstance(value, tuple):
            path.write_bytes(value[0])
            path.chmod(value[1])
        else:
            path.write_bytes(value)
    for path in sorted(root.rglob("*"), key=lambda p: -len(p.parts)):
        os.utime(path, (1_600_000_000, 1_600_000_000), follow_symlinks=False)
    os.utime(root, (1_600_000_000, 1_600_000_000))
    return stdin


def tree(root: Path) -> str:
    """The local tree after a case: each entry's type, mode, size, time and
    content hash, or link target."""
    lines = []
    for path in sorted(root.rglob("*")):
        st = path.lstat()
        rel = path.relative_to(root)
        if path.is_symlink():
            lines.append(f"{rel} link -> {os.readlink(path)}")
        elif path.is_dir():
            lines.append(f"{rel} dir {st.st_mode & 0o7777:o} {int(st.st_mtime)}")
        else:
            digest = hashlib.sha256(path.read_bytes()).hexdigest()[:16] if st.st_size < (64 << 20) else f"{st.st_size} bytes"
            lines.append(f"{rel} file {st.st_mode & 0o7777:o} {st.st_size} {int(st.st_mtime)} {digest} links={st.st_nlink}")
    return "\n".join(lines) + "\n"


TAR_KINDS = {tarfile.REGTYPE: "file", tarfile.AREGTYPE: "file", tarfile.DIRTYPE: "dir", tarfile.SYMTYPE: "link", tarfile.LNKTYPE: "hardlink",
             tarfile.CHRTYPE: "char", tarfile.BLKTYPE: "block", tarfile.FIFOTYPE: "fifo"}


def tar_listing(data: bytes, times: bool) -> str:
    """The members of a tar archive, maybe compressed, in order: name,
    type, mode, owner, size, modification time when `times`, link target
    and content hash."""
    try:
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:*") as t:
            lines = []
            for m in t:
                digest = ""
                if m.isfile():
                    f = t.extractfile(m)
                    digest = hashlib.sha256(f.read() if f else b"").hexdigest()[:16]
                when = f" {m.mtime}" if times else ""
                lines.append(f"{m.name} {TAR_KINDS.get(m.type, repr(m.type))} {m.mode:o} {m.uid}:{m.gid} {m.size}{when} {m.linkname} {digest}")
            return "\n".join(lines) + "\n"
    except (tarfile.TarError, EOFError) as e:
        return f"<not a tar archive: {type(e).__name__}> {len(data)} bytes\n"


def usage_peak(usage: object) -> int:
    """One `wait4` rusage's `ru_maxrss` in bytes, which charges the whole
    tree the reaper waited for."""
    maxrss = getattr(usage, "ru_maxrss", 0)
    return int(maxrss) if os.uname().sysname == "Darwin" else int(maxrss) * 1024


class PeakRSS:
    """The peak resident memory of one process on its own.

    `wait4`'s `ru_maxrss` charges a process the memory of every child it
    reaped; an `ssh://` client's `ssh` buffers much of the stream (about
    245 MiB on a large copy) and this client reaps it where Docker exits
    without reaping it, so the kernel's own high-water mark for the process
    (macOS's `ri_lifetime_max_phys_footprint`, Linux's `VmHWM`, neither of
    which any child adds to) is read while the process runs. The mark only
    grows, so the last reading before the process exits is its peak.
    """

    def __init__(self, pid: int) -> None:
        self.pid = pid
        self.peak = 0

    def sample(self) -> None:
        value = self._read()
        if value is not None and value > self.peak:
            self.peak = value

    def _read(self) -> int | None:
        if sys.platform == "darwin":
            return _darwin_peak(self.pid)
        if sys.platform.startswith("linux"):
            return _linux_peak(self.pid)
        return None


def _linux_peak(pid: int) -> int | None:
    try:
        with open(f"/proc/{pid}/status", encoding="ascii") as status:
            for line in status:
                if line.startswith("VmHWM:"):
                    return int(line.split()[1]) * 1024
    except (OSError, ValueError, IndexError):
        return None
    return None


class _RusageInfoV4(ctypes.Structure):
    """`struct rusage_info_v4`, up to the field read."""

    _fields_ = [
        ("ri_uuid", ctypes.c_uint8 * 16),
        *((name, ctypes.c_uint64) for name in (
            "ri_user_time", "ri_system_time", "ri_pkg_idle_wakeups", "ri_interrupt_wkups", "ri_pageins",
            "ri_wired_size", "ri_resident_size", "ri_phys_footprint", "ri_proc_start_abstime",
            "ri_proc_exit_abstime", "ri_child_user_time", "ri_child_system_time",
            "ri_child_pkg_idle_wakeups", "ri_child_interrupt_wkups", "ri_child_pageins",
            "ri_child_elapsed_abstime", "ri_diskio_bytesread", "ri_diskio_byteswritten",
            "ri_cpu_time_qos_default", "ri_cpu_time_qos_maintenance", "ri_cpu_time_qos_background",
            "ri_cpu_time_qos_utility", "ri_cpu_time_qos_legacy", "ri_cpu_time_qos_user_initiated",
            "ri_cpu_time_qos_user_interactive", "ri_billed_system_time", "ri_serviced_system_time",
            "ri_logical_writes", "ri_lifetime_max_phys_footprint")),
    ]


_libproc: ctypes.CDLL | None = None


def _darwin_peak(pid: int) -> int | None:
    global _libproc
    if _libproc is None:
        _libproc = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
        _libproc.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
    info = _RusageInfoV4()
    if _libproc.proc_pid_rusage(pid, 4, ctypes.byref(info)) != 0:
        return None
    return int(info.ri_lifetime_max_phys_footprint)


def wait_with_rusage(p: subprocess.Popen[bytes], stdin: bytes | None, timeout: float, signals: list[tuple[float, str]]) -> tuple[int, bytes, bytes, int]:
    outs: dict[str, bytes] = {}

    def drain(name: str, pipe: io.BufferedReader) -> None:
        outs[name] = pipe.read()

    readers = [threading.Thread(target=drain, args=(n, pipe)) for n, pipe in (("out", p.stdout), ("err", p.stderr))]
    for r in readers:
        r.start()

    def feed() -> None:
        try:
            if stdin:
                p.stdin.write(stdin)
            p.stdin.close()
        except OSError:
            pass

    writer = threading.Thread(target=feed)
    writer.start()
    start = time.monotonic()
    for at, name in signals:
        time.sleep(max(0.0, at - (time.monotonic() - start)))
        if p.poll() is None:
            p.send_signal(getattr(signal, name))
    rss = PeakRSS(p.pid)
    deadline = start + timeout
    while True:
        rss.sample()
        pid, status, usage = os.wait4(p.pid, os.WNOHANG)
        if pid:
            break
        if time.monotonic() > deadline:
            p.kill()
            pid, status, usage = os.wait4(p.pid, 0)
            break
        time.sleep(0.02)
    p.returncode = os.waitstatus_to_exitcode(status)
    writer.join()
    for r in readers:
        r.join()
    return p.returncode, outs.get("out", b""), outs.get("err", b""), rss.peak or usage_peak(usage)


def run_signalled(argv: list[str], env: dict[str, str], timeout: float, stdin: bytes | None, cwd: str | None, signals: list[tuple[float, str]], Run: "type[Run]") -> "Run":
    p = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    code, out, err, rss = wait_with_rusage(p, stdin, timeout, signals)
    return Run(code, out.decode(errors="replace"), err.decode(errors="replace"), rss=rss, raw=out)


def run_pty(argv: list[str], env: dict[str, str], steps: list[tuple], timeout: float, cwd: str) -> tuple[int, str, bool, str]:
    """Runs the client on a new PTY under a shell that owns it as its
    controlling terminal, records `stty -g` before and after the client,
    and plays the steps. Signals go to the client itself."""
    master, slave = os.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    state = Path(cwd) / ".stty"
    wrapper = ["/bin/sh", "-c", 'stty -g > "$0"; "$@"; c=$?; stty -g > "$0.after"; exit $c', str(state), *argv]

    def controlling() -> None:
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    p = subprocess.Popen(wrapper, env=env, cwd=cwd, stdin=slave, stdout=slave, stderr=slave, start_new_session=True, preexec_fn=controlling)
    os.close(slave)
    transcript = b""
    failure = ""

    def client_pid() -> int | None:
        r = subprocess.run(["pgrep", "-P", str(p.pid)], capture_output=True, text=True, check=False)
        pids = r.stdout.split()
        return int(pids[0]) if pids else None

    def read_for(seconds: float) -> None:
        nonlocal transcript
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            r, _, _ = select.select([master], [], [], max(0.0, min(0.05, end - time.monotonic())))
            if r:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    return
                if not chunk:
                    return
                transcript += chunk

    for step in steps:
        if step[0] == "expect":
            want = step[1].encode() if isinstance(step[1], str) else step[1]
            end = time.monotonic() + 20
            while want not in transcript and time.monotonic() < end and p.poll() is None:
                read_for(0.05)
            read_for(0.05)
            if want not in transcript:
                failure = f"never saw {step[1]!r}"
                break
        elif step[0] == "send":
            os.write(master, step[1])
        elif step[0] == "resize":
            fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", step[1], step[2], 0, 0))
        elif step[0] == "sleep":
            read_for(step[1])
        elif step[0] == "signal":
            pid = client_pid()
            if pid:
                os.kill(pid, getattr(signal, step[1]))
    end = time.monotonic() + timeout
    while p.poll() is None and time.monotonic() < end:
        read_for(0.1)
    if p.poll() is None:
        p.kill()
        failure = failure or "still running"
    read_for(0.3)
    os.close(master)
    before = state.read_text() if state.exists() else "missing"
    after = Path(str(state) + ".after").read_text() if Path(str(state) + ".after").exists() else "missing"
    for f in (state, Path(str(state) + ".after")):
        f.unlink(missing_ok=True)
    return p.wait(), transcript.decode(errors="replace").replace("\r\n", "\n"), before == after, failure


def run_cell(case: "Case", argv: list[str], env: dict[str, str], docker: str, host: str, work: Path, Run: "type[Run]", run: Callable[..., "Run"], oracle_env: dict[str, str] | None = None) -> "Run":
    """One cell of a stream case: `argv` with `env`; the Docker CLI steps
    before and after it with `oracle_env`, else `env`."""
    oracle_env = env if oracle_env is None else oracle_env
    slug = re.sub(r"[^a-z0-9]+", "-", case.name.lower()).strip("-")
    local = work / "local" / f"{slug}-{len(list((work / 'local').glob(slug + '-*'))) if (work / 'local').exists() else 0}"
    local.mkdir(parents=True, exist_ok=True)
    stdin = case.stdin
    if case.local is not None:
        made = make_local(local, case.local)
        if made is not None:
            stdin = made
    effects = []
    t0 = int(time.time())
    for command in case.before:
        if command[0] == "__sleep__":
            time.sleep(float(command[1]))
            if command is case.before[0]:
                t0 = int(time.time())
            continue
        r = run([docker, "-H", host, *substitute(command, str(local), t0)], oracle_env, timeout=600)
        if r.code != 0 and command[:2] != ["rm", "-f"]:
            effects.append(f"before {' '.join(command[:3])}: exit {r.code}: {r.err.strip()[-300:]}")
    full = substitute(argv, str(local), t0)
    if case.pty is not None:
        code, transcript, restored, failure = run_pty(full, env, case.pty, case.timeout, str(local))
        result = Run(code, transcript, "")
        effects.append(f"terminal restored: {restored}")
        if failure:
            effects.append(f"pty: {failure}")
    else:
        p = subprocess.Popen(full, env=env, cwd=str(local), stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        code, out, err, rss = wait_with_rusage(p, stdin, case.timeout, case.signals)
        text = tar_listing(out, case.tar_times) if case.stdout_tar else out.decode(errors="replace")
        if not case.stdout_tar and len(out) > 1 << 20:
            text = f"{len(out)} bytes, sha256 {hashlib.sha256(out).hexdigest()}\n"
        result = Run(code, text, err.decode(errors="replace"), rss=rss)
    for command in case.after:
        r = run([docker, "-H", host, *substitute(command, str(local), t0)], oracle_env, timeout=600)
        effects.append(f"{' '.join(command[:2])}: exit {r.code}\n{r.out}{r.err}")
    if case.local is not None:
        effects.append(tree(local).replace(str(local), "{local}"))
    result.effects = recent("\n".join(effects))
    if case.stdout_tar:
        result.out = recent(result.out)
    result.err = result.err.replace(str(local), "{local}")
    result.out = result.out.replace(str(local), "{local}")
    return result
