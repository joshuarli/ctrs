#!/usr/bin/env python3
"""Ask one DNS server for a name's A records, over UDP or TCP.

For tests that check a *published* DNS port: the host's dig is not on every
platform (Alpine ships bind-tools separately), and the query must go to an
address the test chose, so the suite carries its own client.

Usage: dns_query.py [--tcp] [--timeout SECONDS] ADDRESS PORT NAME

Prints one IPv4 address per line, exits 0 when at least one A record came
back, and exits 1 (printing nothing) on a refused, truncated or timed-out
query. Follows a compression pointer into the question section only, which is
all an A answer needs.
"""
import socket
import struct
import sys


def query(name, ident):
    packet = bytearray(struct.pack('!HHHHHH', ident, 0x0100, 1, 0, 0, 0))  # RD
    for label in name.rstrip('.').split('.'):
        packet.append(len(label))
        packet.extend(label.encode())
    packet.append(0)
    packet.extend(struct.pack('!HH', 1, 1))  # A, IN
    return bytes(packet)


def skip_name(msg, at):
    while at < len(msg):
        length = msg[at]
        if length == 0:
            return at + 1
        if length & 0xc0 == 0xc0:
            return at + 2
        at += 1 + length
    raise ValueError('truncated name')


def addresses(msg):
    if len(msg) < 12:
        raise ValueError('short reply')
    _, flags, qd, an = struct.unpack('!HHHH', msg[:8])
    if flags & 0x000f:
        raise ValueError('rcode %d' % (flags & 0x000f))
    at = 12
    for _ in range(qd):
        at = skip_name(msg, at) + 4
    out = []
    for _ in range(an):
        at = skip_name(msg, at)
        rtype, rclass, _, rdlen = struct.unpack('!HHIH', msg[at:at + 10])
        at += 10
        if rtype == 1 and rclass == 1 and rdlen == 4:
            out.append('.'.join(str(b) for b in msg[at:at + 4]))
        at += rdlen
    return out


def ask(address, port, name, tcp, timeout):
    ident = 0x6374
    packet = query(name, ident)
    if tcp:
        with socket.create_connection((address, port), timeout) as sock:
            sock.sendall(struct.pack('!H', len(packet)) + packet)
            head = sock.recv(2)
            if len(head) != 2:
                raise ValueError('no length prefix')
            (length,) = struct.unpack('!H', head)
            body = b''
            while len(body) < length:
                chunk = sock.recv(length - len(body))
                if not chunk:
                    raise ValueError('short reply')
                body += chunk
            return body
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        sock.settimeout(timeout)
        sock.sendto(packet, (address, port))
        while True:
            body, _ = sock.recvfrom(4096)
            if len(body) >= 2 and struct.unpack('!H', body[:2])[0] == ident:
                return body


def main(argv):
    tcp = False
    timeout = 2.0
    rest = []
    i = 0
    while i < len(argv):
        if argv[i] == '--tcp':
            tcp = True
        elif argv[i] == '--timeout':
            i += 1
            timeout = float(argv[i])
        else:
            rest.append(argv[i])
        i += 1
    if len(rest) != 3:
        print('usage: dns_query.py [--tcp] [--timeout S] ADDRESS PORT NAME', file=sys.stderr)
        return 2
    try:
        found = addresses(ask(rest[0], int(rest[1]), rest[2], tcp, timeout))
    except (OSError, ValueError):
        return 1
    for address in found:
        print(address)
    return 0 if found else 1


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
