"""Fetch one pinned input from sources.lock.json, verified by buildlib.

Usage: sh bootstrap/buildlib-run -- scripts/fetch-input.py NAME

Downloads the input to $CTRS_INPUTS_DIR (default $XDG_CACHE_HOME/ctrs-inputs,
else ~/.cache/ctrs-inputs) under the file name its URL ends in, unless a file
there already has the pinned size and SHA-256, and prints `VERSION PATH` on
stdout. A download that does not match the pin is refused, and so is a
corrupted file already in the directory (buildlib re-fetches it and fails on
the mismatch). `cargo xtask kernel` and scripts/ci/kernel-source.sh take the
guest kernel's version and tarball from here, so the lock is the only place
the version is written down.
"""

import os
import sys
from pathlib import Path

from buildlib.locks import FetchError, LockError, fetch_input, load_sources

ROOT = Path(__file__).resolve().parent.parent


def inputs_dir() -> Path:
    override = os.environ.get("CTRS_INPUTS_DIR")
    if override:
        return Path(override)
    return Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "ctrs-inputs"


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print("usage: fetch-input.py NAME", file=sys.stderr)
        return 2
    try:
        item = load_sources(ROOT / "sources.lock.json").get(argv[1])
        directory = inputs_dir()
        directory.mkdir(parents=True, exist_ok=True)
        path = fetch_input(item, directory / item.url.rsplit("/", 1)[1])
    except (LockError, FetchError) as error:
        print(f"fetch-input: {error}", file=sys.stderr)
        return 1
    print(item.version, path)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
