"""Throwaway certificates for the client harnesses, made with openssl:
a CA, server certificates it signs for given names, and client
certificates for mutual TLS. Every key is P-256, valid for two days.
"""

import ipaddress
import subprocess
from pathlib import Path

EC = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes"]
QUIET = {"check": True, "capture_output": True}


def authority(d: Path, name: str) -> tuple[Path, Path]:
    """A self-signed CA named NAME: its certificate and key."""
    ca, key, ext = d / f"{name}.crt", d / f"{name}.key", d / f"{name}.ext"
    ext.write_text("[req]\ndistinguished_name=dn\n[dn]\n[ca]\nbasicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n")
    subprocess.run(["openssl", "req", "-x509", *EC, "-keyout", str(key), "-out", str(ca), "-days", "2", "-subj", f"/CN={name}", "-config", str(ext), "-extensions", "ca"], **QUIET)
    return ca, key


def issue(d: Path, ca: tuple[Path, Path], stem: str, subject: str, usage: str, names: list[str] = (), valid: tuple[str, str] | None = None) -> tuple[Path, Path]:
    """A certificate CA signs for SUBJECT with extended key usage USAGE
    (serverAuth or clientAuth) and NAMES as its subject alternative names,
    valid for two days from now or over VALID, two openssl times
    (YYYYMMDDHHMMSSZ): its certificate and key."""
    cert, key, csr, ext = d / f"{stem}.crt", d / f"{stem}.key", d / f"{stem}.csr", d / f"{stem}.ext"
    sans = ",".join(f"IP:{n}" if is_ip(n) else f"DNS:{n}" for n in names)
    ext.write_text(f"basicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={usage}\n" + (f"subjectAltName={sans}\n" if sans else ""))
    subprocess.run(["openssl", "req", *EC, "-keyout", str(key), "-out", str(csr), "-subj", f"/CN={subject}"], **QUIET)
    period = ["-not_before", valid[0], "-not_after", valid[1]] if valid else ["-days", "2"]
    subprocess.run(["openssl", "x509", "-req", "-in", str(csr), "-CA", str(ca[0]), "-CAkey", str(ca[1]), "-CAcreateserial", "-out", str(cert), *period, "-extfile", str(ext)], **QUIET)
    return cert, key


def is_ip(name: str) -> bool:
    try:
        ipaddress.ip_address(name)
    except ValueError:
        return False
    return True
