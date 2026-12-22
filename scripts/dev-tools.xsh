##! Install the pinned development tools.
##!
##! Usage: sh bootstrap/buildlib-tasks scripts/dev-tools.xsh
##!
##! Links the owned CPython and git (.github/tools.lock.json) and the Node pinned in sources.lock.json
##! into $XDG_DATA_HOME/ctrs-dev/bin (default ~/.local/share/ctrs-dev/bin), checking each download
##! against its pin. On Linux it also installs the owned musl clang (laputa-systems/llvm-prebuilt-musl),
##! puts a `cc` there that drives it against the system's musl headers and loader, and builds the
##! libgcc_s.so.1 the musl Rust host loads from its libunwind, so Rust builds and links with no
##! distribution compiler or GCC runtime.

use locks
use safe_extract
use targets
use tool_cache
use tool_install

type Layout = {root: Path, home: Path, bin: Path, triple: Str}

proc present(target: Path, kind: Str) -> Bool {
  match fs.stat(target, follow_symlinks: true) {
    Ok(info) => info.kind == kind
    Err(_) => false
  }
}

proc stamped(stamp: Path, expected: Str) -> Result[Bool, Error] {
  return Ok(false) when !present(stamp, "file")
  Ok(stamp.read_text()? == expected)
}

proc link(destination: Path, target: Path) -> Result[Unit, Error] {
  destination.parent().mkdir(parents: true)?
  destination.remove()?
  destination.symlink(to: target)?
  Ok()
}

proc owned_tool(layout: Layout, name: Str) -> Result[Path, Error] {
  tool_install.install(layout.root / ".github/tools.lock.json", name, tool_cache.default_cache_directory()?,
    layout.triple, tool_install.fetch_release)
}

# The stamp records the archive's digest, so a changed pin unpacks again.
proc unpack(home: Path, archive_file: Path, sha256: Str, name: Str) -> Result[Path, Error] {
  let target = home / name
  let stamp = target / ".ctrs-dev-sha256"
  return Ok(target) when stamped(stamp, sha256)?
  let staging = home / f"{name}.partial"
  staging.remove()?
  safe_extract.extract(archive_file, staging)?
  let children = fs.children(staging)?.collect()
  if children.len() != 1 {
    fail f"{archive_file.name()}: expected one top-level directory, found {children.len()}"
  }
  target.remove()?
  children[0].path.rename(to: target)?
  staging.remove()?
  stamp.write(sha256)?
  Ok(target)
}

proc runs(executable: Path) -> Bool {
  match run.capture --text $executable --version {
    Ok(out) => out.status.ok
    Err(_) => false
  }
}

proc install_python(layout: Layout) -> Result[Str, Error] {
  let python = owned_tool(layout, "cpython")? / "python3"
  link(layout.bin / "python3", python)?
  link(layout.bin / "python", python)?
  let version = run.text $python --version ?
  Ok(f"{version.trim()}: {python.display()}")
}

proc install_node(layout: Layout) -> Result[Str, Error] {
  let sources = locks.load_sources(layout.root / "sources.lock.json")?
  let pinned = [item for item in sources.inputs if (item.extra.get("tool") ?? "") == "node" and item.target == layout.triple]
  var reason = f"no pinned node for {layout.triple}"
  if pinned.len() > 0 {
    let item = pinned[0]
    let archive_file = locks.fetch_input(item, layout.home / "downloads" / Path(item.urls[0]?).name(), timeout: 600s)?
    let prefix = unpack(layout.home, archive_file, item.sha256, f"{item.name}-{item.version}")?
    let node = prefix / "bin/node"
    if runs(node) {
      link(layout.bin / "node", node)?
      return Ok(f"node {item.version}: {prefix.display()}")
    }
    reason = f"pinned node {item.version} does not run here (it needs musl 1.2.5 or newer)"
  }
  (layout.bin / "node").remove()?
  match process.which("node") {
    Ok(found) => Ok(f"node: {reason}; using {found.display()}")
    Err(_) => { fail f"{reason}, and no node is on PATH; install the distribution's nodejs" }
  }
}

