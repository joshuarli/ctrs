from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import re
import secrets
import shutil
import sys
import time

import diagnostic_signals
import reporting
import runner
import workspace


PHASES = ("install", workspace.INSTALL_VERIFICATION)


def sample(engine, record):
    name = "w12-" + hashlib.sha256(record["trial_id"].encode()).hexdigest()[:16]
    inspected, = json.loads(engine.sh(["inspect", name], timeout=20).stdout)
    identity = inspected["Id"]
    if (not re.fullmatch(r"[a-f0-9]{64}", identity)
            or inspected["Config"]["Labels"].get("dev.ctrs.campaign.run") != record["run_id"]
            or not inspected["State"]["Running"]):
        raise ValueError("W12 application container identity is unverified")
    before = time.monotonic()
    stats = engine.docker_json(f"/containers/{identity}/stats?stream=false&one-shot=true", background=True)
    after = time.monotonic()
    if not stats or stats.get("id") != identity:
        raise ValueError("W12 one-shot stats did not identify the same workload container")
    usage = stats["cpu_stats"]["cpu_usage"]
    total = usage["total_usage"]
    if type(total) is not int or total <= 0:
        raise ValueError("W12 workload CPU counter is unavailable")
    return {"id": identity, "start": inspected["State"]["StartedAt"],
            "engine_read": stats["read"], "begin_monotonic": before,
            "end_monotonic": after, "usage": usage}


def main(root, binary, private, logs):
    diagnostic_signals.install_cleanup_signals()
    runner.WORK = private
    runner.RESULTS = root / ".work/native-perf/results"
    runner.HOLD = root / ".work/tmp/hold"
    runner.HOLDS = root / ".work/tmp/holds"
    runner.CTRS_BIN = binary
    runner.DOCKER = runner.find_docker()
    workspace.INPUTS = root / ".work/tmp"
    phase = runner.resource_phase
    run = "w12-container-cpu-" + secrets.token_hex(5)
    ctx = runner.RunContext(run)
    ctx.resource_lane = "installed-default"
    ctx.design = "container-cpu-attribution"
    ctx.provenance["driver_sha256"] = runner.sha256_file(Path(__file__))
    evidence = ctx.results_dir
    print("results:", evidence, flush=True)

    @contextmanager
    def observed(engine, record, section):
        if section not in PHASES:
            with phase(engine, record, section):
                yield
            return
        initial = sample(engine, record)
        with phase(engine, record, section):
            yield
        final = sample(engine, record)
        if (initial["id"], initial["start"]) != (final["id"], final["start"]):
            raise ValueError("W12 workload container changed during CPU collection")
        growth = final["usage"]["total_usage"] - initial["usage"]["total_usage"]
        if growth <= 0:
            raise ValueError("W12 container CPU did not increase during the phase")
        record["resources"].setdefault("container_cpu", {})[section] = {
            "before": initial, "after": final, "container_cpu_seconds": growth / 1e9,
        }

    runner.resource_phase = observed
    try:
        for pair, order in enumerate((("ctrs", "orbstack"), ("orbstack", "ctrs")), 1):
            if shutil.disk_usage(root).free < 16 * 1024**3:
                raise ValueError("W12 stopped at the system disk floor")
            runner.wait_for_quiet_host(4., 900.)
            for index, name in enumerate(order):
                row = runner.run_one(ctx, name, "W12", "warm", pair_id=pair,
                                     order_index=index, keep_warm=True, slot=name, layout="full-bind")
                if (not row["correctness"]["ok"] or row["validation_errors"]
                        or reporting.host_contended(row)):
                    raise ValueError(f"W12 attribution leg failed: {row['trial_id']}: {row['validation_errors']}")
                if row["resources"]["engine"]["ncpu"] != 9:
                    raise ValueError("W12 guest CPU allocation changed")
                if name == "ctrs" and row["cpu_accounting"] != {"complete": True, "nat_connections": 0}:
                    raise ValueError("W12 ctrs coverage unexpectedly includes host NAT")
                samples = {}
                for section in PHASES:
                    cpu = row["resources"]["phases"][section]
                    guest = row["resources"]["container_cpu"][section]["container_cpu_seconds"]
                    host = cpu["cpu_seconds"]
                    if cpu["errors"] or type(host) not in (int, float) or host <= 0:
                        raise ValueError(f"invalid W12 engine/container CPU boundary: {cpu}")
                    samples[section] = {"container_cpu_s": guest, "engine_cpu_s": host,
                                        "outside_container_cpu_s": host - guest,
                                        "seconds": cpu["operation_wall_seconds"]}
                result = {"pair": pair, "engine": name, "trial": row["trial_id"], "phases": samples}
                with (logs / "comparison.jsonl").open("a") as output:
                    output.write(json.dumps(result) + "\n")
                print(json.dumps(result), flush=True)
    finally:
        runner.resource_phase = phase
        for engine in ctx.engines.values():
            engine.stop()
    return 0


if __name__ == "__main__":
    raise SystemExit(main(*map(Path, sys.argv[1:])))
