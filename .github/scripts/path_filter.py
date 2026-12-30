#!/usr/bin/env python3
import os
import subprocess
import sys


def _git(args, cwd):
    return subprocess.run(
        ["git", *args], cwd=cwd, capture_output=True, text=True, check=False
    )


def classify(base, head, cwd="."):
    if not base or set(base) == {"0"}:
        return True
    for rev in (base, head):
        if _git(["rev-parse", "--verify", "-q", rev + "^{commit}"], cwd).returncode != 0:
            return True
    diff = _git(["diff", "--name-only", base, head], cwd)
    if diff.returncode != 0:
        return True
    files = [line for line in diff.stdout.splitlines() if line]
    if not files:
        return True
    return not all(
        f.endswith(".md")
        or os.path.basename(f).startswith("LICENSE")
        or (f.startswith("work/") and f.endswith(".json"))
        or f in (".gitignore", ".github/workflows/fleet-policy.yml")
        for f in files
    )


def main(argv):
    if len(argv) >= 3:
        base, head = argv[1], argv[2]
        code = classify(base, head)
    elif os.environ.get("EVENT_NAME") in ("schedule", "workflow_dispatch"):
        code = True
    else:
        code = classify(os.environ.get("BASE_SHA", ""), os.environ.get("HEAD_SHA", ""))
    line = "code=" + ("true" if code else "false")
    output_path = os.environ.get("GITHUB_OUTPUT")
    if output_path:
        with open(output_path, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")
    else:
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
