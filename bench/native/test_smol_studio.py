import json
import os
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import ownership
import smol_studio


def short_test_root() -> Path:
    return Path.home() / ".s" / f"smsh-test-{os.getpid()}"


class SmolStudioPinsTests(unittest.TestCase):
    def test_pins_record_exact_source_and_artifact_identity(self):
        pins = smol_studio.load_pins()
        ctrs = pins["ctrs"]
        self.assertEqual(len(ctrs["source_sha"]), 40)
        self.assertEqual(len(ctrs["binary"]["sha256"]), 64)
        self.assertEqual(len(ctrs["guest"]["files"]["Image"]), 64)
        studio = pins["studio"]
        self.assertEqual(studio["donor_commit"], "d800ec81505c1bc47dc66c414fbdb1fee0ec09bb")
        self.assertEqual(len(studio["package"]["sha256"]), 64)
        self.assertEqual(len(studio["binaries"]["Contents/Resources/engine/smolvm-bin"]), 64)
        self.assertEqual(pins["engine_image"]["layer_count"],
                         len(pins["engine_image"]["layer_diff_ids"]))
        self.assertEqual(len(pins["shared_client"]["docker"]["sha256"]), 64)

    def test_verify_pins_fails_closed_on_missing_artifacts(self):
        with tempfile.TemporaryDirectory() as tmp:
            receipt = smol_studio.verify_pins(Path(tmp))
        self.assertFalse(receipt["ok"])
        self.assertTrue(any("missing ctrs binary" in item for item in receipt["mismatches"]))
        self.assertTrue(any("missing Studio DMG" in item for item in receipt["mismatches"]))


class SmolStudioIsolationTests(unittest.TestCase):
    def test_short_vm_data_root_keeps_socket_path_under_macos_limit(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.object(smol_studio, "SHORT_ROOT_BASE", short_test_root()):
                adapter = smol_studio.StudioAdapter(Path(tmp) / "deep" / "workspace",
                                                    "run-1", Path(tmp) / "pins")
                socket = adapter.smolvm_data / "Library/Caches/smolvm/vms/97f8e982d1380e86/docker.sock"
                self.assertLess(len(str(socket).encode()), 104)

    def test_resolve_socket_requires_the_isolated_vm_data_root(self):
        short_root = short_test_root()
        try:
            with tempfile.TemporaryDirectory() as tmp, \
                    mock.patch.object(smol_studio, "SHORT_ROOT_BASE", short_root):
                adapter = smol_studio.StudioAdapter(Path(tmp) / "workspace", "run-1",
                                                    Path(tmp) / "pins")
                meta_root = adapter.docker_config / "contexts" / "meta" / "one"
                meta_root.mkdir(parents=True)
                outside = Path(tmp) / "outside.sock"
                outside.write_text("")
                (meta_root / "meta.json").write_text(json.dumps({
                    "Name": "smol",
                    "Endpoints": {"docker": {"Host": f"unix://{outside}"}}}))
                with self.assertRaises(ValueError):
                    adapter.resolve_socket()
                inside = adapter.smolvm_data / "Library/Caches/smolvm/vms/x/docker.sock"
                inside.parent.mkdir(parents=True)
                inside.write_text("")
                (meta_root / "meta.json").write_text(json.dumps({
                    "Name": "smol",
                    "Endpoints": {"docker": {"Host": f"unix://{inside}"}}}))
                self.assertEqual(adapter.resolve_socket(), f"unix://{inside}")
        finally:
            shutil.rmtree(short_root, ignore_errors=True)

    def test_reset_removes_only_marked_scratch_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "one"
            root.mkdir()
            self.assertFalse(smol_studio._remove_marked(root))
            self.assertTrue(root.exists())
            (root / smol_studio.MARKER_NAME).write_text("owned\n")
            self.assertTrue(smol_studio._remove_marked(root))
            self.assertFalse(root.exists())

    def test_verify_endpoint_identity_rejects_other_platforms(self):
        smol_studio.verify_endpoint_identity({
            "Os": "linux", "Arch": "arm64", "ServerVersion": "29.10.0"})
        with self.assertRaises(ValueError):
            smol_studio.verify_endpoint_identity({
                "Os": "darwin", "Arch": "arm64", "ServerVersion": "29.10.0"})
        with self.assertRaises(ValueError):
            smol_studio.verify_endpoint_identity({
                "Os": "linux", "Arch": "amd64", "ServerVersion": "29.10.0"})


class OwnershipExecutableTests(unittest.TestCase):
    def test_executable_match_resolves_noncanonical_comm_paths(self):
        with tempfile.TemporaryDirectory() as tmp:
            real_dir = Path(tmp) / "engine"
            real_dir.mkdir()
            binary = real_dir / "smolvm-bin"
            binary.write_text("")
            noncanonical = f"{Path(tmp)}/runtime/../engine/smolvm-bin"
            self.assertTrue(ownership.matches_executable(
                {"n": str(binary)}, noncanonical))
            self.assertFalse(ownership.matches_executable(
                {"n": str(binary)}, str(real_dir / "other")))


if __name__ == "__main__":
    unittest.main()
