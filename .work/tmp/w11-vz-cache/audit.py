from collections import Counter
import hashlib
import json
import statistics
import sys
from pathlib import Path

from mixed_resources import summarize

work = Path(".work/tmp/w11-vz-cache")
seed = Counter((f"item-{index}", hashlib.md5(str(index).encode()).hexdigest()) for index in range(1, 501))
initramfs = "fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87"
kernel = "19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f"

def read(path):
    return json.loads(path.read_text())

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

for mode in (sys.argv[1:] or ["cached", "uncached"]):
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
    assert [proc["executable"]["sha256"] for proc in ownership if proc["role"] == "daemon"] == [digest(work / mode / "ctrs")]
    assert {asset["sha256"] for proc in ownership if proc["role"] == "vm" for asset in proc["boot_assets"]} == {
        kernel, initramfs,
    }
    growth = trial["resources"]["cycle_growth"]
    observations = growth["observations"]
    assert len(cycles) == len(observations)
    assert growth["minimum_coverage_met"]
    directory = result / "ctrs"
    seen_writes = 0
    retained_identity = None
    disk_identity = None
    unique_allocations = []
    per_cycle_footprint = []

    expected_roles = {(proc["pid"], proc["kernel_start_identity"], proc["comm"]): proc["role"]
                      for proc in ownership}
    assert len(expected_roles) == 2
    for index, cycle in enumerate(cycles):
        assert cycle["exact_state"]
        folder = directory / f"cycle-{index}"
        file, = observations[index]["allocation"]["files"]
        identity = file["device"], file["inode"]
        if disk_identity is None:
            disk_identity = identity
        assert disk_identity == identity
        assert Path(file["path"]).resolve() == (work / f"engine-{mode}/data/vm/data.img").resolve()
        unique_allocations.append(file["allocated_bytes"] == file["exclusive_allocated_bytes"])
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
        interval = observations[index]["interval"]
        samples = [json.loads(line) for line in (folder / "resource-interval.jsonl").read_text().splitlines()]
        assert len(samples) == interval["sample_count"]
        footprints = []
        for sample in samples:
            assert sample["ownership_verified"] and not sample["ownership_errors"]
            keyed = {(proc["pid"], proc["kernel_start_identity"], proc["comm"]): proc["footprint_bytes"]
                     for proc in sample["procs"]}
            assert keyed.keys() == expected_roles.keys()
            by_role = {expected_roles[identity]: size for identity, size in keyed.items()}
            footprints.append(tuple(by_role[role] for role in ("daemon", "vm")))
        ordered = sorted(footprints, key=sum)
        mid = len(ordered) // 2
        middle = ordered[mid:mid + 1] if len(ordered) % 2 else ordered[mid - 1:mid + 1]
        by_role = [statistics.mean(members) for members in zip(*middle, strict=True)]
        assert sum(by_role) == interval["steady_phys_footprint_bytes"]
        per_cycle_footprint.append(by_role)
    print(mode, result.name, "trials_sha256", digest(trial_file))
    print("exact_cycles", len(cycles), "api", 5000 * len(cycles), "exact_writes", seen_writes,
          "queue", 200 * len(cycles), "artifacts", 400 * len(cycles), "build_jobs", 16 * len(cycles))
    print("binary", digest(work / mode / "ctrs"), "ordinary_equals_private", unique_allocations)
    for label, end_index in (("first_six", 5), ("all", len(cycles) - 1)):
        print(label)
        print("daemon_vm_footprint_first", per_cycle_footprint[0], "final", per_cycle_footprint[end_index])
        at = observations[:end_index + 1]
        metrics = summarize(growth["plan"], at)
        for key in ("active_disk_allocation", "physical_footprint", "file_descriptors"):
            print(key, {name: metrics[key][name] for name in (
                "growth_status", "post_warmup_growth", "return_status",
                "return_difference", "final_return_difference")})
        phases = [trial["resources"]["phases"][f"cycle_{index}_mixed_work"] for index in range(end_index + 1)]

        clean_cpu = [phase["cpu_seconds"] for phase in phases[1:] if not phase["errors"]]
        walls = [phase["operation_wall_seconds"] for phase in phases[1:] if not phase["errors"]]
        print("mixed_work_wall_s", min(walls), statistics.median(walls), max(walls))
        print("mixed_work_cpu_observations", len(clean_cpu), "median", statistics.median(clean_cpu))
