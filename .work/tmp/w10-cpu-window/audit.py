import collections
import hashlib
import json
import statistics
import sys
from pathlib import Path

sys.path.insert(0, "bench/native")
from reporting import bootstrap_ci
from recovery_trace import classify_failures, verify_persisted_items, workload_metrics

def rows(path):
    return [json.loads(line) for line in path.read_text().splitlines()]

def identity(proc):
    return proc["pid"], proc["kernel_start_identity"], proc["comm"]

def snapshot(sample):
    result = {identity(proc): proc for proc in sample["procs"]}
    assert len(result) == len(sample["procs"])
    return result

def delta(before, after):
    assert before.keys() == after.keys()
    result = {}
    for key in before:
        elapsed = after[key]["cputime_s"] - before[key]["cputime_s"]
        assert elapsed >= 0
        result[key] = elapsed
    return result

def bracket(samples, start, end):
    before = [sample for sample in samples if all(
        proc["ended_monotonic"] <= start for proc in sample.values()
    )][-1]
    after = [sample for sample in samples if all(
        proc["started_monotonic"] >= end for proc in sample.values()
    )][0]
    return delta(before, after), min(
        proc["started_monotonic"] for proc in before.values()
    ), max(proc["ended_monotonic"] for proc in after.values())

def examine(trial):
    phase = trial["resources"]["phases"]["recovery_workload"]
    before, after = snapshot(phase["before"]), snapshot(phase["after"])
    assert not phase["errors"]
    total = sum(delta(before, after).values())
    assert abs(total - phase["cpu_seconds"]) <= 1e-6
    assert trial["metrics"]["unexpected_errors"] == 0
    assert trial["metrics"]["requests_ok"] > 0
    assert trial["resources"]["ownership_verified"] is True
    run = Path(".work/native-perf/results") / trial["run_id"]
    folder = run / "trials" / trial["trial_id"].removeprefix(trial["run_id"] + "-")
    timeline = json.loads((folder / "timeline.json").read_text())
    kill = timeline["kill_command_begin_ns"] / 1e9
    start = timeline["start_command_begin_ns"] / 1e9
    first_read = timeline["first_success_ns"] / 1e9
    assert phase["operation_started_monotonic"] < kill < start < first_read
    assert first_read < phase["operation_ended_monotonic"]
    assert abs(first_read - start - trial["metrics"]["recovery_s"]) < 1e-9
    samples = []
    for raw in rows(folder / "resources.jsonl"):
        if not raw["ownership_verified"] or raw["ownership_errors"]:
            continue
        processes = snapshot(raw)
        if processes.keys() == before.keys():
            samples.append(processes)
    assert samples
    metrics = trial["metrics"]
    attempts = rows(folder / "attempts.jsonl")
    load = [attempt for attempt in attempts if attempt["scope"] == "load"]
    assert len(load) + sum(a["scope"] == "readiness" for a in attempts) == len(attempts)
    successful = [attempt for attempt in load if attempt["ok"] is True]
    assert len(successful) == metrics["requests_ok"]
    failed = classify_failures(attempts, timeline["kill_command_begin_ns"], timeline["first_success_ns"])
    assert not failed["unexpected_errors"] and failed["host_client_valid"]
    assert len(failed["expected_outage_errors"]) == metrics["expected_outage_errors"]
    writes = [attempt["write"] for attempt in successful if attempt["kind"] == "write"]
    uncertain = [attempt["write"] for attempt in failed["expected_outage_errors"] if attempt["kind"] == "write"]
    assert len(writes) == metrics["acknowledged_writes"]
    persisted = json.loads((folder / "persisted-items.json").read_text())
    assert verify_persisted_items(persisted, writes, uncertain) == metrics["persisted_uncertain_writes"]
    assert workload_metrics(load, timeline["kill_command_begin_ns"], timeline["first_success_ns"],
                            require_reads=True, require_writes=True)["recovered_requests_ok"] == metrics["recovered_requests_ok"]

    def steady(left, right):
        window = [sample for sample in samples if all(
            left <= proc["started_monotonic"] <= proc["ended_monotonic"] <= right
            for proc in sample.values()
        )]
        before, after = window[0], window[-1]
        outer_first = round(min(p["started_monotonic"] for p in before.values()) * 1e9)
        outer_last = round(max(p["ended_monotonic"] for p in after.values()) * 1e9)
        inner_first = round(max(p["ended_monotonic"] for p in before.values()) * 1e9)
        inner_last = round(min(p["started_monotonic"] for p in after.values()) * 1e9)
        completed = [a for a in successful if inner_first <= a["ended_ns"] < inner_last]
        envelope = [a for a in successful if outer_first <= a["ended_ns"] < outer_last]
        assert len(completed) > 1000 and {a["kind"] for a in completed} == {"read", "write"}
        return {"cpu": sum(delta(before, after).values()), "min_completions": len(completed),
                "max_completions": len(envelope), "span_s": (inner_last - inner_first) / 1e9}

    common = {
        "total": total, "requests": len(successful), "acknowledged_writes": len(writes),
        "pre_outage": steady(phase["operation_started_monotonic"] + 1, kill - 0.5),
        "post_recovery": steady(first_read + 1, phase["operation_ended_monotonic"] - 1),
    }
    if trial["engine"] == "orbstack":
        return common
    startup, startup_before, startup_after = bracket(samples, start, first_read)
    whole, whole_before, whole_after = bracket(samples, kill, first_read)
    assert phase["operation_started_monotonic"] < whole_before <= kill
    assert first_read <= whole_after < phase["operation_ended_monotonic"]
    assert startup_after == whole_after
    assert whole_before <= startup_before <= start
    return {
        **common,
        "kill_to_first_exact_upper_cpu": sum(whole.values()),
        "restart_to_first_exact_upper_cpu": sum(startup.values()),
        "kill_to_restart_max_before_margin": kill - whole_before,
        "restart_max_before_margin": start - startup_before,
        "first_exact_max_after_margin": whole_after - first_read,
        "kill_to_first_exact_upper_daemon_cpu": sum(
            value for key, value in whole.items() if "Virtualization.VirtualMachine" not in key[2]
        ),
    }

