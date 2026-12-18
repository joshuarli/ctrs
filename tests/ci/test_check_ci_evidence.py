"""Offline tests of the CI evidence gate (.github/workflows/scripts/check-ci-evidence.py).

Each case runs the real script against the real workflow or a mutated copy and
needs the gate to fail for the missing, duplicated, skipped or failed lane."""
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / ".github/workflows/scripts/check-ci-evidence.py"
WORKFLOW = ROOT / ".github/workflows/ci.yml"
RUNNER = ROOT / "tests/arm64-build.sh"


def job_names(workflow: str) -> list[str]:
    names, in_jobs = [], False
    for line in workflow.splitlines():
        if line and not line.startswith(" "):
            in_jobs = line.startswith("jobs:")
        elif in_jobs and line.startswith("  ") and not line.startswith("   ") and line.rstrip().endswith(":"):
            names.append(line.strip()[:-1])
    return [name for name in names if name != "evidence"]


class CheckCiEvidence(unittest.TestCase):
    def setUp(self) -> None:
        holder = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"))
        self.addCleanup(holder.cleanup)
        self.dir = Path(holder.name)
        self.text = WORKFLOW.read_text()
        self.needs = {name: {"result": "success"} for name in job_names(self.text)}

    def run_gate(self, workflow: str | None = None, needs: object = None, runner: Path = RUNNER) -> subprocess.CompletedProcess[str]:
        path = self.dir / "ci.yml"
        path.write_text(self.text if workflow is None else workflow)
        env = {**os.environ, "NEEDS_JSON": json.dumps(self.needs if needs is None else needs)}
        return subprocess.run([sys.executable, str(SCRIPT), "--workflow", str(path), "--runner", str(runner)],
                              check=False, capture_output=True, text=True, env=env, timeout=120)

    def assert_fails(self, result: subprocess.CompletedProcess[str], message: str) -> None:
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn(message, result.stderr)

    def test_the_real_workflow_with_every_job_green_passes(self) -> None:
        self.assertGreaterEqual(len(self.needs), 6, "the real workflow lists its jobs")
        result = self.run_gate()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ran exactly once", result.stdout)

    def test_every_result_but_success_fails_the_gate(self) -> None:
        for outcome in ("failure", "cancelled", "skipped"):
            with self.subTest(outcome=outcome):
                self.needs["linux-musl"] = {"result": outcome}
                self.assert_fails(self.run_gate(), f"job linux-musl did not succeed: {outcome}")

    def test_a_shard_job_the_gate_does_not_await_fails_it(self) -> None:
        del self.needs["arm64-compat"]
        self.assert_fails(self.run_gate(), "job arm64-compat is not awaited by evidence")

    def test_an_awaited_job_the_workflow_does_not_define_fails_it(self) -> None:
        self.needs["ghost"] = {"result": "success"}
        self.assert_fails(self.run_gate(), "evidence awaits ghost")

    def test_a_qualification_case_dropped_from_the_matrix_fails(self) -> None:
        self.assertIn("          - lifecycle\n", self.text)
        self.assert_fails(self.run_gate(self.text.replace("          - lifecycle\n", "")),
                          "qualification case lifecycle runs in no shard")

    def test_a_qualification_case_run_twice_fails(self) -> None:
        duplicated = self.text.replace("          - lifecycle\n", "          - lifecycle\n          - identity\n")
        self.assert_fails(self.run_gate(duplicated), "qualification case identity runs in 2 shards")

    def test_a_case_the_runner_lacks_fails(self) -> None:
        renamed = self.text.replace("          - lifecycle\n", "          - lifecycle\n          - invented\n")
        self.assert_fails(self.run_gate(renamed), "which the runner does not have")

    def test_a_case_added_to_the_runner_but_not_the_workflow_fails(self) -> None:
        runner = self.dir / "runner.sh"
        runner.write_text("#!/bin/bash\nprintf '%s\\n' environment compatibility identity platform cross lifecycle newcase\n")
        self.assert_fails(self.run_gate(runner=runner), "qualification case newcase runs in no shard")

    def test_a_case_flag_in_a_comment_or_a_matrix_name_is_not_a_shard(self) -> None:
        commented = self.text.replace("  arm64-compat-cross:\n", "  # run it with --case platform\n  arm64-compat-cross:\n", 1)
        self.assertEqual(self.run_gate(commented).returncode, 0)
        self.assert_fails(self.run_gate(self.text + "        run: bash tests/arm64-build.sh --case platform\n"),
                          "qualification case platform runs in 2 shards")

    def test_a_musl_platform_dropped_from_the_matrix_fails(self) -> None:
        dropped = self.text.replace("            platform: linux/arm64\n", "")
        self.assert_fails(self.run_gate(dropped), "linux-musl covers linux/arm64 0 times")

    def test_missing_needs_json_is_a_usage_error(self) -> None:
        env = {key: value for key, value in os.environ.items() if key != "NEEDS_JSON"}
        result = subprocess.run([sys.executable, str(SCRIPT)], check=False, capture_output=True, text=True, env=env, timeout=60)
        self.assertEqual(result.returncode, 2)
        self.assertIn("NEEDS_JSON", result.stderr)


if __name__ == "__main__":
    unittest.main()
