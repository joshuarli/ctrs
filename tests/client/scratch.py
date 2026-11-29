"""Scratch directories for the client harnesses.

Every run writes under TMPDIR, else the checkout's .work/tmp, and nowhere
else. Unix socket paths are limited to 104 bytes on macOS, and a path under
a worktree's .work/ is longer than that once the Docker CLI adds its
plugin-socket directory, so `Short` gives a scratch directory a short name:
a symlink in /tmp to it. The sockets themselves stay under the scratch
root; closing removes the link with the directory.
"""

import os
import secrets
import shutil
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


def root() -> Path:
    base = Path(os.environ.get("TMPDIR") or REPO / ".work" / "tmp").resolve()
    base.mkdir(parents=True, exist_ok=True)
    return base


def make(prefix: str) -> Path:
    """A new directory under the scratch root."""
    return Path(tempfile.mkdtemp(prefix=prefix, dir=root())).resolve()


class Short:
    """A new scratch directory (`target`) and a short name for it (`path`)."""

    def __init__(self, prefix: str, short: bool = True):
        self.target = make(prefix)
        if not short:
            self.path = self.target
            return
        while True:
            # /tmp, not TMPDIR: the name must be short whatever TMPDIR is.
            link = Path("/tmp") / f"{prefix}{secrets.token_hex(4)}"
            try:
                link.symlink_to(self.target, target_is_directory=True)
                break
            except FileExistsError:
                continue
        self.path = link

    def close(self) -> None:
        if self.path != self.target:
            self.path.unlink(missing_ok=True)
        shutil.rmtree(self.target, ignore_errors=True)
