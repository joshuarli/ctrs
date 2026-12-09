"""Reads a tar archive on stdin, as `docker export` and `docker cp` write one.

  tar_members.py list NAME...   each named member in archive order:
                                KIND MODE SIZE NAME[ -> LINK], MODE as the
                                header has it (octal), KIND one of f d l h c b p
  tar_members.py typed          how many members carry file-type bits in MODE
  tar_members.py times NAME...  each named member's mtime, in seconds
  tar_members.py strip NAME...  the archive without the named members and
                                what is under them, written to stdout
  tar_members.py write          writes, instead of reading, an archive of a
                                directory t whose members have set times
                                (TIMES), one a hard link and one a symlink
  tar_members.py blobs          each blobs/sha256/ file of `docker save`'s
                                layout: NAME SIZE, in archive order
  tar_members.py layout         `docker save`'s layout: each kind of member
                                once (KIND MODE IDS NAME, a blob as *, IDS
                                how the header writes its uid, gid and
                                device fields), then the key order of
                                index.json and manifest.json
  tar_members.py root           each manifest `docker save`'s index.json
                                names: its media type, its key order, whether
                                it is indented, then its config's and its
                                layers' media types, or for an index each
                                entry's media type with its config's and
                                its artifact type
  tar_members.py digest         the digest of the first entry `docker save`'s
                                index.json lists
  tar_members.py referrers      the entries `docker save`'s index.json lists
                                after the first, as compact JSON, then whole
                                if each one's manifest, config and layers
                                are in the archive, else what is missing
  tar_members.py layers         each layer `docker save`'s manifest.json
                                names: how it is compressed, from its bytes
                                (gzip, zstd or tar), its size and digest,
                                then the digest of the tar it decodes to
  tar_members.py owned          writes an archive of a directory o whose
                                members have set owners (OWNERS), one a
                                set-uid file, one a hard link to it, one a
                                symlink, and one with ids only PAX can hold
"""

import gzip
import hashlib
import io
import json
import subprocess
import sys
import tarfile

KINDS = {
    tarfile.REGTYPE: "f",
    tarfile.AREGTYPE: "f",
    tarfile.DIRTYPE: "d",
    tarfile.SYMTYPE: "l",
    tarfile.LNKTYPE: "h",
    tarfile.CHRTYPE: "c",
    tarfile.BLKTYPE: "b",
    tarfile.FIFOTYPE: "p",
}


# The members `write` makes and their mtimes; t/h is a hard link to t/f.
TIMES = {"t": 1000000000, "t/sub": 1100000000, "t/f": 1200000000, "t/l": 1300000000, "t/zero": 0, "t/zdir": 0}


# The members `owned` makes: kind, uid, gid and mode; o/h is a hard link to o/f.
OWNERS = {
    "o": (tarfile.DIRTYPE, 502, 20, 0o755),
    "o/f": (tarfile.REGTYPE, 1001, 1002, 0o4755),
    "o/l": (tarfile.SYMTYPE, 1003, 1004, 0o777),
    "o/h": (tarfile.LNKTYPE, 1005, 1006, 0o644),
    "o/big": (tarfile.REGTYPE, 3000000, 3000001, 0o2644),
}


def name(member: tarfile.TarInfo) -> str:
    return member.name.rstrip("/")


def write() -> None:
    out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
    for path, kind in (("t", tarfile.DIRTYPE), ("t/sub", tarfile.DIRTYPE), ("t/zdir", tarfile.DIRTYPE), ("t/f", tarfile.REGTYPE), ("t/h", tarfile.LNKTYPE), ("t/l", tarfile.SYMTYPE), ("t/zero", tarfile.REGTYPE), ("t/sub/g", tarfile.REGTYPE)):
        m = tarfile.TarInfo(path)
        m.type = kind
        m.mode = 0o755 if kind == tarfile.DIRTYPE else 0o644
        m.mtime = TIMES.get(path, 1400000000)
        m.linkname = {"t/h": "t/f", "t/l": "f"}.get(path, "")
        data = b"x\n" if kind == tarfile.REGTYPE else b""
        m.size = len(data)
        out.addfile(m, io.BytesIO(data))
    out.close()


def owned() -> None:
    out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
    for path, (kind, uid, gid, mode) in OWNERS.items():
        m = tarfile.TarInfo(path)
        m.type, m.uid, m.gid, m.mode, m.mtime = kind, uid, gid, mode, 1000000000
        m.uname, m.gname = "someone", "somegroup"
        m.linkname = {"o/h": "o/f", "o/l": "f"}.get(path, "")
        data = b"x\n" if kind == tarfile.REGTYPE else b""
        m.size = len(data)
        out.addfile(m, io.BytesIO(data))
    out.close()


def ids(header: bytes) -> str:
    fields = [header[108:116], header[116:124], header[329:337], header[337:345]]
    return "nul" if all(f == bytes(8) for f in fields) else "octal" if all(f == b"0000000\0" for f in fields) else "other"


def keys(value: object) -> str:
    return ",".join(value) if isinstance(value, dict) else ""


