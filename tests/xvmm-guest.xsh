##! Run a trial-only ctrs daemon under XVMM on a disposable copy of a guest disk.
##!
##! Usage: sh bootstrap/buildlib-tasks tests/xvmm-guest.xsh [--image IMAGE] [--worker DIR]
##!          [--cpus N] [--memory MIB] ENGINE XVMM RUNTIME KERNEL INITRD DISK
##!
##! ENGINE is a ctrs built with the xvmm-trial feature, which exits nonzero unless its VM stops cleanly.
##! Without --worker the guest fills its copy of DISK, which may be at most 2 GiB. The daemon and its VM are
##! then killed while they shut down, and must find what was synced when they start again.
##! XVMM is a source checkout and RUNTIME its xsh. --worker stages DIR, copies the
##! stopped disk for three workers, two at a time, and runs "sh -eu /src/build" in IMAGE on each without
##! a network. The build keeps its cache in /cache and leaves its results in /src/out, which must be the
##! same for all three. The third worker's daemon is killed once its cache passes 16 MiB, its VM must
##! end by itself, and the worker is started and built again.
##! Both runs need e2fsck. Scratch files go below .work/tmp and sockets below ~/.s. See docs/evidence/xvmm-guest.md.

on INT [process] { exit 130 }
on TERM [process] { exit 143 }

const GIB = 1073741824

enum Phase { Prepare, Build, Crash, Rebuild, CutShutdown, AfterCut }

type Trial = {engine: Path, image: Str, cpus: Int, memory: Int, machine: Map[Any], source: Path, runtime: Path, scratch: Path}

proc docker(argv: List[Str]) -> Result[Str] {
  let output = run.text --timeout=1800s docker @argv ?
  Ok(output.trim())
}

proc prepare(trial: Trial, root: Path, worker: Path?) -> Result[Unit] {
  let image = trial.image
  print (docker(["pull", "--quiet", image])?)
  let source = root / "src"
  source.mkdir()?
  (source / "input").write("workspace-proof\n")?
  let volume = (run.text $trial.engine workspace import $image $source ?).trim()
  let script = "cat /src/input > /cache/value && ! touch /src/denied"
  let container = docker(["create", "--network=none", "-v", f"{volume}:/src:ro", "-v", "cache:/cache", image, "sh", "-ec", script])?
  let _ = docker(["start", container])?
  if docker(["wait", container])? != "0" { fail docker(["logs", container])? }
  let _ = docker(["rm", container])?
  let cached = docker(["run", "--rm", "--network=none", "-v", "cache:/cache:ro", image, "cat", "/cache/value"])?
  fail "cache did not preserve the workspace content" if cached != "workspace-proof"
  # Without this a guest's sync ends in the host's memory, and a power cut there loses it.
  let cache = docker(["run", "--rm", "--network=none", image, "cat", "/sys/block/vda/queue/write_cache"])?
  fail f"the guest's disk is {cache}, so it never asks the host to write it out" if cache != "write back"
  let sectors = docker(["run", "--rm", "--network=none", image, "cat", "/sys/block/vda/size"])?
  let bytes = fs.stat(root / "data.img", follow_symlinks: true)?.size
  fail f"the guest sees {sectors} sectors of a disk of {bytes} bytes" if sectors.parse_int()? * 512 != bytes
  print "Docker API, read-only workspace and persistent cache passed"
  return fill(trial, source, volume) when worker == null
  let prepared = run.text $trial.engine workspace import $image $worker ?
  (root / "worker").write(prepared.trim())?
  Ok()
}

# A file cut short by a full disk must not make the next update report a conflict.
proc fill(trial: Trial, source: Path, volume: Str) -> Result[Unit] {
  let hog = ["run", "--rm", "--network=none", "-v", "hog:/hog", trial.image, "sh", "-c"]
  let _ = docker([@hog, "dd if=/dev/zero of=/hog/fill bs=1M 2>/dev/null; sync"])?
  run dd if=/dev/zero (f"of={source}/big") bs=1048576 count=8 2> /dev/null ?
  let full = run.capture --text $trial.engine workspace update $trial.image $volume $source
  fail "an update fitted on a full disk" if full.status.ok
  fail full.stderr if "No space left" not in full.stderr
  let _ = docker([@hog, "rm /hog/fill"])?
  let sent = (run.text $trial.engine workspace update $trial.image $volume $source ?).trim()
  fail f"the update after the full disk sent {sent} changes instead of 1" if sent != "1"
  let size = docker(["run", "--rm", "--network=none", "-v", f"{volume}:/src:ro", trial.image, "stat", "-c", "%s", "/src/big"])?
  fail f"the guest holds {size} bytes of the file" if size != "8388608"
  print "an update that met a full disk was finished by running it again"
  Ok()
}

