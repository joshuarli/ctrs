"""run.py's startup refusals and output normalizations, offline: no engine
and no Docker CLI.

    python3 -m unittest discover -s tests/client -p 'test_*.py'
"""

import os
import shutil
import subprocess
import sys
import time
import unittest
from pathlib import Path

import scratch
import stream_cases

HERE = Path(__file__).resolve().parent


class PluginEntrypoint(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = scratch.make("run-test-")
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        self.client = self.bin / "ctrs"
        self.client.write_bytes(b"")
        self.out = self.dir / "out"

    def tearDown(self) -> None:
        for link in Path("/tmp").glob("c1cells-*"):
            if link.is_symlink() and link.readlink().is_relative_to(self.dir):
                link.unlink()
        shutil.rmtree(self.dir, ignore_errors=True)

    def run_py(self) -> subprocess.CompletedProcess:
        plugins = self.dir / "plugins"
        plugins.mkdir(exist_ok=True)
        argv = [sys.executable, str(HERE / "run.py"), "--reference", "unix:///nonexistent/reference.sock",
                "--ctrs", "unix:///nonexistent/ctrs.sock", "--docker", str(self.dir / "no-docker"),
                "--client", str(self.client), "--plugins", str(plugins), "--out", str(self.out)]
        env = {**os.environ, "TMPDIR": str(self.dir)}
        return subprocess.run(argv, capture_output=True, text=True, timeout=60, check=False, env=env)

    def test_a_missing_link_stops_the_run_before_it_starts(self) -> None:
        r = self.run_py()
        self.assertEqual((r.returncode, r.stdout), (1, ""))
        self.assertEqual(r.stderr, f"run.py: --plugins needs the ctrs-client link beside the client: {self.bin / 'ctrs-client'} is missing; `cargo xtask host` makes it\n")
        self.assertFalse(self.out.exists(), "nothing is made before the refusal")

    def test_a_link_to_another_program_stops_the_run(self) -> None:
        other = self.bin / "other"
        other.write_bytes(b"")
        (self.bin / "ctrs-client").symlink_to("other")
        r = self.run_py()
        self.assertEqual(r.returncode, 1)
        self.assertEqual(r.stderr, f"run.py: --plugins needs the ctrs-client link beside the client: {self.bin / 'ctrs-client'} is not {self.client}; replace it with `ln -sf ctrs {self.bin / 'ctrs-client'}`\n")

    def test_the_link_lets_the_run_go_on_to_its_next_check(self) -> None:
        (self.bin / "ctrs-client").symlink_to("ctrs")
        r = self.run_py()
        self.assertNotIn("ctrs-client", r.stderr)
        self.assertIn("no-docker", r.stderr, "the run went on to check the Docker CLI")


if __name__ == "__main__":
    unittest.main()


class PeakRss(unittest.TestCase):
    """The RSS a cell is limited by is the client's own, not a helper's.

    `wait4` charges a process the memory of every child it reaped: the
    `ssh://` client reaps an OpenSSH that buffers much of the stream (~245
    MiB on a large copy), which -H ssh cells of run.py measure. The peak
    read while the client runs covers no child, so a 200 MiB grandchild the
    client waited for is not charged to it.
    """

    GRANDCHILD = """
import os, time
hog = os.fork()
if hog == 0:
    data = bytearray(200 * 1024 * 1024)
    for at in range(0, len(data), 4096):
        data[at] = 1
    os._exit(0)
os.waitpid(hog, 0)
time.sleep(1.0)
"""

    def test_a_reaped_helper_is_not_the_clients_memory(self) -> None:
        pid = os.fork()
        if pid == 0:  # pragma: no cover - the child execs or dies
            try:
                os.execv(sys.executable, [sys.executable, "-c", self.GRANDCHILD])
            finally:
                os._exit(127)
        peak = stream_cases.PeakRSS(pid)
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            peak.sample()
            reaped, status, usage = os.wait4(pid, os.WNOHANG)
            if reaped:
                break
            time.sleep(0.02)
        else:  # pragma: no cover - a run that hangs is a broken environment
            os.kill(pid, 9)
            self.fail("the child never exited")
        self.assertEqual(os.waitstatus_to_exitcode(status), 0)
        charged = stream_cases.usage_peak(usage)
        self.assertGreaterEqual(charged, 190 << 20, f"wait4 charges the reaped helper to the client: {charged >> 20} MiB")
        self.assertGreater(peak.peak, 0, "the client's own peak was read")
        self.assertLess(peak.peak, 100 << 20, f"the client's own peak stays its own: {peak.peak >> 20} MiB")


class KeptRows(unittest.TestCase):
    def test_a_redrawn_table_keeps_its_header_its_own_rows_and_its_clearing(self) -> None:
        frame = "NAME   PIDS\x1b[K\nc7-up  1\x1b[K\nc12ref 54\x1b[K\nc1-web 1\x1b[K\n\x1b[K\n\x1b[J"
        own = "NAME   PIDS\x1b[K\nc7-up  1\x1b[K\nc1-web 1\x1b[K\n\x1b[K\n\x1b[J"
        kept = stream_cases.keep_rows("\x1b[H" + frame + "\x1b[H" + frame.replace("c12ref 54", "c12ref 57"), ("c1-", "c7-"))
        self.assertEqual(kept, "\x1b[H" + own + "\x1b[H" + own)
        self.assertEqual(stream_cases.frames(kept), own, "a moved row of another container draws no new frame")
