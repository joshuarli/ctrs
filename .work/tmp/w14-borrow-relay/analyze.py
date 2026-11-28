from collections import defaultdict
import json
from pathlib import Path
from statistics import median
import sys

from reporting import bootstrap_ci

path = Path(sys.argv[1])
rows = [json.loads(line) for line in path.read_text().splitlines()]
bucket = defaultdict(dict)
total = {"stock": {}, "candidate": {}}
for probe in rows:
    [row] = [json.loads(line) for line in Path(probe["trial_jsonl"]).read_text().splitlines()]
    engine = row["engine"]
    assert engine == probe["engine"] == "ctrs" and probe["backlog"] == 128 and not probe["errors"]
    variant = probe["variant"]
    assert variant in total
    assert row["correctness"]["ok"] and probe["rejection"] is None
    assert row["correctness"]["checks"] == {"results_exact": True, "no_leaked_sessions": True,
                                           "owned_cleanup": True}
    assert row["workload_params"]["server_backlog"] == 128
    metrics = row["metrics"]
    assert metrics["successes"] == metrics["expected_successes"] == 3200
    assert metrics["leaked_sessions"] == 0 and not any(metrics["errors"].values())
    assert len(metrics["clients"]) == 32
    assert len({client["id"] for client in metrics["clients"]}) == 32
    assert all(client["successes"] == len(client["latencies_ms"]) == 100 and not client["errors"]
               for client in metrics["clients"])
    assert probe["at_least_900_ms"] == sum(ms >= 900 for client in metrics["clients"]
                                         for ms in client["latencies_ms"])
    assert not any(probe["tcp"]["delta"].values())
    assert probe["tcp"]["before"]["namespace"] == probe["tcp"]["after"]["namespace"]
    phase = row["resources"]["phases"]["lifecycle"]
    assert phase["cpu_seconds"] > 0 and not phase["errors"]
    values = {key: metrics[key] for key in ("completion_seconds", "latency_p50_ms",
                                            "latency_p95_ms", "latency_p99_ms", "cleanup_latency_ms")}
    values["cpu_s_per_success"] = phase["cpu_seconds"] / metrics["successes"]
    values["physical_footprint"] = row["resources"]["peak_phys_footprint_bytes"]
    assert all(value > 0 for value in values.values())
    total[variant].setdefault("at_least_900", []).append(probe["at_least_900_ms"])
    assert variant not in bucket[probe["pair"]]
    bucket[probe["pair"]][variant] = (row["paired_inputs"], values)
    if engine == "ctrs":
        routes = probe["tcp"]["published_relays"]
        assert sum(routes.values()) == 3200 and row["cpu_accounting"]["complete"] is False
        for label, amount in routes.items():
            total[variant].setdefault(label, []).append(amount)
        processes = probe["tcp"]["running_identity"]["required_processes"]
        binary = next(proc["executable"]["sha256"] for proc in processes if proc["role"] == "daemon")
        import hashlib
        expected = hashlib.sha256((path.parent / variant / "ctrs").read_bytes()).hexdigest()
        assert binary == expected == row["provenance"]["build_outputs"]["ctrs_binary_sha256"]
        roles = {proc["pid"]: (proc["role"], proc["kernel_start_identity"]) for proc in processes}
        before = {proc["pid"]: proc for proc in phase["before"]["procs"]}
        after = {proc["pid"]: proc for proc in phase["after"]["procs"]}
        assert before.keys() == after.keys() == roles.keys()
        sums = {}
        for pid, (role, identity) in roles.items():
            assert before[pid]["kernel_start_identity"] == after[pid]["kernel_start_identity"] == identity
            sums[role] = after[pid]["cputime_s"] - before[pid]["cputime_s"]
        assert abs(sum(sums.values()) - phase["cpu_seconds"]) <= 1e-6
        for role, cpu in sums.items():
            total[variant].setdefault(role + "_cpu_seconds", []).append(cpu)
pairs = list(bucket.values())
assert len(pairs) == 5 and all(pair.keys() == {"stock", "candidate"} for pair in pairs)
assert len({json.dumps(data[0], sort_keys=True) for pair in pairs for data in pair.values()}) == 1
metrics = pairs[0]["stock"][1]
for key in metrics:
    candidate = [pair["candidate"][1][key] for pair in pairs]
    stock = [pair["stock"][1][key] for pair in pairs]
    ratios = [left / right for left, right in zip(candidate, stock, strict=True)]
    print(key, median(stock), median(candidate), median(ratios), bootstrap_ci(ratios), min(ratios), max(ratios))
print(json.dumps(total))
