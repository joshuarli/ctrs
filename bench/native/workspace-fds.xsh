##! Count open host descriptors of a private macOS ctrs daemon and its VM while a guest holds files open.
##!
##! Usage: sh bootstrap/buildlib-tasks bench/native/workspace-fds.xsh [--maximum 1000|10000|100000] ROOT IMAGE
##!
##! ROOT holds probe.sock and data/ of a freshly started daemon. IMAGE is a local BusyBox image.
##! A bind stops at 1000 files, because the VM keeps host descriptors for it.

on INT [process] { exit 130 }
on TERM [process] { exit 143 }

const LIMIT = 2048

type Probe = {docker: List[Str], daemon: Int, vm: Int, disk: Path}

proc owner(disk: Path) -> Result[Int] {
  let owners = (run.text lsof -nP -t $disk ?).lines().collect()
  fail f"expected one owner of {disk}, found {owners.len()}" if owners.len() != 1
  Ok(owners[0] as Int)
}

proc descriptors(pid: Int) -> Result[Int] {
  let rows = run.text lsof -nP -p $pid -Ff ?
  Ok([row for row in rows.lines() if rx"^f[0-9]+$".matches(row)].len())
}

proc report(probe: Probe, label: Str) -> Result[Unit] {
  fail "the VM changed during the probe" if owner(probe.disk)? != probe.vm
  let daemon = descriptors(probe.daemon)?
  let vm = descriptors(probe.vm)?
  print f"{label} {daemon} {vm}"
  io.flush_stdout()?
  fail "stop before exhausting host descriptors" if daemon > LIMIT or vm > LIMIT
  Ok()
}

# A tail process in the guest holds the files open until it is killed.
proc measure(probe: Probe, kind: Str, mount: Str, image: Str, sizes: List[Int]) -> Result[Unit] {
  let docker = probe.docker
  {
    let name = (run.text @docker run -d --pull=never --network=none -v $mount -w /probe $image sleep 3600 ?).trim()
    defer { run @docker rm -fv $name > /dev/null }
    for size in sizes {
      run --timeout=180s @docker exec $name sh -ec r"seq 0 $(($1 - 1)) | xargs -r touch" fill $size ?
      for cycle in range(2) {
        run @docker exec -d $name sh -ec r"for i in 1 2 3; do ls >/dev/null; done; exec tail -f /dev/null $(seq 0 $(($1 - 1))) >/dev/null" hold $size ?
        run --timeout=180s @docker exec $name sh -c r"until p=$(pidof tail) && [ $(ls -l /proc/$p/fd | grep -c /probe/) = $1 ]; do sleep 0.1; done" opened $size ?
        report(probe, f"{kind} {size} {cycle} opened")?
        run --timeout=180s @docker exec $name sh -c "killall tail; while pidof tail >/dev/null; do sleep 0.1; done" ?
        report(probe, f"{kind} {size} {cycle} closed")?
      }
    }
  }
  report(probe, f"{kind} 0 - removed")
}

cli main(root: Path, image: Str, maximum: Int = 1000) {
  fail "--maximum must be 1000, 10000 or 100000" if maximum not in [1000, 10000, 100000]
  let directory = root.resolve()?
  let socket = directory / "probe.sock"
  let disk = directory / "data/vm/data.img"
  let daemon = Path(f"{socket}.pid").read_text()?.trim().split(" ")[0].lines().collect()[0] as Int
  let probe = Probe(docker: ["docker", "--host", f"unix://{socket}"], daemon: daemon, vm: owner(disk)?, disk: disk)
  fail "start with a fresh private VM before the bind trial" if descriptors(probe.vm)? > 48
  print "mount files cycle phase daemon vm"
  measure(probe, "volume", "/probe", image, [size for size in [0, 1000, 10000, 100000] if size <= maximum])?
  let shared = fs.tempdir_in(directory)?
  measure(probe, "bind", f"{shared.host_path()?}:/probe", image, [0, 1000])?
}
