#!/usr/bin/env python3
"""Qualify a published ctrs release, the artifacts users install, against
Docker Engine as the oracle."""

import argparse
import hashlib
import http.client
import json
import os
import platform
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile
from collections.abc import Callable, Iterable
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO = Path(__file__).resolve().parents[2]
PROG = "tests/release/qualify_release.py"
DOWNLOADS = "https://github.com/joshuarli/ctrs/releases/download"
RELEASE_TAG = re.compile(r"release-[0-9a-f]{40}")
MAC = "aarch64-apple-darwin"
LINUX = {"amd64": "x86_64-unknown-linux-musl", "arm64": "aarch64-unknown-linux-musl"}
TARGETS = (MAC, *LINUX.values())
GUEST = {"zip": "ctrs-guest-aarch64.tar.gz", "tar.xz": "ctrs-guest-aarch64.tar.xz"}
GUEST_FILES = ("Image", "initramfs.cpio", "data.img")
SUITES = ("e2e", "semantics", "restart")
SUITE_TIMEOUT = 3 * 3600
TOOLS = ("bash bzip2 coreutils curl diffutils docker-cli-compose file findutils gawk grep gzip iproute2 jq "
         "netcat-openbsd perl procps-ng sed socat tar util-linux util-linux-misc xz zstd")
LINUX_SOCKET = "/run/ctrs/docker.sock"
LINUX_DATA = "/var/lib/ctrs-engine"
MIRROR = "public.ecr.aws/docker/library"
PULL_TRIES = 5
PULL_RETRY_SECS = 60
HUB_TOKEN_URL = "https://auth.docker.io/token?service=registry.docker.io&scope=repository:ratelimitpreview/test:pull"
HUB_PREVIEW_URL = "https://registry-1.docker.io/v2/ratelimitpreview/test/manifests/latest"
HUB_BUDGET = re.compile(r"(\d+);\s*w=(\d+)")
RATE_LIMITED = re.compile(r"\b429\b|toomanyrequests|too many requests|limits how many pulls", re.IGNORECASE)
BASE_IMAGES = ("alpine:3.21", "alpine:3.22", "alpine:3.23", "alpine:latest", "busybox:1.36", "busybox:latest", "debian:13",
               "httpd:2.4-alpine", "nginx:alpine", "node:22-alpine", "postgres:17-alpine", "python:3.13-alpine",
               "redis:7-alpine", "registry:2")
IN_BOX_IMAGES = "/rq-images"
# A cell's container root is an overlay, so the suites cannot name the host's disk for the
# device-throttle checks (CTRS-81). Each engine instead gets a loop-backed ext4 disk as its Docker
# root, and the suites throttle that device: it is the disk the containers' writes reach. The image
# is sparse, in the container's own layer; the loop device detaches (autoclear) when the mount goes.
CELL_DISK_GIB = 32
LINUX_ROOT = "/var/lib/ctrs"  # the candidate's DockerRootDir, where its containers' layers are written
CELL_DISK = """\
set -eu
mnt=$1
img=/cell-disk.img
truncate -s %dG "$img"
mkfs.ext4 -q -F -m 0 -E lazy_itable_init=1,nodiscard "$img"
mkdir -p "$mnt"
attached=
for try in 1 2 3 4 5; do
  dev=$(losetup -f)
  [ -b "$dev" ] || mknod "$dev" b 7 "${dev#/dev/loop}"
  if losetup "$dev" "$img" 2>/dev/null; then attached=1; break; fi
done
[ -n "$attached" ] || { echo "no loop device could be attached: the host needs /dev/loop-control and a loop driver" >&2; exit 1; }
mount "$dev" "$mnt"
losetup -d "$dev"
# Only BFQ takes per-device weights, and only on a device it schedules.
echo bfq > "/sys/block/${dev#/dev/}/queue/scheduler" || echo "the loop device keeps its scheduler: no per-device blkio weights" >&2
echo "$dev"
""" % CELL_DISK_GIB
STOP_SIGNALS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP, signal.SIGQUIT)

INTRO = """\
fetch downloads a release's assets, checks them against SHA256SUMS and the
pin, and unpacks them as an install does. macos and linux run the
compatibility suites on the release (the candidate) and on Docker Engine
(the reference) in disposable, isolated engines, and report as a blocker
every check that fails on the candidate and not on the reference.

The cells of the release matrix: macos on Apple silicon (the VM, the
release's guest kernel, initramfs and data disk); linux --arch amd64 on an
AMD64 Docker host; linux --arch arm64 on an ARM64 Docker host. The fourth
cell, ARM64 images under emulation on AMD64, is tests/arm64-build.sh with
BIN set to the fetched x86_64-unknown-linux-musl directory."""

NOTES = f"""\
suites: e2e (tests/e2e.sh), semantics (tests/compat-semantics.sh) and
restart (its engine section: containers across an engine stop and start).
On macOS e2e runs on the candidate alone, because its published-port and
Mac-boundary checks need the engine on the Mac, so every e2e failure there
blocks. A run prints each suite's counts and blockers and keeps each
suite's log in its --work directory.

--images FILE loads one archive of the suites' base images into every
engine, candidate and reference, before its suites, so the suites pull
them from no registry. When FILE does not exist yet the first engine makes
it: it pulls each image once from public.ecr.aws/docker/library, names it
as on Docker Hub and saves them all; a pull the registry refuses for its
rate limit is tried again every {PULL_RETRY_SECS} s, up to {PULL_TRIES} tries. Give one
FILE to every cell of an architecture and to later runs. The suites' own
pull checks still reach Docker Hub.

Ctrl-C or SIGTERM stops the run at the current step, removes the engines,
containers, volumes and images it made (unless --keep) and dies by the
signal (exit 130 for Ctrl-C in a shell); a second signal skips the removal.
fetch keeps only verified downloads, so running it again resumes.

exit status: 0 fetched or qualified; 1 not qualified, or the run could not
go on (the message says which); 2 usage error."""