pure build_argv(trial: Trial, volume: Str, mode: List[Str]) -> List[Str] {
  ["run", @mode, "--pull=never", "--network=none", "-v", f"{volume}:/src", "-v", "cache:/cache", trial.image,
    "sh", "-euc", "test ! -e /sys/class/net/eth0; exec sh -eu /src/build"]
}

# Sends one host change in, builds, and brings the results back to the worker's own tree.
proc compile(trial: Trial, root: Path) -> Result[Unit] {
  let volume = (root / "worker").read_text()?
  let tree = root / "tree"
  (tree / "host-change").write("sent before the build\n")?
  let sent = (run.text $trial.engine workspace update $trial.image $volume $tree ?).trim()
  fail f"the worker sent {sent} changes instead of 1" if sent != "1"
  let _ = docker(build_argv(trial, volume, ["--rm"]))?
  let applied = (run.text $trial.engine workspace apply $trial.image $volume $tree ?).trim()
  print f"built without a network and returned {applied} changes"
  Ok()
}

proc check_kept(trial: Trial) -> Result[Unit] {
  let kept = docker(["run", "--rm", "--network=none", "-v", "cache:/cache:ro", trial.image, "cat", "/cache/kept"])?
  fail "the cache lost data that was synced before the crash" if kept != "kept"
  Ok()
}

# Starts a build, and returns while it is writing its cache.
proc interrupt(trial: Trial, root: Path) -> Result[Unit] {
  let volume = (root / "worker").read_text()?
  let _ = docker(["run", "--rm", "--network=none", "-v", "cache:/cache", trial.image, "sh", "-ec", "echo kept >/cache/kept; sync"])?
  let container = docker(build_argv(trial, volume, ["-d"]))?
  let _ = docker(["exec", container, "sh", "-c", r"until [ $(du -sm /cache | cut -f1) -gt 16 ]; do sleep 0.1; done"])?
  fail "the build ended before it was interrupted" if docker(["inspect", "-f", "{{.State.Running}}", container])? != "true"
  Ok()
}

proc ready(child: ProcessHandle, socket: Path) -> Result[Unit] {
  for _ in range(400) {
    return Ok() when socket.exists()?
    fail "the daemon exited before it was ready" if process.wait_timeout([child], 50ms)? != null
  }
  fail "the daemon did not open its socket"
}

# The daemon stops its own VM, so only the daemon gets the signal; the scope kills the group if that fails.
proc stop(child: ProcessHandle) -> Result[Unit] {
  process.kill(child.pid, signal: "TERM")?
  let ended = process.wait_timeout([child], 25s)?
  fail "the daemon did not stop within 25 s" if ended == null
  fail f"the daemon exited with {ended.status.shell_code()?}" if !ended.status.ok
  Ok()
}

proc alive(pid: Int) -> Result[Bool] {
  for entry in process.list()? { if entry.pid == pid { return Ok(true) } }
  Ok(false)
}

# Kills the daemon and its VM after the VM was told to stop and before it has.
proc cut_shutdown(trial: Trial, child: ProcessHandle) -> Result[Unit] {
  let _ = docker(["run", "--rm", "--network=none", "-v", "cache:/cache", trial.image, "sh", "-ec", "echo kept >/cache/kept; sync"])?
  let _ = docker(["run", "-d", "--network=none", "-v", "cache:/cache", trial.image, "sh", "-c", "while :; do dd if=/dev/zero of=/cache/busy bs=1M count=32 2>/dev/null; done"])?
  let monitors = [entry.pid for entry in process.list()? if entry.parent_pid == child.pid]
  fail f"the daemon has {monitors.len()} children instead of its VM" if monitors.len() != 1
  process.kill(child.pid, signal: "TERM")?
  fail "the daemon stopped before it could be interrupted" if process.wait_timeout([child], 20ms)? != null
  fail "the VM stopped before it could be interrupted" if !alive(monitors[0])?
  process.kill(monitors[0], signal: "KILL")?
  process.kill(child.pid, signal: "KILL")?
  for _ in range(100) {
    return Ok() when !alive(monitors[0])?
    time.sleep(100ms)?
  }
  fail "the killed VM did not end in 10 s"
}

# Kills the daemon alone. Its VM must end by itself, or it would go on writing the disk that the next one opens.
proc kill_daemon(child: ProcessHandle) -> Result[Unit] {
  let monitors = [entry.pid for entry in process.list()? if entry.parent_pid == child.pid]
  fail f"the daemon has {monitors.len()} children instead of its VM" if monitors.len() != 1
  process.kill(child.pid, signal: "KILL")?
  for _ in range(100) {
    return Ok() when !alive(monitors[0])?
    time.sleep(100ms)?
  }
  fail "the VM outlived its daemon by 10 s"
}

