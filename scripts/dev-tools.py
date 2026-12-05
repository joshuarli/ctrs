"""Install the pinned development tools.

Usage: sh bootstrap/buildlib-run -- scripts/dev-tools.py

bootstrap/buildlib-run (vendored from laputa-systems/buildlib) supplies the
pinned CPython 3.15 with laputa-buildlib importable. This script links that
interpreter and the Node pinned in sources.lock.json into
$XDG_DATA_HOME/ctrs-dev/bin (default ~/.local/share/ctrs-dev/bin), verifying
each download with buildlib. It also links the owned git
(laputa-systems/git-build, pinned in .github/tools.lock.json) there. On Linux it also installs the owned musl clang
(laputa-systems/llvm-prebuilt-musl, pinned in .github/tools.lock.json), puts
a `cc` there that drives it against the system's musl headers and loader, and
builds the libgcc_s.so.1 the musl Rust host loads from its libunwind, so Rust
builds and links with no distribution compiler or GCC runtime.
"""

import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path

from buildlib import tools
from buildlib.locks import fetch_input, load_sources

ROOT = Path(__file__).resolve().parent.parent
HOME = Path(os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share") / "ctrs-dev"
BIN = HOME / "bin"
TOOLS_LOCK = ROOT / ".github/tools.lock.json"
TOOLS_CACHE = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "laputa-tools"


def native_triple() -> str:
    machine = {"amd64": "x86_64", "arm64": "aarch64"}.get(platform.machine().lower(), platform.machine().lower())
    system = platform.system()
    if system == "Darwin" and machine == "aarch64":
        return "aarch64-apple-darwin"
    if system == "Linux" and machine in ("x86_64", "aarch64"):
        return f"{machine}-unknown-linux-musl"
    sys.exit(f"dev-tools: no pinned tools for {system} {machine}")


def link(name: str, path: Path) -> None:
    BIN.mkdir(parents=True, exist_ok=True)
    dest = BIN / name
    if dest.is_symlink() or dest.exists():
        dest.unlink()
    dest.symlink_to(path)


def unpack(archive: Path, sha256: str, name: str) -> Path:
    """Unpack an archive into HOME/<name>; the stamp records the archive's digest."""
    target = HOME / name
    stamp = target / ".ctrs-dev-sha256"
    if stamp.is_file() and stamp.read_text() == sha256:
        return target
    if target.exists():
        shutil.rmtree(target)
    target.mkdir(parents=True)
    subprocess.run(["tar", "-xf", str(archive), "-C", str(target), "--strip-components=1"], check=True)
    stamp.write_text(sha256)
    return target


def runs(executable: Path) -> bool:
    return subprocess.run([str(executable), "--version"], capture_output=True, check=False).returncode == 0


def install_node(triple: str) -> str:
    lock = load_sources(ROOT / "sources.lock.json")
    pinned = next((item for item in lock.inputs if item.extra.get("tool") == "node" and item.target == triple), None)
    if pinned is not None:
        archive = fetch_input(pinned, HOME / "downloads" / pinned.url.rsplit("/", 1)[1])
        prefix = unpack(archive, pinned.sha256, f"{pinned.name}-{pinned.version}")
        if runs(prefix / "bin/node"):
            link("node", prefix / "bin/node")
            return f"node {pinned.version}: {prefix}"
        reason = f"pinned node {pinned.version} does not run here (it needs musl 1.2.5 or newer)"
    else:
        reason = f"no pinned node for {triple}"
    if (BIN / "node").is_symlink():
        (BIN / "node").unlink()
    system_node = shutil.which("node")
    if system_node is None:
        sys.exit(f"dev-tools: {reason}, and no node is on PATH; install the distribution's nodejs")
    return f"node: {reason}; using {system_node}"


def replace_link(dest: Path, source: Path) -> None:
    if dest.is_symlink() or dest.exists():
        dest.unlink()
    dest.symlink_to(source)


def build_libgcc_s(llvm: Path, cc: Path, arch: str) -> Path:
    """Build the libgcc_s.so.1 that the musl Rust host loads from owned libunwind.

    rustc, cargo and proc-macros need `_Unwind_*` from libgcc_s.so.1. Debian
    and Ubuntu ship only a glibc build and Alpine's comes from GCC, so this
    links llvm-prebuilt-musl's libunwind and compiler-rt builtins into a shared
    library with that soname. setup-dev links it beside the Rust toolchain's
    own libraries, which rustc and cargo find through their $ORIGIN/../lib rpath.
    """
    prefix = llvm.parent
    unwind = prefix / "lib/libunwind.a"
    builtins = next((prefix / "lib/clang").glob(f"*/lib/linux/libclang_rt.builtins-{arch}.a"), None)
    if not unwind.is_file() or builtins is None:
        sys.exit(f"dev-tools: {prefix} lacks libunwind.a or compiler-rt builtins for {arch}")
    target = HOME / "lib/libgcc_s.so.1"
    stamp = HOME / "lib/.libgcc_s-llvm"
    if target.is_file() and stamp.is_file() and stamp.read_text() == str(prefix):
        return target
    target.parent.mkdir(parents=True, exist_ok=True)
    partial = target.with_name(target.name + ".partial")
    subprocess.run(
        [str(cc), "-shared", "-nostdlib", "-Wl,-soname,libgcc_s.so.1", "-o", str(partial),
         "-Wl,--whole-archive", str(unwind), "-Wl,--no-whole-archive", "-lc", str(builtins)],
        check=True,
    )
    partial.replace(target)
    stamp.write_text(str(prefix))
    return target


def musl_sysroot(arch: str) -> Path:
    """A sysroot of the system's musl loader, and headers if any, for the owned clang.

    The clang package brings musl's startup objects and libc; a dynamic link
    resolves -lc to the loader, /lib/ld-musl-<arch>.so.1, through the sysroot.
    Rust proc-macros link -lgcc_s, which usr/lib/libgcc_s.so answers once
    build_libgcc_s has run. Alpine's musl-dev installs headers in /usr/include.
    Debian's and Ubuntu's musl-dev depends on GCC, so setup-dev does not
    install it there and `cc` can link but not compile C; nothing ctrs builds
    on Linux compiles C.
    """
    loader = Path(f"/lib/ld-musl-{arch}.so.1")
    if not loader.exists():
        sys.exit(f"dev-tools: {loader} is missing; install musl")
    root = HOME / "sysroot"
    (root / "usr/lib").mkdir(parents=True, exist_ok=True)
    (root / "lib").mkdir(exist_ok=True)
    replace_link(root / "lib" / loader.name, loader)
    replace_link(root / "usr/lib/libgcc_s.so", HOME / "lib/libgcc_s.so.1")
    include = root / "usr/include"
    if include.is_symlink():
        include.unlink()
    if Path("/etc/alpine-release").is_file():
        include.symlink_to("/usr/include")
    return root


def install_clang(triple: str) -> str:
    """Install the owned clang, a `cc` that drives it for musl, and `ar`."""
    arch = triple.split("-", 1)[0]
    llvm = tools.install(tools.load_lock(TOOLS_LOCK), "llvm", TOOLS_CACHE, target=triple)
    sysroot = musl_sysroot(arch)
    cc = BIN / "cc"
    if cc.is_symlink() or cc.exists():
        cc.unlink()
    cc.write_text(f'#!/bin/sh\nexec "{llvm}/clang" --target={arch}-linux-musl --sysroot="{sysroot}" "$@"\n')
    cc.chmod(0o755)
    link("ar", llvm / "llvm-ar")
    libgcc_s = build_libgcc_s(llvm, cc, arch)
    return f"clang: {llvm}/clang as {cc}; {libgcc_s} from its libunwind"


def install_git(triple: str) -> str:
    """Install the owned git and link it into BIN, so no distribution git is needed."""
    git = tools.install(tools.load_lock(TOOLS_LOCK), "git", TOOLS_CACHE, target=triple)
    link("git", git / "git")
    return f"git: {git}/git"


def write_env(triple: str) -> Path:
    """Write the file a shell sources to use these tools."""
    lines = [f'export PATH="{BIN}:${{CARGO_HOME:-$HOME/.cargo}}/bin:$PATH"']
    if triple == "aarch64-unknown-linux-musl":
        # .cargo/config.toml links this target with rust-lld for the guest
        # build from macOS; a Linux host's proc-macros need the cc driver.
        lines.append("export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc")
    env = HOME / "env"
    env.write_text("\n".join(lines) + "\n")
    return env


def main() -> None:
    triple = native_triple()
    link("python3", Path(sys.executable))
    link("python", Path(sys.executable))
    print(f"python {platform.python_version()}: {sys.executable}")
    print(install_node(triple))
    print(install_git(triple))
    if triple.endswith("-linux-musl"):
        print(install_clang(triple))
    print(f". {write_env(triple)}")


if __name__ == "__main__":
    main()
