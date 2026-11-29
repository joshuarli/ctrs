#!/usr/bin/env python3
"""A UDP server that answers each datagram with the peer address it saw, and
a client that asks it: the published UDP port cases of tests/e2e.sh run them
in containers.

  udp_pong.py serve PORT      answers "pong <peer address>" on every address
  udp_pong.py ask HOST PORT   prints the answer; exits 1 if none comes in 6 s
"""
import socket
import sys
from typing import NoReturn


def serve(port: int) -> NoReturn:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(('', port))
    while True:
        _, peer = s.recvfrom(512)
        s.sendto(b'pong ' + peer[0].encode(), peer)


def ask(host: str, port: int) -> int:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.settimeout(2)
    for _ in range(3):
        try:
            s.sendto(b'ping', (host, port))
            print(s.recv(512).decode())
            return 0
        except OSError:
            continue
    return 1


def main(argv: list[str]) -> int:
    match argv[1:]:
        case ['serve', port]:
            return serve(int(port))
        case ['ask', host, port]:
            return ask(host, int(port))
    print(__doc__, file=sys.stderr)
    return 2


if __name__ == '__main__':
    sys.exit(main(sys.argv))
