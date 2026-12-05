import contextlib
import hashlib
import http.server
import io
import json
import os
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
import unittest
import zipfile
from pathlib import Path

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


class Release:
    """A release on a local HTTP server. The asset named slow sends part of itself, then
    waits (stalled) or keeps sending a little at a time (trickling) until the test ends."""

    def __init__(self, slow: str = "", trickle: bool = False) -> None:
        self.files = {
            f"ctrs-{TRIPLE}.zip": zipped(f"ctrs-{TRIPLE}", b"daemon"),
            f"ctrs-init-{TRIPLE}.zip": zipped(f"ctrs-init-{TRIPLE}", b"agent"),
        }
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

    def pin(self, path: Path, **wrong: str) -> Path:
        def asset(name: str) -> dict[str, str]:
            return {"archive": name, "sha256": wrong.get(name, hashlib.sha256(self.files[name]).digest().hex())}
        path.write_text(json.dumps({"tag": TAG, "guest": asset(f"ctrs-{TRIPLE}.zip"),
                                    "targets": {TRIPLE: {"binary": asset(f"ctrs-{TRIPLE}.zip"),
                                                         "init": asset(f"ctrs-init-{TRIPLE}.zip")}}}))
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
        self.assertEqual((bindir / "ctrs").read_bytes(), b"daemon")
        self.assertEqual((bindir / "ctrs-init").read_bytes(), b"agent")
        self.assertEqual(os.readlink(bindir / "ctrs-client"), "ctrs")
        self.assertTrue(os.access(bindir / "ctrs-init", os.X_OK))
        self.assertEqual(self.leftovers(), [])

    def test_refuses_an_asset_the_pin_does_not_record(self) -> None:
        name = f"ctrs-init-{TRIPLE}.zip"
        with Release() as release:
            done = self.fetch(release, "--pin", str(release.pin(self.dir / "pin.json", **{name: "00" * 32})))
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


if __name__ == "__main__":
    unittest.main()
