"""Pushes an image whose attestation the registry lists signatures for.

  referrers.py REGISTRY REPOSITORY TAG ARCH USER PASSWORD

REGISTRY is HOST:PORT, spoken to over plain HTTP with basic auth. The image
is an OCI index of one linux/ARCH manifest and its attestation manifest.
The attestation's referrers are a sigstore bundle, which moby's pull keeps,
and an artifact of another type, which it does not; both are listed under
the `sha256-HEX` tag of the OCI referrers tag schema, as a registry without
the referrers API keeps them. Every blob is the same on each run. Prints
the index.json entries `docker save` writes after the image's root once it
is pulled, then `whole`, as `tar_members.py referrers` prints them.
"""

import base64
import gzip
import hashlib
import io
import json
import sys
import tarfile
import urllib.request
from email.message import Message

OCI_INDEX = "application/vnd.oci.image.index.v1+json"
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
OCI_CONFIG = "application/vnd.oci.image.config.v1+json"
OCI_LAYER = "application/vnd.oci.image.layer.v1.tar+gzip"
EMPTY = "application/vnd.oci.empty.v1+json"
IN_TOTO = "application/vnd.in-toto+json"
SIGSTORE_BUNDLE = "application/vnd.dev.sigstore.bundle.v0.3+json"
OTHER = "application/vnd.example.other+json"


def digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def compact(value: object) -> bytes:
    return json.dumps(value, separators=(",", ":")).encode()


def descriptor(media_type: str, data: bytes, **extra: object) -> dict[str, object]:
    return {"mediaType": media_type, "digest": digest(data), "size": len(data), **extra}


class Registry:
    def __init__(self, host: str, user: str, password: str) -> None:
        self.base = f"http://{host}/v2"
        self.auth = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()

    def send(self, method: str, url: str, body: bytes | None = None, content_type: str | None = None) -> Message:
        request = urllib.request.Request(url, data=body, method=method, headers={"Authorization": self.auth})
        if content_type:
            request.add_header("Content-Type", content_type)
        with urllib.request.urlopen(request) as response:
            return response.headers

    def blob(self, repository: str, data: bytes) -> None:
        location = self.send("POST", f"{self.base}/{repository}/blobs/uploads/")["Location"]
        if location.startswith("/"):
            location = self.base.removesuffix("/v2") + location
        joiner = "&" if "?" in location else "?"
        self.send("PUT", f"{location}{joiner}digest={digest(data)}", data, "application/octet-stream")

    def manifest(self, repository: str, reference: str, media_type: str, data: bytes) -> None:
        self.send("PUT", f"{self.base}/{repository}/manifests/{reference}", data, media_type)


def layer_tar() -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w", format=tarfile.USTAR_FORMAT) as tar:
        data = b"signed\n"
        member = tarfile.TarInfo("signed")
        member.size, member.mode, member.mtime = len(data), 0o644, 0
        tar.addfile(member, io.BytesIO(data))
    return out.getvalue()


def main() -> int:
    host, repository, tag, arch, user, password = sys.argv[1:7]
    registry = Registry(host, user, password)
    tar = layer_tar()
    layer = gzip.compress(tar, mtime=0)
    config = compact({"architecture": arch, "os": "linux", "config": {"Cmd": ["cat", "/signed"]}, "rootfs": {"type": "layers", "diff_ids": [digest(tar)]}})
    manifest = compact({"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": descriptor(OCI_CONFIG, config), "layers": [descriptor(OCI_LAYER, layer)]})
    statement = compact({"_type": "https://in-toto.io/Statement/v0.1", "predicateType": "https://slsa.dev/provenance/v0.2", "subject": [{"name": "_", "digest": {"sha256": digest(manifest)[7:]}}], "predicate": {}})
    attestation_config = compact({"architecture": "unknown", "os": "unknown", "config": {}, "rootfs": {"type": "layers", "diff_ids": [digest(statement)]}})
    attestation = compact({
        "schemaVersion": 2,
        "mediaType": OCI_MANIFEST,
        "config": descriptor(OCI_CONFIG, attestation_config),
        "layers": [descriptor(IN_TOTO, statement, annotations={"in-toto.io/predicate-type": "https://slsa.dev/provenance/v0.2"})],
    })
    index = compact({
        "schemaVersion": 2,
        "mediaType": OCI_INDEX,
        "manifests": [
            descriptor(OCI_MANIFEST, manifest, platform={"architecture": arch, "os": "linux"}),
            descriptor(OCI_MANIFEST, attestation, annotations={"vnd.docker.reference.digest": digest(manifest), "vnd.docker.reference.type": "attestation-manifest"}, platform={"architecture": "unknown", "os": "unknown"}),
        ],
    })
    empty = b"{}"
    referrers = []
    for artifact_type, content in ((SIGSTORE_BUNDLE, compact({"mediaType": SIGSTORE_BUNDLE, "verificationMaterial": {}, "dsseEnvelope": {}})), (OTHER, compact({"other": True}))):
        referrer = compact({
            "schemaVersion": 2,
            "mediaType": OCI_MANIFEST,
            "artifactType": artifact_type,
            "config": descriptor(EMPTY, empty),
            "layers": [descriptor(artifact_type, content)],
            "subject": descriptor(OCI_MANIFEST, attestation),
        })
        referrers.append((artifact_type, content, referrer))
    for blob in (layer, config, statement, attestation_config, empty, *(content for _, content, _ in referrers)):
        registry.blob(repository, blob)
    registry.manifest(repository, digest(manifest), OCI_MANIFEST, manifest)
    registry.manifest(repository, digest(attestation), OCI_MANIFEST, attestation)
    registry.manifest(repository, tag, OCI_INDEX, index)
    for _, _, referrer in referrers:
        registry.manifest(repository, digest(referrer), OCI_MANIFEST, referrer)
    listed = compact({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": [descriptor(OCI_MANIFEST, r, artifactType=t) for t, _, r in referrers]})
    registry.manifest(repository, digest(attestation).replace(":", "-", 1), OCI_INDEX, listed)
    bundle = referrers[0][2]
    saved = [descriptor(OCI_MANIFEST, bundle, annotations={"io.containerd.manifest.subject": digest(attestation)}, artifactType=SIGSTORE_BUNDLE)]
    print(json.dumps(saved, separators=(",", ":")))
    print("whole")
    return 0


if __name__ == "__main__":
    sys.exit(main())
