#!/usr/bin/env python3
"""Four-cell runner for the native client slice (C1).

    tests/client/run.py --reference unix:///tmp/ref.sock --ctrs unix://$CTRS_SOCKET \
        [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--out DIR]

Every case runs four times: the pinned Docker CLI and `ctrs client`, each
against the reference engine and the ctrs engine. Both engines get the same
small state first, made by the Docker CLI (the oracle), never by the client
under test. Cells, as docs/roadmap.md defines them:

  reference    Docker CLI x reference engine: the expected behavior.
  engine       Docker CLI x ctrs: compared with `reference`.
  client       ctrs client x reference: compared with `reference`.
  integrated   ctrs client x ctrs: compared with `engine` (the clients agree)
               and passes only when `engine` also matched `reference`.

Comparison is on exit status, stdout and stderr. Declared normalizations,
and nothing else: the client's name in usage and help text (`docker` reads
as `ctrs client`); relative times ("3 minutes ago", "Up 2 hours") and the
column padding they change; across engines also object IDs and absolute
timestamps. Per case, and declared in cases(): a client section that is the
client's own identity is left out ("server" part); rows Docker orders by Go
map iteration compare as a multiset; output that prints the engine's own
identity (version, kernel, OS) is not compared across engines, so its
integrated cell is the clients' agreement on the ctrs engine. Results go to
DIR/results.tsv with every raw output beside it. Docker's CLI must be the
pinned 29.10.0; the runner refuses another.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path

import stream_cases

PINNED_DOCKER = "29.10.0"
IMAGE = "alpine:3.22"
SECOND_IMAGE = "busybox:1.37"


@dataclass
class Case:
    name: str
    args: list[str]
    env: dict[str, str]
    # Which part of the output is compared: "all", or "server" (from the
    # "Server:" line on, for commands whose client section is the
    # client's own identity).
    part: str = "all"
    note: str = ""
    # Help text: the client's name is normalized in stdout too.
    help: bool = False
    # Rows Docker orders by Go map iteration (the repositories of one
    # image), which varies between runs: compared as a multiset of lines.
    unordered: bool = False
    # Output that prints the engine's own identity (version, OS, kernel):
    # the engine cell is not compared, and the integrated cell is the
    # clients' agreement on the ctrs engine.
    identity: bool = False
    # Stream and lifecycle cases (C3, tests/client/stream_cases.py): bytes
    # on stdin; Docker CLI commands run against the cell's engine before the
    # case and after it, whose output counts as the case's effect; signals
    # sent to the client as (seconds after start, name); a PTY script;
    # local files made in the case's working directory, whose tree after
    # the case counts as an effect; stdout read as a tar listing; container
    # IDs normalized within one engine; the client's peak RSS recorded.
    stdin: bytes | None = None
    before: list[list[str]] = field(default_factory=list)
    after: list[list[str]] = field(default_factory=list)
    signals: list[tuple[float, str]] = field(default_factory=list)
    pty: list[tuple] | None = None
    local: dict[str, object] | None = None
    tar_stdout: bool = False
    ids: bool = False
    timeout: int = 120
    rss_limit_mib: int | None = None
    # Log and event timestamps normalized within one engine: each cell's
    # container is a new one.
    times: bool = False
    # A redrawn table (`stats`): stdout read as its distinct frames, since
    # how many frames a run draws depends on its timing.
    frames: bool = False


def cases() -> list[Case]:
    c = []

    def add(name: str, *args: str, env: dict[str, str] | None = None, part: str = "all", note: str = "", unordered: bool = False, identity: bool = False) -> None:
        c.append(Case(name, list(args), env or {}, part, note, unordered=unordered, identity=identity))

    for command in ["version", "info", "ps", "images", "inspect", "container ls", "image ls", "system info", "container inspect", "image inspect"]:
        c.append(Case(f"help {command}", [*command.split(), "--help"], {}, help=True))
    add("version", "version", part="server", note="client section is ctrs client's identity", identity=True)
    add("version format server", "version", "--format", "{{.Server.Version}} {{.Server.APIVersion}} {{.Server.MinAPIVersion}} {{.Server.Os}}/{{.Server.Arch}}", identity=True)
    add("version format json server", "version", "--format", "{{json .Server}}", identity=True)
    add("version negotiated api", "version", "--format", "{{.Client.APIVersion}} {{.Client.DefaultAPIVersion}}", identity=True)
    add("version DOCKER_API_VERSION", "version", "--format", "{{.Client.APIVersion}}", env={"DOCKER_API_VERSION": "1.44"})
    add("version DOCKER_API_VERSION above server", "version", "--format", "{{.Client.APIVersion}}", env={"DOCKER_API_VERSION": "1.99"}, identity=True)
    add("version bad format", "version", "--format", "{{.Client.Version}")
    add("info", "info", part="server", note="client section is ctrs client's identity and plugins", identity=True)
    add("info format", "info", "--format", "{{.ServerVersion}} {{.OSType}} {{.Architecture}} {{.NCPU}} {{.Driver}}", identity=True)
    add("info format json plugins", "info", "--format", "{{json .Plugins}}")
    add("info format missing field", "info", "--format", "{{.Bogus}}")
    add("ps", "ps")
    add("ps all", "ps", "-a")
    add("ps quiet all", "ps", "-aq")
    add("ps no-trunc", "ps", "-a", "--no-trunc")
    add("ps size", "ps", "-s")
    add("ps last", "ps", "-n", "1")
    add("ps latest quiet", "ps", "-lq")
    add("ps format json", "ps", "-a", "--format", "json")
    add("ps format table", "ps", "-a", "--format", "table {{.Names}}\t{{.State}}\t{{.Label \"c1.role\"}}\t{{.Image}}")
    add("ps format raw", "ps", "-a", "--format", "raw")
    add("ps filter label", "ps", "-a", "--filter", "label=c1.role=web")
    add("ps filter status", "ps", "-a", "--filter", "status=exited", "--format", "{{.Names}}")
    add("ps filter name", "ps", "--filter", "name=c1-web", "--format", "{{.Names}} {{.Ports}}")
    add("ps bad template", "ps", "--format", "{{.Bogus}}")
    add("ps extra argument", "ps", "extra")
    add("ps unknown flag", "ps", "--bogus")
    add("ps bad int", "ps", "-n", "abc")
    add("ps bad filter", "ps", "-f", "nofilter")
    add("container ls alias", "container", "list", "-a", "--format", "{{.Names}}")
    add("images", "images")
    add("images all", "images", "-a", unordered=True)
    add("images quiet", "images", "-q", unordered=True)
    add("images digests", "images", "--digests", unordered=True)
    add("images no-trunc", "images", "--no-trunc", unordered=True)
    add("images tree", "images", "--tree")
    add("images repository", "images", "alpine", unordered=True)
    add("images format json", "images", "--format", "json", unordered=True)
    add("images format", "images", "--format", "{{.Repository}}:{{.Tag}} {{.Size}}", unordered=True)
    add("images filter reference", "images", "-f", "reference=c1/*", unordered=True)
    add("images too many", "images", "a", "b")
    add("images tree conflict", "images", "--tree", "-q")
    add("image ls alias", "image", "ls", "--format", "{{.Repository}}:{{.Tag}}", unordered=True)
    add("inspect container", "inspect", "c1-web")
    add("inspect format", "inspect", "-f", "{{.Name}} {{.State.Status}} {{.State.Running}} {{index .Config.Labels \"c1.role\"}}", "c1-web")
    add("inspect format json labels", "inspect", "-f", "{{json .Config.Labels}}", "c1-web")
    add("inspect format missing health", "inspect", "-f", "{{.State.Health}}", "c1-web")
    add("inspect format health status", "inspect", "-f", "{{.State.Health.Status}}", "c1-web")
    add("inspect json", "inspect", "--format", "json", "c1-web")
    add("inspect size", "inspect", "-s", "-f", "{{.SizeRootFs}}", "c1-web")
    add("inspect image", "inspect", "--type", "image", IMAGE)
    add("inspect image format", "inspect", "-f", "{{.Os}}/{{.Architecture}} {{.RepoTags}}", IMAGE)
    add("inspect several", "inspect", "-f", "{{.Id}}", "c1-web", IMAGE, "c1-missing")
    add("inspect missing", "inspect", "c1-missing")
    add("inspect bad type", "inspect", "--type", "bogus", "x")
    add("inspect no arguments", "inspect")
    add("container inspect", "container", "inspect", "-f", "{{.Name}}", "c1-web")
    add("container inspect missing", "container", "inspect", "c1-missing")
    add("image inspect", "image", "inspect", "-f", "{{.Id}}", IMAGE)
    add("image inspect missing", "image", "inspect", "c1-missing")
    add("context flag", "--context", "c1ctx", "ps", "-a", "--format", "{{.Names}}")
    add("context env", "ps", "-a", "--format", "{{.Names}}", env={"DOCKER_CONTEXT": "c1ctx"})
    add("context missing", "--context", "c1-nosuch", "ps")
    add("host and context", "-H", "unix:///nonexistent.sock", "--context", "c1ctx", "ps")
    add("missing socket", "-H", "unix:///nonexistent/c1.sock", "ps")
    add("bad host", "-H", "foo://bar", "ps")
    add("bad api version", "ps", env={"DOCKER_API_VERSION": "abc"})
    add("unknown command", "c1-bogus")
    add("unknown global flag", "--bogus", "ps")
    add("double dash", "--", "version", "--format", "{{.Server.Version}}", identity=True)
    return c


DURATION = re.compile(r"\b(\d+|About an?|Less than a) (second|seconds|minute|minutes|hour|hours|day|days|week|weeks|month|months|year|years)\b")
PADDING = re.compile(r" {2,}")
HEX_ID = re.compile(r"\b[0-9a-f]{64}\b|\b[0-9a-f]{12}\b")
TIMESTAMP = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?( [A-Z]{2,5})?")


def program_name(text: str) -> str:
    text = re.sub(r"^docker: ", "ctrs client: ", text, flags=re.M).replace("unknown command: docker ", "unknown command: ctrs client ")
    text = text.replace("'docker ", "'ctrs client ").replace("Usage:  docker ", "Usage:  ctrs client ").replace('"docker image ', '"ctrs client image ')
    text = re.sub(r"^  docker (\S)", r"  ctrs client \1", text, flags=re.M)
    text = re.sub(r"^\tdocker ", "\tctrs client ", text, flags=re.M)
    return text.replace(", docker ", ", ctrs client ")


def normalize(text: str, across_engines: bool) -> str:
    text = DURATION.sub("<duration>", text)
    if across_engines:
        text = HEX_ID.sub("<id>", text)
        text = TIMESTAMP.sub("<time>", text)
    return PADDING.sub("  ", text)


def server_part(text: str) -> str:
    at = text.find("Server:")
    return text[at:] if at >= 0 else text


@dataclass
class Run:
    code: int
    out: str
    err: str
    effects: str = ""
    rss: int = 0
    raw_out: bytes = b""


def run(argv: list[str], env: dict[str, str], timeout: int = 120, stdin: bytes | None = None, cwd: str | None = None, signals: list[tuple[float, str]] | None = None) -> Run:
    if not signals:
        p = subprocess.run(argv, env=env, capture_output=True, timeout=timeout, check=False, input=stdin, cwd=cwd)
        return Run(p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace"), raw_out=p.stdout)
    return stream_cases.run_signalled(argv, env, timeout, stdin, cwd, signals, Run)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def setup(docker: str, host: str, env: dict[str, str]) -> None:
    def d(*args: str, check: bool = True) -> Run:
        r = run([docker, "-H", host, *args], env, timeout=600)
        if check and r.code != 0:
            raise SystemExit(f"setup failed on {host}: docker {' '.join(args)}: {r.err.strip()}")
        return r

    d("rm", "-f", "c1-web", "c1-exited", check=False)
    for image in (IMAGE, SECOND_IMAGE):
        if d("image", "inspect", image, check=False).code != 0:
            d("pull", "-q", image)
    d("tag", IMAGE, "c1/tagged:1")
    d("run", "-d", "--name", "c1-web", "--label", "c1.role=web", "-p", "127.0.0.1:18080:80", IMAGE, "sleep", "86400")
    d("run", "--name", "c1-exited", "--label", "c1.role=job", IMAGE, "true")


def make_context(config_dir: Path, host: str) -> None:
    name = "c1ctx"
    meta = config_dir / "contexts" / "meta" / hashlib.sha256(name.encode()).hexdigest()
    meta.mkdir(parents=True, exist_ok=True)
    (meta / "meta.json").write_text(json.dumps({"Name": name, "Metadata": {}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": False}}}))


def compare(a: Run, b: Run, case: Case, across_engines: bool) -> bool:
    def view(r: Run) -> tuple[int, str, str, str]:
        out, err = r.out, program_name(r.err)
        if case.help:
            out = program_name(out)
        if case.part == "server":
            out = server_part(out)
        out, err = normalize(out, across_engines), normalize(err, across_engines)
        if case.unordered:
            out = "\n".join(sorted(out.split("\n")))
        effects = normalize(r.effects, across_engines)
        if case.ids:
            out, err, effects = (stream_cases.ids(t) for t in (out, err, effects))
        if case.frames:
            out = stream_cases.frames(out)
        if case.times:
            out, err, effects = (TIMESTAMP.sub("<time>", t) for t in (out, err, effects))
        return r.code, out, err, effects

    return view(a) == view(b)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--reference", required=True, help="unix:// endpoint of the reference Docker Engine")
    parser.add_argument("--ctrs", required=True, help="unix:// endpoint of the ctrs engine")
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--out", default=".work/client-cells")
    parser.add_argument("--keep", action="store_true", help="leave the test containers")
    parser.add_argument("--select", default="", help="run only the cases whose name matches this regular expression")
    args = parser.parse_args()

    for host in (args.reference, args.ctrs):
        if not host.startswith("unix://"):
            raise SystemExit(f"run.py: {host}: only unix:// endpoints are qualified")
    out = Path(args.out)
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    work = Path(tempfile.mkdtemp(prefix="c1cells-", dir="/tmp"))
    config_dir = work / "docker-config"
    config_dir.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DOCKER_", "CTRS_SOCKET"))}
    env.update({"DOCKER_CONFIG": str(config_dir), "TZ": "UTC", "TMPDIR": str(work), "HOME": str(work)})

    version = run([args.docker, "--version"], env)
    if PINNED_DOCKER not in version.out:
        raise SystemExit(f"run.py: {args.docker} is {version.out.strip()}, not Docker CLI {PINNED_DOCKER}")
    client = str(Path(args.client).resolve())
    rev = subprocess.run(["git", "rev-parse", "--short", "HEAD"], capture_output=True, text=True, check=False).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], capture_output=True, text=True, check=False).stdout.strip()
    identity = {
        "docker_cli": version.out.strip(),
        "docker_cli_sha256": sha256(os.path.realpath(args.docker)),
        "client": client,
        "client_sha256": sha256(client),
        "source": rev + ("+dirty" if dirty else ""),
    }
    engines = {"reference": args.reference, "ctrs": args.ctrs}
    for label, host in engines.items():
        v = run([args.docker, "-H", host, "version", "--format", "{{.Server.Platform.Name}}|{{.Server.Version}}|{{.Server.APIVersion}}"], env)
        if v.code != 0:
            raise SystemExit(f"run.py: {label} engine at {host} does not answer: {v.err.strip()}")
        identity[f"{label}_engine"] = f"{host} {v.out.strip()}"
        setup(args.docker, host, env)
    (out / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")

    rows = []
    totals: dict[str, list[int]] = {cell: [0, 0] for cell in ("engine", "client", "integrated")}
    for case in cases() + stream_cases.cases(Case):
        if args.select and not re.search(args.select, case.name):
            continue
        results: dict[str, Run] = {}
        for label, host in engines.items():
            make_context(config_dir, host)
            case_env = dict(env, **case.env)
            for who, argv in (("docker", [args.docker]), ("client", [client, "client"])):
                uses_host = not any(a in ("-H", "--context") for a in case.args) and "DOCKER_CONTEXT" not in case.env
                full = argv + (["-H", host] if uses_host else []) + case.args
                if case.before or case.after or case.local is not None or case.pty is not None or case.stdin is not None or case.signals:
                    r = stream_cases.run_cell(case, full, case_env, args.docker, host, work, Run, run)
                else:
                    r = run(full, case_env)
                results[f"{who}-{label}"] = r
                slug = re.sub(r"[^a-z0-9]+", "-", case.name.lower()).strip("-")
                for stream, text in (("out", r.out), ("err", r.err), ("effects", r.effects)):
                    (out / f"{slug}.{who}-{label}.{stream}").write_text(text)
                (out / f"{slug}.{who}-{label}.code").write_text(f"{r.code}\n")
                if case.rss_limit_mib is not None:
                    (out / f"{slug}.{who}-{label}.rss").write_text(f"{r.rss}\n")
        ref = results["docker-reference"]
        engine_ok = case.identity or compare(ref, results["docker-ctrs"], case, across_engines=True)
        client_ok = compare(ref, results["client-reference"], case, across_engines=False)
        if case.rss_limit_mib is not None:
            for label in engines:
                peak = results[f"client-{label}"].rss
                if peak > case.rss_limit_mib << 20:
                    client_ok = False
                print(f"  rss {label}: docker {results[f'docker-{label}'].rss >> 20} MiB, ctrs client {peak >> 20} MiB (limit {case.rss_limit_mib} MiB)")
        agree_ok = compare(results["docker-ctrs"], results["client-ctrs"], case, across_engines=False)
        integrated_ok = agree_ok and engine_ok
        for cell, ok in (("engine", engine_ok), ("client", client_ok), ("integrated", integrated_ok)):
            totals[cell][0 if ok else 1] += 1
        integrated = "pass" if integrated_ok else ("engine gap" if agree_ok else "fail")
        engine = "identity" if case.identity else ("pass" if engine_ok else "differs")
        rows.append([case.name, str(ref.code), engine, "pass" if client_ok else "fail", integrated, case.note])
        print(f"{case.name:40} ref={ref.code:<3} engine={engine:8} client={'pass' if client_ok else 'FAIL':5} integrated={integrated}")

    with open(out / "results.tsv", "w") as f:
        f.write("case\treference exit\tengine (docker x ctrs)\tclient (ctrs client x reference)\tintegrated (ctrs client x ctrs)\tnote\n")
        for row in rows:
            f.write("\t".join(row) + "\n")
    print(json.dumps(identity, indent=2))
    for cell, (ok, bad) in totals.items():
        print(f"{cell}: {ok} pass, {bad} not")
    if not args.keep:
        for host in engines.values():
            run([args.docker, "-H", host, "rm", "-f", "c1-web", "c1-exited"], env)
    shutil.rmtree(work, ignore_errors=True)
    return 0 if totals["client"][1] == 0 else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("run.py: interrupted; the test containers c1-web and c1-exited may remain on both engines (the next run removes them)", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
