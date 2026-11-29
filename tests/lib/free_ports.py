#!/usr/bin/env python3
"""Prints COUNT distinct host ports, space-separated, each free for TCP and
UDP on the wildcard and loopback addresses of IPv4 and IPv6, drawn at random
from 20000-39999 so suites run side by side on one host rarely draw the same.

A port is free when checked, not reserved: another program can take it
before the suite publishes it, and the check that uses it then fails.

Usage: tests/lib/free_ports.py COUNT
"""
import random
import socket
import sys

ADDRESSES = ((socket.AF_INET, '0.0.0.0'), (socket.AF_INET, '127.0.0.1'), (socket.AF_INET6, '::'), (socket.AF_INET6, '::1'))


def free(port: int) -> bool:
    for family, address in ADDRESSES:
        for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
            try:
                s = socket.socket(family, kind)
            except OSError:
                continue
            with s:
                if family == socket.AF_INET6:
                    s.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
                try:
                    s.bind((address, port))
                except OSError:
                    return False
    with socket.socket() as s:
        s.settimeout(0.2)
        return s.connect_ex(('127.0.0.1', port)) != 0


def main() -> int:
    count = int(sys.argv[1])
    candidates = random.sample(range(20000, 40000), 20000)
    ports = []
    for port in candidates:
        if free(port):
            ports.append(port)
            if len(ports) == count:
                print(' '.join(map(str, ports)))
                return 0
    print(f'free_ports: fewer than {count} free ports in 20000-39999', file=sys.stderr)
    return 1


if __name__ == '__main__':
    sys.exit(main())
