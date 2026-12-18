import contextlib
import hashlib
import http.server
import io
import json
import os
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import unittest
import zipfile
from unittest import mock
from pathlib import Path
from typing import Any

import qualify_release as q

SCRIPT = Path(q.__file__).resolve()
TAG = "release-" + "ab" * 20
TRIPLE = q.LINUX["amd64"]


def run_cli(*argv: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run([sys.executable, str(SCRIPT), *argv], check=False, capture_output=True, text=True, timeout=60)


def zipped(member: str, payload: bytes) -> bytes:
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as archive:
        archive.writestr(member, payload)
    return out.getvalue()


def xz_tarred(member: str, payload: bytes) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:xz") as archive:
        entry = tarfile.TarInfo(member)
        entry.size, entry.mode = len(payload), 0o755
        archive.addfile(entry, io.BytesIO(payload))
    return out.getvalue()


ARCHIVERS = {"zip": zipped, "tar.xz": xz_tarred}


FAKE_DOCKER = """\
import json, os, sys
state_path = os.environ["FAKE_DOCKER_STATE"]
state = json.load(open(state_path)) if os.path.exists(state_path) else {"images": [], "containers": [], "volumes": [], "calls": []}
argv = sys.argv[1:]
state["calls"].append(argv)
def done(code=0, out=""):
    json.dump(state, open(state_path, "w"))
    print(out, end="")
    sys.exit(code)
command = argv[0]
if command == "version":
    done(out="Docker Engine - Community|linux/amd64\\n")
if command == "info":
    done(out="/var/lib/docker\\n")
if command == "build":
    state["images"].append(argv[argv.index("-t") + 1])
    done(out="sha256:00\\n")
if command == "run":
    image = next(a for a in argv if a.endswith("-tools:1"))
    if image not in state["images"]:
        done(125, "Unable to find image '%s' locally\\n" % image)
    if "--rm" in argv:
        done(out="Filesystem 1024-blocks Used Available Capacity Mounted on\\n/dev/x 900000000 1 800000000 1% /root-dir\\n")
    name = argv[argv.index("--name") + 1]
    state["containers"].append(name)
    state["volumes"] += [argv[i + 1].split(":")[0] for i, a in enumerate(argv) if a == "-v" and not argv[i + 1].startswith("/")]
    state.setdefault("mounts", {})[name] = [argv[i + 1] for i, a in enumerate(argv) if a == "-v" and argv[i + 1].startswith("/")]
    done(out="0123\\n")
if command == "exec":
    box = next((c for c in state["containers"] if c in argv), None)
    if box is None:
        done(1, "No such container\\n")
    inner = argv[argv.index(box) + 1:]
    if inner[:1] == ["docker"]:
        held = state.setdefault("held", {}).setdefault(box, [])
        def host_path(path):
            for spec in state["mounts"][box]:
                src, dst = spec.split(":")[:2]
                if path.startswith(dst + "/"):
                    return src + path[len(dst):]
            done(1, "%s is not mounted in %s\\n" % (path, box))
        def missing(names):
            return [n for n in names if n not in held]
        sub, rest = inner[1], inner[2:]
        if sub == "pull":
            held.append(rest[-1])
            done()
        if sub == "tag" and not missing(rest[:1]):
            held.append(rest[1])
            done()
        if sub == "rmi" and not missing(rest):
            held[:] = [n for n in held if n not in rest]
            done()
        if sub == "save" and not missing(rest[2:]):
            with open(host_path(rest[1]), "w") as out:
                json.dump(rest[2:], out)
            done()
        if sub == "load" and os.path.exists(host_path(rest[-1])):
            held.extend(json.load(open(host_path(rest[-1]))))
            done()
        done(1, "fake docker in %s: %s failed\\n" % (box, inner))
    if any("losetup -f" in a for a in argv):
        disks = state.setdefault("disks", [])
        disks.append([box, argv[-1]])
        done(out="/dev/loop%d\\n" % (8 + len(disks)))
    if "--version" in argv:
        if os.environ.get("FAKE_DOCKER_BREAK"):
            done(1, "the candidate's binary does not run\\n")
        done(out="ctrs 0.0.0, build test\\n")
    if any(a.startswith("tests/") or "tests/" in a for a in argv):
        done(out="\\n3 passed, 0 failed, 0 skipped\\n")
    done()
if command == "rm":
    state["containers"] = [c for c in state["containers"] if c not in argv]
    done()
if command == "volume":
    state["volumes"] = [v for v in state["volumes"] if v not in argv]
    done()
if command == "rmi":
    if argv[1] not in state["images"]:
        done(1, "Error response from daemon: No such image: %s\\n" % argv[1])
    state["images"].remove(argv[1])
    done()
done(2, "fake docker: unknown command %s\\n" % argv)
"""


class Release:
    """A release on a local HTTP server. The asset named slow sends part of itself, then
    waits (stalled) or keeps sending a little at a time (trickling) until the test ends."""

    def __init__(self, slow: str = "", trickle: bool = False, forms: tuple[str, ...] = ("zip",)) -> None:
        self.files = {}
        for form in forms:
            self.files[f"ctrs-{TRIPLE}.{form}"] = ARCHIVERS[form](f"ctrs-{TRIPLE}", f"{form} daemon".encode())
            self.files[f"ctrs-init-{TRIPLE}.{form}"] = ARCHIVERS[form](f"ctrs-init-{TRIPLE}", f"{form} agent".encode())
        self.files["SHA256SUMS"] = "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\n"
                                           for name, data in self.files.items()).encode()
        self.started = threading.Event()
        self.finished = threading.Event()
        release = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:
                name = self.path.rsplit("/", 1)[-1]
                if self.path != f"/{TAG}/{name}" or name not in release.files:
                    self.send_error(404)
                    return
                data = release.files[name]
                self.send_response(200)
                self.send_header("Content-Length", str(len(data) + (1 << 30 if name == slow else 0)))
                self.end_headers()
                self.wfile.write(data)
                self.wfile.flush()
                if name != slow:
                    return
                release.started.set()
                try:
                    while not release.finished.wait(0.001 if trickle else 30) and trickle:
                        self.wfile.write(b"x" * 4096)
                        self.wfile.flush()
                except OSError:
                    pass

            def log_message(self, format: str, *args: object) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever)

    def __enter__(self) -> "Release":
        self.thread.start()
        return self

    def __exit__(self, *_exc: object) -> None:
        self.finished.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def pin(self, path: Path, form: str = "zip", **wrong: str) -> Path:
        def asset(name: str) -> dict[str, str]:
            return {"archive": name, "sha256": wrong.get(name, hashlib.sha256(self.files[name]).digest().hex())}
        path.write_text(json.dumps({"tag": TAG, "guest": asset(f"ctrs-{TRIPLE}.{form}"),
                                    "targets": {TRIPLE: {"binary": asset(f"ctrs-{TRIPLE}.{form}"),
                                                         "init": asset(f"ctrs-init-{TRIPLE}.{form}")}}}))
        return path


