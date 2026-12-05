import os
import subprocess
import sys
import uuid

suffix = uuid.uuid4().hex[:12]
client = "cs-stdin-client-" + suffix
sizes = (65536, 1048576, 8388608)
rounds = 3
names = [f"cs-stdin-{suffix}-{size}-{i}" for size in sizes for i in range(rounds)]
script = "\n".join(
    f"head -c {size} /dev/zero | timeout -s KILL 20 docker run --rm -i --name {name} alpine:3.23 wc -c || echo 'no end of {size} bytes'"
    for name, size in zip(names, [size for size in sizes for _ in range(rounds)])
)


def docker(*args: str, timeout: float = 30) -> str:
    return subprocess.run(["docker", *args], capture_output=True, text=True, timeout=timeout, check=True).stdout.strip()


try:
    out = docker("run", "--rm", "--name", client, "-v", os.environ["CTRS_SOCKET"] + ":/var/run/docker.sock", "--entrypoint", "sh", "docker:29.5.2-cli", "-c", script, timeout=300)
    counts = out.splitlines()
    want = [str(size) for size in sizes for _ in range(rounds)]
    ended = sum(got == expected for got, expected in zip(counts, want))
    print(f"stdin ended {ended} of {len(want)}")
    if counts != want:
        print("\n".join(counts), file=sys.stderr)
except (subprocess.SubprocessError, OSError) as error:
    print(error, file=sys.stderr)
    sys.exit(1)
finally:
    for name in (client, *names):
        try:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10)
        except subprocess.TimeoutExpired:
            pass