class Refused(Exception):
    """The run cannot go on: bad input, the wrong host, an unverified asset or a failed step."""


class Interrupted(BaseException):
    def __init__(self, signum: int) -> None:
        super().__init__(signum)
        self.signum = signum


def interrupted(signum: int, _frame: object) -> None:
    for sig in STOP_SIGNALS:
        signal.signal(sig, signal.SIG_DFL)
    print(f"\nqualify_release: {signal.Signals(signum).name}: stopping; another signal skips the cleanup",
          file=sys.stderr, flush=True)
    raise Interrupted(signum)


def assets(triple: str, form: str) -> list[str]:
    if triple == MAC:
        return [f"ctrs-{MAC}.{form}", GUEST[form]]
    return [f"ctrs-{triple}.{form}", f"ctrs-init-{triple}.{form}"]


def release_form(names: Iterable[str]) -> str:
    """The archive form of a pin's or a SHA256SUMS's assets: tar.xz when any is one, else zip."""
    return "tar.xz" if any(name.endswith(".tar.xz") for name in names) else "zip"


def listed(sums_text: str) -> dict[str, str]:
    found = {}
    for line in sums_text.splitlines():
        fields = line.split()
        if len(fields) == 2:
            found[fields[1].lstrip("*")] = fields[0]
    return found


def pinned(pin: dict[str, Any]) -> dict[str, str]:
    entries = [pin["guest"], *(asset for target in pin["targets"].values() for asset in target.values())]
    return {entry["archive"]: entry["sha256"] for entry in entries}


def digest_problem(name: str, digest: str, sums: dict[str, str], pin: dict[str, str] | None) -> str:
    """Why an asset with this SHA-256 must not be used, or "" when it may."""
    if name not in sums:
        return f"SHA256SUMS does not list {name}"
    if sums[name] != digest:
        return f"{name} has sha256 {digest}, SHA256SUMS lists {sums[name]}"
    if pin is not None and pin.get(name) != digest:
        return f"{name} has sha256 {digest}, the pin records {pin.get(name) or 'nothing'}"
    return ""


def sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def download(url: str, dest: Path, problem: Callable[[str], str]) -> None:
    """Downloads url to dest, which appears only once problem(its sha256) is ""."""
    fd, part = tempfile.mkstemp(dir=dest.parent, prefix=f".{dest.name}.", suffix=".part")
    try:
        why = problem(waitable(lambda: copy_body(url, fd)))
        if why:
            raise Refused(why)
        os.replace(part, dest)
    except OSError as e:
        raise Refused(f"downloading {url}: {e}") from e
    finally:
        Path(part).unlink(missing_ok=True)


def copy_body(url: str, fd: int) -> str:
    """Writes url's body to fd, closes fd, and returns the body's sha256."""
    h = hashlib.sha256()
    request = urllib.request.Request(url, headers={"User-Agent": "ctrs-release-qualify"})
    try:
        with os.fdopen(fd, "wb") as out, urllib.request.urlopen(request, timeout=120) as response:
            while chunk := response.read(1 << 20):
                h.update(chunk)
                out.write(chunk)
    except (OSError, http.client.HTTPException) as e:
        raise Refused(f"downloading {url}: {e}") from e
    return h.hexdigest()


def waitable[T](work: Callable[[], T]) -> T:
    """Runs work on another thread while the main thread waits in short steps.

    Python runs signal handlers only on the main thread, between bytecodes: a
    signal that lands just before the main thread blocks in a socket read waits
    until the read returns, which on a stalled download is the socket timeout.
    The stop signals stay blocked while the thread starts, so a handler never
    raises inside threading's own locks, and the thread inherits the block.
    When a stop signal ends the wait the thread is left running and dies with
    the process, which dies by that signal, so work must own everything it
    touches."""
    done: list[T] = []
    failed: list[Refused] = []

    def run() -> None:
        try:
            done.append(work())
        except Refused as e:
            failed.append(e)

    worker = threading.Thread(target=run, daemon=True)
    unblocked = signal.pthread_sigmask(signal.SIG_BLOCK, STOP_SIGNALS)
    try:
        worker.start()
    finally:
        signal.pthread_sigmask(signal.SIG_SETMASK, unblocked)
    while worker.is_alive():
        worker.join(0.1)
    if failed:
        raise failed[0]
    return done[0]


def staged(final: Path, build: Callable[[Path], None]) -> None:
    """Builds a directory beside final and puts it in final's place only when build returns."""
    staging = Path(tempfile.mkdtemp(dir=final.parent, prefix=f".{final.name}."))
    try:
        build(staging)
        staging.chmod(0o755)
        if final.exists():
            shutil.rmtree(final)
        staging.rename(final)
    finally:
        if staging.exists():
            shutil.rmtree(staging)


