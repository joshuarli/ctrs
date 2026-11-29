import os
import subprocess
import sys
import time
import uuid

docker = ["docker"]
suffix = uuid.uuid4().hex[:12]
source = "cs-archive-source-" + suffix
client = "cs-archive-client-" + suffix


def run(*args, timeout=30):
    return subprocess.run(docker + list(args), capture_output=True, text=True, timeout=timeout, check=True).stdout.strip()


try:
    run("run", "-d", "--name", source, "alpine:3.23", "sh", "-c", "truncate -s 536870912 /file; exec sleep 300", timeout=120)
    run("exec", source, "test", "-f", "/file")
    run("run", "-d", "--name", client, "-v", os.environ["CTRS_SOCKET"] + ":/var/run/docker.sock", "--entrypoint", "sh", "docker:29.5.2-cli", "-c", f"set -o pipefail; docker cp {source}:/file - | (sleep 20; wc -c)", timeout=120)
    time.sleep(2)
    if run("inspect", "-f", "{{.State.Running}}", client) != "true":
        raise RuntimeError("copy client exited before the concurrent exec")
    run("exec", source, "true", timeout=10)
    status = run("wait", client, timeout=120)
    count = int(run("logs", client))
    if status != "0" or count <= 536870912:
        raise RuntimeError(f"copy exit {status}, archive bytes {count}")
    print("exec answered and copy completed")
except (subprocess.SubprocessError, OSError, ValueError, RuntimeError) as error:
    print(error, file=sys.stderr)
    sys.exit(1)
finally:
    for name in (client, source):
        try:
            subprocess.run(docker + ["rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
        except subprocess.TimeoutExpired:
            pass
