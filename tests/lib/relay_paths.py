"""Published-connection counts from `GET /ctrs/relays`, as path deltas.

usage: relay_paths.py BEFORE AFTER MODE

BEFORE and AFTER are the three numbers `tests/e2e.sh` reads from the
endpoint before and after its published-port section (NAT legs, the VM's NAT
network, the vsock fallback). MODE is `counted` — every connection the
section made must be on one of those three paths — or `no-nat-legs`, the
same with `CTRS_TEST_NO_NAT_LEGS` set, which leaves the engine no NAT path at
all, so every connection must be a vsock one (CTRS-206). Prints `ok` when it
is, and what it saw when it is not.
"""

import sys

WANT = 70  # the section makes at least this many accepted connections


def counts(text):
    parts = text.split()
    if len(parts) != 3:
        raise SystemExit(f"bad relay counts: {text!r}")
    return [int(p) for p in parts]


def main():
    before, after, mode = counts(sys.argv[1]), counts(sys.argv[2]), sys.argv[3]
    nat_leg, vmnet, vsock = (a - b for a, b in zip(after, before))
    if mode == "no-nat-legs":
        if nat_leg == 0 and vmnet == 0 and vsock >= WANT:
            print("ok")
        else:
            print(f"bad: vsock={vsock} nat_leg={nat_leg} vmnet={vmnet}, want no NAT path and vsock >= {WANT}")
    elif mode == "counted":
        total = nat_leg + vmnet + vsock
        print(f"ok {total} connections counted" if total >= WANT else f"bad: {total} counted, want >= {WANT}")
    else:
        raise SystemExit(f"unknown mode {mode}")


if __name__ == "__main__":
    main()
