"""Two-day P-256 certificates for client TLS and mutual TLS harnesses."""

import ipaddress
import shutil
import subprocess
import sys
from collections.abc import Sequence
from datetime import datetime
from pathlib import Path

CERTTOOL = "gnutls-certtool" if sys.platform == "darwin" else "certtool"


def available() -> bool:
    return shutil.which(CERTTOOL) is not None


def certtool(*args: str | Path) -> None:
    subprocess.run([CERTTOOL, "--no-text", *args], check=True, capture_output=True)


def private_key(path: Path, *, rsa: bool = False) -> None:
    algorithm = ["--key-type=rsa", "--bits=2048"] if rsa else ["--key-type=ecdsa", "--curve=secp256r1"]
    certtool("--generate-privkey", *algorithm, "--pkcs8", "--template", "/dev/null", "--outfile", path)


def authority(d: Path, name: str) -> tuple[Path, Path]:
    """Create a fresh test CA and return its certificate and private key."""
    ca, key, ext = d / f"{name}.crt", d / f"{name}.key", d / f"{name}.ext"
    ext.write_text(f'cn = "{name}"\nca\ncert_signing_key\ncrl_signing_key\nexpiration_days = 2\n')
    private_key(key)
    certtool("--generate-self-signed", "--load-privkey", key, "--template", ext, "--hash=sha256", "--outfile", ca)
    return ca, key


def issue(d: Path, ca: tuple[Path, Path], stem: str, subject: str, usage: str, names: Sequence[str] = (), valid: tuple[str, str] | None = None) -> tuple[Path, Path]:
    """Issue a leaf for two days or for the UTC interval given as YYYYMMDDHHMMSSZ."""
    cert, key, ext = d / f"{stem}.crt", d / f"{stem}.key", d / f"{stem}.ext"
    purpose = {"serverAuth": "tls_www_server", "clientAuth": "tls_www_client"}[usage]
    lines = [f'cn = "{subject}"', "signing_key", purpose]
    for name in names:
        try:
            ipaddress.ip_address(name)
        except ValueError:
            lines.append(f'dns_name = "{name}"')
        else:
            lines.append(f'ip_address = "{name}"')
    if valid is None:
        lines.append("expiration_days = 2")
    else:
        for field, value in zip(("activation_date", "expiration_date"), valid, strict=True):
            date = datetime.strptime(value, "%Y%m%d%H%M%SZ")
            lines.append(f'{field} = "{date:%Y-%m-%d %H:%M:%S UTC}"')
    ext.write_text("\n".join(lines) + "\n")
    private_key(key)
    certtool("--generate-certificate", "--load-privkey", key, "--load-ca-certificate", ca[0],
             "--load-ca-privkey", ca[1], "--template", ext, "--hash=sha256", "--outfile", cert)
    return cert, key
