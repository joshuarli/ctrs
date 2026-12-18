#!/usr/bin/env python3
"""Reproducible isolated ctrs vs Smol Studio headless shootout on arm64 macOS.

Run only on a quiet Apple Silicon Mac.  `smoke` verifies private endpoints,
pinned image identity, lifecycle, restart persistence, bind identity, tar
correctness and Compose/Buildx capability.  `bench` scores the compact first
pass cells only when perf-gate-ready passes before and after.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import secrets
import shutil
import statistics
import subprocess
import sys
import tarfile
import time
from pathlib import Path

BENCH = Path(__file__).resolve().parent
REPO = BENCH.parents[1]
sys.path.insert(0, str(BENCH))

import smol_studio  # noqa: E402
import ownership  # noqa: E402
import collect  # noqa: E402
import reporting  # noqa: E402

SHORT_ROOTS = REPO / ".work" / "tmp" / "sm"
DEFAULT_OUT = REPO / ".work" / "tmp" / "smol-shootout"
ARMS = ("ctrs", "smol-studio")


def utcnow() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def monotonic() -> float:
    return time.monotonic()


def configure(pins_dir: Path | None):
    pins_dir = smol_studio.pins_dir_from_env(pins_dir)
    pins = smol_studio.load_pins()
    os.environ["NP_SMOL_PINS_DIR"] = str(pins_dir)
    os.environ["NP_SMOL_SHOOTOUT"] = "1"
    os.environ["NP_CTRS_BIN"] = str(pins_dir / pins["ctrs"]["binary"]["path"])
    os.environ["NP_CTRS_GUEST_DIR"] = str(pins_dir / pins["ctrs"]["guest"]["dir"])
    os.environ["NP_DOCKER"] = str(pins_dir / pins["shared_client"]["docker"]["path"])
    os.environ["CTRS_GUEST_DIR"] = os.environ["NP_CTRS_GUEST_DIR"]
    for key in ("CTRS_CPUS", "CTRS_MEMORY_MIB"):
        os.environ.pop(key, None)
    import runner
    runner.CTRS_BIN = Path(os.environ["NP_CTRS_BIN"])
    runner.DOCKER = os.environ["NP_DOCKER"]
    runner.MATCH_ENGINE = "smol-studio"
    return runner, pins, pins_dir


def host_facts() -> dict:
    def run(args):
        return subprocess.run(args, capture_output=True, text=True, timeout=15).stdout.strip()

    facts = {
        "utc": utcnow(), "uname": run(["uname", "-a"]),
        "macos": run(["sw_vers"]), "cpu": run(["sysctl", "-n", "machdep.cpu.brand_string"]),
        "cores": os.cpu_count(), "loadavg": list(os.getloadavg()),
        "disk": run(["df", "-h", str(REPO)]),
        "power_thermal": run(["pmset", "-g", "therm"]),
        "battery": run(["pmset", "-g", "batt"]),
    }
    try:
        facts["perf_gate"] = subprocess.run(["perf-gate-ready"], capture_output=True,
                                             text=True, timeout=30).returncode
        facts["perf_gate_output"] = facts.get("perf_gate_output", "")
    except Exception as exc:
        facts["perf_gate"] = f"unavailable: {exc}"
    return facts


def gate(label: str, out_dir: Path) -> tuple[bool, dict]:
    try:
        cp = subprocess.run(["perf-gate-ready"] + (["-1"] if label == "post" else []),
                            capture_output=True, text=True, timeout=60)
        record = {"utc": utcnow(), "label": label, "returncode": cp.returncode,
                  "stdout": cp.stdout, "stderr": cp.stderr}
        (out_dir / f"perf-gate-{label}.json").write_text(json.dumps(record, indent=2) + "\n")
        return cp.returncode == 0, record
    except Exception as exc:
        record = {"utc": utcnow(), "label": label, "returncode": None, "error": str(exc)}
        (out_dir / f"perf-gate-{label}.json").write_text(json.dumps(record, indent=2) + "\n")
        return False, record


def short_root(tag: str) -> Path:
    path = SHORT_ROOTS / f"{tag}{secrets.token_hex(3)}"
    path.mkdir(parents=True, exist_ok=True)
    return path


def new_engine(runner, arm: str, run_id: str, root: Path, resource_lane: str):
    return runner.Engine(arm, run_id, fresh_dir=root, resource_lane=resource_lane)


def cleanup_root(arm: str, root: Path) -> None:
    if arm == "smol-studio":
        smol_studio.StudioAdapter(root, "cleanup").reset()
    else:
        smol_studio._remove_marked(root)
        if root.exists():
            shutil.rmtree(root, ignore_errors=True)


def endpoint_identity(engine) -> dict:
    if engine.name == "smol-studio":
        identity = engine.studio.endpoint_identity()
        socket = engine.socket
    else:
        version = json.loads(engine.sh(["version", "--format", "{{json .Server}}"]).stdout)
        info = json.loads(engine.sh(["info", "--format", "{{json .}}"]).stdout)
        identity = {
            "ServerVersion": version.get("Version"), "APIVersion": version.get("ApiVersion"),
            "Os": version.get("Os"), "Arch": version.get("Arch"),
            "KernelVersion": version.get("KernelVersion"), "NCPU": info.get("NCPU"),
            "MemTotal": info.get("MemTotal"), "Driver": info.get("Driver"),
            "OperatingSystem": info.get("OperatingSystem"),
        }
        socket = engine.socket
    smol_studio.verify_endpoint_identity(identity)
    if not socket or not socket.startswith("unix://"):
        raise ValueError("engine endpoint is not an explicit Unix socket")
    return {"socket": socket, **identity}


def image_ref() -> str:
    return "docker:i-was-a-digest"


def load_image(engine, pins_dir: Path, pins: dict) -> dict:
    archive = pins_dir / pins["engine_image"]["archive_path"]
    cp = engine.sh(["load", "-i", str(archive)], timeout=900)
    ref = image_ref()
    inspected = json.loads(engine.sh(["image", "inspect", ref], timeout=60).stdout)
    return {"load_output": cp.stdout.strip()[-500:], "ref": ref,
            "inspect_id": inspected[0].get("Id"),
            "diff_ids": inspected[0].get("RootFS", {}).get("Layers")}


def verify_image_content(engine, pins_dir: Path, pins: dict, work: Path) -> dict:
    ref = image_ref()
    inspected = json.loads(engine.sh(["image", "inspect", ref], timeout=60).stdout)[0]
    layers = inspected.get("RootFS", {}).get("Layers") or []
    expected_diff_ids = pins["engine_image"]["layer_diff_ids"]
    if layers != expected_diff_ids:
        raise ValueError(f"{engine.name} image diff IDs differ from the pinned archive")
    archive_path = work / f"{engine.name}-image.tar"
    with archive_path.open("wb") as out:
        cp = subprocess.run([os.environ["NP_DOCKER"], "image", "save", ref],
                            env=engine.env(), stdout=out, stderr=subprocess.PIPE, timeout=600)
    if cp.returncode != 0:
        raise RuntimeError(f"{engine.name} image save failed: {cp.stderr.decode(errors='replace')[:300]}")
    found = None
    with tarfile.open(archive_path) as archive:
        for member in archive.getmembers():
            if not member.isfile() or member.size > 16 << 20:
                continue
            data = archive.extractfile(member).read()
            try:
                doc = json.loads(data)
            except Exception:
                continue
            rootfs = doc.get("rootfs") if isinstance(doc, dict) else None
            if isinstance(rootfs, dict) and rootfs.get("diff_ids") == expected_diff_ids:
                found = {"config_digest": "sha256:" + hashlib.sha256(data).hexdigest(),
                         "member": member.name, "diff_ids": rootfs.get("diff_ids")}
                break
    archive_path.unlink(missing_ok=True)
    if not found or found["config_digest"] != pins["engine_image"]["config_digest"]:
        raise ValueError(f"{engine.name} saved image config digest differs: {found}")
    if inspected.get("Architecture") != "arm64":
        raise ValueError(f"{engine.name} image architecture is not arm64")
    return {"ref": ref, "inspect_id": inspected.get("Id"),
            "config_digest": found["config_digest"], "diff_ids": found["diff_ids"],
            "layer_count": len(found["diff_ids"])}


def process_resources(engine) -> dict:
    socket_path = Path(engine.socket.removeprefix("unix://"))
    try:
        identity = ownership.discover(engine.name, socket_path, engine.dir)
    except Exception as exc:
        return {"processes": [], "cpu_seconds": None, "footprint_bytes": None,
                "errors": [str(exc)]}
    boundary = collect.cpu_boundary(identity)
    procs = boundary.get("procs", [])
    cpu_values = [p.get("cputime_s") for p in procs]
    cpu_total = (sum(cpu_values) if procs and all(isinstance(v, (int, float)) for v in cpu_values)
                 else None)
    return {
        "processes": [{"pid": p["pid"], "role": p.get("role"), "comm": p.get("comm"),
                       "cputime_s": p.get("cputime_s"), "footprint_bytes": p.get("footprint_bytes"),
                       "rss_kb": p.get("rss_kb")} for p in procs],
        "cpu_seconds": cpu_total,
        "footprint_bytes": sum(p.get("footprint_bytes") or 0 for p in procs),
        "errors": boundary.get("errors", []),
    }


def disk_bytes(paths: list[Path]) -> int:
    total = 0
    for base in paths:
        if not base.exists():
            continue
        for path in base.rglob("*"):
            try:
                st = path.lstat()
            except OSError:
                continue
            if path.is_file():
                total += st.st_blocks * 512
    return total


def snapshot(engine, pins_dir: Path, pins: dict) -> dict:
    identity = endpoint_identity(engine)
    resources = process_resources(engine)
    if engine.name == "smol-studio":
        paths = [engine.studio.smolvm_data, engine.studio.home, engine.studio.docker_config]
    else:
        paths = [engine.dir / "data", engine.dir / "state"]
    used = disk_bytes(paths)
    st = os.statvfs(REPO)
    return {"identity": identity, "processes": resources["processes"],
            "cpu_seconds": resources.get("cpu_seconds"),
            "footprint_bytes": resources.get("footprint_bytes"),
            "allocated_disk_bytes": used,
            "host_free_bytes": st.f_bavail * st.f_frsize}


def run_container_probe(engine, expect: str = "np-ok") -> dict:
    cp = engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                    "--entrypoint", "/bin/sh", image_ref(), "-c",
                    f"echo {expect}; uname -m"], timeout=120)
    ok = expect in cp.stdout and ("aarch64" in cp.stdout or "arm64" in cp.stdout)
    if not ok:
        raise ValueError(f"container probe output wrong: {cp.stdout!r} {cp.stderr!r}")
    return {"output": cp.stdout.strip(), "ok": ok}


def warm_lifecycle(engine, name: str, repeats: int = 3) -> dict:
    starts, execs, removes, totals = [], [], [], []
    for _ in range(repeats):
        t0 = monotonic()
        engine.sh(["run", "-d", "--network", "none", "--pull", "never", "--name", name,
                   "--entrypoint", "/bin/sh", image_ref(), "-c", "sleep 60"], timeout=120)
        t1 = monotonic()
        cp = engine.sh(["exec", name, "/bin/sh", "-c", "echo np-smoke-exec; uname -m"], timeout=60)
        t2 = monotonic()
        engine.sh(["rm", "-f", name], timeout=60)
        t3 = monotonic()
        if "np-smoke-exec" not in cp.stdout or "aarch64" not in cp.stdout:
            raise ValueError(f"warm exec output wrong: {cp.stdout!r}")
        left = engine.sh(["ps", "-aq", "--filter", f"name={name}"], timeout=30).stdout.strip()
        if left:
            raise ValueError(f"warm container not removed: {left}")
        starts.append(t1 - t0)
        execs.append(t2 - t1)
        removes.append(t3 - t2)
        totals.append(t3 - t0)
    return {"start_s": statistics.median(starts), "exec_s": statistics.median(execs),
            "remove_s": statistics.median(removes), "total_s": statistics.median(totals),
            "repeats": repeats, "raw": {"start_s": starts, "exec_s": execs,
                                        "remove_s": removes, "total_s": totals},
            "ok": True}


def stop_engine(engine) -> dict:
    t0 = monotonic()
    record = engine.stop()
    elapsed = monotonic() - t0
    return {"elapsed_s": elapsed, "record": record}


def restart_measured(engine) -> tuple[float, dict]:
    t0 = monotonic()
    engine.ensure_up()
    identity = endpoint_identity(engine)
    wall = monotonic() - t0
    return wall, identity


def smoke(runner, pins_dir: Path, pins: dict, out_dir: Path, args) -> int:
    out_dir.mkdir(parents=True, exist_ok=True)
    results = {"utc": utcnow(), "host": host_facts(), "arms": {}}
    failures = []
    for arm in ARMS:
        root = short_root(f"smoke-{arm[:2]}-")
        engine = new_engine(runner, arm, "smoke", root, "installed-default")
        arm_result = {"root": str(root)}
        try:
            t0 = monotonic()
            engine.ensure_up()
            ready_s = monotonic() - t0
            identity = endpoint_identity(engine)
            arm_result["endpoint"] = {"ready_s": ready_s, "identity": identity}
            if arm == "smol-studio":
                bad = [p for p in engine.studio.processes()
                       if "--prepare-containers" in p["command"]]
                if bad:
                    raise ValueError(f"Studio GUI/prepare process still running: {bad}")
            load = load_image(engine, pins_dir, pins)
            arm_result["load"] = load
            arm_result["content"] = verify_image_content(engine, pins_dir, pins, root)
            arm_result["first_run"] = run_container_probe(engine)
            arm_result["processes_after_run"] = process_resources(engine)
            if not engine.sh(["compose", "version"], timeout=60).stdout.strip():
                raise ValueError("docker compose version did not answer")
            buildx = engine.sh(["buildx", "version"], timeout=60).stdout.strip()
            arm_result["compose"] = engine.sh(["compose", "version"], timeout=60).stdout.strip()
            arm_result["buildx"] = buildx
            context_dir = root / "build-smoke"
            context_dir.mkdir(parents=True, exist_ok=True)
            (context_dir / "hello").write_text("#!/bin/sh\necho np-build-ok\n")
            (context_dir / "hello").chmod(0o755)
            (context_dir / "Dockerfile").write_text(
                f"FROM {image_ref()}\nCOPY hello /hello\n")
            try:
                build = engine.sh(["build", "--load", "-t", "np-build-smoke:latest",
                                   str(context_dir)], timeout=600)
                built = engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                                   "--entrypoint", "/hello", "np-build-smoke:latest"], timeout=120)
                arm_result["build_capability"] = {"ok": "np-build-ok" in built.stdout,
                                                  "output": built.stdout.strip()[-500:],
                                                  "log_tail": (build.stdout + build.stderr)[-500:]}
            except Exception as exc:
                arm_result["build_capability"] = {"ok": False, "error": str(exc)}
            # stopped restart and persisted data
            volume = f"np-smoke-vol-{arm}"
            engine.sh(["volume", "rm", "-f", volume], check=False, timeout=60)
            engine.sh(["volume", "create", volume], timeout=60)
            engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                       "--entrypoint", "/bin/sh", "-v", f"{volume}:/data", image_ref(),
                       "-c", "printf keep > /data/keep"], timeout=120)
            engine.sh(["rm", "-f", f"np-smoke-{arm}"], check=False, timeout=60)
            stopped = stop_engine(engine)
            restart_s, restart_identity = restart_measured(engine)
            persisted = engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                                   "--entrypoint", "/bin/sh", "-v", f"{volume}:/data", image_ref(),
                                   "-c", "cat /data/keep"], timeout=120).stdout.strip()
            if persisted != "keep":
                raise ValueError(f"{arm} persisted volume data mismatch: {persisted!r}")
            arm_result["restart"] = {"stop_s": stopped["elapsed_s"], "restart_s": restart_s,
                                     "identity": restart_identity,
                                     "persisted_data": persisted,
                                     "image_after_restart": verify_image_content(
                                         engine, pins_dir, pins, root)}
            # CTRS-250 bind identity: delete/recreate and rename/recreate host paths.
            # Studio's shared VM mounts only the isolated HOME at the same path, so
            # every host bind fixture lives under each arm's scratch HOME.
            arm_home = Path(engine.env()["HOME"])
            bind_base = arm_home / "bind-identity"
            bind_base.mkdir(parents=True, exist_ok=True)
            failures_bind = []
            for index in range(args.bind_cycles):
                for mode in ("recreate", "rename"):
                    host = bind_base / f"case-{index}-{mode}"
                    shutil.rmtree(host, ignore_errors=True)
                    host.mkdir(parents=True)
                    (host / "spec.json").write_text('{"version": 1}')
                    if mode == "rename":
                        old = bind_base / f"case-{index}-{mode}-old"
                        shutil.rmtree(old, ignore_errors=True)
                        host.rename(old)
                        host.mkdir(parents=True)
                    if index == 0 and mode == "recreate":
                        (host / "spec.json").write_text('{"version": 1}')
                    else:
                        (host / "spec.json").write_text('{"version": 2}')
                    time.sleep(0.02 if index < 10 else 0.01)
                    cp = engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                                    "--entrypoint", "/bin/sh", "-v", f"{host}:/in:ro", image_ref(),
                                    "-c", "cat /in/spec.json"], timeout=60, check=False)
                    expected = '{"version": 1}' if (index == 0 and mode == "recreate") else '{"version": 2}'
                    if cp.returncode != 0 or cp.stdout.strip() != expected:
                        failures_bind.append({"index": index, "mode": mode,
                                              "returncode": cp.returncode,
                                              "stdout": cp.stdout.strip()[:200],
                                              "stderr": cp.stderr.strip()[:200]})
            arm_result["bind_identity"] = {"cycles": args.bind_cycles, "modes": 2,
                                           "failures": failures_bind,
                                           "ok": not failures_bind}
            # CTRS-251 GNU tar directory identity on a host bind
            tar_image = args.tar_image
            if not tar_image and isinstance(pins.get("tar_image"), dict):
                tar_pin = pins["tar_image"]
                engine.sh(["load", "-i", str(pins_dir / tar_pin["archive_path"])], timeout=600)
                loaded = json.loads(engine.sh(["image", "inspect", tar_pin["reference"]], timeout=60).stdout)[0]
                if loaded.get("RootFS", {}).get("Layers") != tar_pin["layer_diff_ids"]:
                    raise ValueError("GNU tar fixture image diff IDs differ from pins")
                tar_image = tar_pin["reference"]
            if tar_image:
                tar_result = {"image": tar_image}
                host = Path(engine.env()["HOME"]) / "tar-bind"
                host.mkdir(parents=True, exist_ok=True)
                work_tar = host.parent / "tar-fixture.tar"
                with tarfile.open(work_tar, "w") as tf:
                    for dirname in ("arch/arm64/tools", "arch/powerpc/configs"):
                        info = tarfile.TarInfo(dirname)
                        info.type = tarfile.DIRTYPE
                        info.mode = 0o755
                        tf.addfile(info)
                        child = tarfile.TarInfo(f"{dirname}/file.txt")
                        payload = b"np-tar-ok\n"
                        child.size = len(payload)
                        tf.addfile(child, fileobj=__import__("io").BytesIO(payload))
                cp = engine.sh(["run", "--rm", "--network", "none", "--pull", "never",
                                "--entrypoint", "/bin/sh", "-v", f"{host}:/work",
                                "-v", f"{work_tar}:/fixture.tar:ro", tar_image,
                                "-c", "tar --version | head -1; tar xf /fixture.tar -C /work && "
                                      "test -f /work/arch/arm64/tools/file.txt && "
                                      "stat -c '%a' /work/arch/arm64/tools"], timeout=120,
                               check=False)
                tar_result.update({"returncode": cp.returncode,
                                   "stdout": cp.stdout.strip()[-500:],
                                   "stderr": cp.stderr.strip()[-500:],
                                   "ok": cp.returncode == 0})
                arm_result["tar_correctness"] = tar_result
            else:
                arm_result["tar_correctness"] = {
                    "ok": None, "skipped": "pass --tar-image with a pinned arm64 GNU tar image"}
            engine.sh(["volume", "rm", "-f", volume], check=False, timeout=60)
            engine.sh(["rmi", "-f", "np-build-smoke:latest"], check=False, timeout=60)
            arm_result["ok"] = arm_result["bind_identity"]["ok"]
            if not arm_result["ok"]:
                failures.append(f"{arm}: bind identity failed")
        except Exception as exc:
            arm_result["ok"] = False
            arm_result["error"] = str(exc)
            failures.append(f"{arm}: {exc}")
        finally:
            try:
                engine.stop()
            except Exception:
                pass
            if not args.keep_roots:
                cleanup_root(arm, root)
        results["arms"][arm] = arm_result
    results["ok"] = not failures
    results["failures"] = failures
    (out_dir / "smoke.json").write_text(json.dumps(results, indent=2) + "\n")
    print(json.dumps({"ok": results["ok"], "failures": failures,
                      "out": str(out_dir / "smoke.json")}, indent=2))
    return 0 if results["ok"] else 1


def warm_arm(runner, arm: str, run_id: str, root: Path, resource_lane: str,
             pins_dir: Path, pins: dict) -> object:
    engine = new_engine(runner, arm, run_id, root, resource_lane)
    engine.ensure_up()
    endpoint_identity(engine)
    load_image(engine, pins_dir, pins)
    run_container_probe(engine, "np-warm")
    return engine


def bench(runner, pins_dir: Path, pins: dict, out_dir: Path, args) -> int:
    out_dir.mkdir(parents=True, exist_ok=True)
    ok_pre, pre = gate("pre", out_dir)
    if not ok_pre:
        print(json.dumps({"ok": False, "refused": "perf-gate-ready failed before scoring",
                          "gate": pre.get("stdout", ""), "out": str(out_dir)}, indent=2))
        return 2
    host = host_facts()
    (out_dir / "host.json").write_text(json.dumps(host, indent=2) + "\n")
    cells = [c.strip() for c in args.cells.split(",") if c.strip()]
    raw_path = out_dir / "raw.jsonl"
    samples = []
    failures = []

    def record(sample: dict) -> None:
        samples.append(sample)
        with raw_path.open("a") as out:
            out.write(json.dumps(sample) + "\n")

    warm_roots = {}
    warm_engines = {}
    try:
        if any(cell in ("warm-lifecycle", "idle", "stopped-restart") for cell in cells):
            for arm in ARMS:
                root = short_root(f"{arm[:2]}-warm-")
                warm_roots[arm] = root
                warm_engines[arm] = warm_arm(runner, arm, args.run_id, root,
                                             args.resource_lane, pins_dir, pins)
        for cell in cells:
            for pair in range(1, args.pairs + 1):
                order = ARMS if pair % 2 == 1 else ARMS[::-1]
                per_pair = {}
                for slot, arm in enumerate(order):
                    sample = {"utc_start": utcnow(), "cell": cell, "pair": pair,
                              "arm": arm, "slot": slot, "cohort": args.resource_lane}
                    try:
                        if cell == "fresh-root":
                            root = short_root(f"{arm[:2]}-fresh-")
                            engine = new_engine(runner, arm, args.run_id, root,
                                                args.resource_lane)
                            t0 = monotonic()
                            engine.ensure_up()
                            identity = endpoint_identity(engine)
                            wall = monotonic() - t0
                            sample.update({"metrics": {"ready_s": wall},
                                           "identity": identity,
                                           "processes": process_resources(engine)["processes"],
                                           "correctness": {"ok": True, "identity": True}})
                            engine.stop()
                            if not args.keep_roots:
                                cleanup_root(arm, root)
                        elif cell == "stopped-restart":
                            engine = warm_engines[arm]
                            endpoint_identity(engine)
                            stop_engine(engine)
                            wall, identity = restart_measured(engine)
                            verify_image_content(engine, pins_dir, pins, warm_roots[arm])
                            sample.update({"metrics": {"restart_s": wall},
                                           "identity": identity,
                                           "correctness": {"ok": True, "persisted_image": True}})
                        elif cell == "warm-lifecycle":
                            engine = warm_engines[arm]
                            endpoint_identity(engine)
                            result = warm_lifecycle(engine, f"np-wl-{arm}-{pair}")
                            sample.update({"metrics": result,
                                           "identity": endpoint_identity(engine),
                                           "correctness": {"ok": result["ok"]}})
                        elif cell == "idle":
                            engine = warm_engines[arm]
                            endpoint_identity(engine)
                            before = process_resources(engine)
                            t0 = monotonic()
                            time.sleep(args.idle_seconds)
                            after = process_resources(engine)
                            window = monotonic() - t0
                            cpu = None
                            if before.get("cpu_seconds") is not None and after.get("cpu_seconds") is not None:
                                cpu = (after["cpu_seconds"] - before["cpu_seconds"]) / window
                            if engine.name == "smol-studio":
                                paths = [engine.studio.smolvm_data, engine.studio.home,
                                         engine.studio.docker_config]
                            else:
                                paths = [engine.dir / "data", engine.dir / "state"]
                            allocated = disk_bytes(paths)
                            st = os.statvfs(REPO)
                            t_wake = monotonic()
                            result = warm_lifecycle(engine, f"np-idle-{arm}-{pair}", repeats=1)
                            wake = monotonic() - t_wake
                            sample.update({"metrics": {
                                "idle_window_s": window, "idle_cpu_cores": cpu,
                                "idle_footprint_bytes": after.get("footprint_bytes"),
                                "allocated_disk_bytes": allocated,
                                "host_free_bytes": st.f_bavail * st.f_frsize,
                                "wake_total_s": wake, "wake_start_s": result["start_s"],
                                "wake_exec_s": result["exec_s"]},
                                "identity": endpoint_identity(engine),
                                "processes": after.get("processes"),
                                "correctness": {"ok": result["ok"]}})
                        else:
                            raise ValueError(f"unknown cell {cell!r}")
                    except Exception as exc:
                        sample["correctness"] = {"ok": False, "error": str(exc)}
                        failures.append(f"{cell} pair {pair} {arm}: {exc}")
                    sample["utc_end"] = utcnow()
                    record(sample)
                    per_pair[arm] = sample
                # pair gate check: resource budgets must be comparable for scoring
                if any(s["correctness"].get("ok") is not True for s in per_pair.values()):
                    continue
                if args.resource_lane == "matched":
                    left_i = per_pair.get("ctrs", {}).get("identity", {})
                    right_i = per_pair.get("smol-studio", {}).get("identity", {})
                    lc, rc = left_i.get("NCPU"), right_i.get("NCPU")
                    lm, rm = left_i.get("MemTotal"), right_i.get("MemTotal")
                    if lc != rc or not lm or not rm or max(lm, rm) / min(lm, rm) > 1.01:
                        record({"utc": utcnow(), "cell": cell, "pair": pair,
                                "type": "resource_mismatch", "ctrs": left_i,
                                "studio": right_i})
                        continue
                left = per_pair.get("ctrs", {}).get("metrics", {})
                right = per_pair.get("smol-studio", {}).get("metrics", {})
                for key in left.keys() & right.keys():
                    if isinstance(left[key], (int, float)) and isinstance(right[key], (int, float)) and \
                            left[key] > 0 and right[key] > 0:
                        sample_ratio = left[key] / right[key]
                        record({"utc": utcnow(), "cell": cell, "pair": pair,
                                "type": "paired_ratio", "metric": key,
                                "ratio_ctrs_over_studio": sample_ratio,
                                "identity_check": True})
    finally:
        for arm, engine in warm_engines.items():
            try:
                engine.stop()
            except Exception:
                pass
            if not args.keep_roots:
                cleanup_root(arm, warm_roots[arm])
    ok_post, post = gate("post", out_dir)
    summary = summarize(samples, cells, args, ok_pre and ok_post)
    (out_dir / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    (out_dir / "summary.md").write_text(render(summary) + "\n")
    print(json.dumps({"ok": all(x["assessment"] != "invalid" for x in summary["cells"]),
                      "out": str(out_dir), "post_gate": ok_post, "failures": failures},
                     indent=2))
    return 0 if ok_post and not failures else 1


def summarize(samples: list[dict], cells: list[str], args, gates_ok: bool) -> dict:
    output = {"utc": utcnow(), "cohort": args.resource_lane, "pairs": args.pairs,
              "gates_ok": gates_ok, "cells": []}
    ratio_samples = [s for s in samples if s.get("type") == "paired_ratio"]
    for cell in cells:
        entry = {"cell": cell, "metrics": {}, "assessment": "invalid"}
        for metric in sorted({s["metric"] for s in ratio_samples if s["cell"] == cell}):
            pairs = [s for s in ratio_samples if s["cell"] == cell and s["metric"] == metric]
            ratios = [s["ratio_ctrs_over_studio"] for s in pairs]
            left_values = []
            right_values = []
            for s in samples:
                if s.get("cell") == cell and s.get("type") is None and s.get("correctness", {}).get("ok"):
                    val = s.get("metrics", {}).get(metric)
                    if isinstance(val, (int, float)):
                        (left_values if s["arm"] == "ctrs" else right_values).append(val)
            low, high = reporting.bootstrap_ci(ratios) if len(ratios) >= 2 else (math.nan, math.nan)
            assessment = (reporting.classify(len(ratios), low, high)
                          if gates_ok and len(ratios) >= 10 else ("pilot" if len(ratios) < 10 else "unscored"))
            entry["metrics"][metric] = {
                "pairs": len(ratios),
                "ctrs_median": statistics.median(left_values) if left_values else None,
                "studio_median": statistics.median(right_values) if right_values else None,
                "ratio_median_ctrs_over_studio": statistics.median(ratios) if ratios else None,
                "ratio_ci95": [low, high] if len(ratios) >= 2 else None,
                "assessment": assessment,
            }
        if entry["metrics"]:
            entry["assessment"] = "measured" if gates_ok else "unscored-busy-host"
        output["cells"].append(entry)
    return output


def render(summary: dict) -> str:
    lines = [f"# Smol Studio headless shootout ({summary['cohort']}, {summary['utc']})", "",
             f"Pairs: {summary['pairs']}; perf-gate-ready pre/post ok: {summary['gates_ok']}",
             "", "| Cell | Metric | Pairs | ctrs median | Studio median | ctrs/Studio | 95% CI | Assessment |",
             "| --- | --- | ---: | ---: | ---: | ---: | --- | --- |"]
    for cell in summary["cells"]:
        for metric, values in cell["metrics"].items():
            ci = values["ratio_ci95"]
            ci_text = f"{ci[0]:.3f}-{ci[1]:.3f}" if ci and math.isfinite(ci[0]) else "n/a"
            ratio = values["ratio_median_ctrs_over_studio"]
            lines.append(
                f"| {cell['cell']} | {metric} | {values['pairs']} | "
                f"{values['ctrs_median']:.6g} | {values['studio_median']:.6g} | "
                f"{ratio:.3f}× | {ci_text} | {values['assessment']} |"
                if ratio is not None else
                f"| {cell['cell']} | {metric} | {values['pairs']} | n/a | n/a | n/a | n/a | {values['assessment']} |")
    return "\n".join(lines) + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="command", required=True)
    p = sub.add_parser("pins")
    p.add_argument("--dir", type=Path, default=None)
    p.add_argument("--fetch", action="store_true")
    p = sub.add_parser("host-facts")
    p = sub.add_parser("smoke")
    p.add_argument("--pins-dir", type=Path, default=None)
    p.add_argument("--out", type=Path, default=None)
    p.add_argument("--bind-cycles", type=int, default=15)
    p.add_argument("--tar-image", default=os.environ.get("NP_TAR_IMAGE"))
    p.add_argument("--keep-roots", action="store_true")
    p = sub.add_parser("bench")
    p.add_argument("--pins-dir", type=Path, default=None)
    p.add_argument("--out", type=Path, default=None)
    p.add_argument("--cohort", dest="resource_lane", choices=("installed-default", "matched"),
                   default="installed-default")
    p.add_argument("--pairs", type=int, default=10)
    p.add_argument("--cells", default="fresh-root,stopped-restart,warm-lifecycle,idle")
    p.add_argument("--idle-seconds", type=float, default=30.0)
    p.add_argument("--keep-roots", action="store_true")
    args = ap.parse_args()
    if args.command == "pins":
        root = args.dir or smol_studio.pins_dir_from_env()
        receipt = smol_studio.fetch_pins(root) if args.fetch else smol_studio.verify_pins(root)
        print(json.dumps(receipt, indent=2))
        return 0 if receipt["ok"] else 1
    if args.command == "host-facts":
        print(json.dumps(host_facts(), indent=2))
        return 0
    runner, pins, pins_dir = configure(args.pins_dir)
    verification = smol_studio.verify_pins(pins_dir, pins)
    if not verification["ok"]:
        print(json.dumps(verification, indent=2))
        return 1
    run_id = time.strftime("%Y%m%dT%H%M%S")
    args.run_id = run_id
    out_dir = args.out or (DEFAULT_OUT / run_id)
    out_dir.mkdir(parents=True, exist_ok=True)
    if args.command == "smoke":
        return smoke(runner, pins_dir, pins, out_dir, args)
    if args.command == "bench":
        return bench(runner, pins_dir, pins, out_dir, args)
    return 2


if __name__ == "__main__":
    sys.exit(main())
