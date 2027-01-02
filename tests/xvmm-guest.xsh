##! Run a trial-only ctrs daemon under XVMM on a disposable copy of a guest disk.
##!
##! Usage: sh bootstrap/buildlib-tasks tests/xvmm-guest.xsh [--pci] [--image IMAGE] [--worker DIR]
##!          ENGINE XVMM RUNTIME KERNEL INITRD DISK
##!
##! ENGINE is a ctrs built with the xvmm-trial feature, which exits nonzero unless its VM stops cleanly.
##! XVMM is a source checkout and RUNTIME its xsh. --pci is for x86-64. --worker clones the stopped disk
##! twice (APFS) and compiles DIR/su-exec.c offline with the packages in DIR/apks on each clone.
##! Scratch files go below .work/tmp and sockets below ~/.s. See docs/evidence/xvmm-guest.md.

on INT [process] { exit 130 }
on TERM [process] { exit 143 }

const GIB = 1073741824

type Trial = {engine: Path, image: Str, machine: Map[Any], source: Path, runtime: Path, scratch: Path}

proc docker(argv: List[Str]) -> Result[Str] {
  let output = run.text --timeout=120s docker @argv ?
  Ok(output.trim())
}

proc prepare(trial: Trial, root: Path, worker: Path?) -> Result[Unit] {
  let image = trial.image
  print (docker(["pull", image])?)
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
  print "Docker API, read-only workspace and persistent cache passed"
  if worker != null {
    let prepared = run.text $trial.engine workspace import $image $worker ?
    (root / "worker").write(prepared.trim())?
  }
  Ok()
}

const BUILD = r"""
test "$(cat /cache/value)" = workspace-proof
test ! -e /cache/worker
test ! -e /sys/class/net/eth0
apk add --no-network /src/apks/*.apk >/dev/null
gcc -O2 -Wall -Werror /src/su-exec.c -o /cache/worker
test "$(/cache/worker 1234:1234 id -u)" = 1234
echo "$1" > /cache/value
cat /cache/value
"""

proc compile(trial: Trial, root: Path, branch: Str) -> Result[Unit] {
  let worker = (root / "worker").read_text()?
  let output = docker(["run", "--rm", "--pull=never", "--network=none", "-v", f"{worker}:/src:ro", "-v", "cache:/cache",
    trial.image, "sh", "-ec", BUILD, "worker", branch])?
  fail f"worker did not verify branch {branch}: {output}" if output != branch
  print f"branch {branch} compiled su-exec and verified uid 1234"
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

# Boots the disk in root, runs the preparation or one branch's build, and stops the daemon.
proc boot(trial: Trial, root: Path, branch: Str?, worker: Path?) -> Result[Unit] {
  let sockets = fs.tempdir_in(Path(env.get("HOME")?) / ".s")?
  let home = sockets.host_path()?
  (home / ".s").mkdir()?
  let socket = home / "docker.sock"
  var machine = trial.machine
  machine["drives"] = [{drive_id: "data", path_on_host: f"{root}/data.img", is_root_device: false, is_read_only: false}]
  json.write(root / "vm.json", machine)?
  let settings = {
    HOME: f"{home}", TMPDIR: f"{root}", DOCKER_HOST: f"unix://{socket}", DOCKER_CONFIG: f"{root}/docker",
    CTRS_SOCKET: f"{socket}", CTRS_DATA_DIR: f"{root}/data", CTRS_STATE_DIR: f"{root}/state",
    CTRS_XVMM_CONFIG: f"{root}/vm.json", CTRS_XVMM_SOURCE: f"{trial.source}", CTRS_XVMM_RUNTIME: f"{trial.runtime}",
    CTRS_CPUS: "1", CTRS_MEMORY_MIB: "1024",
  }
  env (settings) {
    let child = spawn run $trial.engine daemon ?
    defer { child.cancel(signal: "KILL") }
    ready(child, socket)?
    if branch != null { compile(trial, root, branch)? } else { prepare(trial, root, worker)? }
    stop(child)?
  }?
  Ok()
}

cli main(engine: Path, xvmm: Path, runtime: Path, kernel: Path, initrd: Path, disk: Path, pci = false, image: Str = "alpine:3.21", worker: Str = "") {
  fail "use a disposable fixture disk up to 1 GiB" if fs.stat(disk, follow_symlinks: true)?.size > GIB
  let scratch = p".".resolve()? / ".work/tmp"
  scratch.mkdir(parents: true)?
  let arguments = if pci { " ctrs.xvmm_reset=1" } else { "" }
  let machine: Map[Any] = {
    "boot-source": {
      kernel_image_path: kernel.resolve()?.display(),
      initrd_path: initrd.resolve()?.display(),
      boot_args: f"console=ttyS0 reboot=k panic=1 rdinit=/init{arguments}",
    },
    "machine-config": {vcpu_count: 1, mem_size_mib: 1024},
    vsock: {guest_cid: 3, uds_path: "v"},
  }
  let trial = Trial(engine: engine.resolve()?, image: image, machine: machine, source: xvmm.resolve()? / "src",
    runtime: runtime.resolve()?, scratch: scratch)
  let base = fs.tempdir_in(scratch)?
  let root = base.host_path()?
  disk.copy(to: root / "data.img")?
  let input = if worker != "" { Path(worker).resolve()? } else { null }
  boot(trial, root, null, input)?
  return when input == null
  for branch in ["first", "second"] {
    let clone = fs.tempdir_in(scratch)?
    let target = clone.host_path()?
    let _ = fs.copy_file(root / "data.img", target / "data.img", reflink: "always")?
    let _ = fs.copy_tree(root / "data", target / "data")?
    (root / "worker").copy(to: target / "worker")?
    boot(trial, target, branch, null)?
  }
}