class Scratch(unittest.TestCase):
    def setUp(self) -> None:
        holder = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"))
        self.addCleanup(holder.cleanup)
        self.dir = Path(holder.name)

    def leftovers(self) -> list[str]:
        return sorted(p.name for p in self.dir.rglob("*") if p.name.endswith(".part") or p.name.startswith("."))


class Digests(unittest.TestCase):
    def test_refuses_what_the_sums_or_pin_do_not_vouch_for(self) -> None:
        sums = q.listed("aa  one.zip\nbb *two.zip\nnot a line at all\n")
        self.assertEqual(sums, {"one.zip": "aa", "two.zip": "bb"})
        self.assertEqual(q.digest_problem("one.zip", "aa", sums, None), "")
        self.assertEqual(q.digest_problem("one.zip", "aa", sums, {"one.zip": "aa"}), "")
        self.assertIn("does not list", q.digest_problem("three.zip", "cc", sums, None))
        self.assertIn("SHA256SUMS lists aa", q.digest_problem("one.zip", "cc", sums, None))
        self.assertIn("the pin records zz", q.digest_problem("one.zip", "aa", sums, {"one.zip": "zz"}))
        self.assertIn("the pin records nothing", q.digest_problem("one.zip", "aa", sums, {}))


class Comparison(unittest.TestCase):
    OUTPUT = "  FAIL early\n\n1 passed, 1 failed, 0 skipped\n  failed: early\nmore\n\n5 passed, 2 failed, 1 skipped\n  failed: a b\n  failed: c\n"

    def test_reads_the_last_summary_and_its_failures(self) -> None:
        self.assertEqual(q.outcome(self.OUTPUT), q.Outcome(5, 2, 1, frozenset({"a b", "c"})))
        self.assertIsNone(q.outcome("  FAIL x\n[timed out]\n"))

    def test_blocks_on_candidate_only_failures(self) -> None:
        cand = q.Outcome(5, 2, 0, frozenset({"x", "y"}))
        self.assertEqual(q.blockers(cand, q.Outcome(6, 1, 0, frozenset({"y"})), True), ["x"])
        self.assertEqual(q.blockers(cand, None, False), ["x", "y"])
        self.assertEqual(q.blockers(cand, None, True), ["(the suite did not finish on the reference)"])
        self.assertEqual(q.blockers(None, cand, True), ["(the suite did not finish on the candidate)"])
        self.assertEqual(q.blockers(q.Outcome(1, 1, 0, frozenset()), q.Outcome(2, 0, 0, frozenset()), True),
                         ["(failures without names)"])
        self.assertEqual(q.blockers(q.Outcome(3, 0, 0, frozenset()), None, False), [])

    def test_report_exit_status(self) -> None:
        ok = q.Outcome(3, 0, 0, frozenset())
        with open(os.devnull, "w") as quiet, contextlib.redirect_stdout(quiet):
            self.assertEqual(q.report({"semantics": (ok, ok, True)}), 0)
            self.assertEqual(q.report({"semantics": (q.Outcome(2, 1, 0, frozenset({"x"})), ok, True)}), 1)
            self.assertEqual(q.report({}), 1)