# Boots the disk in root for one phase.
proc boot(trial: Trial, root: Path, phase: Phase, worker: Path? = null) -> Result[Unit] {
  let sockets = fs.tempdir_in(Path(env.get("HOME")?) / ".s")?
  let home = sockets.host_path()?
  (home / ".s").mkdir()?
  let socket = home / "docker.sock"
  var machine = trial.machine
  machine["drives"] = [{drive_id: "data", path_on_host: f"{root}/data.img", is_root_device: false, is_read_only: false, cache_type: "Writeback"}]
  json.write(root / "vm.json", machine)?
  let settings = {
    HOME: f"{home}", TMPDIR: f"{root}", DOCKER_HOST: f"unix://{socket}", DOCKER_CONFIG: f"{root}/docker",
    CTRS_SOCKET: f"{socket}", CTRS_DATA_DIR: f"{root}/data", CTRS_STATE_DIR: f"{root}/state",
    CTRS_XVMM_CONFIG: f"{root}/vm.json", CTRS_XVMM_SOURCE: f"{trial.source}", CTRS_XVMM_RUNTIME: f"{trial.runtime}",
    CTRS_CPUS: f"{trial.cpus}", CTRS_MEMORY_MIB: f"{trial.memory}",
  }
  env (settings) {
    let child = spawn run $trial.engine daemon ?
    defer { child.cancel(signal: "KILL") }
    ready(child, socket)?
    match phase {
      Prepare => prepare(trial, root, worker)?
      Build => compile(trial, root)?
      Crash => {
        interrupt(trial, root)?
        return kill_daemon(child)
      }
      Rebuild => {
        check_kept(trial)?
        compile(trial, root)?
      }
      CutShutdown => return cut_shutdown(trial, child)
      AfterCut => check_kept(trial)?
    }
    stop(child)?
  }?
  Ok()
}

proc digests(out: Path) -> Result[Str] {
  let files = [f"{entry.path.relative_to(out)?} {entry.path.read_bytes()?.sha256().hex()}" for entry in fs.walk(out)? if entry.path.is_file()?]
  fail f"{out} holds no results" if files.is_empty()
  Ok((files |> sort |> collect()).join("\n"))
}

# Builds on a copy of the prepared disk and returns the digests of the results.
proc work(trial: Trial, base: Path, input: Path, crash: Bool) -> Result[Str] {
  let clone = fs.tempdir_in(trial.scratch)?
  let root = clone.host_path()?
  let _ = fs.copy_file(base / "data.img", root / "data.img", reflink: "auto")?
  for name in ["data", "state"] { let _ = fs.copy_tree(base / name, root / name)? }
  let _ = fs.copy_tree(input, root / "tree")?
  (base / "worker").copy(to: root / "worker")?
  if crash { boot(trial, root, .Crash)? }
  boot(trial, root, if crash { .Rebuild } else { .Build })?
  run e2fsck -fn (root / "data.img") > /dev/null ?
  digests(root / "tree/out")
}

cli main(engine: Path, xvmm: Path, runtime: Path, kernel: Path, initrd: Path, disk: Path, image: Str = "alpine:3.21", worker: Str = "", cpus: Int = 1, memory: Int = 1024) {
  let limit = if worker != "" { 32 } else { 2 }
  fail f"use a disposable fixture disk up to {limit} GiB" if fs.stat(disk, follow_symlinks: true)?.size > limit * GIB
  let scratch = p".".resolve()? / ".work/tmp"
  scratch.mkdir(parents: true)?
  let machine: Map[Any] = {
    "boot-source": {
      kernel_image_path: kernel.resolve()?.display(),
      initrd_path: initrd.resolve()?.display(),
      boot_args: "console=ttyS0 reboot=k panic=1 rdinit=/init",
    },
    "machine-config": {vcpu_count: cpus, mem_size_mib: memory},
    vsock: {guest_cid: 3, uds_path: "v"},
  }
  let trial = Trial(engine: engine.resolve()?, image: image, cpus: cpus, memory: memory, machine: machine,
    source: xvmm.resolve()? / "src", runtime: runtime.resolve()?, scratch: scratch)
  let base = fs.tempdir_in(scratch)?
  let root = base.host_path()?
  let _ = fs.copy_file(disk, root / "data.img", reflink: "auto")?
  let input = if worker != "" { Path(worker).resolve()? } else { null }
  boot(trial, root, .Prepare, worker: input)?
  if input == null {
    boot(trial, root, .CutShutdown)?
    boot(trial, root, .AfterCut)?
    run e2fsck -fn (root / "data.img") > /dev/null ?
    print "what was synced before an interrupted shutdown was kept"
    return
  }
  let built = [false, false, true] |> par-map(jobs: 2) { |crash| work(trial, root, input, crash)? }
  fail f"the workers' results differ:\n{built.join("\n\n")}" if built[1] != built[0] or built[2] != built[0]
  print f"all three workers returned the same results:\n{built[0]}"
}
