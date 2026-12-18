"""Offline regression tests for benchmark isolation and honest outcomes.

No engine, VM, Docker installation, network service, or user data is used.
"""

import argparse
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
from unittest.mock import Mock, patch

import runner


def completed(stdout="", code=0):
    return subprocess.CompletedProcess([], code, stdout, "")


class FixtureContext:
    def __init__(self, root):
        self.root = Path(root)
        self.run_id = "test-run-000001"
        self.workload_id = "test-run-000001:W6:pair-1"

    def trial_dir(self, engine, case, state):
        path = self.root / engine / case
        path.mkdir(parents=True, exist_ok=True)
        return path

    def new_record(self, *_):
        return {"trial_id": self.run_id, "metrics": {}, "correctness": {"ok": True, "checks": {}},
                "resources": {}, "workload_params": {}, "validation_errors": [], "notes": []}


def fake_engine(name="orbstack"):
    engine = Mock()
    engine.name = name
    engine.socket = f"unix:///bench/{name}.sock"
    engine.builder_name = f"np-dc-{name}-verified"
    engine.config_overrides = {}
    engine.sh.return_value = completed()
    engine.compose.return_value = completed()
    return engine


class CleanupOwnershipTests(unittest.TestCase):
    def test_project_orphans_require_matching_label_and_identity(self):
        for label, identity, allowed in (("owned", "abc", True), ("other", "abc", False), ("owned", "other", False)):
            with self.subTest(label=label, identity=identity):
                engine = fake_engine()
                engine.sh.side_effect = [completed(), completed("abc\n"), completed(json.dumps([
                    {"Id": identity, "Config": {"Labels": {"com.docker.compose.project": label}}}]))] + ([completed()] if allowed else [])
                if allowed:
                    runner.compose_down(engine, "owned")
                else:
                    with self.assertRaisesRegex(RuntimeError, "exact project ownership"):
                        runner.compose_down(engine, "owned")
                commands = [call.args[0] for call in engine.sh.call_args_list]
                self.assertIn("label=com.docker.compose.project=owned", commands[1])
                self.assertFalse(any(arg.startswith("name=") for cmd in commands for arg in cmd))
                self.assertEqual([cmd for cmd in commands if cmd[0] == "rm"], [["rm", "-f", "--", "abc"]] if allowed else [])


