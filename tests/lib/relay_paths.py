"""Connection counts from `GET /ctrs/relays`, as path deltas.

usage: relay_paths.py BEFORE AFTER MODE

BEFORE and AFTER are the six numbers `tests/e2e.sh` reads from the endpoint
around a section: published connections over the agent's NAT leg, over the
VM's NAT network and over the guest-initiated vsock fallback, then
host.docker.internal connections over the NAT relay and over vsock, then
published connections a Linux host's daemon carried to the container itself.

MODE is `counted` — every published connection the section made is on one of
the VM's three paths, and there are at least WANT of them — or `direct`, the
same on a Linux host, where every one is the daemon's own — or `no-nat-legs`,
the same with `CTRS_TEST_NO_NAT_LEGS` set, whose engine has no NAT path at
all, so every published and host.docker.internal connection must be a vsock
one (CTRS-206). Prints `ok` and what it saw when it is, and what it saw when
it is not.
"""

import sys

# The published-port section makes at least this many connections: 50
# sequential and 20 parallel requests alone.
WANT = 70


def counts(text):
    parts = text.split()
    if len(parts) != 6:
        raise SystemExit(f"bad relay counts: {text!r}")
    return [int(p) for p in parts]


def main():
    before, after, mode = counts(sys.argv[1]), counts(sys.argv[2]), sys.argv[3]
    delta = [a - b for a, b in zip(after, before)]
    nat_leg, vmnet, vsock, host_nat, host_vsock, direct = delta
    seen = f"vsock={vsock} nat_leg={nat_leg} vmnet={vmnet} host_vsock={host_vsock} host_nat={host_nat} direct={direct}"
    if mode == "no-nat-legs":
        if nat_leg or vmnet or host_nat:
            print(f"bad: {seen}, want no NAT path in use")
        elif vsock < WANT:
            print(f"bad: {seen}, want vsock >= {WANT}")
        else:
            print(f"ok {seen}")
    elif mode == "host-no-nat-legs":
        # host.docker.internal from the host.docker.internal section alone.
        if host_nat:
            print(f"bad: {seen}, want no NAT relay in use for host.docker.internal")
        elif host_vsock < 1:
            print(f"bad: {seen}, want host_vsock >= 1")
        else:
            print(f"ok {seen}")
    elif mode == "counted":
        total = nat_leg + vmnet + vsock
        if direct:
            print(f"bad: {seen}, want no direct relay in the VM")
        else:
            print(f"ok {total} connections counted ({seen})" if total >= WANT else f"bad: {total} counted ({seen}), want >= {WANT}")
    elif mode == "direct":
        if nat_leg or vmnet or vsock:
            print(f"bad: {seen}, want only direct relays on a Linux host")
        else:
            print(f"ok {direct} connections counted ({seen})" if direct >= WANT else f"bad: {direct} counted ({seen}), want >= {WANT}")
    else:
        raise SystemExit(f"unknown mode {mode}")


if __name__ == "__main__":
    main()
