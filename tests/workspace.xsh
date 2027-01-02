##! Move a small tree through "ctrs workspace" on a running engine and check both sides.
##!
##! Usage: CTRS_SOCKET=PATH sh bootstrap/buildlib-tasks tests/workspace.xsh [CTRS_BINARY]
##!
##! Needs docker and a local Alpine image ($IMAGE, default alpine:3.21). Scratch files go below
##! .work/tmp in the current directory.

on INT [process] { exit 130 }
on TERM [process] { exit 143 }

type Rig = {ctrs: Path, image: Str, volume: Str, source: Path}

proc transfer(rig: Rig, direction: Str) -> Result[Str] {
  let output = run.text $rig.ctrs workspace $direction $rig.image $rig.volume $rig.source ?
  Ok(output.trim())
}

proc guest(rig: Rig, script: Str) -> Result[Str] {
  let output = run.text docker run --rm --network none -v f"{rig.volume}:/w" -w /w $rig.image sh -ec $script ?
  Ok(output.trim())
}

proc expect(what: Str, wanted: Str, found: Str) -> Result[Unit] {
  fail f"{what}: expected '{wanted}', got '{found}'" if found != wanted
  Ok()
}

proc refused(rig: Rig, what: Str, direction: Str, reason: Str) -> Result[Unit] {
  let out = run.capture --text $rig.ctrs workspace $direction $rig.image $rig.volume $rig.source
  fail f"{what} was accepted" if out.status.ok
  fail f"{what}: {out.stderr}" if reason not in out.stderr
  Ok()
}

proc names(directory: Path) -> Result[List[Str]] {
  Ok([entry.name for entry in fs.children(directory)?])
}

# Kills a transfer at several points, then finishes it with a rerun.
proc interrupt(rig: Rig, direction: Str) -> Result[Unit] {
  for delay in [50ms, 150ms, 300ms, 500ms] {
    let child = spawn run $rig.ctrs workspace $direction $rig.image $rig.volume $rig.source > /dev/null 2> /dev/null ?
    time.sleep(delay)?
    child.cancel(signal: "KILL")?
  }
  let _ = transfer(rig, direction)?
  expect(f"{direction} after interrupted transfers", "0", transfer(rig, direction)?)?
  Ok()
}

proc check(rig: Rig) -> Result[Unit] {
  let source = rig.source
  expect("unchanged update", "0", transfer(rig, "update")?)?
  expect("unchanged apply", "0", transfer(rig, "apply")?)?

  fp"{source}/old".remove()?
  fp"{source}/keep/a".write_atomic("ONE\n")?
  fp"{source}/keep/b".chmod(0o700)?
  fp"{source}/fresh".mkdir()?
  fp"{source}/fresh/file with space".write("new\n")?
  expect("update count", "7", transfer(rig, "update")?)?
  let updated = guest(rig, r"""echo $(cat keep/a hard "fresh/file with space") $(stat -c %a keep/b) $(test -e old || echo gone)""")?
  expect("guest after update", "ONE one new 700 gone", updated)?
  expect("settled update", "0", transfer(rig, "update")?)?

  let _ = guest(rig, "echo built >keep/out; rm fresh/*; rmdir fresh; echo TWO >keep/b; ln -sf b keep/link; chmod 711 keep")?
  fp"{source}/host-only".write("host\n")?
  expect("apply count", "6", transfer(rig, "apply")?)?
  expect("applied new file", "built\n", fp"{source}/keep/out".read_text()?)?
  expect("applied change", "TWO\n", fp"{source}/keep/b".read_text()?)?
  expect("applied link", "b", fp"{source}/keep/link".readlink()?.display())?
  expect("host-only file", "host\n", fp"{source}/host-only".read_text()?)?
  fail "apply kept a removed directory" if fp"{source}/fresh".exists()?
  expect("settled apply", "0", transfer(rig, "apply")?)?
  expect("host-only change still goes in", "1", transfer(rig, "update")?)?

  let archive = source.parent / "all.tar"
  run $rig.ctrs workspace export $rig.image $rig.volume $archive ?
  expect("exported file", "TWO\n", run.text tar -xOf $archive workspace/keep/b ?)?

  let _ = guest(rig, "echo guest >keep/a; echo more >keep/more")?
  fp"{source}/keep/a".write("host\n")?
  refused(rig, "a conflicting apply", "apply", "changed on both sides")?
  refused(rig, "a conflicting update", "update", "changed on both sides")?
  fail "a refused apply wrote a file" if fp"{source}/keep/more".exists()?
  fp"{source}/keep/a".write("guest\n")?
  expect("apply after resolving", "1", transfer(rig, "apply")?)?

  let _ = guest(rig, "mkdir -p .git/hooks; echo evil >.git/hooks/post-checkout")?
  refused(rig, "a Git hook", "apply", "Git's own data")?
  let _ = guest(rig, "rm -r .git/hooks; ln -s /etc/passwd escape")?
  refused(rig, "an escaping link", "apply", "links outside")?
  let _ = guest(rig, "rm escape; mkfifo pipe")?
  refused(rig, "a pipe", "apply", "type that cannot be replaced")?
  let _ = guest(rig, "rm pipe")?

  {
    let writer = (run.text docker run -d --network none -v f"{rig.volume}:/w" $rig.image sleep 300 ?).trim()
    defer { run docker rm -f $writer > /dev/null }
    refused(rig, "a transfer with a running container", "apply", "stop the containers")?
  }

  let _ = guest(rig, r"mkdir many; i=0; while [ $i -lt 400 ]; do echo $i >many/$i; i=$((i + 1)); done")?
  interrupt(rig, "apply")?
  expect("files after interrupted applies", "400", f"{names(fp"{source}/many")?.len()}")?
  fail "a staging directory was left" if [name for name in names(source)? if "partial" in name].len() > 0
  fp"{source}/many".remove()?
  interrupt(rig, "update")?
  let _ = guest(rig, "test ! -e many")?
  let left = run.text docker ps -aq --filter label=io.ctrs.workspace ?
  expect("transfer containers left", "", left.trim())?
  Ok()
}

proc trial(ctrs: Path, image: Str, directory: Path) -> Result[Unit] {
  let source = directory / "src"
  for name in ["keep", "old/deep", ".git"] { (source / name).mkdir(parents: true)? }
  fp"{source}/keep/a".write("one\n")?
  fp"{source}/keep/b".write("two\n", mode: 0o755)?
  fp"{source}/old/deep/x".write("gone\n")?
  fp"{source}/.git/HEAD".write("ref\n")?
  fp"{source}/keep/link".symlink(to: p"a")?
  fp"{source}/keep/a".hardlink(at: fp"{source}/hard")?
  fp"{source}/keep".chmod(0o751)?

  {
    let volume = (run.text $ctrs workspace import $image $source ?).trim()
    defer { run $ctrs workspace rm $volume }
    check({ctrs, image, volume, source})?
  }
  expect("records left", "", names(directory / "state/workspaces")?.join(" "))?
  Ok()
}

let here = p".".resolve()?
let ctrs = Path(if args.len() > 0 { args[0] } else { "target/debug/ctrs" }).resolve()?
let socket = env.get("CTRS_SOCKET")?
let image = env.get_or("IMAGE", "alpine:3.21")?
(here / ".work/tmp").mkdir(parents: true)?
let scratch = fs.tempdir_in(here / ".work/tmp")?
let directory = scratch.host_path()?
env ({CTRS_STATE_DIR: f"{directory}/state", DOCKER_HOST: f"unix://{socket}"}) { trial(ctrs, image, directory)? }?
print "workspace transfers passed"
