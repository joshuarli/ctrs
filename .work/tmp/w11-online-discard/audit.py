from collections import Counter
import hashlib
import json
import statistics
import sys
from pathlib import Path

from mixed_resources import summarize

work = Path(".work/tmp/w11-online-discard")
seed = Counter((f"item-{index}", hashlib.md5(str(index).encode()).hexdigest()) for index in range(1, 501))
boot = {
    "stock": "7169b9f31b5afa289cb88a9f0079faec7a9d2b20e23a327aa60af7cea11bb64c",
    "discard": "c231a7d10244a1692009c4c7b88f1da73d1c43d6e8fdb6e8c2aafb82d3fe55b1",
}
host_binary = "10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17"
kernel = "19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f"

def read(path):
    return json.loads(path.read_text())

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

for mode in (sys.argv[1:] or ["stock", "discard"]):
    log = (work / f"leg-{mode}.log").read_text().splitlines()
    line, = [line for line in log if line.startswith("RESULTS ")]
    result = Path(line.removeprefix("RESULTS "))
    assert read(result / "driver-result.json") == {"status": "passed", "cleanup_errors": [], "error": None}
    trial_file = result / "trials.jsonl"
    trial = read(trial_file)
    assert trial["correctness"]["ok"] and not trial["validation_errors"]
    cycles = trial["cycles"]
    assert len(cycles) >= 6
    ownership = trial["running_identity"]["required_processes"]
    assert [proc["executable"]["sha256"] for proc in ownership if proc["role"] == "daemon"] == [host_binary]
    assert {asset["sha256"] for proc in ownership if proc["role"] == "vm" for asset in proc["boot_assets"]} == {
        kernel, boot[mode],
    }
    growth = trial["resources"]["cycle_growth"]
    observations = growth["observations"]
    assert len(cycles) == len(observations)
    assert growth["minimum_coverage_met"]
    directory = result / "ctrs"
    seen_writes = 0
    retained_identity = None
    cycle_modes = []
    unique_allocations = []
    for index, cycle in enumerate(cycles):
        assert cycle["exact_state"]
        folder = directory / f"cycle-{index}"
        state = read(folder / "discard-observation.json")
        assert state["mode"] == mode and digest(work / "observe.py") == state["observer_sha256"]
        (_, (fs, source, mount_options)), = state["mount"]
        assert (fs, source) == ("ext4", "/dev/vda")
        assert ("discard" in mount_options.split(",")) == (mode == "discard")
        file, = observations[index]["allocation"]["files"]
        assert (file["device"], file["inode"]) == (state["host_device"], state["host_inode"])
        unique_allocations.append(file["allocated_bytes"] == file["exclusive_allocated_bytes"])
        cycle_modes.append(state["vda_stat"])
        raw_writes = read(folder / "acknowledged-writes.json")
        writes = Counter((write["name"], write["payload"]) for write in raw_writes)
        assert sum(writes.values()) == len(writes) == len(raw_writes)
        assert Counter(map(tuple, read(folder / "persisted-items.json"))) == seed + writes
        assert Counter(map(tuple, read(folder / "explicitly-deleted-items.json"))) == writes
        assert Counter(map(tuple, read(folder / "retained-items.json"))) == seed
        seen_writes += len(writes)
        load = read(folder / "load.json")
        assert load["reads_ok"] + load["writes_ok"] == 5000 and load["writes_ok"] == len(writes)
        assert load["errors"] == 0
        queue = read(folder / "queue.json")
        assert queue["correctness"]["ok"] and queue["metrics"]["jobs"] == 200 and queue["metrics"]["artifacts"] == 400
        jobs = read(folder / "build-jobs.json")
        assert len(jobs) == 16 and all(job["error"] is None and job["cleanup_error"] is None for job in jobs)
        if retained_identity is None:
            retained_identity = read(folder / "service-lifecycle.json")
        assert read(folder / "service-lifecycle.json") == retained_identity
        assert read(folder / "resource-observation.json") == observations[index]
    print(mode, result.name, "trials_sha256", digest(trial_file))
    print("exact_cycles", len(cycles), "api", 5000 * len(cycles), "exact_writes", seen_writes,
          "queue", 200 * len(cycles), "artifacts", 400 * len(cycles), "build_jobs", 16 * len(cycles))
    print("ordinary_equals_private", unique_allocations)
    for label, end_index in (("first_six", 5), ("all", len(cycles) - 1)):
        print(label)
        print("discard_ops_end", cycle_modes[end_index][11], "discard_sectors_end", cycle_modes[end_index][13])
        at = observations[:end_index + 1]
        metrics = summarize(growth["plan"], at)
        for key in ("active_disk_allocation", "physical_footprint", "file_descriptors"):
            print(key, {name: metrics[key][name] for name in (
                "growth_status", "post_warmup_growth", "return_status",
                "return_difference", "final_return_difference")})
        phases = [trial["resources"]["phases"][f"cycle_{index}_mixed_work"] for index in range(end_index + 1)]
        clean_cpu = [phase["cpu_seconds"] for phase in phases[1:] if not phase["errors"]]
        print("mixed_work_cpu_observations", len(clean_cpu), "median", statistics.median(clean_cpu))
