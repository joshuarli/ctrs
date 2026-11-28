import json
from pathlib import Path
import secrets
import subprocess
import sys
import time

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
run_id = "w13-guest-bridge-" + secrets.token_hex(3)
result_dir = runner.RESULTS / run_id
result_dir.mkdir()
print(result_dir, flush=True)
label = "dev.ctrs.campaign.run=" + run_id
network = run_id + "-net"
library = "/tmp/w13-receiver.so"
tool = "/tmp/w13-native.py"
inputs = {"native.py": tool, "receive.so": library}
input_hashes = {key: runner.sha256_file(root / key) for key in inputs}
artifact = "/w13/artifact.bin"
streams = 4
part = (1 << 30) // streams


def work(engine_name, directions, output):
    engine = runner.Engine(engine_name, run_id, fresh_dir=warm, resource_lane="installed-default")
    containers = []
    network_id = None
    command = ["python3", tool]
    environment = ["-e", "W13_RECEIVER_DYLIB=" + library]
    try:
        engine.ensure_up()
        if engine_name == "ctrs" and (engine.proc is None or engine.proc.poll() is not None):
            raise ValueError("ctrs bridge diagnostic requires an owned daemon")
        image, image_pin = runner.pinned_api_image(engine)
        network_id = engine.sh(["network", "create", "--label", label, network]).stdout.strip()
        for role in ("server", "client"):
            name = run_id + "-" + role
            container = engine.sh(["run", "-d", "--pull=never", "--network", network, "--name", name,
                                   "--tmpfs", "/w13:rw,size=2g", "--label", label, "--entrypoint",
                                   "python3", image, "-c", "import time; time.sleep(300)"]).stdout.strip()
            containers.append((name, container))
            for local, remote in inputs.items():
                engine.sh(["cp", str(root / local), name + ":" + remote])
                found = engine.sh(["exec", name, "sha256sum", remote]).stdout.split()[0]
                if found != input_hashes[local]:
                    raise ValueError("the copied native tool differs")
        server, client = [name for name, _ in containers]
        info = runner.safe_engine_info(engine)
        if not info or info["ncpu"] != 9:
            raise ValueError("require nine disclosed guest vCPUs")
        details = {"engine": engine_name, "server_version": engine.server_version(),
                   "image": image_pin, "resources": info, "input_hashes": input_hashes}
        if engine_name == "ctrs":
            identity = ownership.discover(engine.name, Path(engine.socket.removeprefix("unix://")), engine.dir)
            procs = identity["required_processes"]
            if ([p["executable"]["sha256"] for p in procs if p["role"] == "daemon"] != [host_sha] or
                {a["sha256"] for p in procs if p["role"] == "vm" for a in p["boot_assets"]} != boot_hashes):
                raise ValueError("running ctrs kernel, initrd or binary differs")
            details["owned_processes"] = procs
        (result_dir / (engine_name + "-identity.json")).write_text(json.dumps(details, indent=2) + "\n")

        def prepare(name):
            return engine.sh(["exec", *environment, name, *command,
                              "prepare", artifact, str(part)]).stdout.strip()

        digest = prepare(server)
        if len(digest) != 64 or prepare(client) != digest:
            raise ValueError("bridge artifact digests differ")

        def single(direction, source, destination, bind, address):
            port = str(runner.free_port())
            receipt = "/w13/" + secrets.token_hex(6) + ".json"
            launch = [runner.DOCKER, "exec", *environment, source, *command, "server",
                      bind, port, direction, str(streams), artifact, str(part), digest, receipt]
            proc = subprocess.Popen(launch, env=engine.env(), stdout=subprocess.DEVNULL,
                                    stderr=subprocess.PIPE, text=True)
            try:
                time.sleep(1)
                if proc.poll() is not None:
                    raise RuntimeError("guest transfer server exited early: " + proc.communicate()[1])
                payload = json.loads(engine.sh(["exec", *environment, destination, *command, "client",
                                                address, port, direction, str(streams), artifact,
                                                str(part), digest], timeout=120).stdout)
                _, error = proc.communicate(timeout=120)
                if proc.returncode:
                    raise RuntimeError("guest transfer server failed: " + error)
                stored = json.loads(engine.sh(["exec", source, "cat", receipt], timeout=30).stdout)
                result = transfer.transfer_result(payload, stored, direction, streams, part, digest)
                if not result["ok"] or result["verified_bytes"] != 1 << 30:
                    raise ValueError("bridge result failed exact byte or digest verification")
                return result
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
                proc.stderr.close()

        for direction in directions:
            capacity = single(direction, server, server, "127.0.0.1", "127.0.0.1")
            path = [single(direction, server, client, "0.0.0.0", server) for trial in range(3)]
            flags = [transfer.tool_limited(attempt["goodput_bytes_per_second"], 0,
                                          capacity["goodput_bytes_per_second"], "container-to-container")
                     for attempt in path]
            row = {"engine": engine_name, "direction": direction, "streams": streams, "digest": digest,
                   "input_hashes": input_hashes, "capacity": capacity, "attempts": path, "tool_limited": flags}
            print(json.dumps(row), file=output, flush=True)
            print(engine_name, direction, "3 exact path transfers", "limited flags", flags, flush=True)
    finally:
        cleanup_errors = []
        for name, container in reversed(containers):
            try:
                match, = json.loads(engine.sh(["inspect", container], timeout=30).stdout)
                if match["Config"]["Labels"].get("dev.ctrs.campaign.run") != run_id or match["Name"] != "/" + name:
                    raise ValueError("refusing to remove a container without the owned label")
                engine.sh(["rm", "-f", container], timeout=30)
            except Exception as error:
                cleanup_errors.append(repr(error))
        if network_id is not None:
            try:
                match, = json.loads(engine.sh(["network", "inspect", network_id], timeout=30).stdout)
                if match["Labels"].get("dev.ctrs.campaign.run") != run_id or match["Name"] != network:
                    raise ValueError("refusing to remove a network without the owned label")
                engine.sh(["network", "rm", network_id], timeout=30)
            except Exception as error:
                cleanup_errors.append(repr(error))
        try:
            engine.stop()
        finally:
            if cleanup_errors:
                raise RuntimeError("; ".join(cleanup_errors))


with (result_dir / "admission.jsonl").open("x") as output:
    work("ctrs", ("upload", "download"), output)
    work("orbstack", ("download", "upload"), output)
(result_dir / "complete.json").write_text('{"status":"passed","exact_transfers":16}\n')
