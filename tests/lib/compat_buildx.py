#!/usr/bin/env python3
"""Artifact readers for tests/compat-buildx.sh.

Subcommands print one value and exit 0 when they could read it:

  free-port                      a free 127.0.0.1 TCP port
  wait-registry HOST:PORT        until /v2/ answers (30 s)
  registry HOST:PORT REPO REF FIELD
                                 the pushed manifest, read as a client would;
                                 FIELD is label, platforms, attestations,
                                 digest or annotation:KEY; prints "missing (...)" when
                                 the registry has no such manifest
                                 (FIELD exists prints present);
                                 COMPAT_REGISTRY_AUTH=USER:PASSWORD sends
                                 basic credentials
  oci-label FILE                 the compat.case label of an OCI layout tar
  oci-layout FILE                the platforms of an OCI layout tar whose
                                 every blob the index names is present with
                                 its digest and size; else what is wrong
  archive-tags FILE              RepoTags of a docker archive's manifest.json
  archive-root FILE              the digests index.json names in an archive

Invoked as docker-credential-* it is a file-backed credential helper that
keeps credentials in $DOCKER_CONFIG/creds.json.
"""

import base64
import hashlib
import json
import os
import socket
import sys
import tarfile
import time
import urllib.error
import urllib.request

LABEL = "compat.case"
ATTESTATION = "attestation-manifest"
ACCEPT = ", ".join(
    [
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ]
)


def is_attestation(descriptor: dict) -> bool:
    return descriptor.get("annotations", {}).get("vnd.docker.reference.type") == ATTESTATION


def credential(command: str) -> int:
    path = os.path.join(os.environ["DOCKER_CONFIG"], "creds.json")
    body = sys.stdin.read().strip()
    try:
        with open(path, encoding="utf-8") as f:
            store = json.load(f)
    except (OSError, ValueError):
        store = {}
    if command == "get":
        if body not in store:
            print("credentials not found in native keychain")
            return 1
        print(json.dumps({"ServerURL": body, **store[body]}))
        return 0
    if command == "list":
        print(json.dumps({k: v["Username"] for k, v in store.items()}))
        return 0
    if command == "store":
        p = json.loads(body)
        store[p["ServerURL"]] = {"Username": p["Username"], "Secret": p["Secret"]}
    elif command == "erase":
        store.pop(body, None)
    else:
        print(f"unknown credential command {command}", file=sys.stderr)
        return 2
    with open(path, "w", encoding="utf-8") as f:
        json.dump(store, f)
    return 0


def free_port() -> None:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        print(s.getsockname()[1])


def wait_registry(reg: str) -> int:
    deadline = time.monotonic() + 30
    while True:
        try:
            with urllib.request.urlopen(f"http://{reg}/v2/", timeout=5):
                return 0
        except urllib.error.HTTPError as e:
            if e.code == 401:
                return 0
            raise
        except OSError:
            if time.monotonic() > deadline:
                print(f"registry {reg} did not answer", file=sys.stderr)
                return 1
            time.sleep(0.5)


def registry(reg: str, repo: str, ref: str, field: str) -> None:
    headers = {"Accept": ACCEPT}
    if auth := os.environ.get("COMPAT_REGISTRY_AUTH"):
        headers["Authorization"] = "Basic " + base64.b64encode(auth.encode()).decode()

    def read(path: str) -> bytes:
        req = urllib.request.Request(f"http://{reg}/v2/{repo}/{path}", headers=headers)
        with urllib.request.urlopen(req, timeout=30) as r:
            return r.read()

    def get(path: str) -> dict:
        return json.loads(read(path))

    try:
        raw = read(f"manifests/{ref}")
    except OSError as e:
        print(f"missing ({e})")
        return
    root = json.loads(raw)
    entries = root.get("manifests")
    images = [m for m in entries or [] if not is_attestation(m)]
    if field == "exists":
        print("present")
    elif field == "digest":
        print("sha256:" + hashlib.sha256(raw).hexdigest())
    elif field == "platforms":
        if entries is None:
            print("single")
        else:
            print(",".join(sorted(f'{m["platform"]["os"]}/{m["platform"]["architecture"]}' for m in images)))
    elif field == "attestations":
        print(len(entries or []) - len(images))
    elif field.startswith("annotation:"):
        key = field.split(":", 1)[1]
        found = root.get("annotations", {}).get(key)
        for m in images:
            found = found or get(f"manifests/{m['digest']}").get("annotations", {}).get(key)
        print(found or "none")
    elif field == "label":
        manifest = get(f"manifests/{images[0]['digest']}") if entries is not None else root
        config = get(f"blobs/{manifest['config']['digest']}")
        print(config.get("config", {}).get("Labels", {}).get(LABEL, "none"))
    else:
        raise SystemExit(f"unknown registry field {field}")


