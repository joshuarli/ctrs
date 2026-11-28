"""Writes to stdout a tar whose member has an absolute name and a PAX xattr, as Compose sends a secret."""

import io
import sys
import tarfile

data = b"compat-secret\n"
info = tarfile.TarInfo("/run/compat-secret/token")
info.size = len(data)
info.mode = 0o400
info.pax_headers = {"SCHILY.xattr.user.compat": "1"}
out = io.BytesIO()
with tarfile.open(fileobj=out, mode="w", format=tarfile.PAX_FORMAT) as tar:
    tar.addfile(info, io.BytesIO(data))
sys.stdout.buffer.write(out.getvalue())
