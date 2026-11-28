import json
from pathlib import Path
import re
import secrets
import shutil
import time
import tomllib

import diagnostic_signals
import ownership
import runner

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
root = Path(__file__).resolve().parent
runner.CTRS_BIN = root / "ctrs"
binary_hash = runner.sha256_file(runner.CTRS_BIN)
assert binary_hash == "1ffca1e0fe28228bcaa5800a2b3db5cb9ad9bbd14b8360fa7647363554fbb6f5"
boot_hashes = {
    "19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f",
    "fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87",
}
stores = runner.REPO / ".work/tmp/w6mc.aLDWC3/engines"
engine_roots = {8192: stores / "ctrs-warm", 5632: stores / "ctrs-candidate-20261122T231355-5652"}
paths = {mode: directory / "data/vm/data.img" for mode, directory in engine_roots.items()}
assert all(path.is_file() and not path.is_symlink() for path in paths.values())
run_id = "w6-upload-work-" + secrets.token_hex(3)
result = runner.RESULTS / run_id
result.mkdir()
print(result, flush=True)
source = runner.ensure_pinned_source(runner.W6_ZLIB_SOURCE, runner.W6_DIR)
expected = tomllib.loads((runner.BENCH / "assets.lock").read_text())["artifacts"]["w6"]["zlib"]
image = "gcc:14.2.0-bookworm@sha256:b99b86a28812b1e6453a231a947dc43d76fe192788a12f344a9b568bf9f5d24c"
engine_list = {mode: runner.Engine("ctrs", run_id, fresh_dir=directory,
                                  resource_lane="installed-default",
                                  config_overrides={"CTRS_MEMORY_MIB": str(mode)})
               for mode, directory in engine_roots.items()}


def resources(engine, mode):
    info = runner.safe_engine_info(engine, memory_candidate=True)
    if (info["ncpu"], info["vm_memory_ceiling_bytes"], info["vm_oom_kills"]) != (9, mode << 20, 0):
        raise ValueError(f"invalid guest envelope: {info}")
    return info


def trial(mode, pair, output):
    engine = engine_list[mode]
    if shutil.disk_usage(runner.REPO).free < 16 * 1024**3:
        raise ValueError("W6 operating disk floor")
    engine.ensure_up()
    if engine.proc is None or engine.proc.poll() is not None:
        raise ValueError("W6 requires a daemon started for the private stores")
    image_info, = json.loads(engine.sh(["image", "inspect", image]).stdout)
    assert image_info["Architecture"] == "arm64" and image.split("@", 1)[1] in " ".join(image_info["RepoDigests"])
    runner.wake_vm(engine)
    running = ownership.discover(engine.name, Path(engine.socket.removeprefix("unix://")), engine.dir)
    owned = running["required_processes"]
    if ([p["executable"]["sha256"] for p in owned if p["role"] == "daemon"] != [binary_hash] or
        {a["sha256"] for p in owned if p["role"] == "vm" for a in p["boot_assets"]} != boot_hashes):
        raise ValueError("running engine binary or boot assets differ")
    before = resources(engine, mode)
    work = result / f"{pair}-{mode}"
    work.mkdir()
    dockerfile = work / "Dockerfile"
    shutil.copyfile(runner.W6_DIR / "Dockerfile", dockerfile)
    shutil.copyfile(source, work / runner.W6_ZLIB_SOURCE["file"])
    (work / "stamp.txt").write_text(f"{run_id}-{pair}\n")
    command = dockerfile.read_text().strip().splitlines()[-1]
    tag = "npw6/upload-diag:" + run_id.removeprefix("w6-upload-work-") + "-" + f"{pair}-{mode}"
    log = engine.dir / "daemon.log"
    offset = log.stat().st_size
    start = time.monotonic_ns()
    build = engine.sh(runner.build_args(engine, "default", [
        "--no-cache", "--progress=rawjson", "--platform", "linux/arm64",
        "-t", tag, "-f", str(dockerfile), str(work),
    ]), timeout=120, check=False)
    elapsed = time.monotonic_ns() - start
    (work / "build.stderr").write_text(build.stderr)
    if build.returncode:
        raise ValueError(f"zlib build failed at {mode} MiB")
    try:
        compile_vertex = runner._buildkit_vertex(build.stderr, command, cached=False)
        logs = []
        with log.open("rb") as handle:
            handle.seek(offset)
            for raw in handle:
                if match := re.search(rb"w6_upload (finish|patch|direct)((?: [0-9]+)+)\s*$", raw):
                    kind, values = match.groups()
                    logs.append({"method":kind.decode("ascii"), "values":[int(value) for value in values.split()]})
        assert logs
        actual = engine.sh(["run", "--rm", "--network", "none", tag, "sha256sum", "/src/libz.a"]).stdout.split()[0]
        if actual != expected:
            raise ValueError("zlib archive differs from frozen hash")
        row = {"pair":pair, "ceiling_mib":mode, "elapsed_ns":elapsed, "image_id":image_info["Id"],
               "artifact":actual, "compile":compile_vertex, "upload_events":logs, "before":before,
               "after":resources(engine, mode), "running_identity":running}
        print(json.dumps(row), file=output, flush=True)
        print(pair, mode, len(logs), "upload events and exact archive", flush=True)
    finally:
        engine.sh(["image", "rm", tag], timeout=30)


try:
    with (result / "checks.jsonl").open("x") as output:
        for pair in range(1, 6):
            modes = (8192, 5632) if pair % 2 else (5632, 8192)
            for mode in modes:
                trial(mode, pair, output)
finally:
    for engine in engine_list.values():
        engine.stop()
(result / "complete.json").write_text('{"status":"passed","zlib_archives":10}\n')
