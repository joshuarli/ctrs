import tempfile
import unittest
from pathlib import Path
from unittest import mock

import runner

TARGET_BYTES = 4_129_034_240


class CeilingCalibrationTests(unittest.TestCase):
    def test_ceiling_lands_post_boot_memtotal_within_pair_gate(self) -> None:
        # Probe-measured values from the pinned release guest at a ~4 GiB
        # ceiling: the kernel/initramfs reservation is ~96 MiB and stable
        # across balloon states.
        trial_mib = (TARGET_BYTES >> 20) + runner.CTRS_PROBE_HEADROOM_MIB
        reserve = 96 * (1 << 20) + 100_000
        measured = (trial_mib << 20) - reserve
        mib = runner.ceiling_mib_from_measured(TARGET_BYTES, trial_mib, measured)
        post_boot = (mib << 20) - reserve
        ratio = post_boot / TARGET_BYTES
        self.assertLessEqual(ratio, 1.01)
        self.assertGreaterEqual(ratio, 1 / 1.01)

    def test_ceiling_rounds_up_and_rejects_nonsense(self) -> None:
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

    def test_matched_lane_probes_memory_instead_of_using_a_fixed_reserve(self) -> None:
        class Sentinel(Exception):
            pass
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(runner, "probe_ctrs_memory_ceiling",
                                  side_effect=Sentinel) as probe, \
                mock.patch.object(runner, "orbstack_resources", return_value=(4, TARGET_BYTES)), \
                mock.patch.object(runner.Engine, "sh", side_effect=RuntimeError("down")), \
                mock.patch.object(runner.sys, "platform", "darwin"), \
                mock.patch.dict(runner.os.environ, {}, clear=False):
            runner.os.environ.pop("CTRS_MEMORY_MIB", None)
            runner.os.environ.pop("CTRS_CPUS", None)
            engine = runner.Engine("ctrs", "test", fresh_dir=Path(directory))
            with self.assertRaises(Sentinel):
                engine.ensure_up(timeout=1)
            args = probe.call_args[0]
            self.assertEqual(args[0], TARGET_BYTES)
            self.assertEqual(args[2], 4)

    def test_ambient_memory_override_skips_the_probe(self) -> None:
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(runner, "probe_ctrs_memory_ceiling") as probe, \
                mock.patch.object(runner, "orbstack_resources", return_value=(4, TARGET_BYTES)), \
                mock.patch.object(runner.Engine, "sh", side_effect=RuntimeError("down")), \
                mock.patch.object(runner.sys, "platform", "darwin"), \
                mock.patch.object(runner.subprocess, "Popen", side_effect=RuntimeError("no spawn")), \
                mock.patch.dict(runner.os.environ, {"CTRS_MEMORY_MIB": "4096"}, clear=False):
            engine = runner.Engine("ctrs", "test", fresh_dir=Path(directory))
            with self.assertRaises(RuntimeError):
                engine.ensure_up(timeout=1)
            probe.assert_not_called()
