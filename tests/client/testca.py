"""Two-day certificates for client TLS and mutual TLS harnesses, made in
pure Python: P-256 ECDSA keys and signatures, and an RSA key for the cases
that need a key of another type."""

import base64
import hashlib
import ipaddress
import secrets
from collections.abc import Sequence
from datetime import UTC, datetime, timedelta
from pathlib import Path

type Point = tuple[int, int]

P = 0xFFFFFFFF00000001000000000000000000000000FFFFFFFFFFFFFFFFFFFFFFFF
N = 0xFFFFFFFF00000000FFFFFFFFFFFFFFFFBCE6FAADA7179E84F3B9CAC2FC632551
A = P - 3
G = (0x6B17D1F2E12C4247F8BCE6E563A440F277037D812DEB33A0F4A13945D898C296,
     0x4FE342E2FE1A7F9B8EE7EB4A7C0F9E162BCE33576B315ECECBB6406837BF51F5)

ECDSA_SHA256 = "1.2.840.10045.4.3.2"
EC_PUBLIC_KEY = "1.2.840.10045.2.1"
PRIME256V1 = "1.2.840.10045.3.1.7"
RSA_ENCRYPTION = "1.2.840.113549.1.1.1"
COMMON_NAME = "2.5.4.3"
SUBJECT_KEY_IDENTIFIER = "2.5.29.14"
KEY_USAGE = "2.5.29.15"
SUBJECT_ALT_NAME = "2.5.29.17"
BASIC_CONSTRAINTS = "2.5.29.19"
AUTHORITY_KEY_IDENTIFIER = "2.5.29.35"
EXT_KEY_USAGE = "2.5.29.37"
PURPOSES = {"serverAuth": "1.3.6.1.5.5.7.3.1", "clientAuth": "1.3.6.1.5.5.7.3.2"}
DIGITAL_SIGNATURE = 0x80
KEY_CERT_SIGN = 0x04
CRL_SIGN = 0x02
RSA_EXPONENT = 65537
SMALL_PRIMES = tuple(n for n in range(3, 2000, 2) if all(n % d for d in range(3, int(n**0.5) + 1, 2)))
LIFETIME = timedelta(days=2)


def _add(p: Point | None, q: Point | None) -> Point | None:
    if p is None:
        return q
    if q is None:
        return p
    if p[0] == q[0]:
        if (p[1] + q[1]) % P == 0:
            return None
        slope = (3 * p[0] * p[0] + A) * pow(2 * p[1], -1, P) % P
    else:
        slope = (q[1] - p[1]) * pow(q[0] - p[0], -1, P) % P
    x = (slope * slope - p[0] - q[0]) % P
    return x, (slope * (p[0] - x) - p[1]) % P


def _multiply(k: int, point: Point = G) -> Point:
    result = None
    addend: Point | None = point
    while k:
        if k & 1:
            result = _add(result, addend)
        addend = _add(addend, addend)
        k >>= 1
    assert result is not None
    return result


