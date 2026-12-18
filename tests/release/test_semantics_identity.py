"""The image identity checks of tests/compat-semantics.sh test a pull's identity (CTRS-242).

The script runs its api section against fake docker and curl commands that only record
their calls, so no engine, registry or network is involved."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
SCRIPT = REPO / "tests/compat-semantics.sh"

FAKE_DOCKER = """\
#!/bin/sh
printf 'docker %s\\n' "$*" >> "$FAKE_LOG"
case "$*" in
  "version --format {{.Client.Version}}") echo 29.0.0 ;;
  "version --format {{.Server.Platform.Name}}") echo "Fake Engine" ;;
  "info --format {{.NCPU}}") echo 4 ;;
  pull*) [ -z "${FAKE_PULL_FAILS:-}" ] || { echo "pull refused" >&2; exit 1; } ;;
esac
exit 0
"""
FAKE_CURL = """\
#!/bin/sh
printf 'curl %s\\n' "$*" >> "$FAKE_LOG"
exit 0
"""
IDENTITY_QUERY = "manifests=1&identity=1"
INSPECT_IDENTITY = "http://engine/v1.53/images/alpine:3.23/json"


class IdentityPull(unittest.TestCase):
    def api_section(self, **env: str) -> tuple[list[str], str]:
        """The calls the api section makes on an engine that already holds alpine:3.23, as --images
        leaves it, and the section's own output."""
        holder = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"))
        self.addCleanup(holder.cleanup)
        scratch = Path(holder.name)
        (scratch / "bin").mkdir()
        for name, text in (("docker", FAKE_DOCKER), ("curl", FAKE_CURL)):
            (scratch / "bin" / name).write_text(text)
            (scratch / "bin" / name).chmod(0o755)
        log = scratch / "calls"
        done = subprocess.run(["sh", str(SCRIPT), "api"], check=False, capture_output=True, text=True, timeout=300,
                              env={"PATH": f"{scratch / 'bin'}:{os.environ['PATH']}", "FAKE_LOG": str(log),
                                   "CTRS_SOCKET": "/nonexistent.sock", "TMPDIR": str(scratch), **env})
        self.assertIn("== API versions", done.stdout, done.stdout + done.stderr)
        return log.read_text().splitlines(), done.stdout

    def assert_pull_precedes_identity(self, calls: list[str], pull: str) -> None:
        queries = [i for i, call in enumerate(calls) if call.startswith("curl") and IDENTITY_QUERY in call
                   and "/v1.54/" in call or INSPECT_IDENTITY in call and call.startswith("curl")]
        self.assertEqual(len(queries), 2, calls)
        # The section's earlier request for the list with identities but no manifests comes just before.
        earlier = max(i for i, call in enumerate(calls) if call.startswith("curl") and call.endswith("/images/json?identity=1"))
        self.assertTrue(any(earlier < i < queries[0] for i, call in enumerate(calls) if call == pull),
                        f"{pull} must come between the image list's identity request and the checks: {calls}")

    def test_pulls_the_base_image_before_asking_for_its_identity(self) -> None:
        calls, _out = self.api_section()
        self.assert_pull_precedes_identity(calls, "docker pull -q alpine:3.23")

    def test_pulls_through_the_mirror_when_the_run_has_one(self) -> None:
        calls, _out = self.api_section(CTRS_TEST_MIRROR="mirror.test:5000")
        self.assert_pull_precedes_identity(calls, "docker pull -q mirror.test:5000/library/alpine:3.23")

    def test_a_refused_pull_is_its_own_failure(self) -> None:
        _calls, out = self.api_section(FAKE_PULL_FAILS="1")
        self.assertIn("FAIL api-images-identity-pull\n    want: pull of alpine:3.23 succeeds", out)


if __name__ == "__main__":
    unittest.main()