def fetch(args: argparse.Namespace) -> int:
    pin = None
    if args.pin:
        try:
            pin = json.loads(Path(args.pin).read_text())
        except (OSError, ValueError) as e:
            raise Refused(f"reading the pin {args.pin}: {e}") from e
    tag = args.tag or (pin or {}).get("tag")
    if not tag or not RELEASE_TAG.fullmatch(tag):
        raise Refused("give --tag release-COMMIT (40 hex digits), or a --pin that names one")
    if pin is not None and pin.get("tag") != tag:
        raise Refused(f"the pin records {pin.get('tag')}, not {tag}")
    try:
        expected = pinned(pin) if pin is not None else None
    except (KeyError, TypeError, AttributeError) as e:
        raise Refused(f"the pin {args.pin} lacks an archive or digest: {e!r}") from e
    dest = Path(args.dest or REPO / ".work/tmp/release" / tag).resolve()
    downloads = dest / "downloads"
    downloads.mkdir(parents=True, exist_ok=True)
    base = f"{args.base_url.rstrip('/')}/{tag}/"
    download(base + "SHA256SUMS", downloads / "SHA256SUMS", lambda _digest: "")
    sums = listed((downloads / "SHA256SUMS").read_text())
    form = release_form(expected if expected is not None else sums)
    for triple in args.target or TARGETS:
        for name in assets(triple, form):
            archive = downloads / name
            check = lambda digest, name=name: digest_problem(name, digest, sums, expected)
            if not archive.exists() or check(sha256(archive)):
                download(base + name, archive, check)
            print(f"verified {name}", flush=True)
        unpack(triple, form, downloads, dest)
    print(f"release {tag} in {dest}")
    return 0


def archived(path: Path, member: str, form: str) -> bytes:
    """The bytes of one regular file in a release's zip or tar.xz archive."""
    try:
        if form == "zip":
            with zipfile.ZipFile(path) as archive:
                return archive.read(member)
        with tarfile.open(path, "r:xz") as archive:
            entry = archive.getmember(member)
            stream = archive.extractfile(entry) if entry.isfile() else None
            if stream is None:
                raise Refused(f"{path.name}: {member} is not a regular file")
            return stream.read()
    except (KeyError, zipfile.BadZipFile, tarfile.TarError, EOFError) as e:
        raise Refused(f"{path.name}: {e}") from e


def unpack(triple: str, form: str, downloads: Path, dest: Path) -> None:
    def binaries(into: Path) -> None:
        for name in assets(triple, form):
            if name == GUEST[form]:
                continue
            member = name.removesuffix(f".{form}")
            installed = into / ("ctrs-init" if member.startswith("ctrs-init-") else "ctrs")
            installed.write_bytes(archived(downloads / name, member, form))
            installed.chmod(0o755)
        (into / "ctrs-client").symlink_to("ctrs")
        if triple == MAC and platform.system() == "Darwin":
            signed(into / "ctrs")

    def guest(into: Path) -> None:
        mode = "-xzf" if form == "zip" else "-xJf"
        tar = subprocess.run(["tar", mode, str(downloads / GUEST[form]), "-C", str(into), *GUEST_FILES],
                             check=False, capture_output=True, text=True)
        if tar.returncode != 0:
            raise Refused(f"unpacking {GUEST[form]}: {tar.stderr.strip()}")

    staged(dest / triple, binaries)
    if triple == MAC:
        staged(dest / "guest", guest)


def signed(ctrs: Path) -> None:
    if subprocess.run(["codesign", "--verify", "--strict", str(ctrs)], check=False, capture_output=True).returncode != 0:
        raise Refused(f"{ctrs}: the signature does not verify")
    shown = subprocess.run(["codesign", "-d", "--entitlements", ":-", str(ctrs)], check=False, capture_output=True, text=True)
    if "com.apple.security.virtualization" not in shown.stdout:
        raise Refused(f"{ctrs} lacks the com.apple.security.virtualization entitlement")


@dataclass(frozen=True)
class Outcome:
    passed: int
    failed: int
    skipped: int
    failures: frozenset[str]


SUMMARY = re.compile(r"^(\d+) passed, (\d+) failed, (\d+) skipped$", re.M)
FAILED = re.compile(r"^  failed: (.+)$", re.M)


def outcome(output: str) -> Outcome | None:
    """A suite's counts and failed check names, or None when it did not finish."""
    summaries = list(SUMMARY.finditer(output))
    if not summaries:
        return None
    last = summaries[-1]
    names = frozenset(name.strip() for name in FAILED.findall(output, last.end()))
    return Outcome(int(last[1]), int(last[2]), int(last[3]), names)


def blockers(candidate: Outcome | None, reference: Outcome | None, oracle: bool) -> list[str]:
    """The checks that keep the release from qualifying in one suite."""
    if candidate is None:
        return ["(the suite did not finish on the candidate)"]
    unnamed = ["(failures without names)"] if candidate.failed and not candidate.failures else []
    if not oracle:
        return sorted(candidate.failures) or unnamed
    if reference is None:
        return ["(the suite did not finish on the reference)"]
    return sorted(candidate.failures - reference.failures) or unnamed


Results = dict[str, tuple[Outcome | None, Outcome | None, bool]]


def counts(result: Outcome | None) -> str:
    return "did not finish" if result is None else f"{result.passed} passed, {result.failed} failed, {result.skipped} skipped"


def report(results: Results, budgets: list[str] | None = None) -> int:
    blocked = not results
    for suite, (cand, ref, oracle) in results.items():
        print(f"\n{suite}: candidate {counts(cand)}" + (f"; reference {counts(ref)}" if oracle else " (candidate only)"))
        found = blockers(cand, ref, oracle)
        blocked |= bool(found)
        for name in found:
            print(f"  BLOCKER {name}")
        if oracle and cand is not None and ref is not None:
            for name in sorted(cand.failures & ref.failures):
                print(f"  both fail {name}")
            for name in sorted(ref.failures - cand.failures):
                print(f"  reference fails {name}")
    if budgets:
        print()
        show_hub(budgets)
    print("\nnot qualified" if blocked else "\nqualified", flush=True)
    return 1 if blocked else 0


