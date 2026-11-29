#!/usr/bin/env python3
"""Puts the manifest cases' fixed images into a registry (lane C10).

    tests/client/registry_seed.py URL USER:PASSWORD

URL is http://HOST:PORT or https://HOST:PORT; a TLS registry's
certificate is not verified, since the registries the cases use are
throwaway ones with self-signed certificates. Every blob and manifest is
fixed bytes, so every cell starts from the same registry content whatever
engine it runs on. Tags in c10/app:

  schema2   a Docker image manifest, linux/amd64, written with 3-space indents
  oci       an OCI image manifest, linux/arm64/v8 with os.features, compact,
            with an annotation holding <, > and &
  win       a Docker image manifest, windows/amd64 with os.version
  artifact  an OCI manifest whose config names no platform
  index     an OCI index of schema2 and oci, 2-space indents
  list      a Docker manifest list of schema2 and win
  spaced    a Docker image manifest with 4-space indents and a final newline
  noconfig  a Docker image manifest whose config blob was deleted after
"""

import base64
import hashlib
import json
import ssl
import sys
import urllib.error
import urllib.request

REPO = "c10/app"
DOCKER_MANIFEST = "application/vnd.docker.distribution.manifest.v2+json"
DOCKER_LIST = "application/vnd.docker.distribution.manifest.list.v2+json"
DOCKER_CONFIG = "application/vnd.docker.container.image.v1+json"
DOCKER_LAYER = "application/vnd.docker.image.rootfs.diff.tar.gzip"
OCI_MANIFEST = "application/vnd.oci.image.manifest.v1+json"
OCI_INDEX = "application/vnd.oci.image.index.v1+json"
OCI_CONFIG = "application/vnd.oci.image.config.v1+json"
OCI_LAYER = "application/vnd.oci.image.layer.v1.tar+gzip"


def digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


class Registry:
    def __init__(self, url: str, credentials: str):
        self.url = url.rstrip("/")
        self.auth = "Basic " + base64.b64encode(credentials.encode()).decode()
        self.context = ssl._create_unverified_context() if url.startswith("https://") else None

    def request(self, method: str, url: str, body: bytes = b"", content_type: str = "") -> str:
        """Sends one request and returns its Location header ("" if none)."""
        if not url.startswith("http"):
            url = self.url + url
        req = urllib.request.Request(url, data=body if method in ("PUT", "POST") else None, method=method)
        req.add_header("Authorization", self.auth)
        if content_type:
            req.add_header("Content-Type", content_type)
        with urllib.request.urlopen(req, context=self.context, timeout=30) as resp:
            resp.read()
            return resp.headers.get("Location", "")

    def blob(self, data: bytes) -> dict:
        d = digest(data)
        location = self.request("POST", f"/v2/{REPO}/blobs/uploads/")
        sep = "&" if "?" in location else "?"
        self.request("PUT", f"{location}{sep}digest={d}", data, "application/octet-stream")
        return {"size": len(data), "digest": d}

    def delete_blob(self, d: str) -> None:
        self.request("DELETE", f"/v2/{REPO}/blobs/{d}")

    def manifest(self, tag: str, media_type: str, body: bytes) -> dict:
        self.request("PUT", f"/v2/{REPO}/manifests/{tag}", body, media_type)
        return {"mediaType": media_type, "size": len(body), "digest": digest(body)}


def config(platform: dict, layer: bytes) -> bytes:
    doc = dict(platform)
    doc.update({"config": {"Env": ["PATH=/bin"]}, "rootfs": {"type": "layers", "diff_ids": [digest(layer)]}})
    return json.dumps(doc, separators=(",", ":")).encode()


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit(__doc__)
    reg = Registry(sys.argv[1], sys.argv[2])
    layer = b"c10 layer bytes\n"
    layer_desc = reg.blob(layer)
    amd64 = reg.blob(config({"architecture": "amd64", "os": "linux"}, layer))
    arm64 = reg.blob(config({"architecture": "arm64", "os": "linux", "variant": "v8", "os.features": ["c10"]}, layer))
    win = reg.blob(config({"architecture": "amd64", "os": "windows", "os.version": "10.0.20348.1"}, layer))
    artifact = reg.blob(b"{}")

    def docker_manifest(cfg: dict) -> bytes:
        doc = {"schemaVersion": 2, "mediaType": DOCKER_MANIFEST, "config": dict(mediaType=DOCKER_CONFIG, **cfg), "layers": [dict(mediaType=DOCKER_LAYER, **layer_desc)]}
        return json.dumps(doc, indent=3).encode()

    schema2 = reg.manifest("schema2", DOCKER_MANIFEST, docker_manifest(amd64))
    oci_doc = {"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": dict(mediaType=OCI_CONFIG, **arm64), "layers": [dict(mediaType=OCI_LAYER, **layer_desc)], "annotations": {"org.c10.note": "a<b>&c"}}
    oci = reg.manifest("oci", OCI_MANIFEST, json.dumps(oci_doc, separators=(",", ":")).encode())
    windows = reg.manifest("win", DOCKER_MANIFEST, docker_manifest(win))
    artifact_doc = {"schemaVersion": 2, "mediaType": OCI_MANIFEST, "config": dict(mediaType="application/vnd.c10.config.v1+json", **artifact), "layers": [dict(mediaType=OCI_LAYER, **layer_desc)]}
    reg.manifest("artifact", OCI_MANIFEST, json.dumps(artifact_doc, separators=(",", ":")).encode())
    index_doc = {"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": [
        dict(schema2, platform={"architecture": "amd64", "os": "linux"}),
        dict(oci, platform={"architecture": "arm64", "os": "linux", "variant": "v8"}),
    ], "annotations": {"org.c10.index": "yes"}}
    reg.manifest("index", OCI_INDEX, json.dumps(index_doc, indent=2).encode())
    list_doc = {"schemaVersion": 2, "mediaType": DOCKER_LIST, "manifests": [
        dict(schema2, platform={"architecture": "amd64", "os": "linux"}),
        dict(windows, platform={"architecture": "amd64", "os": "windows", "os.version": "10.0.20348.1"}),
    ]}
    reg.manifest("list", DOCKER_LIST, json.dumps(list_doc, indent=3).encode())
    spaced = {"schemaVersion": 2, "mediaType": DOCKER_MANIFEST, "config": dict(mediaType=DOCKER_CONFIG, **amd64), "layers": [dict(mediaType=DOCKER_LAYER, **layer_desc)]}
    reg.manifest("spaced", DOCKER_MANIFEST, (json.dumps(spaced, indent=4) + "\n").encode())
    lost = reg.blob(config({"architecture": "amd64", "os": "linux", "c10": "noconfig"}, layer))
    reg.manifest("noconfig", DOCKER_MANIFEST, docker_manifest(lost))
    reg.delete_blob(lost["digest"])
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except urllib.error.HTTPError as e:
        raise SystemExit(f"registry_seed.py: {e.code} {e.reason}: {e.read().decode(errors='replace')}")