def layout() -> None:
    data = sys.stdin.buffer.read()
    archive = tarfile.open(fileobj=io.BytesIO(data), mode="r:")
    lines: list[str] = []
    docs: dict[str, object] = {}
    for m in archive:
        raw = data[m.offset : m.offset + 512]
        shown = raw[0:100].rstrip(b"\0").decode()
        if shown.startswith("blobs/sha256/") and m.isreg():
            shown = "blobs/sha256/*"
        line = f"{KINDS.get(m.type, m.type)} {m.mode:o} {ids(raw)} {shown}"
        if line not in lines:
            lines.append(line)
        if m.name in ("index.json", "manifest.json"):
            docs[m.name] = json.loads(archive.extractfile(m).read(), object_pairs_hook=dict)
    index = docs.get("index.json", {})
    manifest = docs.get("manifest.json", [])
    lines.append(f"index.json {keys(index)} {keys((index.get('manifests') or [{}])[0])}")
    lines.append(f"manifest.json {keys((manifest or [{}])[0])}")
    print("\n".join(lines))


def root() -> None:
    archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
    files = {m.name: archive.extractfile(m).read() for m in archive if m.isreg()}
    if "index.json" not in files:
        print("no index.json")
        return
    for entry in json.loads(files["index.json"])["manifests"]:
        raw = files["blobs/sha256/" + entry["digest"].removeprefix("sha256:")]
        manifest = json.loads(raw, object_pairs_hook=dict)
        form = "indented" if raw.startswith(b"{\n") else "compact"
        if "manifests" in manifest:
            children = []
            for m in manifest["manifests"]:
                child = json.loads(files.get("blobs/sha256/" + m["digest"].removeprefix("sha256:"), b"{}"))
                children.append(" ".join(filter(None, (m["mediaType"], child.get("config", {}).get("mediaType"), child.get("artifactType")))))
            print(f"{entry['mediaType']} {keys(manifest)} {form} {','.join(children)}")
            continue
        layer_types = ",".join(layer["mediaType"] for layer in manifest["layers"])
        print(f"{entry['mediaType']} {keys(manifest)} {form} {manifest['config']['mediaType']} {layer_types}")


def referrers() -> None:
    archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
    files = {m.name: archive.extractfile(m).read() for m in archive if m.isreg()}
    listed = json.loads(files["index.json"], object_pairs_hook=dict)["manifests"][1:]
    print(json.dumps(listed, separators=(",", ":")))

    def blob(d: str) -> str:
        return "blobs/sha256/" + d.removeprefix("sha256:")

    missing = [entry["digest"] for entry in listed if blob(entry["digest"]) not in files]
    for entry in listed:
        if blob(entry["digest"]) in files:
            manifest = json.loads(files[blob(entry["digest"])])
            missing += [b["digest"] for b in [manifest["config"], *manifest["layers"]] if blob(b["digest"]) not in files]
    print("whole" if not missing else "missing " + ",".join(missing))


def layers() -> None:
    archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
    files = {m.name: archive.extractfile(m).read() for m in archive if m.isreg()}
    for image in json.loads(files["manifest.json"]):
        for path in image["Layers"]:
            data = files[path]
            if data[:3] == b"\x1f\x8b\x08":
                kind, tar = "gzip", gzip.decompress(data)
            elif data[:4] == b"\x28\xb5\x2f\xfd" or (
                len(data) >= 8 and data[0] & 0xF0 == 0x50 and data[1:4] == b"\x2a\x4d\x18"
            ):
                kind, tar = "zstd", subprocess.run(["zstd", "-d", "-c", "-q"], input=data, capture_output=True, check=True).stdout
            else:
                kind, tar = "tar", data
            print(f"{kind} {len(data)} sha256:{hashlib.sha256(data).hexdigest()} tar=sha256:{hashlib.sha256(tar).hexdigest()}")


def main() -> int:
    command, wanted = sys.argv[1], sys.argv[2:]
    if command == "layout":
        layout()
        return 0
    if command == "layers":
        layers()
        return 0
    if command == "root":
        root()
        return 0
    if command == "referrers":
        referrers()
        return 0
    if command == "digest":
        archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
        index = next(archive.extractfile(m).read() for m in archive if m.name == "index.json")
        print(json.loads(index)["manifests"][0]["digest"])
        return 0
    if command == "write":
        write()
        return 0
    if command == "owned":
        owned()
        return 0
    archive = tarfile.open(fileobj=sys.stdin.buffer, mode="r|")
    if command == "strip":
        out = tarfile.open(fileobj=sys.stdout.buffer, mode="w|", format=tarfile.PAX_FORMAT)
        for m in archive:
            if any(name(m) == w or name(m).startswith(w + "/") for w in wanted):
                continue
            m.mode &= 0o7777
            out.addfile(m, archive.extractfile(m) if m.isreg() else None)
        out.close()
        return 0
    if command == "blobs":
        for m in archive:
            if m.isreg() and m.name.startswith("blobs/sha256/"):
                print(f"{m.name} {m.size}")
        return 0
    typed = 0
    for m in archive:
        typed += m.mode > 0o7777
        if name(m) not in wanted:
            continue
        if command == "list":
            link = f" -> {m.linkname}" if m.linkname else ""
            print(f"{KINDS.get(m.type, m.type)} {m.mode:o} {m.size} {name(m)}{link}")
        elif command == "times":
            print(f"{name(m)} {int(m.mtime)}")
    if command == "typed":
        print(typed)
    return 0


if __name__ == "__main__":
    sys.exit(main())