def run(argv: list[str], env: dict[str, str] | None = None, timeout: float = 600) -> str:
    """Runs a step of the cell; a failed step stops the run."""
    try:
        done = subprocess.run(argv, check=False, env=env, capture_output=True, text=True, timeout=timeout)
    except subprocess.TimeoutExpired as e:
        raise Refused(f"{shlex.join(argv)} did not finish within {timeout:.0f} s") from e
    except OSError as e:
        raise Refused(f"{shlex.join(argv)}: {e}") from e
    if done.returncode != 0:
        raise Refused(f"{shlex.join(argv)} exited {done.returncode}: {(done.stdout + done.stderr).strip()[-2000:]}")
    return done.stdout


def undo(argv: list[str], env: dict[str, str] | None = None, timeout: float = 300) -> None:
    """Runs a cleanup step; a failure is reported and the cleanup goes on."""
    try:
        done = subprocess.run(argv, check=False, env=env, capture_output=True, text=True, timeout=timeout)
        failed = done.returncode != 0 and f"exited {done.returncode}: {(done.stdout + done.stderr).strip()[-500:]}"
    except (OSError, subprocess.TimeoutExpired) as e:
        failed = str(e)
    if failed:
        print(f"qualify_release: cleanup {shlex.join(argv)} {failed}", file=sys.stderr, flush=True)


def wait_until(ready: Callable[[], bool], seconds: float, what: str) -> None:
    deadline = time.monotonic() + seconds
    while not ready():
        if time.monotonic() > deadline:
            raise Refused(f"{what} within {seconds:.0f} s")
        time.sleep(1)


def answers(sock: Path) -> bool:
    try:
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(5)
            s.connect(str(sock))
            s.sendall(b"GET /_ping HTTP/1.0\r\nHost: engine\r\n\r\n")
            return s.recv(64).split(b" ")[1:2] == [b"200"]
    except OSError:
        return False


def hub_budget(timeout: float = 20) -> str:
    """The anonymous Docker Hub pulls this host's address has left, or why that could not be read.

    A HEAD of Docker's rate-limit preview repository with an anonymous token reports the budget and
    spends none of it. It runs where a stop signal still ends the wait."""
    return waitable(lambda: read_hub_budget(timeout))


def read_hub_budget(timeout: float) -> str:
    try:
        token_request = urllib.request.Request(HUB_TOKEN_URL, headers={"User-Agent": "ctrs-release-qualify"})
        with urllib.request.urlopen(token_request, timeout=timeout) as response:
            token = json.load(response)["token"]
        head = urllib.request.Request(HUB_PREVIEW_URL, method="HEAD", headers={
            "User-Agent": "ctrs-release-qualify", "Authorization": f"Bearer {token}"})
        with urllib.request.urlopen(head, timeout=timeout) as response:
            left, limit = response.headers.get("ratelimit-remaining"), response.headers.get("ratelimit-limit")
    except (OSError, http.client.HTTPException, ValueError, KeyError, TypeError) as e:
        if isinstance(e, urllib.error.HTTPError):
            e.close()
        return f"unknown ({e})"
    remaining, total = (HUB_BUDGET.match(value or "") for value in (left, limit))
    if remaining is None or total is None:
        return f"unknown (the preview answered without ratelimit headers: remaining {left!r}, limit {limit!r})"
    return f"{remaining[1]} of {total[1]} left in each {total[2]} s window"


def measure_hub(budgets: list[str], when: str) -> None:
    """Records the anonymous Docker Hub budget at a point of the cell."""
    budgets.append(f"Docker Hub anonymous pulls {when}: {hub_budget()}")


def show_hub(budgets: list[str]) -> None:
    for line in budgets:
        print(line, flush=True)


def require_free(path: Path, minimum: float) -> None:
    free = shutil.disk_usage(path).free / (1 << 30)
    if free < minimum:
        raise Refused(f"{path} has {free:.1f} GiB free, below --min-free-gib {minimum:g}")


def suite_argv(suite: str) -> list[str]:
    return {"e2e": ["bash", "tests/e2e.sh"], "semantics": ["sh", "tests/compat-semantics.sh"],
            "restart": ["sh", "tests/compat-semantics.sh", "engine"]}[suite]


def suite_output(argv: list[str], env: dict[str, str], cwd: Path | None) -> str:
    """A suite's merged output; a suite that runs past SUITE_TIMEOUT is stopped and reads as unfinished."""
    try:
        return subprocess.run(argv, check=False, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, errors="replace", timeout=SUITE_TIMEOUT).stdout
    except subprocess.TimeoutExpired as e:
        partial = e.stdout or b""
        return (partial.decode(errors="replace") if isinstance(partial, bytes) else partial) + "\n[timed out]\n"


def save(work: Path, name: str, text: str) -> Outcome | None:
    log = work / f"{name}.log"
    log.write_text(text)
    result = outcome(text)
    print(f"{name}: {counts(result)} ({log})", flush=True)
    return result


def fresh(work: Path) -> Path:
    try:
        work.mkdir(parents=True)
    except FileExistsError as e:
        raise Refused(f"{work} exists; remove it or give another --work") from e
    return work


