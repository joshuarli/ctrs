#!/usr/bin/env python3
"""The CI evidence gate: the last job of ci.yml, which cannot go green unless every
job ran to success and the shards together cover each required lane exactly once.

Reads the `needs` context as JSON from NEEDS_JSON. Fails when

- a job of the workflow (other than this gate) is not awaited by the gate;
- an awaited job did not succeed (failed, was skipped or cancelled, or is absent);
- the ARM64 qualification cases the workflow names, in the matrix shards and in
  fixed `--case` arguments, are not exactly the runner's own case list, each once;
- the musl test matrix does not cover exactly the required platforms, each once.
"""
import argparse
import json
import os
import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

GATE = "evidence"
MUSL_JOB = "linux-musl"
MUSL_PLATFORMS = ("linux/amd64", "linux/arm64")


def job_blocks(workflow: str) -> dict[str, list[str]]:
    """The lines of each job under the top-level `jobs:` key, by job name."""
    blocks: dict[str, list[str]] = {}
    current = None
    in_jobs = False
    for line in workflow.splitlines():
        if re.match(r"^\S", line):
            in_jobs = line.rstrip() == "jobs:"
            current = None
            continue
        if not in_jobs:
            continue
        key = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", line)
        if key:
            current = key.group(1)
            blocks[current] = []
        elif current is not None:
            blocks[current].append(line)
    return blocks


def matrix_list(block: list[str], key: str) -> list[str]:
    """The items of a `key:` list in a job block (a `- item` per line)."""
    items: list[str] = []
    indent = None
    for line in block:
        if indent is None:
            found = re.match(r"^(\s*)" + re.escape(key) + r":\s*$", line)
            if found:
                indent = len(found.group(1))
            continue
        item = re.match(r"^(\s*)- (.+?)\s*$", line)
        if item and len(item.group(1)) > indent:
            items.append(item.group(2))
        elif line.strip() and not re.match(r"^\s*#", line):
            break
    return items


def matrix_values(block: list[str], key: str) -> list[str]:
    """Every `key: value` line in a job block (matrix include entries)."""
    values = []
    for line in block:
        found = re.match(r"^\s*(?:- )?" + re.escape(key) + r":\s*(\S+)\s*$", line)
        if found:
            values.append(found.group(1))
    return values


def covered_cases(blocks: dict[str, list[str]]) -> Counter[str]:
    """How many times each qualification case is named: matrix shards list
    whitespace-separated cases per entry; other jobs pass `--case NAME`."""
    count: Counter[str] = Counter()
    for block in blocks.values():
        for entry in matrix_list(block, "cases"):
            count.update(entry.split())
        for line in block:
            if not line.lstrip().startswith("#"):
                count.update(re.findall(r"--case[ =]([a-z][a-z-]*)", line))
    return count


def check(workflow: str, needs: dict[str, object], runner_cases: list[str]) -> list[str]:
    problems: list[str] = []
    blocks = job_blocks(workflow)
    declared = set(blocks) - {GATE}
    if GATE not in blocks:
        problems.append(f"the workflow has no {GATE} job")
    for name in sorted(declared - set(needs)):
        problems.append(f"job {name} is not awaited by {GATE}")
    for name in sorted(set(needs) - declared):
        problems.append(f"{GATE} awaits {name}, which the workflow does not define")
    for name in sorted(needs):
        entry = needs[name]
        result = entry.get("result") if isinstance(entry, dict) else None
        if result != "success":
            problems.append(f"job {name} did not succeed: {result}")

    count = covered_cases(blocks)
    for case in runner_cases:
        if count[case] == 0:
            problems.append(f"qualification case {case} runs in no shard")
        elif count[case] > 1:
            problems.append(f"qualification case {case} runs in {count[case]} shards")
    for case in sorted(set(count) - set(runner_cases)):
        problems.append(f"the workflow names qualification case {case}, which the runner does not have")

    platforms = Counter(matrix_values(blocks.get(MUSL_JOB, []), "platform"))
    for platform in MUSL_PLATFORMS:
        if platforms[platform] != 1:
            problems.append(f"{MUSL_JOB} covers {platform} {platforms[platform]} times, want once")
    for platform in sorted(set(platforms) - set(MUSL_PLATFORMS)):
        problems.append(f"{MUSL_JOB} covers {platform}, which is not a required platform")
    return problems


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--workflow", type=Path, default=Path(".github/workflows/ci.yml"))
    parser.add_argument("--runner", type=Path, default=Path("tests/arm64-build.sh"),
                        help="the qualification runner; its --list names every case")
    args = parser.parse_args()
    try:
        needs = json.loads(os.environ["NEEDS_JSON"])
    except (KeyError, json.JSONDecodeError) as err:
        print(f"check-ci-evidence: NEEDS_JSON is missing or not JSON: {err!r}", file=sys.stderr)
        return 2
    listed = subprocess.run(["bash", str(args.runner), "--list"], check=False,
                            capture_output=True, text=True, timeout=60)
    if listed.returncode != 0 or not listed.stdout.split():
        print(f"check-ci-evidence: {args.runner} --list failed: {listed.stderr.strip()}", file=sys.stderr)
        return 2
    runner_cases = listed.stdout.split()
    problems = check(args.workflow.read_text(), needs, runner_cases)
    if problems:
        for problem in problems:
            print(f"check-ci-evidence: {problem}", file=sys.stderr)
        return 1
    print(f"check-ci-evidence: {len(needs)} jobs succeeded; {len(runner_cases)} qualification cases "
          f"ran exactly once; {MUSL_JOB} covered {' '.join(MUSL_PLATFORMS)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
