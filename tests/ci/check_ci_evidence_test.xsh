# Offline tests of the CI evidence gate (.github/workflows/scripts/check-ci-evidence.xsh).
#
# Each case runs the real gate against the real workflow or a mutated copy and needs
# the gate to fail for the missing, duplicated, skipped or failed lane. Run from the
# repository root on the pinned runtime: make test-ci

const GATE = ".github/workflows/scripts/check-ci-evidence.xsh"
const XSH = "scripts/ci/xsh"
const WORKFLOW = p".github/workflows/ci.yml"
const RUNNER = p"tests/arm64-build.sh"

type Need = {result: Str}
type Outcome = {status: Int, stdout: Str, stderr: Str}

# The jobs of the workflow other than the gate, found independently of the gate's own parser.
pure job_names(workflow: Str) -> List[Str] {
  var names: List[Str] = []
  var in_jobs = false
  for line in workflow.lines() {
    if line != "" and !line.starts_with(" ") {
      in_jobs = line.starts_with("jobs:")
    } else if in_jobs and line.starts_with("  ") and !line.starts_with("   ") and line.trim().ends_with(":") {
      let name = line.trim()
      names = names + [name[0..name.byte_len() - 1]]
    }
  }
  [name for name in names if name != "evidence"]
}

pure succeeded(names: List[Str]) -> Map[Need] {
  var needs: Map[Need] = {}
  for name in names { needs[name] = Need(result: "success") }
  needs
}

# Runs the real gate on a workflow text and a needs context. A null `needs` leaves
# NEEDS_JSON unset.
proc run_gate(workflow: Str, needs: Map[Need]?, runner: Path) -> Outcome {
  tempdir dir {
    let copy = fp"{dir}/ci.yml"
    copy.write(workflow)?
    let json_text = if needs != null { json.encode(needs)? } else { "" }
    let out = if needs != null {
      run.capture --text --timeout=120s env "NEEDS_JSON=$json_text" sh $XSH $GATE --workflow $copy --runner $runner
    } else {
      run.capture --text --timeout=120s env -u NEEDS_JSON sh $XSH $GATE --workflow $copy --runner $runner
    }
    Outcome(status: out.status.exit_code()?, stdout: out.stdout, stderr: out.stderr)
  }?
}

proc assert_fails(outcome: Outcome, message: Str) {
  assert outcome.status == 1, f"expected exit 1, got {outcome.status}: {outcome.stderr}"
  assert message in outcome.stderr, f"stderr lacks '{message}': {outcome.stderr}"
}

let text = WORKFLOW.read_text()?
let jobs = job_names(text)
let green = succeeded(jobs)

# the real workflow with every job green passes
assert jobs.len() >= 6, "the real workflow lists its jobs"
let passed = run_gate(text, green, RUNNER)
assert passed.status == 0, f"the real workflow must pass: {passed.stderr}"
assert "ran exactly once" in passed.stdout, f"unexpected success line: {passed.stdout}"
print "ok: the real workflow with every job green passes"

# every result but success fails the gate
for outcome in ["failure", "cancelled", "skipped"] {
  var needs = green
  needs["linux-musl"] = Need(result: outcome)
  assert_fails(run_gate(text, needs, RUNNER), f"job linux-musl did not succeed: {outcome}")
}
print "ok: every result but success fails the gate"

# a shard job the gate does not await fails it
var without: Map[Need] = {}
for {key: name, value: need} in green {
  if name != "arm64-compat" { without[name] = need }
}
assert_fails(run_gate(text, without, RUNNER), "job arm64-compat is not awaited by evidence")
print "ok: a shard job the gate does not await fails it"

# an awaited job the workflow does not define fails it
var ghost = green
ghost["ghost"] = Need(result: "success")
assert_fails(run_gate(text, ghost, RUNNER), "evidence awaits ghost")
print "ok: an awaited job the workflow does not define fails it"

# a qualification case dropped from the matrix fails
assert "          - lifecycle\n" in text, "the matrix lists lifecycle"
assert_fails(run_gate(text.replace("          - lifecycle\n", with: ""), green, RUNNER),
  "qualification case lifecycle runs in no shard")
print "ok: a qualification case dropped from the matrix fails"

# a qualification case run twice fails
let duplicated = text.replace("          - lifecycle\n", with: "          - lifecycle\n          - identity\n")
assert_fails(run_gate(duplicated, green, RUNNER), "qualification case identity runs in 2 shards")
print "ok: a qualification case run twice fails"

# a case the runner lacks fails
let invented = text.replace("          - lifecycle\n", with: "          - lifecycle\n          - invented\n")
assert_fails(run_gate(invented, green, RUNNER), "which the runner does not have")
print "ok: a case the runner lacks fails"

# a case added to the runner but not the workflow fails
tempdir dir {
  let runner = fp"{dir}/runner.sh"
  runner.write("#!/bin/bash\nprintf '%s\\n' environment compatibility identity platform cross lifecycle newcase\n")?
  assert_fails(run_gate(text, green, runner), "qualification case newcase runs in no shard")
}
print "ok: a case added to the runner but not the workflow fails"

# a case flag in a comment is not a shard; a real second one is
let commented = text.replace("  arm64-compat-cross:\n", with: "  # run it with --case platform\n  arm64-compat-cross:\n")
assert commented != text, "the comment was inserted"
let comment_run = run_gate(commented, green, RUNNER)
assert comment_run.status == 0, f"a --case in a comment is not a shard: {comment_run.stderr}"
assert_fails(run_gate(text + "        run: bash tests/arm64-build.sh --case platform\n", green, RUNNER),
  "qualification case platform runs in 2 shards")
print "ok: a case flag in a comment is not a shard"

# a musl platform dropped from the matrix fails
assert "            platform: linux/arm64\n" in text, "the musl matrix lists linux/arm64"
assert_fails(run_gate(text.replace("            platform: linux/arm64\n", with: ""), green, RUNNER),
  "linux-musl covers linux/arm64 0 times")
print "ok: a musl platform dropped from the matrix fails"

# a musl platform that is not required fails
let extra = text.replace("            platform: linux/arm64\n", with: "            platform: linux/arm64\n          - platform: linux/riscv64\n")
assert_fails(run_gate(extra, green, RUNNER), "linux-musl covers linux/riscv64, which is not a required platform")
print "ok: a musl platform that is not required fails"

# missing or malformed NEEDS_JSON is a usage error
let missing = run_gate(text, null, RUNNER)
assert missing.status == 2, f"expected exit 2, got {missing.status}"
assert "NEEDS_JSON" in missing.stderr, f"stderr lacks NEEDS_JSON: {missing.stderr}"
print "ok: missing NEEDS_JSON is a usage error"
