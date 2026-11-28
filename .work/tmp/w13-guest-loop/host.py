import json
from pathlib import Path
import secrets
import subprocess
import sys

import diagnostic_signals
import ownership
import runner
import transfer

diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / ".work/wt/mac-layer-release/target/release/ctrs"
host_sha = "10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17"
boot_hashes = {
    "19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f",
    "fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87",
}
assert runner.sha256_file(runner.CTRS_BIN) == host_sha
root = Path(__file__).resolve().parent
source_store, = [line.removeprefix("Isolated runtime store: ") for line in
                 (runner.REPO / ".work/tmp/mac-layer-release/run.log").read_text().splitlines()
                 if line.startswith("Isolated runtime store: ")]
warm = Path(source_store) / "engines/ctrs-warm"
assert warm.is_dir()
run_id = "w13-guest-loop-" + secrets.token_hex(3)
result_dir = runner.RESULTS / run_id
result_dir.mkdir()
print(result_dir, flush=True)
label = "dev.ctrs.campaign.run=" + run_id
inputs = {"guest.py": "w13-driver.py", "baseline.py": "w13-baseline.py",
          "native.py": "w13-native.py", "receive.so": "w13-receiver.so"}
input_hashes = {key: runner.sha256_file(root / key) for key in inputs}


def work(engine_name, group, first, last, output):
    engine = runner.Engine(engine_name, run_id, fresh_dir=warm, resource_lane="installed-default")
    name = run_id + "-" + group
    container_id = None
    try:
        engine.ensure_up()
        if engine_name == "ctrs" and (engine.proc is None or engine.proc.poll() is not None):
            raise ValueError("ctrs control requires an owned daemon")
        image, image_pin = runner.pinned_api_image(engine)
        container_id = engine.sh(["run", "-d", "--pull=never", "--network", "none",
                                  "--tmpfs", "/w13:rw,size=2g", "--name", name, "--label", label,
                                  "--entrypoint", "python3", image, "-c", "import time; time.sleep(1800)"]).stdout.strip()
        for local, remote in inputs.items():
            path = "/tmp/" + remote
            engine.sh(["cp", str(root / local), name + ":" + path])
            actual = engine.sh(["exec", name, "sha256sum", path]).stdout.split()[0]
            if actual != input_hashes[local]:
                raise ValueError(f"{local} differed after Docker cp")
        info = runner.safe_engine_info(engine)
        if not info or info["ncpu"] != 9:
            raise ValueError(f"guest does not disclose nine vCPUs: {info}")
        details = {"engine": engine_name, "engine_server_version": engine.server_version(),
                   "image": image_pin, "resources": info, "input_hashes": input_hashes}
        if engine_name == "ctrs":
            daemon = ownership.discover(engine.name, Path(engine.socket.removeprefix("unix://")), engine.dir)
            procs = daemon["required_processes"]
            if ([p["executable"]["sha256"] for p in procs if p["role"] == "daemon"] != [host_sha] or
                {a["sha256"] for p in procs if p["role"] == "vm" for a in p["boot_assets"]} != boot_hashes):
                raise ValueError("running ctrs kernel, initrd or binary differs")
            details["owned_processes"] = procs
        (result_dir / (group + "-identity.json")).write_text(json.dumps(details, indent=2) + "\n")
        guest = engine.sh(["exec", name, "python3", "-u", "/tmp/w13-driver.py",
                           str(first), str(last)], timeout=180)
        (result_dir / (group + "-guest.jsonl")).write_text(guest.stdout)
        count = 0
        for line in guest.stdout.splitlines():
            trial = json.loads(line)
            variant = trial["variant"]
            if (trial["library_sha256"] != input_hashes["receive.so"] or
                trial["tool_sha256"] != input_hashes[variant + ".py"] or
                trial["arch"] != "aarch64" or trial["size_bytes"] != 1 << 30):
                raise ValueError("wrong guest tool or workload")
            streams = trial["streams"]
            verified = transfer.transfer_result(trial.pop("client"), trial.pop("server"),
                                                trial["direction"], streams, (1 << 30) // streams, trial["digest"])
            if not verified["ok"] or verified["verified_bytes"] != 1 << 30:
                raise ValueError("W13 guest integrity check failed")
            row = {"engine": engine_name, **trial, "verified": verified}
            print(json.dumps(row), file=output, flush=True)
            count += 1
        if count != (last - first + 1) * 8:
            raise ValueError("guest control did not complete its fixed schedule")
        print(group, count, "exact 1 GiB transfers", flush=True)
    finally:
        try:
            if container_id is not None:
                match, = json.loads(engine.sh(["inspect", container_id], timeout=30).stdout)
                if match["Config"]["Labels"].get("dev.ctrs.campaign.run") != run_id or match["Name"] != "/" + name:
                    raise ValueError("refusing to remove an unowned guest control")
                engine.sh(["rm", "-f", container_id], timeout=30)
        finally:
            engine.stop()


with (result_dir / "controls.jsonl").open("x") as output:
    work("ctrs", "ctrs-first", 1, 2, output)
    work("orbstack", "orbstack", 1, 5, output)
    work("ctrs", "ctrs-last", 3, 5, output)
(result_dir / "complete.json").write_text('{"status":"passed","exact_transfers":80}\n')