def oci_label(path: str) -> None:
    with tarfile.open(path) as t:
        def blob(digest: str) -> dict:
            return json.load(t.extractfile("blobs/sha256/" + digest.split(":", 1)[1]))

        index = json.load(t.extractfile("index.json"))
        m = blob(index["manifests"][0]["digest"])
        while "manifests" in m:
            m = blob([x for x in m["manifests"] if not is_attestation(x)][0]["digest"])
        print(blob(m["config"]["digest"]).get("config", {}).get("Labels", {}).get(LABEL, "none"))


def oci_layout(path: str) -> None:
    with tarfile.open(path) as t:
        def read(descriptor: dict) -> bytes | None:
            algorithm, hexdigest = descriptor["digest"].split(":", 1)
            try:
                f = t.extractfile(f"blobs/{algorithm}/{hexdigest}")
            except KeyError:
                return None
            h, data, size = hashlib.sha256(), bytearray(), 0
            while chunk := f.read(1 << 20):
                h.update(chunk)
                size += len(chunk)
                if len(data) < 1 << 20:
                    data += chunk
            if algorithm != "sha256" or h.hexdigest() != hexdigest or size != descriptor["size"]:
                return None
            return bytes(data)

        if "oci-layout" not in t.getnames():
            print("no oci-layout file")
            return
        index = json.load(t.extractfile("index.json"))
        platforms = []
        pending = [(d, None) for d in index["manifests"]]
        while pending:
            descriptor, platform = pending.pop()
            body = read(descriptor)
            if body is None:
                print(f"missing or corrupt {descriptor['digest']}")
                return
            manifest = json.loads(body)
            if "manifests" in manifest:
                pending += [(m, m.get("platform")) for m in manifest["manifests"] if not is_attestation(m)]
                continue
            for blob in [manifest["config"], *manifest["layers"]]:
                if read(blob) is None:
                    print(f"missing or corrupt {blob['digest']}")
                    return
            if platform:
                platforms.append(f'{platform["os"]}/{platform["architecture"]}')
        print(",".join(sorted(platforms)))


def archive_tags(path: str) -> None:
    with tarfile.open(path) as t:
        manifest = json.load(t.extractfile("manifest.json"))
    print(",".join(tag for m in manifest for tag in m.get("RepoTags") or []))


def archive_root(path: str) -> None:
    with tarfile.open(path) as t:
        index = json.load(t.extractfile("index.json"))
    print(",".join(m["digest"] for m in index["manifests"]))


def main(argv: list[str]) -> int:
    if os.path.basename(argv[0]).startswith("docker-credential-"):
        return credential(argv[1])
    command, args = argv[1], argv[2:]
    if command == "free-port":
        free_port()
    elif command == "wait-registry":
        return wait_registry(*args)
    elif command == "registry":
        registry(*args)
    elif command == "oci-label":
        oci_label(*args)
    elif command == "oci-layout":
        oci_layout(*args)
    elif command == "archive-tags":
        archive_tags(*args)
    elif command == "archive-root":
        archive_root(*args)
    else:
        print(__doc__, file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
