"""Runs a command RUNS times on a terminal of 31 rows and 97 columns.

    tty_size.py RUNS COMMAND...

COMMAND is a docker CLI run or exec with -t of `stty size`, so the CLI
sends the engine this terminal's size. Prints how many runs printed
"31 97" out of RUNS, then each run that did not and what it printed.
"""

import fcntl
import os
import pty
import select
import struct
import sys
import termios

ROWS, COLS = 31, 97


def run_once(argv: list[str]) -> str:
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp(argv[0], argv)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    out = b""
    try:
        while select.select([fd], [], [], 60)[0]:
            chunk = os.read(fd, 4096)
            if not chunk:
                break
            out += chunk
    except OSError:
        pass
    finally:
        os.waitpid(pid, 0)
        os.close(fd)
    return out.decode(errors="replace").replace("\r", "").strip()


def main() -> int:
    runs, argv = int(sys.argv[1]), sys.argv[2:]
    want = f"{ROWS} {COLS}"
    wrong = [(i, got) for i in range(runs) if (got := run_once(argv)) != want]
    print(f"{runs - len(wrong)}/{runs}")
    for i, got in wrong:
        print(f"run {i}: {got!r}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
