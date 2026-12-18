import unittest
from pathlib import Path
from unittest import mock

import runner
import smol_shootout
import smol_studio

STUDIO_MEM_TOTAL = 4_129_034_240


class CeilingCalibrationTests(unittest.TestCase):
    def test_studio_target_is_not_mib_aligned(self):
        # 2026-12: the pinned Studio MemTotal floors to 3937 MiB, not the
        # 3938 a reader assumes; calibration must use exact bytes or the
        # reserve arithmetic silently starts 0.75 MiB short.
        self.assertNotEqual(STUDIO_MEM_TOTAL % (1 << 20), 0)
        self.assertEqual(STUDIO_MEM_TOTAL >> 20, 3937)
        res = runner.studio_resources()
        self.assertEqual(res[1], STUDIO_MEM_TOTAL)

    def test_ceiling_lands_post_boot_memtotal_within_pair_gate(self):
        # Probe-measured values from the pinned release guest at a ~4 GiB
        # ceiling: the kernel/initramfs reservation is ~96 MiB and stable
        # across balloon states.
        trial_mib = (STUDIO_MEM_TOTAL >> 20) + runner.CTRS_PROBE_HEADROOM_MIB
        reserve = 96 * (1 << 20) + 100_000
        measured = (trial_mib << 20) - reserve
        mib = runner.ceiling_mib_from_measured(STUDIO_MEM_TOTAL, trial_mib, measured)
        post_boot = (mib << 20) - reserve
        ratio = post_boot / STUDIO_MEM_TOTAL
        self.assertLessEqual(ratio, 1.01)
        self.assertGreaterEqual(ratio, 1 / 1.01)

    def test_ceiling_rounds_up_and_rejects_nonsense(self):
        aligned = 4096 << 20
        mib = runner.ceiling_mib_from_measured(aligned, 4192, (4192 - 96) << 20)
        self.assertEqual(mib, 4192)
        unaligned = aligned - 1
        mib = runner.ceiling_mib_from_measured(unaligned, 4192, (4192 - 96) << 20)
        self.assertEqual(mib, 4192)
        self.assertGreaterEqual((mib << 20) - (96 << 20), unaligned)
        with self.assertRaises(ValueError):
            runner.ceiling_mib_from_measured(aligned, 4192, 4192 << 20)
        with self.assertRaises(ValueError):
            runner.ceiling_mib_from_measured(aligned, 4192, (4192 + 5) << 20)

    def matched_engine(self, directory: str):
        engine = runner.Engine.__new__(runner.Engine)
        engine.name = "ctrs"
        engine.resource_lane = "matched"
        engine.config_overrides = {}
        engine.environment_extra = {}
        engine.binary = None
        engine.external = False
        engine.dir = Path(directory)
        engine.proc = None
        return engine

    def test_matched_lane_probes_memory_instead_of_using_a_fixed_reserve(self):
        class Sentinel(Exception):
            pass
        import tempfile
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(runner, "probe_ctrs_memory_ceiling",
                                  side_effect=Sentinel) as probe, \
                mock.patch.object(runner, "matched_resources", return_value=(4, STUDIO_MEM_TOTAL)), \
                mock.patch.object(runner.Engine, "sh", side_effect=RuntimeError("down")), \
                mock.patch.object(runner.sys, "platform", "darwin"), \
                mock.patch.dict(runner.os.environ, {}, clear=False):
            runner.os.environ.pop("CTRS_MEMORY_MIB", None)
            runner.os.environ.pop("CTRS_CPUS", None)
            engine = self.matched_engine(directory)
            with self.assertRaises(Sentinel):
                engine.ensure_up(timeout=1)
            args = probe.call_args[0]
            self.assertEqual(args[0], STUDIO_MEM_TOTAL)
            self.assertEqual(args[2], 4)

    def test_ambient_memory_override_skips_the_probe(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(runner, "probe_ctrs_memory_ceiling") as probe, \
                mock.patch.object(runner, "matched_resources", return_value=(4, STUDIO_MEM_TOTAL)), \
                mock.patch.object(runner.Engine, "sh", side_effect=RuntimeError("down")), \
                mock.patch.object(runner.sys, "platform", "darwin"), \
                mock.patch.object(runner.subprocess, "Popen", side_effect=RuntimeError("no spawn")), \
                mock.patch.dict(runner.os.environ, {"CTRS_MEMORY_MIB": "4096"}, clear=False):
            engine = self.matched_engine(directory)
            with self.assertRaises(RuntimeError):
                engine.ensure_up(timeout=1)
            probe.assert_not_called()


class AdmissionIdentityTests(unittest.TestCase):
    def test_ctrs_vm_wakes_before_the_identity_capture(self):
        calls = []
        engine = mock.Mock()
        engine.name = "ctrs"
        runner_mod = mock.Mock()
        runner_mod.wake_vm.side_effect = lambda e: calls.append("wake")
        with mock.patch.object(smol_shootout, "endpoint_identity",
                               side_effect=lambda e: calls.append("capture") or {"MemTotal": 1}):
            identity = smol_shootout.admission_identity(runner_mod, engine)
        self.assertEqual(calls, ["wake", "capture"])
        self.assertEqual(identity, {"MemTotal": 1})

    def test_studio_identity_does_not_wake(self):
        engine = mock.Mock()
        engine.name = "smol-studio"
        runner_mod = mock.Mock()
        with mock.patch.object(smol_shootout, "endpoint_identity", return_value={"MemTotal": 1}):
            smol_shootout.admission_identity(runner_mod, engine)
        runner_mod.wake_vm.assert_not_called()


class CoherenceMarkerTests(unittest.TestCase):
    def workspace(self, directory: str, cli_text: str) -> Path:
        ws = Path(directory) / f"ws-{len(list(Path(directory).iterdir()))}"
        src = ws / "src"
        src.mkdir(parents=True)
        (src / "cli.rs").write_text(cli_text)
        return ws

    def test_marks_exactly_one_about_literal(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            ws = self.workspace(directory, f"pre {smol_shootout.ABOUT_PLAIN} post")
            smol_shootout.apply_coherence_marker(ws)
            text = (ws / "src" / "cli.rs").read_text()
            self.assertIn(smol_shootout.COHERENCE_MARKER, text)
            self.assertNotIn(smol_shootout.ABOUT_PLAIN, text)
            self.assertTrue(text.startswith("pre "))
            self.assertTrue(text.endswith(" post"))

    def test_rejects_drifted_pin_and_reapplication(self):
        import tempfile
        with tempfile.TemporaryDirectory() as directory:
            ws = self.workspace(directory, "no about literal here")
            with self.assertRaises(ValueError):
                smol_shootout.apply_coherence_marker(ws)
            ws = self.workspace(directory, smol_shootout.ABOUT_PLAIN * 2)
            with self.assertRaises(ValueError):
                smol_shootout.apply_coherence_marker(ws)
            ws = self.workspace(directory, smol_shootout.ABOUT_MARKED)
            with self.assertRaises(ValueError):
                smol_shootout.apply_coherence_marker(ws)

    def test_pinned_hyperfine_source_holds_the_literal(self):
        import tarfile
        archive_path = runner.W6_DIR / runner.W6_RUST_SOURCE["file"]
        if not archive_path.is_file():
            self.skipTest("pinned hyperfine source archive not fetched")
        with tarfile.open(archive_path, "r:gz") as archive:
            member = next(m for m in archive.getmembers()
                          if m.name.endswith("/src/cli.rs"))
            text = archive.extractfile(member).read().decode()
        self.assertEqual(text.count(smol_shootout.ABOUT_PLAIN), 1)
        self.assertNotIn(smol_shootout.COHERENCE_MARKER, text)


if __name__ == "__main__":
    unittest.main()
