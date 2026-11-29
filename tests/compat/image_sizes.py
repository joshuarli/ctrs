"""Checks an image's sizes at API 1.47 against the blobs its saved archive holds.

    image_sizes.py SOCKET IMAGE CONTAINER

IMAGE was pulled, so its RepoDigest names its index, and the running
CONTAINER was made from it. Prints one line per check, each ending in "yes",
or in "no:" and what was found:

  list            the plain list has no Manifests and Containers -1
  size            the image's Size is its manifests' Total
  image           the host's image manifest is here; its content is its
                  manifest, config and layers as `docker save` writes them;
                  its Total adds an unpacked size; CONTAINER uses it
  absent          an image manifest that is not here counts nothing
  attestations    each attestation names an image manifest of the index
  attestation-here
                  the host manifest's attestation was pulled with it: it is
                  available, and its content is its manifest, config and
                  layers as `docker save` writes them
  inspect         image inspect's Size is the index plus the host's manifest,
                  config and layers
"""

import http.client
import json
import socket
import sys
import tarfile
import urllib.parse


class Unix(http.client.HTTPConnection):
    def __init__(self, path: str):
        super().__init__("engine", timeout=300)
        self.path = path

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.connect(self.path)


def get(sock: str, path: str) -> http.client.HTTPResponse:
    c = Unix(sock)
    c.request("GET", "/v1.47" + path)
    r = c.getresponse()
    if r.status != 200:
        raise SystemExit(f"GET {path}: {r.status} {r.read()[:200]!r}")
    return r


def saved(sock: str, image: str, keep: set[str]) -> tuple[dict[str, int], dict[str, bytes]]:
    """The size of each blob in the image's saved OCI layout, and the bytes of those in `keep`, by digest."""
    sizes: dict[str, int] = {}
    kept: dict[str, bytes] = {}
    with tarfile.open(fileobj=get(sock, "/images/get?" + urllib.parse.urlencode({"names": image})), mode="r|") as tar:
        for member in tar:
            if not member.name.startswith("blobs/sha256/"):
                continue
            digest = "sha256:" + member.name.rsplit("/", 1)[1]
            sizes[digest] = member.size
            if digest in keep and (f := tar.extractfile(member)):
                kept[digest] = f.read()
    return sizes, kept


def check(name: str, ok: bool, found: object) -> None:
    print(f"{name} {'yes' if ok else f'no: {found}'}")


def main() -> None:
    sock, image, container = sys.argv[1:4]
    query = urllib.parse.urlencode({"filters": json.dumps({"reference": [image]})})
    plain = json.load(get(sock, "/images/json?" + query))
    check("list", len(plain) == 1 and "Manifests" not in plain[0] and plain[0].get("Containers") == -1, plain)
    [row] = json.load(get(sock, "/images/json?manifests=1&" + query))
    manifests = row.get("Manifests") or []
    totals = sum(m["Size"]["Total"] for m in manifests)
    check("size", bool(manifests) and row["Size"] == totals, (row["Size"], totals))

    arch = json.load(get(sock, "/version"))["Arch"]
    host = [m for m in manifests if m["Kind"] == "image" and m["Available"] and m["ImageData"]["Platform"].get("architecture") == arch]
    mine = [m for m in manifests if m["Kind"] == "attestation" and any(m["AttestationData"]["For"] == h["ID"] for h in host)]
    sizes, kept = saved(sock, image, {m["ID"] for m in host + mine})
    content = None
    if len(host) == 1 and host[0]["ID"] in kept:
        m = json.loads(kept[host[0]["ID"]])
        content = sizes[host[0]["ID"]] + sum(sizes.get(b["digest"], 0) for b in [m["config"], *m["layers"]])
    if content is None:
        check("image", False, host)
    else:
        data = host[0]["ImageData"]
        unpacked = data["Size"]["Unpacked"]
        check("image", host[0]["Size"] == {"Content": content, "Total": content + unpacked} and unpacked > 0 and any(c.startswith(container) for c in data["Containers"] or []), (content, host[0]))
    absent = [m for m in manifests if m["Kind"] == "image" and not m["Available"]]
    check("absent", all(m["Size"] == {"Content": 0, "Total": 0} and not m["ImageData"]["Containers"] for m in absent), absent)
    images = {m["ID"] for m in manifests if m["Kind"] == "image"}
    attestations = [m for m in manifests if m["Kind"] == "attestation"]
    check("attestations", all(m["AttestationData"]["For"] in images for m in attestations), attestations)
    here = None
    if len(mine) == 1 and mine[0]["ID"] in kept:
        a = json.loads(kept[mine[0]["ID"]])
        blobs = [a["config"], *a["layers"]]
        if all(b["digest"] in sizes for b in blobs):
            here = sizes[mine[0]["ID"]] + sum(sizes[b["digest"]] for b in blobs)
    check("attestation-here", here is not None and mine[0]["Available"] and mine[0]["Size"] == {"Content": here, "Total": here}, (here, mine))

    inspect = json.load(get(sock, f"/images/{urllib.parse.quote(image, safe='/:@')}/json"))
    index = next((d.split("@", 1)[1] for d in inspect["RepoDigests"] if "@" in d), "")
    want = sizes.get(index, 0) + (content or 0)
    check("inspect", index in sizes and content is not None and inspect["Size"] == want, (inspect["Size"], want))


if __name__ == "__main__":
    main()