class Help(unittest.TestCase):
    def test_reference_lists_every_command_once_with_its_example(self) -> None:
        shown = run_cli("--help")
        self.assertEqual(shown.returncode, 0)
        self.assertEqual(shown.stdout.count("-h, --help"), 1)
        for name, page in q.parser().commands.items():
            self.assertIn(f"command {name}\nusage: {q.PROG} {name}", shown.stdout)
            self.assertIn(page.epilog or "(no example)", shown.stdout)
        self.assertIn("exit status:", shown.stdout)

    def test_bare_invocation_prints_the_reference(self) -> None:
        bare = run_cli()
        self.assertEqual((bare.returncode, bare.stdout), (0, run_cli("-h").stdout))

    def test_every_example_parses(self) -> None:
        for name, page in q.parser().commands.items():
            words = shlex.split((page.epilog or "").removeprefix("example:"))
            words = words[words.index(q.PROG) + 1:]
            self.assertEqual(q.parser().parse_args(words).command, name)

    def test_usage_errors_exit_2_naming_the_argument(self) -> None:
        for argv, words in ((["linux", "--release", "r", "--arch", "sparc"], ("linux", "--arch")),
                            (["macos", "--release", "r"], ("macos", "--docker")),
                            (["fetch", "--target", "x"], ("fetch", "--target")),
                            (["fetch", "--nope"], ("--nope",)),
                            (["nope"], ("COMMAND",))):
            refused = run_cli(*argv)
            self.assertEqual(refused.returncode, 2, argv)
            for word in words:
                self.assertIn(word, refused.stderr, argv)