def _der(tag: int, body: bytes) -> bytes:
    if len(body) < 0x80:
        return bytes([tag, len(body)]) + body
    size = len(body).to_bytes((len(body).bit_length() + 7) // 8, "big")
    return bytes([tag, 0x80 | len(size)]) + size + body


def _integer(value: int) -> bytes:
    return _der(0x02, value.to_bytes(value.bit_length() // 8 + 1, "big"))


def _sequence(*parts: bytes) -> bytes:
    return _der(0x30, b"".join(parts))


def _oid(dotted: str) -> bytes:
    first, second, *rest = (int(arc) for arc in dotted.split("."))
    body = bytearray()
    for arc in (40 * first + second, *rest):
        chunk = [arc & 0x7F]
        while arc := arc >> 7:
            chunk.append(0x80 | arc & 0x7F)
        body += bytes(reversed(chunk))
    return _der(0x06, bytes(body))


def _bit_string(data: bytes) -> bytes:
    return _der(0x03, b"\x00" + data)


def _octet_string(data: bytes) -> bytes:
    return _der(0x04, data)


def _time(moment: datetime) -> bytes:
    if 1950 <= moment.year < 2050:
        return _der(0x17, moment.strftime("%y%m%d%H%M%SZ").encode())
    return _der(0x18, moment.strftime("%Y%m%d%H%M%SZ").encode())


def _name(common_name: str) -> bytes:
    return _sequence(_der(0x31, _sequence(_oid(COMMON_NAME), _der(0x0C, common_name.encode()))))


def _extension(oid: str, value: bytes, *, critical: bool = False) -> bytes:
    return _sequence(_oid(oid), _der(0x01, b"\xff") if critical else b"", _octet_string(value))


def _key_usage(bits: int) -> bytes:
    unused = (bits & -bits).bit_length() - 1
    return _der(0x03, bytes([unused, bits]))


def _pem(label: str, data: bytes) -> str:
    body = base64.b64encode(data).decode()
    return "".join([f"-----BEGIN {label}-----\n", *(body[i:i + 64] + "\n" for i in range(0, len(body), 64)), f"-----END {label}-----\n"])


def _unpem(text: str) -> bytes:
    return base64.b64decode("".join(line for line in text.splitlines() if not line.startswith("-----")))


def _children(der: bytes) -> list[bytes]:
    """The bodies of the TLVs that follow one another in der."""
    out = []
    i = 0
    while i < len(der):
        size = der[i + 1]
        i += 2
        if size & 0x80:
            width = size & 0x7F
            size = int.from_bytes(der[i:i + width], "big")
            i += width
        out.append(der[i:i + size])
        i += size
    return out


def _point_bytes(point: Point) -> bytes:
    return b"\x04" + point[0].to_bytes(32, "big") + point[1].to_bytes(32, "big")


def _ec_pkcs8(private: int) -> bytes:
    public = _point_bytes(_multiply(private))
    key = _sequence(_integer(1), _octet_string(private.to_bytes(32, "big")), _der(0xA1, _bit_string(public)))
    return _sequence(_integer(0), _sequence(_oid(EC_PUBLIC_KEY), _oid(PRIME256V1)), _octet_string(key))


def _ec_private(path: Path) -> int:
    """The scalar of a P-256 PKCS#8 key private_key wrote."""
    _version, algorithm, wrapped = _children(_children(_unpem(path.read_text()))[0])
    if algorithm != _oid(EC_PUBLIC_KEY) + _oid(PRIME256V1):
        raise ValueError(f"{path}: not a P-256 key")
    return int.from_bytes(_children(_children(wrapped)[0])[1], "big")


def _is_probable_prime(candidate: int, rounds: int = 40) -> bool:
    if any(candidate % small == 0 for small in SMALL_PRIMES):
        return False
    d, shifts = candidate - 1, 0
    while d % 2 == 0:
        d //= 2
        shifts += 1
    for _ in range(rounds):
        x = pow(secrets.randbelow(candidate - 3) + 2, d, candidate)
        if x in (1, candidate - 1):
            continue
        for _ in range(shifts - 1):
            x = x * x % candidate
            if x == candidate - 1:
                break
        else:
            return False
    return True


def _prime(bits: int) -> int:
    while True:
        candidate = secrets.randbits(bits) | 3 << (bits - 2) | 1
        if (candidate - 1) % RSA_EXPONENT and _is_probable_prime(candidate):
            return candidate


def _rsa_pkcs8(bits: int) -> bytes:
    while True:
        p, q = _prime(bits // 2), _prime(bits // 2)
        if p != q:
            break
    p, q = max(p, q), min(p, q)
    d = pow(RSA_EXPONENT, -1, (p - 1) * (q - 1))
    fields = (0, p * q, RSA_EXPONENT, d, p, q, d % (p - 1), d % (q - 1), pow(q, -1, p))
    key = _sequence(*(_integer(f) for f in fields))
    return _sequence(_integer(0), _sequence(_oid(RSA_ENCRYPTION), _der(0x05, b"")), _octet_string(key))


def _sign(private: int, message: bytes) -> bytes:
    digest = int.from_bytes(hashlib.sha256(message).digest(), "big")
    while True:
        k = secrets.randbelow(N - 1) + 1
        r = _multiply(k)[0] % N
        s = pow(k, -1, N) * (digest + r * private) % N
        if r and s:
            return _sequence(_integer(r), _integer(s))


def private_key(path: Path, *, rsa: bool = False) -> None:
    """Write a fresh PKCS#8 private key: P-256, or RSA-2048 when rsa."""
    der = _rsa_pkcs8(2048) if rsa else _ec_pkcs8(secrets.randbelow(N - 1) + 1)
    path.write_text(_pem("PRIVATE KEY", der))


def _certificate(path: Path, subject: str, key: int, issuer: str, issuer_key: int, valid: tuple[datetime, datetime], extensions: list[bytes]) -> None:
    public = _point_bytes(_multiply(key))
    key_id = hashlib.sha1(public).digest()
    issuer_key_id = hashlib.sha1(_point_bytes(_multiply(issuer_key))).digest()
    extensions = [*extensions, _extension(SUBJECT_KEY_IDENTIFIER, _octet_string(key_id))]
    if key_id != issuer_key_id:
        extensions.append(_extension(AUTHORITY_KEY_IDENTIFIER, _sequence(_der(0x80, issuer_key_id))))
    algorithm = _sequence(_oid(ECDSA_SHA256))
    tbs = _sequence(
        _der(0xA0, _integer(2)),
        _integer(secrets.randbits(159) | 1 << 158),
        algorithm,
        _name(issuer),
        _sequence(*(_time(moment) for moment in valid)),
        _name(subject),
        _sequence(_sequence(_oid(EC_PUBLIC_KEY), _oid(PRIME256V1)), _bit_string(public)),
        _der(0xA3, _sequence(*extensions)),
    )
    path.write_text(_pem("CERTIFICATE", _sequence(tbs, algorithm, _bit_string(_sign(issuer_key, tbs)))))


def _two_days() -> tuple[datetime, datetime]:
    now = datetime.now(UTC).replace(microsecond=0)
    return now, now + LIFETIME


def _common_name(certificate: Path) -> str:
    tbs = _children(_children(_unpem(certificate.read_text()))[0])[0]
    subject = _children(tbs)[5]
    return _children(_children(_children(subject)[0])[0])[1].decode()


def authority(d: Path, name: str) -> tuple[Path, Path]:
    """Create a fresh test CA and return its certificate and private key."""
    ca, key = d / f"{name}.crt", d / f"{name}.key"
    private_key(key)
    scalar = _ec_private(key)
    _certificate(ca, name, scalar, name, scalar, _two_days(), [
        _extension(BASIC_CONSTRAINTS, _sequence(_der(0x01, b"\xff")), critical=True),
        _extension(KEY_USAGE, _key_usage(KEY_CERT_SIGN | CRL_SIGN), critical=True),
    ])
    return ca, key


def issue(d: Path, ca: tuple[Path, Path], stem: str, subject: str, usage: str, names: Sequence[str] = (), valid: tuple[str, str] | None = None) -> tuple[Path, Path]:
    """Issue a leaf for two days or for the UTC interval given as YYYYMMDDHHMMSSZ."""
    cert, key = d / f"{stem}.crt", d / f"{stem}.key"
    alt_names = []
    for name in names:
        try:
            address = ipaddress.ip_address(name)
        except ValueError:
            alt_names.append(_der(0x82, name.encode()))
        else:
            alt_names.append(_der(0x87, address.packed))
    extensions = [_extension(BASIC_CONSTRAINTS, _sequence(), critical=True)]
    if alt_names:
        extensions.append(_extension(SUBJECT_ALT_NAME, _sequence(*alt_names)))
    extensions += [
        _extension(KEY_USAGE, _key_usage(DIGITAL_SIGNATURE), critical=True),
        _extension(EXT_KEY_USAGE, _sequence(_oid(PURPOSES[usage]))),
    ]
    if valid is None:
        window = _two_days()
    else:
        start, end = (datetime.strptime(value, "%Y%m%d%H%M%SZ").replace(tzinfo=UTC) for value in valid)
        window = (start, end)
    private_key(key)
    _certificate(cert, subject, _ec_private(key), _common_name(ca[0]), _ec_private(ca[1]), window, extensions)
    return cert, key
