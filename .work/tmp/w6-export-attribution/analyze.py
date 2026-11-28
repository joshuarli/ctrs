import calendar
from collections import defaultdict
from datetime import datetime
import json
from pathlib import Path
import statistics
import sys

from reporting import bootstrap_ci

CEILINGS = (8192 << 20, 5632 << 20)
PHASES = ("frontend", "compile_test", "export", "uncovered")
STEPS = ("exporting layers", "pushing layers", "pushing manifest for ")
ARTIFACT = ("fcfbf31a7d309a79dba362d75310ead3eafc35d984248a197f5cfbd2dce09c3f",
            "6b6ba12f2f7ed1e8c7ebe08480e408394c8e66aebec862a10494fb2dc415914b")


def stamp(value):
    whole, fraction = value.removesuffix("Z").split(".")
    wall = datetime.fromisoformat(whole)
    return calendar.timegm(wall.timetuple()) * 1_000_000_000 + int(fraction.ljust(9, "0"))


def interval(item):
    return stamp(item["started"]), stamp(item["completed"])


def measure(root, record, name):
    trial = record["trial_id"].removeprefix(record["run_id"] + "-")
    directory = root / "trials" / trial
    phase = record["resources"]["phases"][f"build_{name}"]
    assert not phase["errors"]
    wall_ns = round(phase["operation_wall_seconds"] * 1e9)
    assert round(phase["operation_wall_seconds"], 3) == record["metrics"][f"build_{name}_s"]
    exercised = json.loads((directory / (name + "-build-compile.json")).read_text())
    compile_begin, compile_end = interval(exercised)
    assert not exercised.get("cached")
    events = [json.loads(line) for line in (directory / (name + "-build.stderr")).read_text().splitlines()
              if line.startswith("{")]
    vertices = [event for packet in events for event in packet.get("vertexes", [])
                if event.get("started") and event.get("completed")]
    matching = [event for event in vertices if event["digest"] == exercised["digest"]]
    assert matching and any(interval(event) == (compile_begin, compile_end) for event in matching)
    begin = min(stamp(event["started"]) for event in vertices)
    export = sorted({interval(event) for event in vertices if event["name"] == "exporting to image"})
    assert len(export) == 2 and export[0][1] <= export[1][0]
    export_begin = export[0][0]
    export_end = export[-1][1]
    assert begin <= compile_begin < compile_end <= export_begin < export_end
    values = (compile_begin - begin, compile_end - compile_begin, export_end - export_begin)
    uncovered = wall_ns - sum(values)
    assert uncovered >= 0
    statuses = [status for packet in events for status in packet.get("statuses", [])
                if status.get("started") and status.get("completed")]
    steps = {}
    for label in STEPS:
        windows = {interval(status) for status in statuses if status["id"].startswith(label)}
        (start, end), = windows
        assert export_begin <= start <= end <= export_end
        steps[label.strip()] = (end - start) / 1e9
    return {"wall": wall_ns / 1e9, **{key: value / 1e9 for key, value in zip(PHASES, (*values, uncovered), strict=True)}, **steps}


def compare(root):
    records = [json.loads(line) for line in (root / "trials.jsonl").read_text().splitlines()]
    assert len(records) == 20
    data = defaultdict(dict)
    for record in records:
        assert record["case"] == "W6" and record["engine"] == "ctrs" and record["correctness"]["ok"]
        assert not record["validation_errors"]
        assert record["metrics"]["cache_mode"] == "no-cache-base-images-retained"
        assert (record["metrics"]["artifact_rust_sha256"], record["metrics"]["artifact_zlib_sha256"]) == ARTIFACT
        info = record["resources"]["engine"]
        assert info["ncpu"] == 9 and info["vm_oom_kills"] == 0
        ceiling = info["vm_memory_ceiling_bytes"]
        assert ceiling in CEILINGS and ceiling not in data[record["pair_id"]]
        samples = {name: measure(root, record, name) for name in ("rust", "zlib")}
        data[record["pair_id"]][ceiling] = {"trial_id":record["trial_id"], "build": samples}
    assert set(data) == set(range(1, 11))
    return [{"run_id":root.name, "pair_id":pair, "stock":row[CEILINGS[0]], "candidate":row[CEILINGS[1]]}
            for pair, row in sorted(data.items())]


output = []
for arg in sys.argv[1:]:
    root = Path(arg)
    rows = compare(root)
    output.extend(rows)
    print(root.name)
    for key in ("wall", *PHASES, *(label.strip() for label in STEPS)):
        stock = [row["stock"]["build"]["zlib"][key] for row in rows]
        candidate = [row["candidate"]["build"]["zlib"][key] for row in rows]
        delta = [b-a for a,b in zip(stock, candidate, strict=True)]
        ratios = [b/a for a,b in zip(stock, candidate, strict=True)]
        print(key, statistics.median(stock), statistics.median(candidate), statistics.median(delta),
              min(delta), max(delta), bootstrap_ci(ratios))
    for row in rows:
        a, b = [row[key]["build"]["zlib"] for key in ("stock", "candidate")]
        print(row["pair_id"], {key: round(b[key]-a[key], 6) for key in a})
Path(".work/tmp/w6-export-attribution/pairs.jsonl").write_text(
    "".join(json.dumps(row, sort_keys=True) + "\n" for row in output))
