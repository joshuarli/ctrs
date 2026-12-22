##! Fetch one pinned input from sources.lock.json, checking its size and SHA-256.
##!
##! Usage: sh bootstrap/buildlib-tasks scripts/fetch-input.xsh NAME
##!
##! Downloads the input to $CTRS_INPUTS_DIR (default $XDG_CACHE_HOME/ctrs-inputs, else
##! ~/.cache/ctrs-inputs) under the file name its URL ends in, unless a file there already has the
##! pinned size and SHA-256, and prints `VERSION PATH`. A file that does not match the pin is fetched
##! again, and a download that does not match is refused. `cargo xtask kernel` and
##! scripts/ci/kernel-source.sh take the guest kernel's version and tarball from here, so the lock is
##! the only place the version is written down.

use locks

proc inputs_directory() -> Result[Path, Error] {
  let override = env.get_or("CTRS_INPUTS_DIR", "")?
  return Ok(Path(override)) when override != ""
  let cache = env.get_or("XDG_CACHE_HOME", "")?
  return Ok(Path(cache) / "ctrs-inputs") when cache != ""
  Ok(Path(env.get("HOME")?) / ".cache/ctrs-inputs")
}

proc main(name: Str) -> Result[Unit, Error] {
  let root = process.script_path()?.resolve()?.parent().parent()
  let item = locks.find_input(locks.load_sources(root / "sources.lock.json")?, name)?
  let directory = inputs_directory()?
  directory.mkdir(parents: true)?
  let destination = directory / Path(item.urls[0]?).name()
  let path = locks.fetch_input(item, destination, timeout: 600s)?
  print f"{item.version} {path.display()}"
  Ok()
}

if args.len() != 1 {
  eprint "usage: fetch-input.xsh NAME"
  exit 2
}
match main(args[0]) {
  Ok(_) => exit 0
  Err(failure) => {
    eprint f"fetch-input: {failure.message}"
    exit 1
  }
}