class ManifestTests(unittest.TestCase):
    def test_validation_needs_no_docker_or_path(self):
        env = {**os.environ, "PATH": ""}
        result = subprocess.run(
            [sys.executable, str(Path(runner.__file__)), "validate-manifest"],
            capture_output=True, text=True, env=env, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = json.loads(result.stdout)
        self.assertIn("W6", manifest["cases"])
        self.assertEqual(len(manifest["cases_sha256"]), 64)

    def test_bad_contract_stops_before_engine_lookup(self):
        with tempfile.TemporaryDirectory() as tmp:
            manifest = Path(tmp) / "cases.toml"
            manifest.write_text("schema_version=1\nschema_version=2\n")
            with patch.object(runner, "CASES_FILE", manifest), \
                    patch.object(runner, "find_docker") as lookup, \
                    patch.object(sys, "argv", ["runner.py", "prepare"]), \
                    contextlib.redirect_stderr(io.StringIO()):
                with self.assertRaises(SystemExit) as err:
                    runner.main()
                self.assertEqual(err.exception.code, 2)
                lookup.assert_not_called()

    def test_shared_orbstack_cold_comparison_rejected_offline(self):
        argv = ["runner.py", "baseline", "--case", "W7", "--a", "ctrs",
                "--b", "orbstack", "--cold"]
        with patch.object(sys, "argv", argv), \
                patch.object(runner, "find_docker") as lookup, \
                contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as err:
                runner.main()
            self.assertEqual(err.exception.code, 2)
            lookup.assert_not_called()


class BuilderIsolationTests(unittest.TestCase):
    def test_engine_specific_builder_config_ignores_ambient_selection(self):
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(runner, "WORK", Path(tmp)), \
                patch.object(runner, "DOCKER", "/usr/bin/docker"), \
                patch.dict(os.environ, {"BUILDX_BUILDER": "user-production"}):
            ctrs = runner.Engine("ctrs", "test")
            orb = runner.Engine("orbstack", "test")
            self.assertNotEqual(ctrs.builder_name, orb.builder_name)
            self.assertNotEqual(ctrs.buildx_config, orb.buildx_config)
            self.assertNotIn("BUILDX_BUILDER", ctrs.env())
            self.assertEqual(ctrs.env()["BUILDX_CONFIG"], str(ctrs.buildx_config))

    def test_existing_builder_with_wrong_endpoint_is_refused(self):
        engine = fake_engine()
        engine.sh.return_value = completed(
            "Name: np-test\nDriver: docker-container\nNodes:\nEndpoint: unix:///wrong\n")
        with self.assertRaisesRegex(RuntimeError, "different endpoint"):
            runner.ensure_dc_builder(engine)
        self.assertEqual(engine.sh.call_count, 1)

    def test_new_builder_gets_explicit_endpoint_and_is_verified(self):
        engine = fake_engine()
        engine.sh.side_effect = [completed(code=1), completed(), completed(
            "Name: np-test\nDriver: docker-container\nNodes:\n"
            f"Endpoint: {engine.socket}\n"
            f'Driver Options: image="{runner.DC_BUILDER_IMAGE}"\n')]
        runner.ensure_dc_builder(engine)
        create = engine.sh.call_args_list[1].args[0]
        self.assertEqual(create[-1], engine.socket)
        self.assertIn(engine.builder_name, create)
        self.assertNotIn("--use", create)

    def test_matching_endpoint_with_wrong_image_is_refused(self):
        engine = fake_engine()
        engine.sh.return_value = completed(
            "Name: np-test\nDriver: docker-container\nNodes:\n"
            f"Endpoint: {engine.socket}\nDriver Options: image=mutable:latest\n")
        with self.assertRaisesRegex(RuntimeError, "pinned BuildKit"):
            runner.ensure_dc_builder(engine)


class WorkloadSafetyTests(unittest.TestCase):
    def test_w3_linux_uses_the_frozen_native_database_pin(self):
        pin = json.loads((runner.FIXTURES / "w8-v6/portfolio.json").read_text())["images"]["np-v6/postgres"]
        with patch.object(runner.linux_lane, "enabled", return_value=True), \
                patch.object(runner.linux_lane, "image", return_value=(pin["manifest"], {"image_diff_ids": pin["diff_ids"]})) as image:
            self.test_w3_reports_complete_commits_and_rejects_corrupt_persisted_payload()
        self.assertEqual(image.call_count, 4)
        self.assertTrue(all(call.args[1] == "db" for call in image.call_args_list))

    def test_w3_reports_complete_commits_and_rejects_corrupt_persisted_payload(self):
        timings = "SET\nTiming is on.\n" + "".join(
            f"BEGIN\nINSERT 0 1\nUPDATE 1\nCOMMIT\nTime: {i}.125 ms\n"
            for i in range(1, runner.W3_TXS + 1))
        rows = {"rows": [[i, f"v{i}"] for i in range(runner.W3_TXS)],
                "meta": [["txs", runner.W3_TXS]], "fsync": "on"}
        with tempfile.TemporaryDirectory() as tmp:
            engine = fake_engine()
            pin = json.loads((runner.FIXTURES / "w8-v6/portfolio.json").read_text())["images"]["np-v6/postgres"]
            volume_owner = "test-run-000001"

            def execute(args, **kwargs):
                if args[:2] == ["image", "inspect"]:
                    self.assertEqual(args[-1], pin["manifest"])
                    return completed(json.dumps([{"Id": pin["manifest"], "Architecture": "arm64",
                                                  "RootFS": {"Layers": pin["diff_ids"]}}]))
                if args[:2] == ["volume", "inspect"]:
                    return completed(json.dumps([{"Name": args[-1], "Labels": {"dev.ctrs.campaign.run": volume_owner}}]))
                if args[0] == "inspect":
                    return completed(json.dumps([{"Config": {"Labels": {"dev.ctrs.campaign.run": "test-run-000001"}}}]))
                if args[0] == "run":
                    self.assertIn("--pull=never", args)
                    self.assertEqual(args[-1], pin["manifest"])
                if "-tAc" in args:
                    return completed("1\n")
                if "-tA" in args:
                    return completed(json.dumps(rows))
                if args[-1] == "/tmp/txmix.sql":
                    self.assertIn("ON_ERROR_STOP=1", args)
                    self.assertIn("LC_ALL=C", args)
                    return completed(timings)
                if "du" in args:
                    return completed("12 /var/lib/postgresql/data\n")
                return completed()

            engine.sh.side_effect = execute

            @contextlib.contextmanager
            def resource_phase(engine, record, name):
                yield
                record["resources"].setdefault("phases", {})[name] = {"operation_wall_seconds": 2}

            with patch.object(runner, "start_sampler", return_value=(None, None)), \
                    patch.object(runner, "resource_phase", resource_phase), \
                    patch.object(runner.time, "monotonic", side_effect=iter(range(1000))), \
                    patch.object(runner.time, "sleep"):
                rec = runner.trial_w3(FixtureContext(tmp), engine, "warm")
                rows["rows"][25][1] = "wrong payload"
                bad_rows = runner.trial_w3(FixtureContext(tmp), engine, "warm")
                timings = timings.replace("COMMIT", "ROLLBACK", 1)
                bad_tx = runner.trial_w3(FixtureContext(tmp), engine, "warm")
                volume_owner = "another-run"
                engine.sh.reset_mock()
                unowned = runner.trial_w3(FixtureContext(tmp), engine, "warm")
                self.assertFalse(unowned["correctness"]["ok"])
                self.assertIn("W3 database volume ownership mismatch", unowned["validation_errors"][0])
                self.assertFalse(any(call.args[0][0] in ("run", "rm") or call.args[0][:2] == ["volume", "rm"]
                                     for call in engine.sh.call_args_list))

            self.assertTrue(rec["correctness"]["ok"], rec)
            self.assertEqual(rec["metrics"]["transaction_p95_ms"], 285.125)
            self.assertEqual(rec["metrics"]["tx_tps"], 150)
            self.assertEqual(rec["metrics"]["verified_transactions"], runner.W3_TXS)
            self.assertIn("transactions_sha256", rec["paired_inputs"])
            self.assertFalse(bad_rows["correctness"]["checks"]["verify_rows"])
            self.assertNotIn("verified_transactions", bad_rows["metrics"])
            self.assertFalse(bad_tx["correctness"]["checks"]["txmix"])
            self.assertNotIn("transaction_p95_ms", bad_tx["metrics"])
            statements = (Path(tmp) / "orbstack/W3/txmix.sql").read_text().splitlines()
            self.assertEqual(statements[:2], ["SET synchronous_commit = on;", r"\timing on"])
            self.assertEqual(len(statements[2:]), runner.W3_TXS)
            self.assertTrue(all(line.count(r"\;") == 3 and line.endswith("COMMIT;") for line in statements[2:]))

    def test_w6_compiles_both_apps_and_records_paired_stamp(self):
        with tempfile.TemporaryDirectory() as tmp:
            ctx = FixtureContext(tmp)
            engine = fake_engine()
            probe_hashes = {
                "/src/target/release/hyperfine": "fcfbf31a7d309a79dba362d75310ead3eafc35d984248a197f5cfbd2dce09c3f",
                "/src/libz.a": "6b6ba12f2f7ed1e8c7ebe08480e408394c8e66aebec862a10494fb2dc415914b",
            }
            solves = []
            emit_reuse = True

            def run_command(args, **kw):
                if args[:2] == ["buildx", "build"]:
                    context = Path(args[args.index("-f") + 1]).parent
                    instruction = (context / "Dockerfile").read_text().strip().splitlines()[-1]
                    cached = emit_reuse and "--no-cache" not in args
                    vertex = {"name": "[stage-0 5/5] " + instruction,
                              "digest": "sha256:" + "f" * 64,
                              "started": "2026-11-17T12:00:00Z", "completed": "2026-11-17T12:00:02Z"}
                    if cached:
                        vertex["cached"] = True
                    solves.append((context.name, args, (context / "stamp.txt").read_bytes()))
                    return subprocess.CompletedProcess(args, 0, "", json.dumps({"vertexes": [vertex]}))
                return completed(f"{probe_hashes[args[-1]]}  {args[-1]}\n" if args[0] == "run" else "")

            engine.sh.side_effect = run_command
            fixture = Path(tmp) / "source"
            (fixture / "rust").mkdir(parents=True)
            shutil.copy(runner.W6_DIR / "Dockerfile", fixture / "Dockerfile")
            shutil.copy(runner.W6_DIR / "rust" / "Dockerfile",
                        fixture / "rust" / "Dockerfile")
            # Fake source archives are sufficient for this mocked build:
            # the test checks orchestration, never executes compilation.
            zlib_pin = dict(runner.W6_ZLIB_SOURCE)
            rust_pin = dict(runner.W6_RUST_SOURCE)
            zlib_pin["sha256"] = hashlib.sha256(b"zlib asset").hexdigest()
            rust_pin["sha256"] = hashlib.sha256(b"rust asset").hexdigest()
            zlib_pin["size"] = len(b"zlib asset")
            rust_pin["size"] = len(b"rust asset")
            (fixture / "zlib-1.3.1.tar.gz").write_bytes(b"zlib asset")
            (fixture / "hyperfine-2.0.0.tar.gz").write_bytes(b"rust asset")
            @contextlib.contextmanager
            def resource_phase(engine, record, name):
                yield
                record["resources"].setdefault("phases", {})[name] = {"operation_wall_seconds": 3.5}

            def start_sampler(*args):
                solves.append(("sampling", None, None))
                return None, None

            with patch.object(runner, "W6_DIR", fixture), \
                    patch.object(runner, "W6_ZLIB_SOURCE", zlib_pin), \
                    patch.object(runner, "W6_RUST_SOURCE", rust_pin), \
                    patch.object(runner, "resource_phase", resource_phase), \
                    patch.object(runner, "start_sampler", return_value=(None, None)) as sampler:
                rec = runner.trial_w6(ctx, engine, "warm")
                good_hash = probe_hashes["/src/target/release/hyperfine"]
                probe_hashes["/src/target/release/hyperfine"] = "a" * 64
                bad_artifact = runner.trial_w6(ctx, engine, "warm")
                probe_hashes["/src/target/release/hyperfine"] = good_hash
                sampler.side_effect = start_sampler
                warm_build = runner.trial_w6(ctx, engine, "warm", build_cache="warm")
                emit_reuse = False
                missed_cache = runner.trial_w6(ctx, engine, "warm", build_cache="warm")
            self.assertTrue(rec["correctness"]["ok"], rec)
            self.assertFalse(bad_artifact["correctness"]["ok"], bad_artifact)
            self.assertFalse(bad_artifact["correctness"]["checks"]["artifact_rust"])
            self.assertTrue(bad_artifact["correctness"]["checks"]["artifact_zlib"])
            builds = [call.args[0] for call in engine.sh.call_args_list
                      if call.args[0][:2] == ["buildx", "build"]]
            self.assertEqual(len(builds), 12)
            self.assertTrue(all("--progress=rawjson" in b for b in builds))
            self.assertTrue(all(b[b.index("--platform") + 1] == "linux/arm64" for b in builds))
            self.assertTrue(all("--no-cache" in b for b in builds[:4]))
            self.assertEqual([step[0] for step in solves[4:9]],
                             ["ctx-rust", "ctx-zlib", "sampling", "ctx-rust", "ctx-zlib"])
            for prime, timed in zip(solves[4:6], solves[7:9], strict=True):
                self.assertEqual([arg for arg in prime[1] if arg != "--no-cache"], timed[1])
                self.assertEqual(prime[2], timed[2])
            self.assertTrue(warm_build["correctness"]["ok"], warm_build)
            self.assertEqual(warm_build["metrics"]["cache_mode"], "primed-build-cache")
            self.assertEqual(warm_build["metrics"]["build_rust_s"], 3.5)
            self.assertNotIn("prime_rust", warm_build["resources"]["phases"])
            self.assertFalse(missed_cache["correctness"]["ok"], missed_cache)
            self.assertIn("did not prove cached=True", missed_cache["validation_errors"][0])
            base = Path(tmp) / "orbstack/W6"
            for name in ("ctx-rust", "ctx-zlib"):
                self.assertEqual((base / name / "stamp.txt").read_text(),
                                 ctx.workload_id + "\n")
            first = runner.workload_id("run", "W6", 1, 1)
            self.assertEqual(first, runner.workload_id("run", "W6", 1, 2))
            self.assertNotEqual(first, runner.workload_id("run", "W6", 2, 3))

    def test_w6_compile_receipt_rejects_ambiguous_missing_and_failed_steps(self):
        instruction = "RUN compile"
        vertex = {"name": "[stage-0 5/5] " + instruction, "digest": "sha256:" + "a" * 64,
                  "started": "2026-11-17T12:00:00Z", "completed": "2026-11-17T12:00:02Z"}
        for vertices in ([], [dict(vertex, error="test failed")], [dict(vertex, completed=None)],
                         [dict(vertex, cached=True)], [vertex, dict(vertex, digest="sha256:" + "b" * 64)]):
            with self.subTest(vertices=vertices), self.assertRaises(ValueError):
                runner._buildkit_vertex(json.dumps({"vertexes": vertices}), instruction, cached=False)

    def test_missing_w6_asset_fails_before_starting_engine(self):
        with tempfile.TemporaryDirectory() as tmp:
            engine = fake_engine()
            with patch.object(runner, "ensure_pinned_source",
                              side_effect=RuntimeError("checksum-pinned fetch failed")):
                rec = runner.trial_w6(FixtureContext(tmp), engine, "warm")
            self.assertFalse(rec["correctness"]["ok"])
            self.assertIn("checksum-pinned", rec["validation_errors"][0])
            engine.ensure_up.assert_not_called()

    def test_w9_completion_metrics_require_all_exact_jobs(self):
        image = "example/marked@" + runner.ci_jobs.IMAGE_DIGEST
        with tempfile.TemporaryDirectory() as tmp:
            class Context(FixtureContext):
                def new_record(self, *args):
                    return super().new_record(*args) | {"trial_id": "w9-trial"}

            engine = fake_engine()
            engine.sh.side_effect = lambda args, **kwargs: completed(
                json.dumps([{"Architecture": "arm64", "RepoDigests": [image]}])
                if args[:2] == ["image", "inspect"] else "")
            jobs = [{"name": f"owned-{n}", "completion_seconds": n / 10} for n in range(1, 17)]

            @contextlib.contextmanager
            def resource_phase(engine, record, name):
                try:
                    yield
                finally:
                    record["resources"].setdefault("phases", {})[name] = {"operation_wall_seconds": 2}

            with patch.object(runner, "resource_phase", resource_phase), \
                    patch.object(runner, "start_sampler", return_value=(None, None)), \
                    patch.object(runner.ci_jobs, "run_condition", return_value=jobs) as condition:
                successful = runner.trial_w9(Context(tmp), engine, "warm", image)
                condition.side_effect = runner.ci_jobs.ConditionFailed([
                    jobs[0] | {"job": 0, "error": "bad output"}])
                failed = runner.trial_w9(Context(tmp), engine, "warm", image)
            self.assertTrue(successful["correctness"]["ok"], successful)
            self.assertEqual(successful["metrics"]["successful_jobs_per_minute_at_4"], 480)
            self.assertEqual(successful["metrics"]["job_completion_p95_ms_at_4"], 1600)
            self.assertEqual(successful["metrics"]["jobs_at_4"], 16)
            self.assertFalse(failed["correctness"]["ok"])
            self.assertNotIn("job_completion_p95_ms_at_1", failed["metrics"])
            self.assertNotIn("jobs_at_1", failed["metrics"])
            raw = Path(tmp) / "orbstack/W9/jobs-at-1.json"
            self.assertEqual(json.loads(raw.read_text())[0]["completion_seconds"], .1)

    def test_w7_builds_two_real_apps_without_pruning(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp) / "w7"
            for app in ("hyperfine", "httpie"):
                (fixture / app).mkdir(parents=True)
                shutil.copy(runner.W7_DIR / app / "Dockerfile",
                            fixture / app / "Dockerfile")
                shutil.copy(runner.W7_DIR / app / 'Dockerfile.offline', fixture / app)
            wheelhouse = Path(tmp) / 'wheels'
            wheelhouse.mkdir()
            wheel = wheelhouse / 'pip-26.3-py3-none-any.whl'
            wheel.write_bytes(b'pinned wheel')
            vendor = Path(tmp) / runner.prepare_vendor.VENDOR_ARCHIVE
            vendor.parent.mkdir(parents=True)
            vendor.write_bytes(b'pinned vendor archive')
            vendor_sha = runner.sha256_file(vendor)
            rust = b"rust asset"
            httpie = b"httpie asset"
            rust_pin = dict(runner.W6_RUST_SOURCE)
            httpie_pin = dict(runner.W7_HTTPIE_SOURCE)
            rust_pin["sha256"] = hashlib.sha256(rust).hexdigest()
            httpie_pin["sha256"] = hashlib.sha256(httpie).hexdigest()
            rust_pin["size"] = len(rust)
            httpie_pin["size"] = len(httpie)
            (fixture / "hyperfine-2.0.0.tar.gz").write_bytes(rust)
            (fixture / "httpie-3.2.4.tar.gz").write_bytes(httpie)
            engine = fake_engine()
            loaded = {}
            notes = []
            corrupt_warm = False
            miscached = False
            lost_ownership = False
            runtime_changed = False
            offline = False
            offline_hyperfine = False
            lock_version = '26.3'

            def respond(args, **kw):
                if args[:2] == ["buildx", "build"]:
                    tag = args[args.index("-t") + 1]
                    owner = args[args.index("--label") + 1].split("=", 1)[1]
                    context = Path(args[args.index("-f") + 1]).parent
                    loaded[tag] = owner, (context / "stamp/note.txt").read_text()
                    notes.append(loaded[tag][1])
                    app = "hyperfine" if "hyperfine" in tag else "httpie"
                    offline_build = offline and app == 'httpie'
                    frozen_hyperfine = offline_hyperfine and app == 'hyperfine'
                    self.assertEqual('--network=none' in args, offline_build or frozen_hyperfine)
                    compile_step = apps[app]['compile_step']
                    if offline_build:
                        self.assertEqual((context / 'wheelhouse' / wheel.name).read_bytes(), b'pinned wheel')
                        compile_step = runner.W7_OFFLINE_HTTPIE_COMPILE
                        self.assertIn(compile_step, (context / 'Dockerfile').read_text())
                    if frozen_hyperfine:
                        self.assertEqual((context / vendor.name).read_bytes(), b'pinned vendor archive')
                        compile_step = runner.W7_OFFLINE_HYPERFINE_COMPILE
                        self.assertIn(compile_step, (context / 'Dockerfile').read_text())
                    compile_cached = not tag.endswith("-uncached")
                    if miscached and app == "hyperfine" and tag.endswith("-incr"):
                        compile_cached = False
                    progress = {"vertexes": [
                        {"name": instruction, "digest": "sha256:" + digit * 64, "cached": cached,
                         "started": "2026-11-17T12:00:00Z", "completed": "2026-11-17T12:00:02Z"}
                        for instruction, digit, cached in (
                            (compile_step, "a", compile_cached),
                            (runner.W7_NOTE_STEP, "b", tag.endswith("-warm")))]}
                    result = completed()
                    result.stderr = json.dumps(progress)
                    return result
                if args[0] == "run":
                    tag = args[3]
                    self.assertIn("--pull=never", args)
                    _, note = loaded[tag]
                    if "--version" in args:
                        return completed("hyperfine 2.0.0\n" if "hyperfine" in tag else "3.2.4\n")
                    if args[4] == 'sha256sum':
                        return completed('a' * 64 + '  /usr/local/bin/hyperfine\n')
                    if args[4:6] == ['python', '-c']:
                        digest = 'b' if runtime_changed and tag.endswith('-incr') else 'c'
                        packages = {'httpie': {'version': '3.2.4', 'runtime_sha256': digest * 64}}
                        if offline:
                            packages['pip'] = {'version': lock_version, 'runtime_sha256': 'd' * 64}
                        return completed(json.dumps(packages))
                    if corrupt_warm and "hyperfine" in tag and tag.endswith("-warm"):
                        note = "wrong incremental-0\n"
                    return completed(note)
                if args[:3] == ["image", "inspect", "--format"]:
                    if lost_ownership and "httpie" in args[-1] and args[-1].endswith("-incr"):
                        return completed("different-owner\n")
                    return completed(loaded[args[-1]][0] + "\n")
                if args[:2] == ["image", "rm"]:
                    del loaded[args[-1]]
                return completed()
            engine.sh.side_effect = respond
            apps = {"hyperfine": dict(runner.W7_APPS["hyperfine"],
                                      source=rust_pin),
                    "httpie": dict(runner.W7_APPS["httpie"],
                                   source=httpie_pin)}
            @contextlib.contextmanager
            def resource_phase(engine, record, name):
                yield
                record["resources"].setdefault("phases", {})[name] = {"operation_wall_seconds": .5}

            with patch.object(runner, "W7_DIR", fixture), \
                    patch.object(runner, "W7_APPS", apps), \
                    patch.object(runner, "resource_phase", resource_phase), \
                    patch.object(runner, "start_sampler",
                                 return_value=(None, None)):
                rec = runner.trial_w7(FixtureContext(tmp), engine, "warm")
                stamp = hashlib.sha256(FixtureContext(tmp).workload_id.encode()).hexdigest()
                self.assertEqual(notes, [f"incremental-{i}:{stamp}\n" for i in (0, 0, 1)] * 2)
                commands = [call.args[0] for call in engine.sh.call_args_list]
                self.assertEqual(loaded, {})
                self.assertTrue(rec['correctness']['checks']['runtime_same_across_cache_states'])
                self.assertEqual(rec['paired_inputs']['hyperfine']['executable_sha256'], 'a' * 64)
                runtime_changed = True
                changed = runner.trial_w7(FixtureContext(tmp), engine, "warm")
                self.assertFalse(changed['correctness']['ok'])
                self.assertIn('httpie runtime differs', changed['validation_errors'][0])
                self.assertEqual(loaded, {})
                runtime_changed = False
                miscached = True
                bad_cache = runner.trial_w7(FixtureContext(tmp), engine, "warm")
                self.assertFalse(bad_cache["correctness"]["ok"])
                self.assertIn("did not prove cached=True", bad_cache["validation_errors"][0])
                self.assertNotIn("hyperfine_incr_first_use_s", bad_cache["metrics"])
                miscached = False
                offline = True
                with patch.object(runner.prepare_wheels, 'prepare', return_value={
                    'path': str(wheelhouse), 'lock_sha256': 'e' * 64,
                    'files': [wheel.name], 'versions': {'pip': '26.3'},
                }):
                    offline_rec = runner.trial_w7(FixtureContext(Path(tmp) / 'offline'), engine, 'warm',
                                                  fixture_version=runner.W7_OFFLINE_HTTPIE_VERSION)
                    self.assertTrue(offline_rec['correctness']['ok'], offline_rec['validation_errors'])
                    self.assertEqual(offline_rec['workload_params']['httpie_wheel_lock_sha256'], 'e' * 64)
                    offline_hyperfine = True
                    with patch.object(runner, 'REPO', Path(tmp)), \
                            patch.object(runner.prepare_vendor, 'VENDOR_SHA256', vendor_sha):
                        both = runner.trial_w7(FixtureContext(Path(tmp) / 'both-offline'), engine, 'warm',
                                               fixture_version=runner.W7_OFFLINE_VERSION)
                    self.assertTrue(both['correctness']['ok'], both['validation_errors'])
                    self.assertEqual(both['workload_params']['hyperfine_vendor_sha256'], vendor_sha)
                    offline_hyperfine = False
                    lock_version = '26.2'
                    wrong_lock = runner.trial_w7(FixtureContext(Path(tmp) / 'wrong-lock'), engine, 'warm',
                                                fixture_version=runner.W7_OFFLINE_HTTPIE_VERSION)
                    self.assertFalse(wrong_lock['correctness']['ok'])
                    self.assertIn('runtime differs from the wheel lock', wrong_lock['validation_errors'][0])
                offline = False
                corrupt_warm = lost_ownership = True
                bad = runner.trial_w7(FixtureContext(tmp), engine, "warm")
            self.assertTrue(rec["correctness"]["ok"], rec)
            self.assertFalse(bad["correctness"]["ok"], bad)
            self.assertNotIn("hyperfine_warm_first_use_s", bad["metrics"])
            self.assertNotIn("hyperfine_incr_s", bad["metrics"])
            self.assertTrue(any("ownership" in error for error in bad["validation_errors"]))
            self.assertEqual(len(loaded), 1)
            self.assertIn("httpie", next(iter(loaded)))
            self.assertFalse(any("prune" in command for command in commands))
            builds = [cmd for cmd in commands if cmd[:2] == ["buildx", "build"]]
            # 3 builds per app: uncached + warm + incremental.
            self.assertEqual(len(builds), 6)
            self.assertEqual(sum("--no-cache" in b for b in builds), 2)
            for app in ("hyperfine", "httpie"):
                for state in ("uncached", "warm", "incr"):
                    self.assertIn(f"{app}_{state}_s", rec["metrics"])
                    self.assertEqual(rec["metrics"][f"{app}_{state}_first_use_s"], .5)
            builds_and_runs = [command for command in commands
                               if command[:2] == ["buildx", "build"] or command[0] == "run"]
            self.assertEqual(len(builds_and_runs), 24)
            for index in range(0, 18, 3):
                build, version, note = builds_and_runs[index:index + 3]
                tag = build[build.index("-t") + 1]
                self.assertEqual((version[3], note[3]), (tag, tag))
            receipts = builds_and_runs[18:]
            self.assertEqual([command[4] for command in receipts], ['sha256sum'] * 3 + ['python'] * 3)
            self.assertEqual([command[3] for command in receipts], [build[build.index('-t') + 1] for build in builds])

    def test_w8_keeps_shared_content_and_labels_it_warm(self):
        with tempfile.TemporaryDirectory() as tmp:
            portfolio = Path(tmp) / "portfolio.json"
            portfolio.write_text(json.dumps({"orbstack": {"busybox": {
                "pull_ref": "127.0.0.1:5000/npw8/busybox@sha256:abc",
                "tag_ref": "127.0.0.1:5000/npw8/busybox:v1", "digest": "sha256:abc"}}}))
            engine = fake_engine()
            engine.sh.side_effect = lambda args, **kw: completed("sha256:abc npw8-ok")
            with patch.object(runner, "PORTFOLIO_FILE", portfolio), \
                    patch.object(runner, "ensure_registry", return_value=5000), \
                    patch.object(runner, "start_sampler", return_value=(None, None)), \
                    patch.object(runner, "compose_down"):
                rec = runner.trial_w8(FixtureContext(tmp), engine, "warm")
            self.assertTrue(rec["correctness"]["ok"], rec)
            commands = [call.args[0] for call in engine.sh.call_args_list]
            self.assertFalse(any("prune" in command for command in commands))
            engine.stop.assert_not_called()
            self.assertEqual(rec["metrics"]["cache_mode"],
                             "fixture-refs-removed-content-retained")

    def soak_result(self, summary, code=0):
        with tempfile.TemporaryDirectory() as tmp:
            clock = [0.0]
            engine = fake_engine()

            def load(args, **kwargs):
                if summary is not None:
                    Path(args[args.index("--out") + 1]).write_text(json.dumps(summary))
                clock[0] = 2.0
                return completed(code=code)

            with patch.object(runner.time, "monotonic", side_effect=lambda: clock[0]), \
                    patch.object(runner, "start_sampler", return_value=(None, None)), \
                    patch.object(runner, "wait_health", return_value=(0.0, {})), \
                    patch.object(runner, "compose_down"), \
                    patch.object(runner, "http_json", return_value=(200, {"items": 500})), \
                    patch.object(runner.subprocess, "run", side_effect=load):
                return runner.trial_w11(FixtureContext(tmp), engine, "warm", duration=1.0)

    def test_soak_rejects_even_one_percent_errors(self):
        rec = self.soak_result({"requests": 100, "errors": 1,
                                "reads_ok": 99, "writes_ok": 0})
        self.assertFalse(rec["correctness"]["ok"])
        self.assertFalse(rec["correctness"]["checks"]["errors_zero"])

    def test_soak_rejects_missing_summary_and_failed_driver(self):
        for summary, code in [(None, 0), ({"requests": 1, "errors": 0,
                                          "reads_ok": 1, "writes_ok": 0}, 1)]:
            with self.subTest(summary=summary, code=code):
                rec = self.soak_result(summary, code)
                self.assertFalse(rec["correctness"]["ok"])
                self.assertEqual(rec["metrics"]["invalid_load_windows"], 1)


class W6SourceTests(unittest.TestCase):
    @staticmethod
    def _pin(payload):
        return {"url": "https://example.invalid/src.tar.gz",
                "file": "src.tar.gz",
                "sha256": hashlib.sha256(payload).hexdigest()}

    @staticmethod
    def _resp(data):
        class Resp:
            def __enter__(self):
                return io.BytesIO(data)

            def __exit__(self, *args):
                return False
        return Resp()

    def test_verified_file_skips_network(self):
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            payload = b"good archive"
            (dest / "src.tar.gz").write_bytes(payload)
            with patch.object(runner.urllib.request, "urlopen",
                              side_effect=AssertionError("network used")):
                self.assertEqual(
                    runner.ensure_pinned_source(self._pin(payload), dest),
                    dest / "src.tar.gz")

    def test_fetch_verifies_checksum_then_installs(self):
        payload = b"fetched archive"
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            with patch.object(runner.urllib.request, "urlopen",
                              return_value=self._resp(payload)) as fetch:
                target = runner.ensure_pinned_source(self._pin(payload), dest)
            self.assertEqual(target.read_bytes(), payload)
            self.assertFalse((dest / "src.tar.gz.part").exists())
            fetch.assert_called_once()

    def test_bench_sources_come_from_the_repository_lock(self):
        lock = {item["name"]: item for item in json.loads((runner.REPO / "sources.lock.json").read_text())["inputs"]}
        for pin, name in ((runner.W6_ZLIB_SOURCE, "zlib"), (runner.W6_RUST_SOURCE, "hyperfine"),
                          (runner.W7_HTTPIE_SOURCE, "httpie")):
            item = lock[name]
            self.assertEqual((pin["url"], pin["sha256"], pin["size"]), (item["url"], item["sha256"], item["size"]))
            self.assertEqual(pin["file"], f"{name}-{item['version']}.tar.gz")
        self.assertNotIn("sources", tomllib.loads((runner.BENCH / "assets.lock").read_text()),
                         "assets.lock must not keep a second copy of the source pins")

    def test_wrong_size_is_refused_even_when_the_digest_matches(self):
        payload = b"fetched archive"
        pin = {**self._pin(payload), "size": len(payload) + 1}
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            with patch.object(runner.urllib.request, "urlopen", return_value=self._resp(payload)):
                with self.assertRaisesRegex(RuntimeError, "size"):
                    runner.ensure_pinned_source(pin, dest)
            self.assertFalse((dest / "src.tar.gz").exists())

    def test_checksum_mismatch_never_installs_or_overwrites(self):
        payload = b"corrupt download"
        pin = self._pin(b"expected bytes")
        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp)
            original = b"pre-existing good archive"
            (dest / "src.tar.gz").write_bytes(original)
            with patch.object(runner.urllib.request, "urlopen",
                              return_value=self._resp(payload)):
                with self.assertRaisesRegex(RuntimeError, "checksum"):
                    runner.ensure_pinned_source(pin, dest)
            self.assertEqual((dest / "src.tar.gz").read_bytes(), original)
            self.assertFalse((dest / "src.tar.gz.part").exists())