class Fetch(Scratch):
    def fetch(self, release: Release, *extra: str) -> subprocess.CompletedProcess[str]:
        return run_cli("fetch", "--tag", TAG, "--dest", str(self.dir / "rel"), "--target", TRIPLE,
                       "--base-url", release.url, *extra)

    def test_unpacks_verified_assets_as_an_install_does(self) -> None:
        with Release() as release:
            done = self.fetch(release, "--pin", str(release.pin(self.dir / "pin.json")))
        self.assertEqual(done.returncode, 0, done.stderr)
        bindir = self.dir / "rel" / TRIPLE
        self.assertEqual((bindir / "ctrs").read_bytes(), b"zip daemon")
        self.assertEqual((bindir / "ctrs-init").read_bytes(), b"zip agent")
        self.assertEqual(os.readlink(bindir / "ctrs-client"), "ctrs")
        self.assertTrue(os.access(bindir / "ctrs-init", os.X_OK))
        self.assertEqual(self.leftovers(), [])

    def test_takes_the_archive_form_the_pin_names_else_tar_xz_when_published(self) -> None:
        for pin_form, taken in ((None, "tar.xz"), ("zip", "zip"), ("tar.xz", "tar.xz")):
            with self.subTest(pin=pin_form):
                rel = Path(tempfile.mkdtemp(dir=self.dir)) / "rel"
                with Release(forms=("zip", "tar.xz")) as release:
                    pin = [] if pin_form is None else ["--pin", str(release.pin(rel.parent / "pin.json", pin_form))]
                    done = run_cli("fetch", "--tag", TAG, "--dest", str(rel), "--target", TRIPLE,
                                   "--base-url", release.url, *pin)
                self.assertEqual(done.returncode, 0, done.stderr)
                self.assertEqual(sorted(p.name for p in (rel / "downloads").iterdir()),
                                 sorted(["SHA256SUMS", f"ctrs-{TRIPLE}.{taken}", f"ctrs-init-{TRIPLE}.{taken}"]))
                self.assertEqual((rel / TRIPLE / "ctrs").read_bytes(), f"{taken} daemon".encode())
                self.assertEqual((rel / TRIPLE / "ctrs-init").read_bytes(), f"{taken} agent".encode())
                self.assertTrue(os.access(rel / TRIPLE / "ctrs-init", os.X_OK))
        self.assertEqual(self.leftovers(), [])

    def test_refuses_an_asset_the_pin_does_not_record(self) -> None:
        name = f"ctrs-init-{TRIPLE}.zip"
        with Release() as release:
            done = self.fetch(release, "--pin", str(release.pin(self.dir / "pin.json", "zip", **{name: "00" * 32})))
        self.assertEqual(done.returncode, 1)
        self.assertIn(f"{name} has sha256", done.stderr)
        self.assertNotIn("Traceback", done.stderr)
        self.assertFalse((self.dir / "rel" / "downloads" / name).exists())
        self.assertFalse((self.dir / "rel" / TRIPLE).exists())
        self.assertEqual(self.leftovers(), [])

    def test_refuses_a_pin_for_another_release(self) -> None:
        pin = self.dir / "pin.json"
        pin.write_text(json.dumps({"tag": "release-" + "cd" * 20}))
        done = run_cli("fetch", "--tag", TAG, "--pin", str(pin), "--dest", str(self.dir / "rel"))
        self.assertEqual(done.returncode, 1)
        self.assertIn("the pin records release-cdcd", done.stderr)

    def test_interrupt_mid_download_leaves_no_partial_and_dies_by_the_signal(self) -> None:
        name = f"ctrs-init-{TRIPLE}.zip"
        for trickle in (False, True):
            with self.subTest(trickle=trickle):
                rel = Path(tempfile.mkdtemp(dir=self.dir)) / "rel"
                with Release(slow=name, trickle=trickle) as release:
                    child = subprocess.Popen([sys.executable, str(SCRIPT), "fetch", "--tag", TAG, "--dest", str(rel),
                                              "--target", TRIPLE, "--base-url", release.url],
                                             stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
                    try:
                        self.assertTrue(release.started.wait(30))
                        child.send_signal(signal.SIGINT)
                        _out, err = child.communicate(timeout=30)
                    finally:
                        child.kill()
                        child.wait()
                self.assertEqual(child.returncode, -signal.SIGINT, err)
                self.assertIn("stopped by SIGINT", err)
                self.assertNotIn("Traceback", err)
                self.assertNotIn("Exception in thread", err)
                downloads = rel / "downloads"
                self.assertTrue((downloads / f"ctrs-{TRIPLE}.zip").exists())
                self.assertFalse((downloads / name).exists())
                self.assertFalse((rel / TRIPLE).exists())
        self.assertEqual(self.leftovers(), [])

    def test_a_failed_unpack_leaves_no_product(self) -> None:
        def broken(into: Path) -> None:
            (into / "ctrs").write_bytes(b"half")
            raise q.Refused("unpacking failed")
        with self.assertRaises(q.Refused):
            q.staged(self.dir / "product", broken)
        self.assertEqual(list(self.dir.iterdir()), [])



class HubBudget(unittest.TestCase):
    """hub_budget against a local stand-in for auth.docker.io and registry-1.docker.io."""

    def serve(self, remaining: str | None, limit: str | None = "100;w=3600", status: int = 200) -> str:
        seen: list[tuple[str, str, str]] = []
        self.seen = seen

        class Handler(http.server.BaseHTTPRequestHandler):
            def reply(self, send_body: bool) -> None:
                seen.append((self.command, self.path, self.headers.get("Authorization", "")))
                body = b'{"token": "anon-token"}' if self.path.startswith("/token") else b""
                self.send_response(status)
                for name, value in (("ratelimit-remaining", remaining), ("ratelimit-limit", limit)):
                    if value is not None:
                        self.send_header(name, value)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                if send_body:
                    self.wfile.write(body)

            def do_GET(self) -> None:
                self.reply(True)

            def do_HEAD(self) -> None:
                self.reply(False)

            def log_message(self, format: str, *args: object) -> None:
                pass

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        base = f"http://127.0.0.1:{server.server_address[1]}"
        patches = (mock.patch.object(q, "HUB_TOKEN_URL", f"{base}/token?scope=ratelimitpreview"),
                   mock.patch.object(q, "HUB_PREVIEW_URL", f"{base}/v2/ratelimitpreview/test/manifests/latest"))
        for patch in patches:
            patch.start()
            self.addCleanup(patch.stop)
        return base

    def test_reads_what_is_left_with_a_head_that_spends_nothing(self) -> None:
        self.serve("94;w=3600")
        self.assertEqual(q.hub_budget(), "94 of 100 left in each 3600 s window")
        self.assertEqual([(method, auth) for method, _path, auth in self.seen],
                         [("GET", ""), ("HEAD", "Bearer anon-token")])
        self.assertEqual(self.seen[1][1], "/v2/ratelimitpreview/test/manifests/latest")

    def test_says_why_it_cannot_read_the_budget(self) -> None:
        self.serve(None)
        self.assertRegex(q.hub_budget(), r"^unknown \(the preview answered without ratelimit headers")
        self.serve("94;w=3600", status=429)
        self.assertRegex(q.hub_budget(), r"^unknown \(HTTP Error 429")
        with socket.socket() as closed:
            closed.bind(("127.0.0.1", 0))
            port = closed.getsockname()[1]
        with mock.patch.object(q, "HUB_TOKEN_URL", f"http://127.0.0.1:{port}/token"):
            self.assertRegex(q.hub_budget(timeout=5), r"^unknown \(")


class MacPlugins(Scratch):
    FAKE = ("import os, sys\n"
            "plugin = os.path.join(os.environ['DOCKER_CONFIG'], 'cli-plugins', 'docker-' + sys.argv[1])\n"
            "if not os.access(plugin, os.X_OK):\n"
            "    sys.exit('docker: unknown command: docker ' + sys.argv[1])\n"
            "os.execv(plugin, [plugin, *sys.argv[1:]])\n")

    def link(self, broken: str = "") -> None:
        docker, plugins, config = self.dir / "docker", self.dir / "plugins", self.dir / "config"
        docker.write_text(f"#!{sys.executable}\n{self.FAKE}")
        (config / "cli-plugins").mkdir(parents=True)
        plugins.mkdir()
        for name in ("compose", "buildx"):
            if name == broken:
                (plugins / f"docker-{name}").symlink_to(self.dir / "removed" / f"docker-{name}")
            else:
                (plugins / f"docker-{name}").write_text("#!/bin/sh\necho \"$0 $*\"\n")
        for script in (docker, *(p for p in plugins.iterdir() if not p.is_symlink())):
            script.chmod(0o755)
        q.link_plugins(str(docker), plugins, {"DOCKER_CONFIG": str(config), "PATH": os.environ["PATH"]})

    def test_links_plugins_that_run(self) -> None:
        self.link()
        self.assertEqual(sorted(p.name for p in (self.dir / "config/cli-plugins").iterdir()), ["docker-buildx", "docker-compose"])

    def test_refuses_a_plugin_that_does_not_run(self) -> None:
        for name in ("compose", "buildx"):
            with self.subTest(name), self.assertRaisesRegex(q.Refused, f"docker-{name} from .* does not run.*unknown command"):
                self.link(broken=name)
            for path in ("plugins", "config"):
                shutil.rmtree(self.dir / path)


class LinuxCell(Scratch):
    BUDGETS = ("94 of 100 left in each 3600 s window", "61 of 100 left in each 3600 s window")

    def cell(self, name: str, *extra: str, broken: bool = False) -> dict[str, Any]:
        """Runs the linux cell's semantics suite on a fake Docker host and a fake Docker Hub budget;
        returns the fake's state and keeps the cell's output in self.out."""
        bindir = self.dir / "rel" / TRIPLE
        bindir.mkdir(parents=True, exist_ok=True)
        for binary in ("ctrs", "ctrs-init"):
            (bindir / binary).write_bytes(b"")
        fake = self.dir / "docker"
        fake.write_text(f"#!{sys.executable}\n{FAKE_DOCKER}")
        fake.chmod(0o755)
        state = self.dir / f"{name}.json"
        args = q.parser().parse_args(["linux", "--release", str(self.dir / "rel"), "--arch", "amd64", "--docker", str(fake),
                                      "--work", str(self.dir / name), "--min-free-gib", "0", *extra])
        args.suite = ["semantics"]
        env = {"DOCKER_HOST": "unix:///nonexistent.sock", "FAKE_DOCKER_STATE": str(state),
               **({"FAKE_DOCKER_BREAK": "1"} if broken else {})}
        shown = io.StringIO()
        with (mock.patch.dict(os.environ, env), mock.patch.object(q, "hub_budget", side_effect=list(self.BUDGETS)),
              contextlib.redirect_stdout(shown)):
            try:
                code = q.linux(args)
            finally:
                self.out = shown.getvalue()
        self.assertEqual(code, 0, self.out)
        self.assertIn("semantics: candidate 3 passed, 0 failed, 0 skipped; reference 3 passed", self.out)
        left = json.loads(state.read_text())
        self.assertEqual((left["images"], left["containers"], left["volumes"]), ([], [], []))
        return left

    def test_reports_the_docker_hub_budget_before_and_after_the_suites(self) -> None:
        self.cell("budget")
        before, after = (f"Docker Hub anonymous pulls {when}: {budget}"
                         for when, budget in zip(("before the cell", "after the suites"), self.BUDGETS))
        self.assertIn(f"\n{before}\n{after}\n\nqualified\n", self.out)

    def test_a_cell_that_stops_reports_the_budget_it_left(self) -> None:
        with self.assertRaisesRegex(q.Refused, "the candidate's binary does not run"):
            self.cell("stopped", broken=True)
        self.assertIn(f"Docker Hub anonymous pulls before the cell: {self.BUDGETS[0]}\n"
                      f"Docker Hub anonymous pulls when the cell stopped: {self.BUDGETS[1]}\n", self.out)
        left = json.loads((self.dir / "stopped.json").read_text())
        self.assertEqual((left["images"], left["containers"], left["volumes"]), ([], [], []))

    def test_runs_candidate_then_reference_and_leaves_nothing(self) -> None:
        calls = self.cell("plain")["calls"]
        runs = [call[call.index("--name") + 1] for call in calls if call[0] == "run" and "--name" in call]
        self.assertEqual([name.rsplit("-", 1)[1] for name in runs], ["candidate", "reference"])

    def test_each_engine_gets_a_loop_disk_under_its_data_root_that_the_suite_throttles(self) -> None:
        left = self.cell("disks")
        calls = left["calls"]
        self.assertEqual([(box.rsplit("-", 1)[1], root) for box, root in left["disks"]],
                         [("candidate", q.LINUX_ROOT), ("reference", "/var/lib/docker")])
        for engine, device in (("candidate", "/dev/loop9"), ("reference", "/dev/loop10")):
            index = {tag: next(i for i, call in enumerate(calls) if call[0] == "exec" and any(a.endswith(f"-{engine}") for a in call) and test(call))
                     for tag, test in (("disk", lambda call: any("losetup -f" in a for a in call)),
                                       ("suite", lambda call: any("tests/" in a for a in call)))}
            self.assertLess(index["disk"], index["suite"], engine)
            self.assertIn(f"CTRS_TEST_DISK={device}", calls[index["suite"]], engine)
        starts = [i for i, call in enumerate(calls) if "start" in call and "engine" in call]
        disk = next(i for i, call in enumerate(calls) if any("losetup -f" in a for a in call))
        self.assertLess(disk, starts[0], "the disk is mounted before the candidate engine starts")

    def test_every_engine_loads_one_image_archive_that_the_first_run_makes(self) -> None:
        images = self.dir / "base-images.tar"
        for name, pulled in (("first", [f"{q.MIRROR}/{image}" for image in q.BASE_IMAGES]), ("again", [])):
            with self.subTest(name):
                steps = []
                for call in self.cell(name, "--images", str(images))["calls"]:
                    box = next((a for a in call if a.endswith(("-candidate", "-reference"))), "")
                    after = call[call.index(box) + 1:] if call[0] == "exec" and box else []
                    if after[:1] == ["docker"]:
                        steps.append((box.rsplit("-", 1)[1], after[1], after[-1]))
                    elif any("tests/" in a for a in after):
                        steps.append((box.rsplit("-", 1)[1], "suite", ""))
                self.assertEqual([image for _, step, image in steps if step == "pull"], pulled)
                self.assertEqual([(engine, step) for engine, step, _ in steps if step in ("load", "suite")],
                                 [("candidate", "load"), ("candidate", "suite"), ("reference", "load"), ("reference", "suite")])
                self.assertEqual(json.loads(images.read_text()), list(q.BASE_IMAGES))
                self.assertEqual(sorted(p.name for p in self.dir.iterdir() if p.name.startswith(".")), [])


class PreloadPulls(Scratch):
    """The archive's pulls on a fake Docker CLI that refuses the first times pulls of ref with refusal,
    for each ref: (refusal, times) in refusals."""

    def make_archive(self, refusals: dict[str, tuple[str, int]]) -> tuple[list[str], list[float], str]:
        state = self.dir / "pulls.json"
        state.write_text(json.dumps({"refusals": refusals, "calls": []}))
        fake = self.dir / "docker"
        fake.write_text(f"#!{sys.executable}\n" + PULL_DOCKER)
        fake.chmod(0o755)
        images = self.dir / "images.tar"
        slept: list[float] = []
        err = io.StringIO()
        with mock.patch.object(q, "time", mock.Mock(wraps=q.time, sleep=slept.append)), contextlib.redirect_stderr(err):
            try:
                q.preload([str(fake)], dict(os.environ, PULL_STATE=str(state)), images, str)
            finally:
                calls = json.loads(state.read_text())["calls"]
        self.assertEqual(json.loads(images.read_text()), list(q.BASE_IMAGES))
        return calls, slept, err.getvalue()

    def test_waits_out_a_rate_limited_pull(self) -> None:
        first = f"{q.MIRROR}/{q.BASE_IMAGES[0]}"
        calls, slept, err = self.make_archive({first: ("toomanyrequests: Rate exceeded", 1)})
        self.assertEqual(calls.count(first), 2)
        self.assertEqual(len(calls), len(q.BASE_IMAGES) + 1)
        self.assertEqual(slept, [q.PULL_RETRY_SECS])
        self.assertIn(f"{first} was rate-limited", err)

    def test_stops_after_the_last_try_or_on_any_other_refusal(self) -> None:
        first = f"{q.MIRROR}/{q.BASE_IMAGES[0]}"
        for refusal, tries in (("429 Too Many Requests", q.PULL_TRIES), ("manifest unknown", 1)):
            with self.subTest(refusal):
                with self.assertRaisesRegex(q.Refused, refusal):
                    self.make_archive({first: (refusal, q.PULL_TRIES)})
                self.assertEqual(json.loads((self.dir / "pulls.json").read_text())["calls"], [first] * tries)
                self.assertFalse((self.dir / "images.tar").exists())


PULL_DOCKER = """\
import json, os, sys
path = os.environ["PULL_STATE"]
state = json.load(open(path))
argv = sys.argv[1:]
def done(code=0, out=""):
    json.dump(state, open(path, "w"))
    print(out, end="", file=sys.stderr if code else sys.stdout)
    sys.exit(code)
if argv[0] == "pull":
    ref = argv[-1]
    state["calls"].append(ref)
    refusal, times = state["refusals"].get(ref, ("", 0))
    if state["calls"].count(ref) <= times:
        done(1, "Error response from daemon: " + refusal + "\\n")
    done()
if argv[0] == "save":
    json.dump(argv[3:], open(argv[2], "w"))
done()
"""

if __name__ == "__main__":
    unittest.main()
