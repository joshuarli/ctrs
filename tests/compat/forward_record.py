"""Decodes the fluentd forward message in log_receiver.py's first line on stdin
and prints its tag, then each named record field, one per line, as TAG and
NAME=VALUE. Exits 1 with `no record` when the line holds none.

usage: forward_record.py NAME...
"""

import ast
import struct
import sys

FIXED = {0xCC: ">B", 0xCD: ">H", 0xCE: ">I", 0xCF: ">Q", 0xD0: ">b", 0xD1: ">h", 0xD2: ">i", 0xD3: ">q", 0xCA: ">f", 0xCB: ">d"}
SIZED = {0xC4: ">B", 0xC5: ">H", 0xC6: ">I", 0xD9: ">B", 0xDA: ">H", 0xDB: ">I"}
COUNTED = {0xDC: (">H", list), 0xDD: (">I", list), 0xDE: (">H", dict), 0xDF: (">I", dict)}
EXT = {0xD4: 1, 0xD5: 2, 0xD6: 4, 0xD7: 8, 0xD8: 16}
EXT_SIZED = {0xC7: ">B", 0xC8: ">H", 0xC9: ">I"}


def take(data: bytes, at: int, fmt: str) -> tuple[object, int]:
    size = struct.calcsize(fmt)
    if at + size > len(data):
        raise ValueError("truncated")
    return struct.unpack_from(fmt, data, at)[0], at + size


def raw(data: bytes, at: int, n: int) -> tuple[bytes, int]:
    if at + n > len(data):
        raise ValueError("truncated")
    return data[at:at + n], at + n


def items(data: bytes, at: int, n: int, kind: type) -> tuple[object, int]:
    if kind is list:
        out = []
        for _ in range(n):
            value, at = unpack(data, at)
            out.append(value)
        return out, at
    out = {}
    for _ in range(n):
        key, at = unpack(data, at)
        out[key], at = unpack(data, at)
    return out, at


def unpack(data: bytes, at: int) -> tuple[object, int]:
    if at >= len(data):
        raise ValueError("truncated")
    b, at = data[at], at + 1
    if b <= 0x7F:
        return b, at
    if b >= 0xE0:
        return b - 0x100, at
    if 0x80 <= b <= 0x8F:
        return items(data, at, b & 0x0F, dict)
    if 0x90 <= b <= 0x9F:
        return items(data, at, b & 0x0F, list)
    if 0xA0 <= b <= 0xBF:
        text, at = raw(data, at, b & 0x1F)
        return text.decode("utf-8", "replace"), at
    if b in (0xC0, 0xC2, 0xC3):
        return {0xC0: None, 0xC2: False, 0xC3: True}[b], at
    if b in FIXED:
        return take(data, at, FIXED[b])
    if b in SIZED:
        n, at = take(data, at, SIZED[b])
        value, at = raw(data, at, n)
        return (value.decode("utf-8", "replace") if b >= 0xD9 else value), at
    if b in COUNTED:
        fmt, kind = COUNTED[b]
        n, at = take(data, at, fmt)
        return items(data, at, n, kind)
    if b in EXT or b in EXT_SIZED:
        if b in EXT:
            n = EXT[b]
        else:
            n, at = take(data, at, EXT_SIZED[b])
        _, at = raw(data, at, 1)
        return raw(data, at, n)
    raise ValueError(f"byte 0x{b:02x} starts no msgpack value")


def record(line: str) -> tuple[str, dict] | None:
    kind, _, shown = line.strip().partition(" ")
    if kind not in ("TCP", "UDP") or not shown:
        return None
    message, _ = unpack(ast.literal_eval(shown), 0)
    if not isinstance(message, list) or len(message) < 3 or not isinstance(message[0], str) or not isinstance(message[2], dict):
        return None
    return message[0], message[2]


def main() -> None:
    line = sys.stdin.readline()
    try:
        found = record(line) if line else None
    except (ValueError, SyntaxError) as error:
        print(f"no record: {error}")
        sys.exit(1)
    if found is None:
        print("no record")
        sys.exit(1)
    tag, fields = found
    print(tag)
    for name in sys.argv[1:]:
        print(f"{name}={fields.get(name, '(missing)')}")


if __name__ == "__main__":
    main()
