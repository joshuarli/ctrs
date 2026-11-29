"""run.py's startup refusals, offline: no engine and no Docker CLI.

    python3 -m unittest discover -s tests/client -p 'test_*.py'
"""

import os
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

import scratch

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
