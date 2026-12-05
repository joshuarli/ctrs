import hashlib
import lzma
import os
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[2] / ".github/workflows/scripts"
BINARIES = {
    "ctrs-aarch64-apple-darwin": ["ctrs-aarch64-apple-darwin"],
    "ctrs-aarch64-unknown-linux-musl": ["ctrs-aarch64-unknown-linux-musl", "ctrs-init-aarch64-unknown-linux-musl"],
    "ctrs-x86_64-unknown-linux-musl": ["ctrs-x86_64-unknown-linux-musl", "ctrs-init-x86_64-unknown-linux-musl"],
}
GUEST = {"Image": b"kernel", "initramfs.cpio": b"initramfs", "data.img": b"disk"}


def script(name: str, *argv: Path) -> subprocess.CompletedProcess[str]:
    return subprocess.run([sys.executable, str(SCRIPTS / name), *map(str, argv)],
                          check=False, capture_output=True, text=True, timeout=120)


class PackageRelease(unittest.TestCase):
    def setUp(self) -> None:
        holder = tempfile.TemporaryDirectory(dir=os.environ.get("TMPDIR"))
        self.addCleanup(holder.cleanup)
        self.dist = Path(holder.name) / "dist"
        for directory, names in BINARIES.items():
            (self.dist / directory).mkdir(parents=True)
            for name in names:
                (self.dist / directory / name).write_bytes(name.encode())
                (self.dist / directory / name).chmod(0o644)
        guest = Path(holder.name) / "guest"
        guest.mkdir()
        for name, payload in GUEST.items():
            (guest / name).write_bytes(payload)
        self.guest = self.dist / "ctrs-guest-aarch64"
        self.guest.mkdir()
        made = script("package-guest.py", guest, self.guest / "ctrs-guest-aarch64.tar.gz",
                      self.guest / "ctrs-guest-aarch64.tar.xz")
        self.assertEqual(made.returncode, 0, made.stderr)

    def test_publishes_tar_xz_beside_the_zips_and_sums_every_asset(self) -> None:
        done = script("package-release.py", self.dist)
        self.assertEqual(done.returncode, 0, done.stderr)
        out = self.dist / "release"
        binaries = [name for names in BINARIES.values() for name in names]
        guest = ["ctrs-guest-aarch64.tar.gz", "ctrs-guest-aarch64.tar.xz"]
        assets = sorted([*(f"{b}.zip" for b in binaries), *(f"{b}.tar.xz" for b in binaries), *guest])
        self.assertEqual(sorted(p.name for p in out.iterdir()), sorted([*assets, "SHA256SUMS"]))
        self.assertEqual((out / "SHA256SUMS").read_text(),
                         "".join(f"{hashlib.sha256((out / a).read_bytes()).hexdigest()}  {a}\n" for a in assets))
        for name in binaries:
            with tarfile.open(out / f"{name}.tar.xz", "r:xz") as archive:
                [entry] = archive.getmembers()
                self.assertEqual((entry.name, entry.isfile(), entry.mode, entry.uid, entry.gid, entry.mtime),
                                 (name, True, 0o755, 0, 0, 0))
                self.assertEqual(archive.extractfile(entry).read(), name.encode())
            with zipfile.ZipFile(out / f"{name}.zip") as archive:
                self.assertEqual(archive.read(name), name.encode())
        with tarfile.open(out / "ctrs-guest-aarch64.tar.xz", "r:xz") as archive:
            self.assertEqual({e.name: archive.extractfile(e).read() for e in archive.getmembers()}, GUEST)

    def test_refuses_guest_archives_that_hold_different_trees(self) -> None:
        with lzma.open(self.guest / "ctrs-guest-aarch64.tar.xz", "wb") as other:
            other.write(b"\0" * 1024)
        done = script("package-release.py", self.dist)
        self.assertEqual(done.returncode, 1)
        self.assertIn("hold different tar streams", done.stderr)
        self.assertFalse((self.dist / "release").exists())


if __name__ == "__main__":
    unittest.main()
