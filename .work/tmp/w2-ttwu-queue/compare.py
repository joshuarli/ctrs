import json
import os
from pathlib import Path
import secrets
import shutil
import statistics
import sys

import diagnostic_signals
import reporting
import runner


LIMITS = {"cpu_seconds_per_success": .95, "p99_ms": 1.03, "seconds_per_success": 1.03}
KERNELS = ("stock", "no-queue")
IPI_TYPES = {"IPI0": "Rescheduling interrupts", "IPI1": "Function call interrupts"}
OPERATIONS = 20_000
MEMORY_CEILING = 8 * 1024**3


def save(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def counts(resources):
    snapshot = resources["guest_kernel_counters"]
    before, after = (snapshot[x]["interrupts"] for x in ("before", "after"))
    deltas = {}
    for key, description in IPI_TYPES.items():
        delta = after[key]["total"] - before[key]["total"]
        if (min(delta, before[key]["total"], after[key]["total"]) < 0
                or before[key]["description"] != description or after[key]["description"] != description
                or snapshot["delta"]["interrupts"][key] != delta):
            raise ValueError(f"unexpected guest IPI counter: {key}")
        deltas[key] = delta
    return deltas


def require_kernel(row, context):
    recorded = {item["role"]: item for item in row["running_identity"]["required_processes"]}
    outputs = context.provenance["build_outputs"]
    if recorded["daemon"]["executable"]["sha256"] != outputs["ctrs_binary_sha256"]:
        raise ValueError("the running ctrs binary changed")
    boot = {Path(item["path"]).name: item["sha256"] for item in recorded["vm"]["boot_assets"]}
    if boot != {"Image": outputs["guest_kernel_sha256"], "initramfs.cpio": outputs["guest_initramfs_sha256"]}:
        raise ValueError("the running guest kernel or initramfs changed")


def main(root, logs, private, binary):
    runner.WORK = private
    runner.RESULTS = root / ".work/native-perf/results"
    runner.HOLD = root / ".work/tmp/hold"
    runner.HOLDS = root / ".work/tmp/holds"
    runner.CTRS_BIN = binary
    runner.DOCKER = runner.find_docker()
    diagnostic_signals.install_cleanup_signals()
    result = runner.RESULTS / ("w2-ttwu-queue-" + secrets.token_hex(5))
    result.mkdir()
    contexts = {}
    for mode in KERNELS:
        os.environ["CTRS_GUEST_DIR"] = str(logs / "out" / mode)
        ctx = runner.RunContext(result.name + "-" + mode)
        ctx.resource_lane = "installed-default"
        ctx.design = "kernel-comparison"
        directory = private / mode
        runner.clone_warm_engine(directory, source=root / ".work/native-perf/engines/ctrs-warm")
        ctx.engines["ctrs"] = runner.Engine("ctrs", ctx.run_id, fresh_dir=directory,
                                            resource_lane=ctx.resource_lane)
        contexts[mode] = ctx
    save(result / "plan.json", {"operations": OPERATIONS, "concurrency": 8, "pairs": 3,
                                "upper_limits": LIMITS,
                                "mode_sources": {mode: ctx.provenance for mode, ctx in contexts.items()},
                                "builder_packages_sha256": runner.sha256_file(logs / "out/packages.txt")})
    print("results:", result, flush=True)
    pairs = []
    for pair in range(1, 4):
        if shutil.disk_usage(root).free < 16 * 1024**3:
            raise ValueError("W2 queue comparison reached the system disk floor")
        runner.wait_for_quiet_host(4., 900.)
        order = KERNELS if pair % 2 else KERNELS[::-1]
        rows = {}
        for index, mode in enumerate(order):
            ctx = contexts[mode]
            engine = ctx.engines["ctrs"]
            os.environ["CTRS_GUEST_DIR"] = str(logs / "out" / mode)
            try:
                row = runner.run_one(ctx, "ctrs", "W2", "warm", pair_id=pair, order_index=index,
                                     keep_warm=True, slot="ctrs", concurrency=8, duration=20.,
                                     write_ratio=.3, seed=7 + 10 * pair,
                                     operations=OPERATIONS, client_location="guest")
                if engine.proc is None or engine.proc.poll() is not None:
                    raise RuntimeError("expected an owned running W2 daemon")
                require_kernel(row, ctx)
                metrics = row["metrics"]
                accounting = row["cpu_accounting"]
                if accounting.get("complete") is not True or accounting.get("nat_connections") != 0:
                    raise ValueError(f"incomplete host CPU coverage: {accounting}")
                if (not row["correctness"]["ok"] or row["validation_errors"]
                        or not row["correctness"]["checks"]["fixed_work_complete"]
                        or metrics["requests_ok"] != OPERATIONS or reporting.host_contended(row)):
                    raise ValueError(f"invalid exact W2 leg: {row['trial_id']}")
                info = runner.safe_engine_info(engine, memory_candidate=True) or {}
                if info.get("ncpu") != 9 or info.get("vm_memory_ceiling_bytes") != MEMORY_CEILING:
                    raise ValueError(f"unexpected W2 guest resource settings: {info}")
                interrupt = counts(row["resources"])
                rows[mode] = {
                    "trial": row["trial_id"], "inputs": row["paired_inputs"],
                    "guest_memory_bytes": info["mem_total_bytes"],
                    "cpu_seconds_per_success": metrics["cpu_seconds_per_success"],
                    "p99_ms": metrics["p99_ms"],
                    "seconds_per_success": metrics["wall_seconds"] / OPERATIONS,
                    "ipi0_per_success": interrupt["IPI0"] / OPERATIONS,
                    "ipi1_per_success": interrupt["IPI1"] / OPERATIONS,
                    "ipi0_and_ipi1_per_success": sum(interrupt.values()) / OPERATIONS,
                }
                print(f"pair {pair} {mode}: {OPERATIONS} exact operations", flush=True)
            finally:
                engine.stop()
        if rows["stock"]["inputs"] != rows["no-queue"]["inputs"]:
            raise ValueError("W2 paired image and client receipts differ")
        if abs(rows["stock"]["guest_memory_bytes"] - rows["no-queue"]["guest_memory_bytes"]) > MEMORY_CEILING // 100:
            raise ValueError("W2 guest visible-memory difference exceeds 1% of the ceiling")
        ratios = {key: rows["no-queue"][key] / rows["stock"][key] for key in LIMITS}
        pairs.append({"pair": pair, "legs": rows, "ratios": ratios})
        save(result / "pairs.json", pairs)
    medians = {key: statistics.median(pair["ratios"][key] for pair in pairs) for key in LIMITS}
    summary = {"complete_pairs": len(pairs), "paired_medians": medians,
               "screen_met": all(value <= LIMITS[key] for key, value in medians.items())}
    save(result / "summary.json", summary)
    print(json.dumps(summary, sort_keys=True), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(*map(Path, sys.argv[1:])))