all_results = []
for run_id in sys.argv[1:]:
    raw_file = Path(".work/native-perf/results") / run_id / "trials.jsonl"
    data = rows(raw_file)
    pairs = collections.defaultdict(dict)
    for trial in data:
        assert trial["run_id"] == run_id and trial["case"] == "W10"
        assert trial["metrics"]["interrupt_service"] == "api"
        assert not trial["validation_errors"]
        pair = pairs[trial["pair_id"]]
        assert trial["engine"] not in pair
        pair[trial["engine"]] = examine(trial)
    assert len(pairs) == 10
    for key, pair in pairs.items():
        assert pair.keys() == {"ctrs", "orbstack"}
        a, b = pair["ctrs"], pair["orbstack"]
        base = b["total"] / b["requests"]
        a["observed_ratio"] = (a["total"] / a["requests"]) / base
        for prefix in ("kill", "restart"):
            a[f"zero_{prefix}_to_first_ratio"] = (
                (a["total"] - a[f"{prefix}_to_first_exact_upper_cpu"]) / a["requests"]
            ) / base
        for phase in ("pre_outage", "post_recovery"):
            x, y = a[phase], b[phase]
            a[f"{phase}_ratio_lower"] = (x["cpu"] / x["max_completions"]) / (y["cpu"] / y["min_completions"])
            a[f"{phase}_ratio_upper"] = (x["cpu"] / x["min_completions"]) / (y["cpu"] / y["max_completions"])
        all_results.append({"run_id": run_id, "pair_id": key, **pair})
    print(run_id, hashlib.sha256(raw_file.read_bytes()).hexdigest())
    for metric in next(iter(pairs.values()))["ctrs"]:
        values = [pair["ctrs"][metric] for pair in pairs.values()]
        if not isinstance(values[0], dict):
            print(metric, statistics.median(values), min(values), max(values), bootstrap_ci(values))
    for engine in ("ctrs", "orbstack"):
        for phase in ("pre_outage", "post_recovery"):
            cells = [pair[engine][phase] for pair in pairs.values()]
            print(engine, phase, "all min completions", sum(cell["min_completions"] for cell in cells),
                  "span range", min(cell["span_s"] for cell in cells), max(cell["span_s"] for cell in cells))
output = Path(".work/tmp/w10-cpu-window/results.jsonl")
output.write_text("".join(json.dumps(row, sort_keys=True) + "\n" for row in all_results))
print("derived sha256", hashlib.sha256(output.read_bytes()).hexdigest())
