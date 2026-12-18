#!/usr/bin/env python3
"""Isolated Smol Studio headless adapter for the native benchmark harness.

The adapter pins and verifies both products, gives each arm scratch HOME,
DOCKER_CONFIG, VM storage, sockets and data roots, resolves Studio's private
socket from its smol context instead of trusting a default context, and
counts only processes whose command line names this arm's workspace.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

BENCH = Path(__file__).resolve().parent
REPO = BENCH.parents[1]
PINS_FILE = BENCH / "smol-studio-macos.pins.json"
DEFAULT_PINS_DIR = REPO / ".work" / "tmp" / "smol-studio-pins"
SHORT_ROOT_BASE = Path.home() / ".s" / "smsh"
PLUGIN_NAMES = ("docker-compose", "docker-buildx")
MARKER_NAME = ".smol-studio-shootout"


def utcnow() -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with Path(path).open("rb") as source:
        for block in iter(lambda: source.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def sha256_sparse_file(path: Path) -> str:
    size = path.stat().st_size
    fd = os.open(path, os.O_RDONLY)
    try:
        digest = hashlib.sha256(b"sparse-extent-v1")
        digest.update(size.to_bytes(8, "little"))
        pos, extents = 0, 0
        while pos < size:
            try:
                start = os.lseek(fd, pos, os.SEEK_DATA)
            except OSError:
                break
            if start >= size:
                break
            try:
                end = os.lseek(fd, start, os.SEEK_HOLE)
            except OSError:
                end = size
            end = min(end, size)
            if end <= start:
                break
            inner = hashlib.sha256()
            remaining = end - start
            os.lseek(fd, start, os.SEEK_SET)
            while remaining > 0:
                chunk = os.read(fd, min(1 << 20, remaining))
                if not chunk:
                    break
                inner.update(chunk)
                remaining -= len(chunk)
            digest.update(start.to_bytes(8, "little"))
            digest.update((end - start).to_bytes(8, "little"))
            digest.update(inner.digest())
            extents += 1
            pos = end
        if extents == 0 and size > 0:
            return sha256_file(path)
        return digest.hexdigest()
    finally:
        os.close(fd)


def load_pins(path: Path | None = None) -> dict:
    return json.loads((path or PINS_FILE).read_text())


def pins_dir_from_env(value: str | Path | None = None) -> Path:
    return Path(value or os.environ.get("NP_SMOL_PINS_DIR") or DEFAULT_PINS_DIR).resolve()


def verify_pins(root: Path, pins: dict | None = None) -> dict:
    pins = pins or load_pins()
    root = Path(root)
    mismatches: list[str] = []
    checked: dict[str, str] = {}

    def need(relative: str, expected: str, label: str) -> None:
        path = root / relative
        if not path.is_file():
            mismatches.append(f"missing {label}: {path}")
            return
        actual = sha256_file(path)
        checked[label] = actual
        if actual != expected:
            mismatches.append(f"{label} sha256 {actual} != {expected}")

    ctrs = pins["ctrs"]
    need(ctrs["binary"]["path"], ctrs["binary"]["sha256"], "ctrs binary")
    need(ctrs["binary"]["archive"], ctrs["binary"]["archive_sha256"], "ctrs binary archive")
    need(ctrs["guest"]["archive"], ctrs["guest"]["archive_sha256"], "ctrs guest archive")
    for name, expected in ctrs["guest"]["files"].items():
        path = root / ctrs["guest"]["dir"] / name
        if name == "data.img":
            if not path.is_file():
                mismatches.append(f"missing ctrs guest data disk: {path}")
            elif path.stat().st_size != ctrs["guest"]["data_img_logical_bytes"]:
                mismatches.append(f"ctrs guest data disk size {path.stat().st_size} != "
                                  f"{ctrs['guest']['data_img_logical_bytes']}")
            else:
                actual = sha256_sparse_file(path)
                checked["ctrs guest data.img"] = actual
                if actual != expected:
                    mismatches.append(f"ctrs guest data.img sparse sha256 {actual} != {expected}")
        else:
            need(f"{ctrs['guest']['dir']}/{name}", expected, f"ctrs guest {name}")
    need("ctrs/SHA256SUMS", ctrs["sha256sums_sha256"], "ctrs SHA256SUMS")

    studio = pins["studio"]
    need(studio["package"]["path"], studio["package"]["sha256"], "Studio DMG")
    need(studio["package"]["path"] + ".sha256", studio["package"]["checksum_file_sha256"],
         "Studio DMG checksum file")
    for relative, expected in studio["binaries"].items():
        need(f"{studio['app_dir']}/{relative}", expected, f"Studio {relative}")

    client = pins["shared_client"]
    need(client["docker"]["path"], client["docker"]["sha256"], "Docker CLI")
    need(client["compose"]["path"], client["compose"]["sha256"], "Compose plugin")
    need(client["buildx"]["path"], client["buildx"]["sha256"], "Buildx plugin")
    need(pins["engine_image"]["archive_path"], pins["engine_image"]["archive_sha256"],
         "Studio engine image archive")
    for key in ("tar_image", "python_image", "rust_image"):
        if isinstance(pins.get(key), dict):
            verify_image_archive(root, pins[key], key, mismatches)
    if isinstance(pins.get("kernel_source"), dict):
        kernel = pins["kernel_source"]
        need(kernel["path"], kernel["sha256"], "kernel source tarball")

    return {"ok": not mismatches, "root": str(root), "mismatches": mismatches,
            "checked": checked, "pins_file": str(PINS_FILE)}


def image_pin_blobs(pin: dict) -> dict:
    """blob filename suffix → digest for every blob a registry image pin records."""
    blobs = pin["blobs"]
    digests = [blobs["manifest"], blobs["config"], *blobs["layers"]]
    return {digest.split(":", 1)[1]: digest for digest in digests}


def verify_image_archive(root: Path, pin: dict, label: str, mismatches: list[str]) -> None:
    archive_path = root / pin["archive_path"]
    if not archive_path.is_file():
        mismatches.append(f"missing {label} archive: {archive_path}")
        return
    import tarfile
    expected = image_pin_blobs(pin)
    seen = set()
    try:
        with tarfile.open(archive_path) as archive:
            for name in archive.getnames():
                blob = Path(name).name
                if blob in expected and name.startswith("blobs/"):
                    data = archive.extractfile(name).read()
                    actual = "sha256:" + hashlib.sha256(data).hexdigest()
                    if actual != expected[blob]:
                        mismatches.append(
                            f"{label} blob {name} sha256 {actual} != {expected[blob]}")
                    seen.add(blob)
    except (OSError, tarfile.TarError) as exc:
        mismatches.append(f"unreadable {label} archive: {exc}")
    for missing in sorted(set(expected) - seen):
        mismatches.append(f"{label} archive lacks blob {missing}")


def fetch_pins(root: Path, pins: dict | None = None) -> dict:
    """Download, checksum-verify and unpack the pinned artifacts into root."""
    pins = pins or load_pins()
    root = Path(root)
    root.mkdir(parents=True, exist_ok=True)
    ctrs = pins["ctrs"]
    studio = pins["studio"]

    def download(url: str, destination: Path) -> None:
        destination.parent.mkdir(parents=True, exist_ok=True)
        if destination.is_file():
            return
        tmp = destination.with_name(destination.name + ".part")
        try:
            subprocess.run(["curl", "-fsSL", "-o", str(tmp), url], check=True)
            tmp.replace(destination)
        finally:
            tmp.unlink(missing_ok=True)

    ctrs_dir = root / "ctrs"
    download(ctrs["sha256sums_url"], ctrs_dir / "SHA256SUMS")
    if sha256_file(ctrs_dir / "SHA256SUMS") != ctrs["sha256sums_sha256"]:
        raise RuntimeError("ctrs SHA256SUMS checksum mismatch")
    sums = {}
    for line in (ctrs_dir / "SHA256SUMS").read_text().splitlines():
        digest, name = line.split()
        sums[name] = digest
    for name, url_key, sha_key in (
            (Path(ctrs["binary"]["archive"]).name, "archive_url", "archive_sha256"),
            (Path(ctrs["guest"]["archive"]).name, "archive_url", "archive_sha256")):
        url = (ctrs["binary"][url_key] if name == Path(ctrs["binary"]["archive"]).name
               else ctrs["guest"][url_key])
        download(url, ctrs_dir / name)
        actual = sha256_file(ctrs_dir / name)
        if actual != sums.get(name) or actual != ctrs["binary" if name == Path(ctrs["binary"]["archive"]).name else "guest"][sha_key]:
            raise RuntimeError(f"ctrs archive checksum mismatch: {name}")
    subprocess.run(["rm", "-rf", str(ctrs_dir / "extracted"), str(ctrs_dir / "guest")], check=True)
    (ctrs_dir / "extracted").mkdir()
    (ctrs_dir / "guest").mkdir()
    subprocess.run(["tar", "-xJf", str(ctrs_dir / Path(ctrs["binary"]["archive"]).name),
                    "-C", str(ctrs_dir / "extracted")], check=True)
    subprocess.run(["tar", "-xJf", str(ctrs_dir / Path(ctrs["guest"]["archive"]).name),
                    "-C", str(ctrs_dir / "guest")], check=True)

    studio_dir = root / "studio"
    package = studio_dir / Path(studio["package"]["path"]).name
    download(studio["package"]["url"], package)
    download(studio["package"]["checksum_url"], studio_dir / (package.name + ".sha256"))
    expected_line = (studio_dir / (package.name + ".sha256")).read_text().strip()
    expected = expected_line.split()[0]
    if sha256_file(package) != expected or expected != studio["package"]["sha256"]:
        raise RuntimeError("Studio DMG checksum mismatch")
    mount = studio_dir / "mnt"
    app = studio_dir / "app"
    if app.exists():
        # cp -R from the read-only DMG preserves read-only modes, which a
        # plain rm -rf cannot descend into on a re-fetch.
        subprocess.run(["chmod", "-R", "u+w", str(app)], check=True)
        subprocess.run(["rm", "-rf", str(app)], check=True)
    mount.mkdir()
    mounted = False
    try:
        subprocess.run(["hdiutil", "attach", "-nobrowse", "-readonly",
                        "-mountpoint", str(mount), str(package)],
                       check=True, stdout=subprocess.DEVNULL)
        mounted = True
        subprocess.run(["cp", "-R", str(mount / "Smol Studio.app"), str(app)], check=True)
    finally:
        if mounted:
            subprocess.run(["hdiutil", "detach", str(mount)], check=True,
                           stdout=subprocess.DEVNULL)
        shutil.rmtree(mount, ignore_errors=True)

    for key in ("tar_image", "python_image", "rust_image"):
        if isinstance(pins.get(key), dict):
            _ensure_registry_archive(root, pins[key])
    if isinstance(pins.get("kernel_source"), dict):
        kernel = pins["kernel_source"]
        download(kernel["url"], root / kernel["path"])
        if sha256_file(root / kernel["path"]) != kernel["sha256"]:
            raise RuntimeError("kernel source tarball checksum mismatch")
    receipt = verify_pins(root, pins)
    if not receipt["ok"]:
        raise RuntimeError("pinned artifacts failed verification: " +
                           "; ".join(receipt["mismatches"]))
    return receipt


def _registry_bytes(repository: str, path: str, token: str, accept: str | None = None) -> bytes:
    import urllib.request
    headers = {"Authorization": f"Bearer {token}"}
    if accept:
        headers["Accept"] = accept
    request = urllib.request.Request(f"https://registry-1.docker.io/v2/{repository}/{path}",
                                     headers=headers)
    with urllib.request.urlopen(request, timeout=300) as response:
        return response.read()


def _ensure_registry_archive(root: Path, pin: dict) -> Path:
    """Download the pinned arm64 blobs and write a docker-load archive."""
    import io
    import tarfile
    import urllib.request
    archive = root / pin["archive_path"]
    if archive.is_file():
        return archive
    repository = pin.get("repository", "library/debian")
    token_url = ("https://auth.docker.io/token?service=registry.docker.io"
                 f"&scope=repository:{repository}:pull")
    token = json.loads(urllib.request.urlopen(token_url, timeout=60).read())["token"]
    manifest_digest = pin["blobs"]["manifest"]
    manifest_bytes = _registry_bytes(
        repository, f"manifests/{manifest_digest}", token,
        "application/vnd.oci.image.manifest.v1+json")
    if "sha256:" + hashlib.sha256(manifest_bytes).hexdigest() != manifest_digest:
        raise RuntimeError(f"{pin['reference']} manifest digest mismatch")
    manifest = json.loads(manifest_bytes)
    config_digest = manifest["config"]["digest"]
    layer_digests = [layer["digest"] for layer in manifest["layers"]]
    if config_digest != pin["blobs"]["config"] or layer_digests != pin["blobs"]["layers"]:
        raise RuntimeError(f"pinned {pin['reference']} blob digests differ from the registry manifest")
    config_bytes = _registry_bytes(repository, f"blobs/{config_digest}", token)
    if "sha256:" + hashlib.sha256(config_bytes).hexdigest() != config_digest:
        raise RuntimeError(f"{pin['reference']} config blob digest mismatch")
    layer_blobs = []
    for layer_digest in layer_digests:
        data = _registry_bytes(repository, f"blobs/{layer_digest}", token)
        if "sha256:" + hashlib.sha256(data).hexdigest() != layer_digest:
            raise RuntimeError(f"{pin['reference']} layer blob digest mismatch")
        layer_blobs.append((layer_digest.split(":", 1)[1], data))
    config_hex = config_digest.split(":", 1)[1]
    manifest_hex = manifest_digest.split(":", 1)[1]
    manifest_json = json.dumps([{"Config": f"blobs/sha256/{config_hex}",
                                 "RepoTags": [pin["reference"]],
                                 "Layers": [f"blobs/sha256/{hexid}" for hexid, _ in layer_blobs]}],
                               separators=(",", ":")).encode()
    index_json = json.dumps({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [{"mediaType": "application/vnd.oci.image.manifest.v1+json",
                       "digest": manifest_digest, "size": len(manifest_bytes),
                       "annotations": {
                           "containerd.io/distribution.source.docker.io": repository,
                           "io.containerd.image.name":
                               "docker.io/library/" + pin["reference"],
                           "org.opencontainers.image.ref.name":
                               pin["reference"].rsplit(":", 1)[-1]}}]},
        separators=(",", ":")).encode()
    oci_layout = b'{"imageLayoutVersion":"1.0.0"}'
    members = [
        ("blobs", None, 0o755, None),
        ("blobs/sha256", None, 0o755, None),
        (f"blobs/sha256/{manifest_hex}", manifest_bytes, 0o444, tarfile.REGTYPE),
        (f"blobs/sha256/{config_hex}", config_bytes, 0o444, tarfile.REGTYPE),
        ("index.json", index_json, 0o644, tarfile.REGTYPE),
        ("manifest.json", manifest_json, 0o644, tarfile.REGTYPE),
        ("oci-layout", oci_layout, 0o444, tarfile.REGTYPE),
    ]
    for index, (hexid, data) in enumerate(layer_blobs):
        members.insert(3 + index, (f"blobs/sha256/{hexid}", data, 0o444, tarfile.REGTYPE))
    temporary = archive.with_name(archive.name + ".part")
    try:
        with tarfile.open(temporary, "w") as tar:
            for name, data, mode, kind in members:
                info = tarfile.TarInfo(name)
                info.mode = mode
                info.uid = info.gid = 0
                info.mtime = 0
                if kind is None:
                    info.type = tarfile.DIRTYPE
                    tar.addfile(info)
                else:
                    info.type = kind
                    info.size = len(data)
                    tar.addfile(info, io.BytesIO(data))
        temporary.replace(archive)
    finally:
        temporary.unlink(missing_ok=True)
    return archive


def _write_marker(directory: Path) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / MARKER_NAME).write_text("ctrs smol-studio headless shootout scratch\n")


def _remove_marked(directory: Path) -> bool:
    directory = Path(directory)
    if not (directory / MARKER_NAME).is_file():
        return False
    shutil.rmtree(directory)
    return True


def _short_data_root(workspace: Path) -> Path:
    key = hashlib.sha256(str(Path(workspace).resolve()).encode()).hexdigest()[:10]
    return SHORT_ROOT_BASE / key


def prepare_ctrs_workspace(workspace: Path, pins_dir: Path) -> dict:
    workspace = Path(workspace)
    _write_marker(workspace)
    home = workspace / "home"
    config = workspace / "docker-config"
    plugins = config / "cli-plugins"
    for path in (home, plugins):
        path.mkdir(parents=True, exist_ok=True)
    pins = load_pins()
    client = pins["shared_client"]
    pins_dir = Path(pins_dir).resolve()
    for name, key in zip(PLUGIN_NAMES, ("compose", "buildx")):
        target = pins_dir / client[key]["path"]
        link = plugins / name
        if link.is_symlink() or link.exists():
            link.unlink()
        try:
            os.link(target, link)
        except OSError:
            shutil.copy2(target, link)
    return {"home": home, "docker_config": config, "plugins": plugins}


def ctrs_environment(workspace: Path, pins_dir: Path) -> dict:
    prepared = prepare_ctrs_workspace(workspace, pins_dir)
    pins = load_pins()
    return {
        "HOME": str(prepared["home"]),
        "DOCKER_CONFIG": str(prepared["docker_config"]),
        "CTRS_GUEST_DIR": str(Path(pins_dir) / pins["ctrs"]["guest"]["dir"]),
        "CTRS_ROSETTA": "off",
    }


def verify_endpoint_identity(identity: dict, expected_os: str = "linux") -> None:
    if identity.get("Os", identity.get("os")) not in (expected_os,):
        raise ValueError(f"unexpected server OS: {identity}")
    arch = identity.get("Arch", identity.get("arch"))
    if arch not in ("arm64", "aarch64"):
        raise ValueError(f"unexpected server architecture: {identity}")
    if not identity.get("ServerVersion", identity.get("server_version")):
        raise ValueError(f"missing server version: {identity}")


class StudioAdapter:
    """One isolated Smol Studio engine workspace and its processes."""

    def __init__(self, workspace: Path, run_id: str, pins_dir: Path | None = None):
        self.dir = Path(workspace)
        self.run_id = run_id
        self.pins_dir = pins_dir_from_env(pins_dir)
        self.pins = load_pins()
        self.app = self.pins_dir / self.pins["studio"]["app_dir"]
        self.studio_bin = self.app / "Contents/MacOS/smol-studio"
        self.engine_bin = self.app / "Contents/Resources/engine/smolvm"
        self.docker_bin = self.pins_dir / self.pins["shared_client"]["docker"]["path"]
        self.home = self.dir / "home"
        self.docker_config = self.dir / "docker-config"
        self.short_root = _short_data_root(self.dir)
        self.smolvm_data = self.short_root / "v"
        self.socket: str | None = None
        self.prepare_log = self.dir / "prepare-containers.log"

    def setup(self) -> None:
        _write_marker(self.dir)
        _write_marker(self.short_root)
        for path in (self.home, self.docker_config / "cli-plugins", self.smolvm_data):
            path.mkdir(parents=True, exist_ok=True)
        pins_dir = self.pins_dir.resolve()
        for name, key in zip(PLUGIN_NAMES, ("compose", "buildx")):
            target = pins_dir / self.pins["shared_client"][key]["path"]
            link = self.docker_config / "cli-plugins" / name
            if link.is_symlink() or link.exists():
                link.unlink()
            try:
                os.link(target, link)
            except OSError:
                shutil.copy2(target, link)

    def env(self, extra: dict | None = None) -> dict:
        env = os.environ.copy()
        env["HOME"] = str(self.home)
        env["DOCKER_CONFIG"] = str(self.docker_config)
        env["SMOLVM_DATA_DIR"] = str(self.smolvm_data)
        env["PATH"] = os.pathsep.join([str(self.docker_bin.parent), env.get("PATH", "")])
        env["BUILDX_CONFIG"] = str(self.dir / "buildx")
        for key in ("DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_TLS_VERIFY",
                    "COMPOSE_PROJECT_NAME", "COMPOSE_FILE", "BUILDX_BUILDER",
                    "DISPLAY", "WAYLAND_DISPLAY"):
            env.pop(key, None)
        if self.socket:
            env["DOCKER_HOST"] = self.socket
        if extra:
            env.update(extra)
        return env

    def resolve_socket(self) -> str:
        meta_root = self.docker_config / "contexts" / "meta"
        matches = []
        for meta_path in sorted(meta_root.glob("*/meta.json")):
            meta = json.loads(meta_path.read_text())
            if meta.get("Name") == "smol":
                host = meta.get("Endpoints", {}).get("docker", {}).get("Host")
                if host:
                    matches.append(host)
        if len(matches) != 1:
            raise ValueError(f"expected one smol context socket, found {matches}")
        host = matches[0]
        if not host.startswith("unix://"):
            raise ValueError(f"smol context is not a Unix socket: {host}")
        path = host.removeprefix("unix://")
        if not Path(path).is_absolute() or not path.startswith(str(self.smolvm_data)):
            raise ValueError(f"smol socket escapes isolated VM storage: {path}")
        if len(os.fsencode(path)) >= 104:
            raise ValueError(f"smol socket path exceeds the macOS Unix-socket limit: {path}")
        if not Path(path).exists():
            raise ValueError(f"smol socket does not exist: {path}")
        self.socket = host
        return host

    def docker_sh(self, args: list[str], env_extra: dict | None = None,
                  timeout: float = 120, check: bool = True) -> subprocess.CompletedProcess:
        cp = subprocess.run([str(self.docker_bin), *args], env=self.env(env_extra),
                            capture_output=True, text=True, timeout=timeout)
        if check and cp.returncode != 0:
            raise RuntimeError(
                f"docker {' '.join(args[:3])} failed ({cp.returncode}): "
                f"{(cp.stderr or cp.stdout).strip()[:400]}")
        return cp

    def endpoint_identity(self) -> dict:
        if not self.socket:
            self.resolve_socket()
        info = self.docker_sh(["info", "--format", "{{json .}}"], timeout=60)
        data = json.loads(info.stdout)
        version = self.docker_sh(["version", "--format", "{{json .Server}}"], timeout=30)
        server = json.loads(version.stdout)
        identity = {
            "ServerVersion": server.get("Version"),
            "APIVersion": server.get("ApiVersion"),
            "Os": server.get("Os"),
            "Arch": server.get("Arch"),
            "KernelVersion": server.get("KernelVersion"),
            "NCPU": data.get("NCPU"),
            "MemTotal": data.get("MemTotal"),
            "Driver": data.get("Driver"),
            "OperatingSystem": data.get("OperatingSystem"),
        }
        verify_endpoint_identity(identity)
        return identity

    def prepare(self, timeout: float = 600) -> dict:
        self.setup()
        started = time.monotonic()
        cp = subprocess.run([str(self.studio_bin), "--prepare-containers"], env=self.env(),
                            capture_output=True, text=True, timeout=timeout)
        wall = time.monotonic() - started
        log = {
            "utc": utcnow(), "command": [str(self.studio_bin), "--prepare-containers"],
            "returncode": cp.returncode, "wall_seconds": wall,
            "stdout": cp.stdout, "stderr": cp.stderr,
            "home": str(self.home), "docker_config": str(self.docker_config),
            "smolvm_data_dir": str(self.smolvm_data),
        }
        self.prepare_log.write_text(json.dumps(log, indent=2) + "\n")
        if cp.returncode != 0:
            raise RuntimeError(
                f"smol-studio --prepare-containers failed ({cp.returncode}): "
                f"{(cp.stderr or cp.stdout).strip()[:600]}")
        self.resolve_socket()
        identity = self.endpoint_identity()
        return {"prepare_wall_seconds": wall, "socket": self.socket,
                "identity": identity, "prepare_log": str(self.prepare_log)}

    def processes(self) -> list[dict]:
        cp = subprocess.run(["ps", "-axo", "pid=,ppid=,etime=,command="],
                            capture_output=True, text=True, timeout=10)
        needles = [str(self.smolvm_data)]
        if self.socket:
            needles.append(self.socket.removeprefix("unix://"))
        if self.dir.exists():
            needles.append(str(self.dir))
        found = []
        for line in cp.stdout.splitlines():
            fields = line.strip().split(None, 3)
            if len(fields) < 4:
                continue
            pid, ppid, etime, command = fields
            if not any(needle and needle in command for needle in needles):
                continue
            if "/bin/sh" in command and "smol" not in command:
                continue
            if "python" in command and "smol_studio.py" in command:
                continue
            found.append({"pid": int(pid), "ppid": int(ppid), "etime": etime,
                          "command": command})
        return found

    def is_running(self) -> bool:
        if not self.docker_config.exists():
            return False
        try:
            self.resolve_socket()
            self.endpoint_identity()
            return True
        except Exception:
            return False

    def stop(self, timeout: float = 30) -> dict:
        record = {"uts": utcnow(), "before": self.processes(), "stop_command": None,
                  "returncode": None, "remaining": []}
        if self.engine_bin.is_file():
            cp = subprocess.run([str(self.engine_bin), "machine", "stop",
                                 "--name", "smol-studio-containers"],
                                env=self.env(), capture_output=True, text=True,
                                timeout=timeout)
            record["stop_command"] = [str(self.engine_bin), "machine", "stop",
                                      "--name", "smol-studio-containers"]
            record["returncode"] = cp.returncode
            record["stdout"] = cp.stdout
            record["stderr"] = cp.stderr
        deadline = time.monotonic() + timeout
        remaining = self.processes()
        while remaining and time.monotonic() < deadline:
            time.sleep(0.25)
            remaining = self.processes()
        if remaining:
            for proc in remaining:
                try:
                    os.kill(proc["pid"], signal.SIGTERM)
                except ProcessLookupError:
                    pass
            time.sleep(2)
            remaining = self.processes()
            for proc in remaining:
                try:
                    os.kill(proc["pid"], signal.SIGKILL)
                except ProcessLookupError:
                    pass
            time.sleep(0.5)
            remaining = self.processes()
        record["remaining"] = remaining
        self.socket = None
        return record

    def reset(self) -> bool:
        self.stop()
        removed = _remove_marked(self.short_root)
        removed = _remove_marked(self.dir) or removed
        return removed


def _endpoint_from_engine(engine, timeout: float = 120) -> dict:
    """Identity for a runner.Engine using its explicit isolated socket."""
    version = json.loads(engine.sh(["version", "--format", "{{json .Server}}"],
                                   timeout=timeout).stdout)
    info = json.loads(engine.sh(["info", "--format", "{{json .}}"], timeout=timeout).stdout)
    identity = {
        "ServerVersion": version.get("Version"),
        "APIVersion": version.get("ApiVersion"),
        "Os": version.get("Os"),
        "Arch": version.get("Arch"),
        "KernelVersion": version.get("KernelVersion"),
        "NCPU": info.get("NCPU"),
        "MemTotal": info.get("MemTotal"),
        "Driver": info.get("Driver"),
        "OperatingSystem": info.get("OperatingSystem"),
    }
    verify_endpoint_identity(identity)
    return identity


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    sub = ap.add_subparsers(dest="command", required=True)
    p = sub.add_parser("pins", help="verify or fetch pinned artifacts")
    p.add_argument("--dir", type=Path, default=None)
    p.add_argument("--fetch", action="store_true")
    p = sub.add_parser("prepare", help="prepare one isolated Studio arm and verify its endpoint")
    p.add_argument("--dir", type=Path, required=True)
    p.add_argument("--pins-dir", type=Path, default=None)
    p.add_argument("--smoke", action="store_true")
    args = ap.parse_args()
    if args.command == "pins":
        root = args.dir or pins_dir_from_env()
        receipt = fetch_pins(root) if args.fetch else verify_pins(root)
        print(json.dumps(receipt, indent=2))
        return 0 if receipt["ok"] else 1
    if args.command == "prepare":
        adapter = StudioAdapter(args.dir, "manual", args.pins_dir)
        result = adapter.prepare()
        print(json.dumps(result, indent=2))
        if args.smoke:
            print(json.dumps(adapter.stop(), indent=2))
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
