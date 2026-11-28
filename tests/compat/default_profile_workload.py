"""An ordinary workload that Docker's default seccomp profile allows."""

import os
import socket
import subprocess

os.mkdir("/tmp/d")
socket.socket().close()
subprocess.run(["true"], check=True)
print("ok")