class ExitStatusTests(unittest.TestCase):
    def test_w1_rejects_unowned_or_unrequested_cold_setup_at_cli_boundary(self):
        for argv, reason in ((['run', '--case', 'W1', '--engine', 'ctrs', '--state', 'cold'],
                              'cold state requires --cold'),
                             (['baseline', '--case', 'W1', '--a', 'ctrs', '--b', 'orbstack', '--cold'],
                              'shared OrbStack endpoint cannot be used')):
            with (patch.object(runner.sys, 'argv', ['runner.py', *argv]),
                  patch.object(runner, 'validate_manifest') as validate,
                  contextlib.redirect_stderr(io.StringIO()) as errors,
                  self.assertRaises(SystemExit) as failure):
                runner.main()
            self.assertEqual(failure.exception.code, 2)
            self.assertIn(reason, errors.getvalue())
            validate.assert_not_called()

    def test_w10_engine_run_requests_installed_defaults_in_private_root(self):
        args = argparse.Namespace(case='W10', cold=False, interrupt_service='engine', engine='ctrs',
                                  state='warm', concurrency=8, duration=90, write_ratio=.3, seed=1)
        context = Mock(resource_lane='matched')
        record = {'trial_id': 'run', 'correctness': {'ok': True}, 'metrics': {}, 'validation_errors': []}
        with (patch.object(runner, 'RunContext', return_value=context),
              patch.object(runner, 'run_one', return_value=record) as run,
              contextlib.redirect_stdout(io.StringIO())):
            self.assertEqual(runner.cmd_run(args), 0)
        self.assertEqual(context.resource_lane, 'installed-default')
        run.assert_called_once_with(context, 'ctrs', 'W10', 'warm', cold=False,
                                    concurrency=8, duration=90, write_ratio=.3, seed=1, interrupt_service='engine')
        with tempfile.TemporaryDirectory() as temporary, patch.object(runner, 'WORK', Path(temporary)):
            engine = runner.Engine.for_recovery('run', resource_lane=context.resource_lane)
            self.assertEqual(engine.resource_lane, 'installed-default')
            self.assertEqual(engine.dir, engine.recovery_root)
            self.assertEqual(engine.recovery_root.parent, Path(temporary) / 'engines')

    def test_equal_memory_ceiling_stops_before_clone(self):
        args = argparse.Namespace(a="ctrs", b="ctrs", case="W6",
                                  candidate_memory_mib=6144, resource_lane="installed-default")
        engine = Mock()
        engine.docker_json.return_value = {"NCPU": 9, "MemTotal": 0, "CtrsMemoryCeiling": 6144 << 20}
        err = io.StringIO()
        with patch.object(runner, "RunContext", return_value=Mock()), \
                patch.object(runner, "Engine", return_value=engine), \
                patch.object(runner, "clone_warm_engine") as clone, \
                patch.object(runner, "run_one") as trial, contextlib.redirect_stderr(err):
            self.assertEqual(runner.cmd_baseline(args), 1)
        engine.docker_json.assert_called_once_with("/info", background=True)
        engine.stop.assert_called_once()
        clone.assert_not_called()
        trial.assert_not_called()
        self.assertIn("installed-default already uses a 6144 MiB VM memory ceiling", err.getvalue())

    def test_memory_candidate_cli_rejects_unusable_comparisons(self):
        command = [sys.executable, str(Path(runner.__file__)), "baseline", "--case", "W6",
                   "--a", "ctrs", "--b", "ctrs", "--resource-lane", "installed-default"]
        for extra, error in [
            (["--candidate-memory-mib", "512"], "must be between 1024"),
            (["--b", "orbstack", "--candidate-memory-mib", "6144"], "requires the macOS ctrs/ctrs"),
            (["--candidate-cpus", "5", "--candidate-memory-mib", "6144"], "not allowed with argument"),
        ]:
            with self.subTest(extra=extra):
                cp = subprocess.run([*command, *extra], capture_output=True, text=True, timeout=10)
                self.assertEqual(cp.returncode, 2, cp.stderr)
                self.assertIn(error, cp.stderr)

    def test_candidate_checkout_requires_its_own_signed_build(self):
        with tempfile.TemporaryDirectory() as temporary:
            checkout = Path(temporary)
            with self.assertRaisesRegex(ValueError, "missing .*target/release/ctrs"):
                runner.candidate_build(checkout)
            (checkout / "target/release").mkdir(parents=True)
            (checkout / "guest/out").mkdir(parents=True)
            for path in ("target/release/ctrs", "guest/out/Image", "guest/out/initramfs.cpio", "guest/out/data.img"):
                (checkout / path).write_bytes(b"x")
            with patch.object(runner.subprocess, "run", return_value=Mock(returncode=1, stderr="not signed")):
                with self.assertRaisesRegex(ValueError, "not validly signed"):
                    runner.candidate_build(checkout)
            build = {"ctrs_binary_sha256": "a", "guest_kernel_sha256": "b"}
            with patch.object(runner.subprocess, "run", return_value=Mock(returncode=0)), \
                    patch.object(runner, "sha256_file", return_value="a"), \
                    patch.object(runner, "guest_provenance", return_value={"guest_kernel_sha256": "b"}):
                with self.assertRaisesRegex(ValueError, "identical to the current build"):
                    runner.candidate_build(checkout)
            with patch.object(runner.subprocess, "run", return_value=Mock(returncode=0)), \
                    patch.object(runner, "sha256_file", side_effect=lambda path: "c" if str(path).startswith(str(checkout)) else "a"), \
                    patch.object(runner, "guest_provenance", return_value={"guest_kernel_sha256": "b"}):
                binary, guest, outputs = runner.candidate_build(checkout)
            self.assertEqual((binary, guest), (checkout.resolve() / "target/release/ctrs", checkout.resolve() / "guest/out"))
            self.assertEqual(outputs, {**build, "ctrs_binary_sha256": "c"})
        with self.assertRaisesRegex(ValueError, "ctrs only"):
            runner.Engine("orbstack", "run", binary=Path("/x"))

    def test_candidate_checkout_slot_b_runs_the_candidate_build(self):
        args = argparse.Namespace(a="ctrs", b="ctrs", case="W7", pairs=0, seed=1,
                                  candidate_checkout=Path("/cand"), resource_lane="installed-default")
        context = Mock(run_id="base-test", slot_overrides={}, engines={})
        outputs = {"ctrs_binary_sha256": "c"}
        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "candidate_build", return_value=(Path("/cand/ctrs"), Path("/cand/guest"), outputs)), \
                patch.object(runner, "clone_warm_engine") as clone, \
                patch.object(runner, "run_one") as trial:
            runner.cmd_baseline(args)
        self.assertEqual(context.design, "candidate")
        self.assertEqual(context.slot_overrides, {"b": {"CTRS_GUEST_DIR": "/cand/guest"}})
        self.assertEqual((context.candidate_binary, context.candidate_build_outputs), (Path("/cand/ctrs"), outputs))
        clone.assert_called_once_with(runner.candidate_dir("base-test"))
        trial.assert_not_called()

    def test_candidate_already_at_default_stops_before_clone(self):
        args = argparse.Namespace(a="ctrs", b="ctrs", case="W6",
                                  candidate_cpus=9, resource_lane="installed-default")
        engine = Mock()
        err = io.StringIO()
        with patch.object(runner, "RunContext", return_value=Mock()), \
                patch.object(runner, "Engine", return_value=engine), \
                patch.object(runner, "safe_engine_info", return_value={"ncpu": 9}), \
                patch.object(runner, "clone_warm_engine") as clone, \
                patch.object(runner, "run_one") as trial, contextlib.redirect_stderr(err):
            self.assertEqual(runner.cmd_baseline(args), 1)
        engine.stop.assert_called_once()
        clone.assert_not_called()
        trial.assert_not_called()
        self.assertIn("installed-default already uses 9 vCPUs", err.getvalue())

    def test_missing_candidate_portfolio_stops_before_clone_and_trials(self):
        args = argparse.Namespace(a="ctrs", b="ctrs", case="W13-overlap",
                                  candidate_cpus=9, resource_lane="installed-default")
        context = Mock(run_id="test")
        engine = Mock()
        engine.sh.side_effect = RuntimeError("No such image")
        contract = json.loads((runner.FIXTURES / "w8-v6/portfolio.json").read_text())
        references = [contract["images"][f"np-v6/{name}"]["config"]
                      for name in ("api", "postgres", "redis")]
        err = io.StringIO()
        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "Engine", return_value=engine) as start_engine, \
                patch.object(runner, "safe_engine_info", return_value={"ncpu": 5}), \
                patch.object(runner, "clone_warm_engine") as clone, \
                patch.object(runner, "run_one") as trial, contextlib.redirect_stderr(err):
            self.assertEqual(runner.cmd_baseline(args), 1)
        start_engine.assert_called_once_with("ctrs", "test", resource_lane="installed-default")
        engine.sh.assert_called_once_with(["image", "inspect", *references], timeout=30)
        engine.stop.assert_called_once()
        clone.assert_not_called()
        trial.assert_not_called()
        self.assertIn("W13-overlap pinned portfolio on ctrs", err.getvalue())
        self.assertIn("w8-v6/README.md", err.getvalue())

    def test_w2_baseline_serializes_sampling_mode_and_requires_pins(self):
        engine = fake_engine()
        engine.system_df.return_value = None
        context = Mock(run_id="one-run", _seq=0, engines={"orbstack": engine}, resource_lane="matched", slot_overrides={})

        def trial(ctx, engine, state, sampling=runner.SamplingMode.PERIODIC, pinned_stack=False):
            self.assertIs(sampling, runner.SamplingMode.PERIODIC)
            self.assertTrue(pinned_stack)
            json.dumps(ctx.workload_params)
            return {"correctness": {"ok": True}, "resources": {}, "validation_errors": []}

        with patch.object(runner, "trial_w2", trial), \
                patch.object(runner, "safe_version", return_value="observed"), \
                patch.object(runner, "safe_engine_info", return_value=None):
            runner.run_one(context, "orbstack", "W2", "warm", pair_id=1)
        self.assertEqual(context.workload_params["sampling"], "periodic")
        self.assertTrue(context.workload_params["pinned_stack"])

    def test_record_captures_executed_defaults_and_post_trial_version(self):
        engine = fake_engine()
        context = Mock(run_id="one-run", _seq=0, engines={"orbstack": engine}, resource_lane="matched", slot_overrides={})

        def trial(ctx, engine, state, duration=300.0, window=30.0, seed=1):
            return {"correctness": {"ok": True}, "resources": {}, "validation_errors": []}

        with patch.object(runner, "trial_w11", trial), \
                patch.object(runner, "safe_version", return_value="observed-after-start"), \
                patch.object(runner, "safe_engine_info", return_value=None):
            rec = runner.run_one(context, "orbstack", "W11", "warm",
                                 pair_id=1, order_index=0, duration=10.0, seed=4)
        self.assertEqual(context.workload_params,
                         {"cold": False, "duration": 10.0, "window": 30.0, "seed": 4,
                          "resource_lane": "matched"})
        self.assertEqual(rec["engine_server_version"], "observed-after-start")
        self.assertEqual(context.workload_id, "one-run:W11:pair-1")

    def test_baseline_returns_failure_and_pairs_seed(self):
        args = argparse.Namespace(a="ctrs", b="orbstack", seed=7, pairs=2,
                                  randomize=False, case="W2", state="warm", cold=False,
                                  concurrency=8, duration=20, write_ratio=0.3)
        context = Mock(engines={}, jsonl="trials.jsonl")
        calls = []

        def trial(ctx, engine, case, state, **kw):
            calls.append((engine, kw))
            return {"correctness": {"ok": len(calls) != 1}, "metrics": {}}

        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "check_baseline_setup"), \
                patch.object(runner, "run_one", side_effect=trial), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(runner.cmd_baseline(args), 1)
        self.assertEqual(calls[0][1]["seed"], calls[1][1]["seed"])
        self.assertEqual(calls[2][1]["seed"], calls[3][1]["seed"])
        self.assertNotEqual(calls[0][1]["seed"], calls[2][1]["seed"])

    def test_noop_assigns_distinct_slots_on_one_engine(self):
        args = argparse.Namespace(a="ctrs", b="ctrs", seed=3, pairs=2,
                                  randomize=False, case="W1", state="warm",
                                  cold=False, concurrency=8, duration=20,
                                  write_ratio=0.3, noise_control=True)
        context = Mock(engines={}, jsonl="trials.jsonl")
        calls = []

        def trial(ctx, engine, case, state, **kw):
            calls.append((engine, kw))
            return {"correctness": {"ok": True}, "metrics": {}}

        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "check_baseline_setup"), \
                patch.object(runner, "run_one", side_effect=trial), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(runner.cmd_baseline(args), 0)
        self.assertEqual(context.design, "noise-control")
        self.assertEqual([(c[0], c[1]["slot"]) for c in calls],
                         [("ctrs", "a"), ("ctrs", "b"),
                          ("ctrs", "b"), ("ctrs", "a")])

    def test_max_pairs_runs_until_enough_pairs_are_admitted(self):
        args = argparse.Namespace(a="ctrs", b="orbstack", seed=3, pairs=2, max_pairs=5,
                                  randomize=False, case="W1", state="warm",
                                  cold=False, concurrency=8, duration=20,
                                  write_ratio=0.3)
        context = Mock(engines={}, jsonl="trials.jsonl")
        calls = []

        def trial(ctx, engine, case, state, **kw):
            calls.append(kw["pair_id"])
            foreign = 3.0 if kw["pair_id"] == 2 else 0.5
            return {"correctness": {"ok": True}, "metrics": {}, "engine": engine,
                    "resources": {"phases": {"run": {"foreign_cpu_cores": foreign,
                                                     "operation_wall_seconds": 5.0}}}}

        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "check_baseline_setup"), \
                patch.object(runner, "run_one", side_effect=trial), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(runner.cmd_baseline(args), 0)
        self.assertEqual(sorted(set(calls)), [1, 2, 3])

    def test_max_pairs_returns_failure_when_the_admission_target_is_unmet(self):
        args = argparse.Namespace(a="ctrs", b="orbstack", seed=3, pairs=2, max_pairs=3,
                                  randomize=False, case="W1", state="warm", cold=False)
        context = Mock(engines={}, jsonl="trials.jsonl")
        row = {"correctness": {"ok": True}, "metrics": {},
               "host_load": {"cpus": 10, "start": [11.0], "end": [11.0]}}
        out, err = io.StringIO(), io.StringIO()
        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "check_baseline_setup"), \
                patch.object(runner, "run_one", return_value=row) as trial, \
                contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            self.assertEqual(runner.cmd_baseline(args), 1)
        self.assertEqual(trial.call_count, 6)
        self.assertIn("admitted 0 of 2", err.getvalue())
        self.assertIn("results: trials.jsonl", out.getvalue())

    def test_cohort_stops_after_consecutive_broken_pairs(self):
        args = argparse.Namespace(a="ctrs", b="orbstack", seed=3, pairs=10, max_pairs=16,
                                  randomize=False, case="W1", state="warm",
                                  cold=False, concurrency=8, duration=20,
                                  write_ratio=0.3)
        context = Mock(engines={}, jsonl="trials.jsonl")
        calls = []

        def trial(ctx, engine, case, state, **kw):
            calls.append(kw["pair_id"])
            ok = engine != "ctrs" or kw["pair_id"] == 2
            return {"correctness": {"ok": ok}, "metrics": {}, "engine": engine,
                    "resources": {"phases": {}}}

        out = io.StringIO()
        with patch.object(runner, "RunContext", return_value=context), \
                patch.object(runner, "check_baseline_setup"), \
                patch.object(runner, "run_one", side_effect=trial), \
                contextlib.redirect_stdout(out):
            self.assertEqual(runner.cmd_baseline(args), 1)
        self.assertEqual(sorted(set(calls)), [1, 2, 3, 4])
        self.assertIn("stopped after 2 consecutive pairs", out.getvalue())

    def test_noop_command_marks_noise_control(self):
        args = argparse.Namespace(engine="ctrs", pairs=3, case=None,
                                  state=None, cold=False, seed=None,
                                  concurrency=8, duration=15.0,
                                  write_ratio=0.3)
        with patch.object(runner, "cmd_baseline", return_value=0) as baseline:
            self.assertEqual(runner.cmd_noop(args), 0)
        self.assertTrue(args.noise_control)
        self.assertEqual((args.a, args.b), ("ctrs", "ctrs"))
        baseline.assert_called_once_with(args)

    def test_holdout_failure_is_not_exit_zero(self):
        args = argparse.Namespace(engines="ctrs,orbstack", ops=240, repos=8,
                                  issues=5, clones=4, seed=1)
        rec = {"correctness": {"ok": False}, "metrics": {}, "validation_errors": ["failed"]}
        with patch.object(runner, "RunContext", return_value=Mock(engines={}, jsonl="trials")), \
                patch.object(runner, "run_one", return_value=rec), \
                contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(runner.cmd_holdout(args), 1)

    def test_holdout_preparation_checks_native_manifest_and_config_before_admission(self):
        refs = {name: f"fixture/{name}@sha256:{digit * 64}"
                for name, digit in (("gitea", "1"), ("db", "2"))}
        config = {"services": {name: {"image": ref} for name, ref in refs.items()}}
        compose = Mock(side_effect=[completed(json.dumps(config)), completed()])
        engine = Mock()
        layers = ["sha256:" + "4" * 64]
        image = {"Os": "linux", "Architecture": "arm64", "RootFS": {"Layers": layers}}
        pin = {"config": "sha256:" + "3" * 64,
               "diff_ids_sha256": runner.hashlib.sha256(json.dumps(layers).encode()).hexdigest()}
        lock = {"artifacts": {"holdout": dict.fromkeys(refs, pin)}}
        with patch.object(runner.tomllib, "loads", return_value=lock):
            engine.sh.side_effect = [
                completed(json.dumps([image | {"Id": image_id, "RepoDigests": [ref]}]))
                for image_id, ref in zip((pin["config"], refs["db"].split("@")[1]), refs.values(), strict=True)]
            observed = runner._holdout_images(engine, compose)
            self.assertEqual(observed["gitea"]["id"], pin["config"])
            self.assertEqual(observed["db"]["id"], refs["db"].split("@")[1])
            self.assertTrue(all(row["config"] == pin["config"] and row["diff_ids"] == layers
                                for row in observed.values()))
            compose.assert_called_with(["pull", "--policy", "missing"], timeout=600)

            native = image | {"Id": pin["config"], "RepoDigests": [refs["gitea"]]}
            for invalid in ({"Architecture": "amd64"}, {"RepoDigests": ["fixture/gitea:latest"]},
                            {"RootFS": {"Layers": []}}, {"Id": "sha256:" + "5" * 64}):
                compose.side_effect = [completed(json.dumps(config)), completed()]
                engine.sh.side_effect = [completed(json.dumps([native | invalid]))]
                with self.assertRaisesRegex(ValueError, "holdout image identity differs for gitea"):
                    runner._holdout_images(engine, compose)
        config["services"]["db"]["image"] = "postgres:17-alpine"
        compose.reset_mock(side_effect=True)
        compose.return_value = completed(json.dumps(config))
        with self.assertRaisesRegex(ValueError, "requires pinned"):
            runner._holdout_images(engine, compose)
        compose.assert_called_once_with(["config", "--format", "json"])

    def test_holdout_starts_without_pulls_and_refuses_a_different_running_image(self):
        images = {"gitea": {"ref": "pinned", "id": "sha256:" + "1" * 64}}
        engine = fake_engine()
        foreign_image = {"Image": "sha256:" + "2" * 64, "Config": {"Labels": {}}}
        engine.sh.side_effect = [completed(), completed("container"),
                                 completed(json.dumps([foreign_image]))]
        sampler = Mock()
        with (
            tempfile.TemporaryDirectory() as temp,
            patch.object(runner, "_holdout_images", return_value=images),
            patch.object(runner, "compose_down"),
            patch.object(runner, "start_sampler", return_value=(sampler, None)),
            patch.object(runner, "stop_sampler") as stop,
            patch.object(runner, "http_json") as request,
        ):
            record = runner.trial_holdout(FixtureContext(temp), engine, "warm")
        self.assertFalse(record["correctness"]["ok"])
        self.assertEqual(record["inputs"]["images"], images)
        self.assertIn("running image or ownership differs", record["validation_errors"][0])
        self.assertEqual(engine.sh.call_args_list[0].args[0][-4:], ["up", "-d", "--pull", "never"])
        stop.assert_called_once_with(sampler)
        request.assert_not_called()

    def test_holdout_rejects_successful_responses_with_wrong_seed_or_clone(self):
        image = {'ref': 'pinned', 'id': 'sha256:' + '1' * 64,
                 'config': 'sha256:' + '2' * 64, 'diff_ids': ['sha256:' + '3' * 64]}
        repo = {'name': 'repo-00', 'description': 'holdout repo 0',
                'default_branch': 'main', 'private': False}
        issue = {'number': 1, 'title': 'issue-0', 'body': 'seeded 0'}

        def run_trial(root, bad_read=False, bad_clone=False):
            engine = fake_engine()
            project = runner.project_name(FixtureContext(root).run_id, engine.name, 'HOLDOUT')
            container = {'Image': image['id'], 'Config': {'Labels': {
                'com.docker.compose.project': project, 'com.docker.compose.service': 'gitea'}}}
            engine.sh.side_effect = [completed(), completed('container'),
                                     completed(json.dumps([container])), completed()]

            def api(base, method, path, body=None):
                if method == 'POST':
                    return 201, issue if path.endswith('/issues') else repo
                if path.endswith('/branches'):
                    return 200, [{'name': 'main'}]
                if '/issues?' in path:
                    return 200, [issue | {'body': 'wrong body'}] if bad_read else [issue]
                if path.startswith('/user/repos?'):
                    return 200, [repo]
                return 200, repo

            readme = b'# repo-00\n\nwrong project\n' if bad_clone else b'# repo-00\n\nholdout repo 0\n'
            with (patch.object(runner, '_holdout_images', return_value={'gitea': image}),
                  patch.object(runner, 'compose_down'),
                  patch.object(runner, 'start_sampler', return_value=(None, None)),
                  patch.object(runner, 'http_json', return_value=(200, {})),
                  patch.object(runner, '_holdout_api', side_effect=api),
                  patch.object(runner.subprocess, 'run', side_effect=[completed(), completed(readme)])):
                return runner.trial_holdout(FixtureContext(root), engine, 'warm', ops=8,
                                            repos=1, issues=1, clones=1)

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            good = run_trial(root / 'good')
            self.assertTrue(good['correctness']['ok'], good['validation_errors'])
            self.assertEqual(len(good['paired_inputs']['cloned_readme_sha256']), 1)
            self.assertEqual(good['paired_inputs']['images']['gitea'],
                             {'ref': image['ref'], 'config': image['config'], 'diff_ids': image['diff_ids']})
            bad = run_trial(root / 'bad-read', bad_read=True)
            self.assertFalse(bad['correctness']['ok'])
            self.assertIn('status 200, seeded content match False', bad['validation_errors'][0])
            bad = run_trial(root / 'bad-clone', bad_clone=True)
            self.assertFalse(bad['correctness']['ok'])
            self.assertIn('unexpected README', bad['validation_errors'][0])

    def test_holdout_rejects_different_inputs_across_successful_engines(self):
        args = argparse.Namespace(engines='ctrs,orbstack', ops=240, repos=8,
                                  issues=5, clones=4, seed=1)
        base = {'correctness': {'ok': True}, 'metrics': {}, 'validation_errors': []}
        receipts = [base | {'paired_inputs': {'cloned_readme_sha256': [engine]}}
                    for engine in ('ctrs', 'orbstack')]
        with (patch.object(runner, 'RunContext', return_value=Mock(engines={}, jsonl='trials')),
              patch.object(runner, 'run_one', side_effect=receipts),
              contextlib.redirect_stdout(io.StringIO()),
              contextlib.redirect_stderr(io.StringIO()) as errors):
            self.assertEqual(runner.cmd_holdout(args), 1)
        self.assertIn('engines disagree', errors.getvalue())