def system_path() -> list[str]:
    """PATH without the directories under HOME, where shims such as a docker launcher or a shell wrapper live."""
    home = Path.home().resolve()
    return [d for d in os.environ.get("PATH", "").split(os.pathsep)
            if d and not Path(d).resolve().is_relative_to(home)]


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def pull(cli: list[str], env: dict[str, str] | None, ref: str) -> None:
    """Pulls ref, waiting PULL_RETRY_SECS after each rate-limited refusal, for up to PULL_TRIES tries."""
    for tries_left in reversed(range(PULL_TRIES)):
        try:
            run(cli + ["pull", "-q", ref], env, timeout=1800)
            return
        except Refused as e:
            if not tries_left or not RATE_LIMITED.search(str(e)):
                raise
            print(f"qualify_release: {ref} was rate-limited; trying again in {PULL_RETRY_SECS} s",
                  file=sys.stderr, flush=True)
            time.sleep(PULL_RETRY_SECS)


def preload(cli: list[str], env: dict[str, str] | None, images: Path, seen: Callable[[Path], str]) -> None:
    """Loads images into the engine cli talks to, which sees a host path p as seen(p); a missing archive is made
    there first, and the engine then loads it like every other."""
    if not images.exists():
        for name in BASE_IMAGES:
            pull(cli, env, f"{MIRROR}/{name}")
            run(cli + ["tag", f"{MIRROR}/{name}", name], env)
            run(cli + ["rmi", f"{MIRROR}/{name}"], env)
        part = images.with_name(f".{images.name}.{os.getpid()}.part")
        try:
            run(cli + ["save", "-o", seen(part), *BASE_IMAGES], env, timeout=1800)
            os.replace(part, images)
        finally:
            part.unlink(missing_ok=True)
        run(cli + ["rmi", *BASE_IMAGES], env)
    run(cli + ["load", "-q", "-i", seen(images)], env, timeout=1800)


def images_file(args: argparse.Namespace) -> Path | None:
    if not args.images:
        return None
    images = Path(args.images).resolve()
    if not images.parent.is_dir():
        raise Refused(f"{images.parent} is not a directory")
    return images


def link_plugins(docker: str, plugins: Path, env: dict[str, str]) -> None:
    """Links PLUGINS' docker-* files into the cell's DOCKER_CONFIG; refuses unless compose and buildx run from there."""
    for plugin in sorted(plugins.glob("docker-*")):
        (Path(env["DOCKER_CONFIG"]) / "cli-plugins" / plugin.name).symlink_to(plugin.resolve())
    for name in ("compose", "buildx"):
        try:
            run([docker, name, "version"], env, timeout=60)
        except Refused as e:
            raise Refused(f"docker-{name} from {plugins} does not run, so the suites' {name} checks cannot: {e}") from e


