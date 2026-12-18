"""Offline tests of tests/lib/pull-retry.sh, which the semantics suite pulls through (CTRS-253)."""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

LIB = Path(__file__).resolve().parents[1] / "lib" / "pull-retry.sh"

RATE_LIMITED = "Error response from daemon: toomanyrequests: Rate exceeded"


class PullRetry(unittest.TestCase):
    def setUp(self) -> None:
        self.dir = Path(tempfile.mkdtemp(prefix="pull-retry-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(self.dir)], check=False)
        bin_dir = self.dir / "bin"
        bin_dir.mkdir()
        # A sleep that only records how long it was asked to wait.
        self.script(bin_dir / "sleep", f'echo "$1" >> {self.dir}/waits')

    def script(self, path: Path, body: str) -> None:
        path.write_text(f"#!/bin/sh\n{body}\n")
        path.chmod(path.stat().st_mode | stat.S_IXUSR)

    def pull(self, answers: list[tuple[int, str]], **env: str) -> subprocess.CompletedProcess[str]:
        """Runs pull_retry on a fake pull that gives each answer in turn, then the last again."""
        for n, (code, text) in enumerate(answers, 1):
            (self.dir / f"answer{n}").write_text(text)
            (self.dir / f"code{n}").write_text(str(code))
        self.script(
            self.dir / "bin" / "fakepull",
            f"""n=$(($(cat {self.dir}/calls 2>/dev/null || echo 0) + 1)); echo $n > {self.dir}/calls
[ "$n" -le {len(answers)} ] || n={len(answers)}
cat {self.dir}/answer$n
exit $(cat {self.dir}/code$n)""",
        )
        notices = self.dir / "notices"
        run_env = {"PATH": f"{self.dir}/bin:{os.environ['PATH']}", "CTRS_TEST_PULL_NOTICE_FD": "8", **env}
        return subprocess.run(
            ["sh", "-c", f'. {LIB}; pull_retry fakepull a b 8>{notices}'],
            capture_output=True, text=True, env=run_env, timeout=30, check=False,
        )

    def calls(self) -> int:
        return int((self.dir / "calls").read_text())

    def waits(self) -> list[str]:
        path = self.dir / "waits"
        return path.read_text().split() if path.exists() else []

    def test_a_rate_limited_pull_is_tried_again_with_a_growing_wait(self) -> None:
        done = self.pull([(1, RATE_LIMITED), (1, "Error response from daemon: 429 Too Many Requests"), (0, "hello-world:latest")])
        self.assertEqual((done.returncode, done.stdout), (0, "hello-world:latest\n"), done.stderr)
        self.assertEqual(self.calls(), 3)
        self.assertEqual(self.waits(), ["5", "10"])
        notices = (self.dir / "notices").read_text()
        self.assertEqual(notices.count("pull_retry: rate-limited; trying again in"), 2, notices)
        self.assertEqual(done.stderr, "", "the waits are announced on the notice descriptor, not in the output")

    def test_a_pull_that_stays_rate_limited_gives_up_with_its_last_answer(self) -> None:
        done = self.pull([(1, RATE_LIMITED)], CTRS_TEST_PULL_TRIES="6")
        self.assertEqual((done.returncode, done.stdout), (1, RATE_LIMITED + "\n"))
        self.assertEqual(self.calls(), 6)
        self.assertEqual(self.waits(), ["5", "10", "20", "40", "60"], "the wait doubles up to 60 s")

    def test_the_tries_and_first_wait_are_set_by_the_environment(self) -> None:
        done = self.pull([(1, RATE_LIMITED)], CTRS_TEST_PULL_TRIES="2", CTRS_TEST_PULL_RETRY_SECS="1")
        self.assertEqual(done.returncode, 1)
        self.assertEqual((self.calls(), self.waits()), (2, ["1"]))

    def test_the_engines_own_words_for_a_rate_limit_are_retried(self) -> None:
        text = "Error response from daemon: public.ecr.aws limits how many pulls it serves: docker login raises the limit, or try again later (status 429)"
        done = self.pull([(1, text), (0, "ok")])
        self.assertEqual((done.returncode, self.calls()), (0, 2), done.stdout)

    def test_another_failure_is_final(self) -> None:
        for text in (
            "Error response from daemon: manifest unknown: not found",
            # A digest that merely contains the digits.
            "Error response from daemon: sha256:ab429cd0 is not valid",
        ):
            with self.subTest(text=text):
                (self.dir / "calls").unlink(missing_ok=True)
                done = self.pull([(1, text), (0, "ok")])
                self.assertEqual((done.returncode, done.stdout), (1, text + "\n"))
                self.assertEqual(self.calls(), 1)

    def test_restart_cannot_keep_the_pull_notice_pipe_open(self) -> None:
        suite = (LIB.parent.parent / "compat-semantics.sh").read_text()
        restart = next(line for line in suite.splitlines() if line.strip().startswith("restarted=$("))
        probe = 'if (echo leaked >&8) 2>/dev/null; then exit 1; fi; echo restarted'
        done = subprocess.run(
            ["sh", "-c", 'exec 8>&2\nfail() { exit 1; }\n' + restart + '\necho "$restarted"'],
            env={**os.environ, "ENGINE_RESTART": probe}, capture_output=True, text=True,
        )
        self.assertEqual((done.returncode, done.stdout, done.stderr), (0, "restarted\n", ""))

    def test_the_semantics_suite_pulls_through_it(self) -> None:
        suite = (LIB.parent.parent / "compat-semantics.sh").read_text()
        self.assertIn('. "$here/lib/pull-retry.sh"', suite)
        pulls = [line for line in suite.splitlines() if "docker pull" in line or "$D pull" in line]
        direct = [line.strip() for line in pulls if "ecr.aws" in line or "setup_" in line or "other" in line]
        self.assertTrue(direct)
        self.assertEqual([line for line in direct if "pull_retry" not in line], [], "a public.ecr.aws pull that is not retried")


if __name__ == "__main__":
    unittest.main()