class GuestProvenanceTests(unittest.TestCase):
    def test_guest_override_uses_selected_assets_even_with_matching_size_and_mtime(self):
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            default = repo / "guest/out"
            override = repo / "override"
            work = repo / "work"
            default.mkdir(parents=True)
            override.mkdir()
            work.mkdir()
            for directory, kernel in ((default, b"old"), (override, b"new")):
                for name, data in (("Image", kernel), ("initramfs.cpio", b"initrd"),
                                   ("data.img", b"disk")):
                    path = directory / name
                    path.write_bytes(data)
                    os.utime(path, ns=(1700000000000000000, 1700000000000000000))
            with patch.object(runner, "REPO", repo), patch.object(runner, "WORK", work):
                with patch.dict(os.environ, {"CTRS_GUEST_DIR": "guest/out"}):
                    baseline = runner.guest_provenance()
                with patch.dict(os.environ, {"CTRS_GUEST_DIR": "override"}):
                    selected = runner.guest_provenance()
                self.assertEqual(baseline["guest_kernel_sha256"], runner.sha256_file(default / "Image"))
                self.assertEqual(selected["guest_kernel_sha256"], runner.sha256_file(override / "Image"))

    def test_guest_hashes_cached_by_stat_signature(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "guest" / "out"
            out.mkdir(parents=True)
            for name in ("Image", "initramfs.cpio", "data.img"):
                (out / name).write_bytes(name.encode())
            work = Path(tmp) / "work"
            work.mkdir()
            with patch.object(runner, "REPO", Path(tmp)), \
                    patch.object(runner, "WORK", work), \
                    patch.dict(os.environ, {"CTRS_GUEST_DIR": "guest/out"}), \
                    patch.object(runner, "sha256_file",
                                 side_effect=lambda p: "ab" * 32) as digest, \
                    patch.object(runner, "sha256_sparse_file",
                                 side_effect=lambda p: "cd" * 32) as sparse:
                first = runner.guest_provenance()
                second = runner.guest_provenance()
            self.assertEqual(first, second)
            self.assertEqual(set(first), {"guest_kernel_sha256",
                                          "guest_initramfs_sha256",
                                          "guest_data_sha256"})
            self.assertEqual(digest.call_count, 2)
            self.assertEqual(sparse.call_count, 1)
            self.assertEqual(first["guest_data_sha256"], "cd" * 32)
            self.assertTrue((work / "guest-asset-hashes.json").is_file())


class LoadMetricTests(unittest.TestCase):
    def test_throughput_counts_successes_and_attempts_separately(self):
        spec = importlib.util.spec_from_file_location("native_load", runner.LOAD_PY)
        load = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(load)

        def worker(wid, base, duration, write_ratio, rng_seed,
                   latencies, counts, stop, error_log, t_start, **kwargs):
            counts.update(reads=3, writes=2, errors=5)
            latencies.extend([1.0] * 5)

        output = io.StringIO()
        with patch.object(load, "worker", worker), \
                patch.object(sys, "argv", ["load.py", "--url", "http://unused",
                                            "--concurrency", "1"]), \
                contextlib.redirect_stdout(output):
            with self.assertRaises(SystemExit) as err:
                load.main()
        self.assertEqual(err.exception.code, 1)
        summary = json.loads(output.getvalue())
        self.assertEqual(summary["requests"], 10)
        self.assertEqual(summary["requests_ok"], 5)
        self.assertAlmostEqual(summary["attempted_rps"], 2 * summary["rps"], delta=0.02)

    def test_failed_requests_do_not_enter_success_latency(self):
        spec = importlib.util.spec_from_file_location("native_load", runner.LOAD_PY)
        load = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(load)
        stop = threading.Event()
        conn = Mock()
        conn.request.side_effect = lambda *a, **kw: stop.set()
        conn.getresponse.return_value.status = 503
        counts = {"reads": 0, "writes": 0, "errors": 0}
        latencies = []
        with patch.object(load.http.client, "HTTPConnection", return_value=conn):
            load.worker(0, ("unused", 80), 1, 0, 1, latencies, counts,
                        stop, [], 0)
        self.assertEqual(counts["errors"], 1)
        self.assertEqual(latencies, [])


if __name__ == "__main__":
    unittest.main()