def macos(args: argparse.Namespace) -> int:
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise Refused("the macos cell runs on Apple silicon")
    release = Path(args.release).resolve()
    ctrs = release / MAC / "ctrs"
    guest = release / "guest"
    if not ctrs.is_file() or not all((guest / name).is_file() for name in GUEST_FILES):
        raise Refused(f"{release} holds no fetched {MAC} release; run fetch --target {MAC} first")
    docker = shutil.which(args.docker)
    if docker is None:
        raise Refused(f"no Docker CLI at {args.docker}")
    images = images_file(args)
    work = Path(args.work or REPO / ".work/tmp/release-qualify/macos").resolve()
    require_free(work.parent if work.parent.exists() else REPO, args.min_free_gib)
    fresh(work)
    sockets = Path.home() / ".s" / f"rq{os.getpid()}"
    cand, ref_sock = sockets / "c.sock", sockets / "r.sock"
    tmp, config, tools = work / "tmp", work / "docker", work / "bin"
    for d in (tmp, config / "cli-plugins", tools, work / "home"):
        d.mkdir(parents=True)
    (tools / "docker").symlink_to(docker)
    (tools / "python3").symlink_to(Path(sys.executable).resolve())
    env = {k: v for k, v in os.environ.items() if k in ("LANG", "LC_ALL", "TERM", "USER", "LOGNAME", "SHELL")}
    env.update(HOME=str(work / "home"), TMPDIR=str(tmp), DOCKER_CONFIG=str(config),
               PATH=os.pathsep.join([str(tools), str(release / MAC), *system_path()]),
               CTRS_BINARY=str(ctrs), CTRS_DATA_DIR=str(work / "data"), CTRS_STATE_DIR=str(work / "state"),
               CTRS_SOCKET=str(cand), CTRS_GUEST_DIR=str(guest), CTRS_CPUS="4", CTRS_MEMORY_MIB="8192")
    link_plugins(docker, Path(args.plugins or Path.home() / ".docker/cli-plugins"), env)
    sockets.mkdir(parents=True, exist_ok=True)
    on_cand = [docker, "-H", f"unix://{cand}"]
    ref = f"rq{os.getpid()}-ref"
    relay = None
    results: Results = {}
    budgets: list[str] = []
    try:
        measure_hub(budgets, "before the cell")
        print(run([str(ctrs), "--version"], env).strip(), flush=True)
        run([str(ctrs), "engine", "start"], env, timeout=300)
        if images:
            preload(on_cand, env, images, str)
        cands = {}
        for suite in args.suite:
            extra = {"ENGINE_RESTART": f"{shlex.quote(str(ctrs))} engine restart"} if suite == "restart" else {}
            cands[suite] = save(work, f"{suite}-candidate", suite_output(suite_argv(suite), {**env, **extra}, REPO))
        restart_ref = ""
        if any(suite != "e2e" for suite in args.suite):
            run(on_cand + ["build", "-q", "-t", f"{ref}:1", str(REPO / "examples/devbox")], env, timeout=1800)
            port = free_port()
            run(on_cand + ["run", "-d", "--name", ref, "--privileged", "--stop-timeout", "60",
                           "-v", f"{ref}-docker:/var/lib/docker", "-v", f"{tmp}:{tmp}", "-p", f"127.0.0.1:{port}:2375",
                           f"{ref}:1", "--host=tcp://0.0.0.0:2375", "--tls=false"], env)
            relay = subprocess.Popen([sys.executable, str(REPO / "tests/client/relay.py"), f"unix:{ref_sock}",
                                      f"tcp:127.0.0.1:{port}"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            wait_until(lambda: answers(ref_sock), 180, "the reference Docker Engine did not answer")
            if images:
                preload([docker, "-H", f"unix://{ref_sock}"], env, images, str)
            restart_ref = (f"{shlex.join(on_cand)} restart -t 60 {ref} >/dev/null && i=0 && "
                           f"until {shlex.quote(docker)} -H unix://{ref_sock} info >/dev/null 2>&1; do "
                           "i=$((i + 1)); [ $i -lt 180 ] || exit 1; sleep 1; done")
        for suite in args.suite:
            if suite == "e2e":
                results[suite] = (cands[suite], None, False)
                continue
            extra = {"CTRS_SOCKET": str(ref_sock), "CTRS_BINARY": "", "CTRS_DATA_DIR": ""}
            if suite == "restart":
                extra["ENGINE_RESTART"] = restart_ref
            ref_out = suite_output(suite_argv(suite), {**env, **extra}, REPO)
            results[suite] = (cands[suite], save(work, f"{suite}-reference", ref_out), True)
        measure_hub(budgets, "after the suites")
    except Refused:
        measure_hub(budgets, "when the cell stopped")
        show_hub(budgets)
        raise
    finally:
        if relay is not None:
            relay.terminate()
            relay.wait()
        if not args.keep:
            if answers(cand):
                undo(on_cand + ["rm", "-f", ref], env)
                undo(on_cand + ["volume", "rm", "-f", f"{ref}-docker"], env)
                undo(on_cand + ["rmi", "-f", f"{ref}:1"], env)
            undo([str(ctrs), "engine", "stop"], env)
            shutil.rmtree(sockets, ignore_errors=True)
            for path in ("data", "state", "home", "tmp"):
                shutil.rmtree(work / path, ignore_errors=True)
    return report(results, budgets)


def in_box(path: Path) -> str:
    return f"{IN_BOX_IMAGES}/{path.name}"


def cell_disk(docker: str, box: str, data_root: str) -> str:
    """Mounts a fresh loop-backed disk over the engine's Docker root in BOX; returns its device."""
    lines = run([docker, "exec", box, "sh", "-c", CELL_DISK, "cell-disk", data_root], timeout=300).split()
    if not lines or not re.fullmatch(r"/dev/loop[0-9]+", lines[-1]):
        raise Refused(f"the cell's disk in {box} did not report a loop device: {lines!r}")
    return lines[-1]


def linux(args: argparse.Namespace) -> int:
    release = Path(args.release).resolve()
    bindir = release / LINUX[args.arch]
    if not (bindir / "ctrs").is_file() or not (bindir / "ctrs-init").is_file():
        raise Refused(f"{release} holds no fetched {LINUX[args.arch]} release; run fetch --target {LINUX[args.arch]} first")
    host = os.environ.get("DOCKER_HOST", "")
    if not host.startswith("unix://"):
        raise Refused("set DOCKER_HOST to the unix:// socket of the Docker Engine that runs the cell's containers")
    docker = shutil.which(args.docker)
    if docker is None:
        raise Refused(f"no Docker CLI at {args.docker}")
    identity = run([docker, "version", "--format", "{{.Server.Platform.Name}}|{{.Server.Os}}/{{.Server.Arch}}"]).strip()
    engine, _, server = identity.partition("|")
    if "ctrs" in engine.lower():
        raise Refused(f"{host} is a ctrs engine; the cell's containers go on a Docker Engine")
    if server != f"linux/{args.arch}":
        raise Refused(f"{host} is {server}, not linux/{args.arch}")
    images = images_file(args)
    work = Path(args.work or REPO / f".work/tmp/release-qualify/linux-{args.arch}").resolve()
    require_free(work.parent if work.parent.exists() else REPO, args.min_free_gib)
    fresh(work)
    prefix = f"rq{os.getpid()}"
    image = f"{prefix}-tools:1"
    common = ["run", "-d", "--privileged", "--cpus", args.cpus, "--memory", args.memory,
              "--entrypoint", "/sbin/tini-static", "-v", f"{REPO}:/src:ro",
              *(["-v", f"{images.parent}:{IN_BOX_IMAGES}"] if images else [])]
    in_suite = ["sh", "-c", 'mkdir -p "$TMPDIR" && exec "$@"', "suite"]
    results: Results = {}
    budgets: list[str] = []
    made: list[list[str]] = []

    def remove_made(down_to: int = 0) -> None:
        while len(made) > down_to:
            undo([docker, *made.pop()])

    try:
        measure_hub(budgets, "before the cell")
        made.append(["rmi", image])
        with_image = len(made)
        run([docker, "build", "-q", "-t", image, "--build-arg", f"DEVBOX_PACKAGES={TOOLS}", str(REPO / "examples/devbox")],
            timeout=1800)
        root = run([docker, "info", "--format", "{{.DockerRootDir}}"]).strip()
        df = run([docker, "run", "--rm", "-v", f"{root}:/root-dir:ro", "--entrypoint", "df", image, "-Pk", "/root-dir"])
        free = int(df.splitlines()[-1].split()[3]) / (1 << 20)
        if free < args.min_free_gib:
            raise Refused(f"the Docker host's {root} has {free:.1f} GiB free, below --min-free-gib {args.min_free_gib:g}")
        cand = f"{prefix}-candidate"
        made += [["volume", "rm", "-f", f"{cand}-agent", f"{cand}-data"], ["rm", "-f", cand]]
        run([docker, *common, "--name", cand, "--tmpfs", "/run", "-v", f"{cand}-agent:/var/lib/ctrs",
             "-v", f"{cand}-data:{LINUX_DATA}", "-v", f"{bindir}:/opt/ctrs:ro", image, "--", "sleep", "infinity"])
        inside = ["-e", f"CTRS_SOCKET={LINUX_SOCKET}", "-e", f"CTRS_DATA_DIR={LINUX_DATA}", "-e", "TMPDIR=/tmp/rq",
                  "-e", "CTRS_BINARY=/opt/ctrs/ctrs", "-e", f"CTRS_TEST_DISK={cell_disk(docker, cand, LINUX_ROOT)}"]
        print(run([docker, "exec", cand, "/opt/ctrs/ctrs", "--version"]).strip(), flush=True)
        run([docker, "exec", *inside, cand, "/opt/ctrs/ctrs", "engine", "start"], timeout=300)
        if images:
            preload([docker, "exec", "-e", f"DOCKER_HOST=unix://{LINUX_SOCKET}", cand, "docker"], None, images, in_box)
        cands = {}
        for suite in args.suite:
            extra = ["-e", "ENGINE_RESTART=/opt/ctrs/ctrs engine restart"] if suite == "restart" else []
            argv = [docker, "exec", "-w", "/src", *inside, *extra, cand, *in_suite, *suite_argv(suite)]
            cands[suite] = save(work, f"{suite}-candidate", suite_output(argv, dict(os.environ), None))
        if not args.keep:
            remove_made(down_to=with_image)
        ref = f"{prefix}-reference"
        made += [["volume", "rm", "-f", f"{ref}-docker"], ["rm", "-f", ref]]
        run([docker, *common, "--name", ref, "-v", f"{ref}-docker:/var/lib/docker", image, "--", "sleep", "infinity"])
        ref_disk = cell_disk(docker, ref, "/var/lib/docker")
        start_ref = "setsid sh -c '/usr/local/sbin/devbox-init >>/var/log/dockerd.log 2>&1' </dev/null &"
        ready_ref = "i=0; until docker info >/dev/null 2>&1; do i=$((i + 1)); [ $i -lt 360 ] || exit 1; sleep 0.5; done"
        run([docker, "exec", ref, "sh", "-c", f"{start_ref} {ready_ref}"], timeout=300)
        if images:
            preload([docker, "exec", ref, "docker"], None, images, in_box)
        restart_ref = ("pid=$(cat /var/run/docker.pid) && kill $pid && while kill -0 $pid 2>/dev/null; do sleep 0.2; done && "
                       f"{start_ref} {ready_ref}")
        ref_inside = ["-e", "CTRS_SOCKET=/var/run/docker.sock", "-e", "TMPDIR=/tmp/rq", "-e", f"CTRS_TEST_DISK={ref_disk}"]
        for suite in args.suite:
            extra = ["-e", f"ENGINE_RESTART={restart_ref}"] if suite == "restart" else []
            argv = [docker, "exec", "-w", "/src", *ref_inside, *extra, ref, *in_suite, *suite_argv(suite)]
            results[suite] = (cands[suite], save(work, f"{suite}-reference", suite_output(argv, dict(os.environ), None)), True)
        measure_hub(budgets, "after the suites")
    except Refused:
        measure_hub(budgets, "when the cell stopped")
        show_hub(budgets)
        raise
    finally:
        if not args.keep:
            remove_made()
    return report(results, budgets)


class Reference(argparse.ArgumentParser):
    """The top-level parser: its help is the reference to every command."""

    commands: dict[str, argparse.ArgumentParser]
    runners: dict[str, Callable[[argparse.Namespace], int]]

    def format_help(self, formatter: argparse.HelpFormatter | None = None) -> str:
        formatter = formatter or self._get_formatter()
        formatter.add_usage(self.usage, self._actions, self._mutually_exclusive_groups)
        formatter.add_text(self.description)
        formatter.start_section("options")
        formatter.add_arguments([action for action in self._actions if action.option_strings])
        formatter.end_section()
        pages = [formatter.format_help().rstrip()]
        for name, command in self.commands.items():
            pages.append(f"command {name}\n" + command.format_help().rstrip())
        return "\n\n".join([*pages, NOTES]) + "\n"


def parser() -> Reference:
    top = Reference(prog=PROG, description=INTRO, formatter_class=argparse.RawDescriptionHelpFormatter, add_help=False)
    top.add_argument("-h", "--help", action="help", help="show this reference; COMMAND -h shows one command's part")
    top.commands = {}
    top.runners = {}
    sub = top.add_subparsers(dest="command", metavar="COMMAND", required=True, parser_class=argparse.ArgumentParser)

    def command(name: str, run_it: Callable[[argparse.Namespace], int], description: str,
                example: str) -> argparse.ArgumentParser:
        page = sub.add_parser(name, prog=f"{PROG} {name}", description=description, epilog=f"example:\n  {example}",
                              formatter_class=argparse.RawDescriptionHelpFormatter, add_help=False)
        page.add_argument("-h", "--help", action="help", help=argparse.SUPPRESS)
        top.commands[name] = page
        top.runners[name] = run_it
        return page

    fetch_page = command("fetch", fetch, """\
Downloads SHA256SUMS and each target's assets from the release, refuses an
asset whose SHA-256 differs from the one SHA256SUMS lists or the pin
records, and unpacks the rest as an install does: DEST/TRIPLE/ctrs,
ctrs-init and the ctrs-client link; DEST/guest/Image, initramfs.cpio and
data.img. On macOS it also checks the host binary's signature and its
virtualization entitlement. It takes the tar.xz archives when the pin
names them, or without a pin when SHA256SUMS lists them, and the zip
archives (with the tar.gz guest) otherwise. No GitHub API calls.""",
                         f"{PROG} fetch --pin ~/usr/tools/sync/ctrs.pin.json --target {MAC}")
    fetch_page.add_argument("--tag", metavar="TAG", help="the release, release-<40 hex digits> (default: the pin's tag)")
    fetch_page.add_argument("--pin", metavar="FILE",
                            help="a ctrs pin file (the one usr sync installs from) whose digests the assets must match")
    fetch_page.add_argument("--dest", metavar="DIR", help="where the release goes (default: .work/tmp/release/TAG)")
    fetch_page.add_argument("--target", metavar="TRIPLE", action="append", choices=TARGETS,
                            help=f"a target to fetch, repeatable: {', '.join(TARGETS)} (default: all)")
    fetch_page.add_argument("--base-url", metavar="URL", default=DOWNLOADS,
                            help="where the release assets are, as URL/TAG/ASSET (default: %(default)s)")

    release_example = ".work/tmp/release/release-02e67a1844329ecdd471e16b542a4cd179cb0c06"
    macos_page = command("macos", macos, """\
Runs on Apple silicon. The candidate is the release's daemon, started by
its own "ctrs engine start" with a private data, state, home, socket and
guest directory, 4 CPUs and 8 GiB. The reference is the Docker Engine of a
devbox (examples/devbox) on the candidate, on the same guest kernel,
reached through tests/client/relay.py. The suites run on the Mac with the
stock Docker CLI and plugins, in a private DOCKER_CONFIG, and a PATH of
that CLI, the release and PATH's directories outside HOME, so no docker
launcher or shell wrapper of the user's stands in.""",
                         f"{PROG} macos --release {release_example} --docker .work/tmp/docker/docker")
    macos_page.add_argument("--docker", metavar="PATH", required=True, help="the stock Docker CLI, 29 or newer (required)")
    macos_page.add_argument("--plugins", metavar="DIR", help="its CLI plugins, compose and buildx (default: ~/.docker/cli-plugins)")

    linux_page = command("linux", linux, """\
Runs against the Docker Engine of a Linux host of the given architecture,
named by DOCKER_HOST (a unix:// socket; a ctrs engine is refused). The
candidate is the release's daemon and agent as root in a disposable
privileged container, the reference Docker Engine in an identical one;
both run the devbox image with the suites' tools added, one after the
other, and each runs the suites inside itself so published ports stay
local to it.""",
                         f"DOCKER_HOST=unix:///run/docker.sock {PROG} linux --release {release_example} --arch amd64")
    linux_page.add_argument("--arch", required=True, choices=sorted(LINUX), help="the host's architecture (required)")
    linux_page.add_argument("--docker", metavar="PATH", default="docker", help="the Docker CLI (default: %(default)s)")
    linux_page.add_argument("--cpus", metavar="N", default="8", help="each engine container's CPU limit (default: %(default)s)")
    linux_page.add_argument("--memory", metavar="SIZE", default="16g",
                            help="each engine container's memory limit (default: %(default)s)")

    for page, work in ((macos_page, "macos"), (linux_page, "linux-ARCH")):
        page.add_argument("--release", metavar="DIR", required=True, help="a directory fetch filled (required)")
        page.add_argument("--suite", metavar="NAME", action="append", choices=SUITES,
                          help=f"a suite to run, repeatable: {', '.join(SUITES)} (default: all)")
        page.add_argument("--work", metavar="DIR",
                          help=f"a new directory for the logs and scratch (default: .work/tmp/release-qualify/{work})")
        page.add_argument("--min-free-gib", metavar="GIB", type=float, default=40,
                          help="refuse to start below this much free space where the run writes (default: %(default)s)")
        page.add_argument("--keep", action="store_true", help="keep the engines, containers and scratch for inspection")
        page.add_argument("--images", metavar="FILE",
                          help="an archive of the suites' base images to load into every engine, made if missing (default: none)")
    return top


def main(argv: list[str]) -> int:
    cli = parser()
    if not argv:
        print(cli.format_help(), end="")
        return 0
    args = cli.parse_args(argv)
    if args.command != "fetch":
        args.suite = args.suite or list(SUITES)
    for sig in STOP_SIGNALS:
        signal.signal(sig, interrupted)
    try:
        return cli.runners[args.command](args)
    except Refused as e:
        print(f"qualify_release: {e}", file=sys.stderr)
        return 1
    except Interrupted as e:
        print(f"qualify_release: stopped by {signal.Signals(e.signum).name}", file=sys.stderr, flush=True)
        signal.signal(e.signum, signal.SIG_DFL)
        signal.raise_signal(e.signum)
        raise


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