# rustc, cargo and proc-macros need `_Unwind_*` from libgcc_s.so.1. Debian and Ubuntu ship only a glibc
# build and Alpine's comes from GCC, so this links llvm-prebuilt-musl's libunwind and compiler-rt
# builtins into a shared library with that soname. setup-dev links it beside the Rust toolchain's own
# libraries, which rustc and cargo find through their $ORIGIN/../lib rpath.
proc build_libgcc_s(layout: Layout, llvm: Path, cc: Path, arch: Str) -> Result[Path, Error] {
  let prefix = llvm.parent()
  let unwind = prefix / "lib/libunwind.a"
  let found = (prefix / "lib/clang").glob(f"*/lib/linux/libclang_rt.builtins-{arch}.a")?.collect()
  if !present(unwind, "file") or found.len() == 0 {
    fail f"{prefix.display()} lacks libunwind.a or compiler-rt builtins for {arch}"
  }
  let builtins = found[0]
  let target = layout.home / "lib/libgcc_s.so.1"
  let stamp = layout.home / "lib/.libgcc_s-llvm"
  return Ok(target) when present(target, "file") and stamped(stamp, prefix.display())?
  target.parent().mkdir(parents: true)?
  let partial = layout.home / "lib/libgcc_s.so.1.partial"
  run $cc -shared -nostdlib -Wl,-soname,libgcc_s.so.1 -o $partial -Wl,--whole-archive $unwind -Wl,--no-whole-archive -lc $builtins ?
  partial.rename(to: target, overwrite: true)?
  stamp.write(prefix.display())?
  Ok(target)
}

# The clang package brings musl's startup objects and libc; a dynamic link resolves -lc to the loader,
# /lib/ld-musl-<arch>.so.1, through the sysroot. Rust proc-macros link -lgcc_s, which
# usr/lib/libgcc_s.so answers once build_libgcc_s has run. Alpine's musl-dev installs headers in
# /usr/include. Debian's and Ubuntu's musl-dev depends on GCC, so setup-dev does not install it there
# and `cc` can link but not compile C; nothing ctrs builds on Linux compiles C.
proc musl_sysroot(home: Path, arch: Str) -> Result[Path, Error] {
  let loader = Path(f"/lib/ld-musl-{arch}.so.1")
  if !present(loader, "file") {
    fail f"{loader.display()} is missing; install musl"
  }
  let sysroot = home / "sysroot"
  link(sysroot / "lib" / loader.name(), loader)?
  link(sysroot / "usr/lib/libgcc_s.so", home / "lib/libgcc_s.so.1")?
  (sysroot / "usr/include").remove()?
  if present(p"/etc/alpine-release", "file") {
    link(sysroot / "usr/include", p"/usr/include")?
  }
  Ok(sysroot)
}

proc install_clang(layout: Layout, arch: Str) -> Result[Str, Error] {
  let llvm = owned_tool(layout, "llvm")?
  let sysroot = musl_sysroot(layout.home, arch)?
  let cc = layout.bin / "cc"
  cc.remove()?
  cc.write(f"#!/bin/sh\nexec \"{llvm.display()}/clang\" --target={arch}-linux-musl --sysroot=\"{sysroot.display()}\" \"$@\"\n")?
  cc.chmod(0o755)?
  link(layout.bin / "ar", llvm / "llvm-ar")?
  let libgcc_s = build_libgcc_s(layout, llvm, cc, arch)?
  Ok(f"clang: {llvm.display()}/clang as {cc.display()}; {libgcc_s.display()} from its libunwind")
}

proc install_git(layout: Layout) -> Result[Str, Error] {
  let git = owned_tool(layout, "git")? / "git"
  link(layout.bin / "git", git)?
  Ok(f"git: {git.display()}")
}

proc write_env(layout: Layout) -> Result[Path, Error] {
  let cargo = "$" + "{CARGO_HOME:-$HOME/.cargo}/bin:$PATH"
  var lines = f"export PATH=\"{layout.bin.display()}:{cargo}\"\n"
  # .cargo/config.toml links this target with rust-lld for the guest build from macOS; a Linux host's
  # proc-macros need the cc driver.
  if layout.triple == "aarch64-unknown-linux-musl" {
    lines += "export CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc\n"
  }
  let file = layout.home / "env"
  file.write(lines)?
  Ok(file)
}

proc main() -> Result[Unit, Error] {
  let host = targets.native_target()?
  let data = env.get_or("XDG_DATA_HOME", "")?
  let home = if data != "" { Path(data) / "ctrs-dev" } else { Path(env.get("HOME")?) / ".local/share/ctrs-dev" }
  let layout = Layout(root: process.script_path()?.resolve()?.parent().parent(), home:, bin: home / "bin", triple: host.triple)
  layout.bin.mkdir(parents: true)?
  print (install_python(layout)?)
  print (install_node(layout)?)
  print (install_git(layout)?)
  if host.os == "linux" {
    print (install_clang(layout, host.triple.split(separator: "-")[0])?)
  }
  print f". {write_env(layout)?.display()}"
  Ok()
}

match main() {
  Ok(_) => exit 0
  Err(failure) => {
    eprint f"dev-tools: {failure.message}"
    exit 1
  }
}
