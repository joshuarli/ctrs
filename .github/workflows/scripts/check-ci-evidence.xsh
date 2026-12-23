# The CI evidence gate: the last job of ci.yml, which cannot go green unless every
# job ran to success and the shards together cover each required lane exactly once.
#
# Reads the `needs` context as JSON from NEEDS_JSON. Fails when
#
# - a job of the workflow (other than this gate) is not awaited by the gate;
# - an awaited job did not succeed (failed, was skipped or cancelled, or is absent),
#   or, when the path filter reports CODE=false, an awaited build job did not skip
#   (the filter job itself must always succeed);
# - the ARM64 qualification cases the workflow names, in the matrix shards and in
#   fixed `--case` arguments, are not exactly the runner's own case list, each once;
# - the musl test matrix does not cover exactly the required platforms, each once.
#
# Exit 0 passes, 1 reports problems, 2 means the gate could not run (usage).
# Run it on the pinned runtime: sh scripts/ci/xsh .github/workflows/scripts/check-ci-evidence.xsh

const GATE = "evidence"
const FILTER_JOB = "changes"
const MUSL_JOB = "linux-musl"
const MUSL_PLATFORMS = ["linux/amd64", "linux/arm64"]

const TOP_LEVEL = rx"^\S"
const JOB_KEY = rx"^  ([A-Za-z0-9_-]+):\s*$"
const LIST_ITEM = rx"^(\s*)- (.+?)\s*$"
const COMMENT = rx"^\s*#"
const CASE_FLAG = rx"--case[ =][a-z][a-z-]*"
const CASES_HEADER = rx"^(\s*)cases:\s*$"
const PLATFORM_ENTRY = rx"^\s*(- )?platform:\s*(\S+)\s*$"

type Entry = {result: Str}

# The lines of each job under the top-level `jobs:` key, by job name.
pure job_blocks(workflow: Str) -> Map[List[Str]] {
  var blocks: Map[List[Str]] = {}
  var current: Str? = null
  var lines: List[Str] = []
  var in_jobs = false
  for line in workflow.lines() {
    if TOP_LEVEL.matches(line) {
      if current != null { blocks[current] = lines }
      in_jobs = line.trim() == "jobs:"
      current = null
      lines = []
      continue
    }
    if !in_jobs { continue }
    let key = JOB_KEY.captures(line)
    if key.len() > 1 {
      if current != null { blocks[current] = lines }
      current = key[1]
      lines = []
    } else if current != null {
      lines = lines + [line]
    }
  }
  if current != null { blocks[current] = lines }
  blocks
}

# The items of the `cases:` list in a job block (a `- item` per line).
pure matrix_list(block: List[Str], header: Regex) -> List[Str] {
  var items: List[Str] = []
  var indent = -1
  for line in block {
    if indent < 0 {
      let found = header.captures(line)
      if found.len() > 1 { indent = found[1].byte_len() }
      continue
    }
    let item = LIST_ITEM.captures(line)
    if item.len() > 2 and item[1].byte_len() > indent {
      items = items + [item[2]]
    } else if line.trim() != "" and !COMMENT.matches(line) {
      break
    }
  }
  items
}

# Every `platform: value` line in a job block (matrix include entries).
pure matrix_values(block: List[Str], entry: Regex) -> List[Str] {
  var values: List[Str] = []
  for line in block {
    let found = entry.captures(line)
    if found.len() > 2 { values = values + [found[2]] }
  }
  values
}

pure bump(counts: Map[Int], name: Str) -> Map[Int] {
  var next = counts
  next[name] = counts.get(name) ?? 0
  next[name] = next[name] + 1
  next
}

# How many times each qualification case is named: matrix shards list
# whitespace-separated cases per entry; other jobs pass `--case NAME`.
pure covered_cases(blocks: Map[List[Str]]) -> Map[Int] {
  var count: Map[Int] = {}
  for {value: block} in blocks {
    for entry in matrix_list(block, CASES_HEADER) {
      for name in entry.fields() { count = bump(count, name) }
    }
    for line in block {
      if COMMENT.matches(line) { continue }
      for flag in CASE_FLAG.find(line) {
        count = bump(count, flag.text[7..])
      }
    }
  }
  count
}

pure check(workflow: Str, needs: Map[Any], runner_cases: List[Str], code: Str) -> List[Str] {
  var problems: List[Str] = []
  let blocks = job_blocks(workflow)
  let declared = [name for name in blocks.keys() if name != GATE]
  let awaited = needs.keys()
  if GATE not in blocks {
    problems = problems + [f"the workflow has no {GATE} job"]
  }
  for name in declared |> sort() {
    if name not in awaited { problems = problems + [f"job {name} is not awaited by {GATE}"] }
  }
  for name in awaited |> sort() {
    if name not in declared {
      problems = problems + [f"{GATE} awaits {name}, which the workflow does not define"]
    }
  }
  let filtered = code == "false"
  if code != "true" and !filtered {
    problems = problems + [f"CODE must be true or false, got '{code}'"]
  }
  for name in awaited |> sort() {
    let result = match needs[name].require(Entry) {
      Ok(entry) => entry.result
      Err(_) => "missing"
    }
    if filtered and name != FILTER_JOB {
      if result != "skipped" { problems = problems + [f"job {name} did not skip: {result}"] }
    } else if result != "success" {
      problems = problems + [f"job {name} did not succeed: {result}"]
    }
  }

  let count = covered_cases(blocks)
  for case in runner_cases {
    let n = count.get(case) ?? 0
    if n == 0 {
      problems = problems + [f"qualification case {case} runs in no shard"]
    } else if n > 1 {
      problems = problems + [f"qualification case {case} runs in {n} shards"]
    }
  }
  for case in count.keys() |> sort() {
    if case not in runner_cases {
      problems = problems + [f"the workflow names qualification case {case}, which the runner does not have"]
    }
  }

  var platforms: Map[Int] = {}
  for platform in matrix_values(blocks.get(MUSL_JOB) ?? [], PLATFORM_ENTRY) {
    platforms = bump(platforms, platform)
  }
  for platform in MUSL_PLATFORMS {
    let n = platforms.get(platform) ?? 0
    if n != 1 { problems = problems + [f"{MUSL_JOB} covers {platform} {n} times, want once"] }
  }
  for platform in platforms.keys() |> sort() {
    if platform not in MUSL_PLATFORMS {
      problems = problems + [f"{MUSL_JOB} covers {platform}, which is not a required platform"]
    }
  }
  problems
}

cli main(workflow: Path = p".github/workflows/ci.yml", runner: Path = p"tests/arm64-build.sh") {
  let raw = env.get_or("NEEDS_JSON", "")?
  guard let decoded = json.decode(raw) else {
    eprint "check-ci-evidence: NEEDS_JSON is missing or not JSON"
    exit 2
  }
  guard let needs = decoded.require(Map[Any]) else {
    eprint "check-ci-evidence: NEEDS_JSON is not a JSON object of jobs"
    exit 2
  }
  let listed = run.capture --text --timeout=60s bash $runner --list
  let runner_cases = listed.stdout.fields()
  if !listed.status.ok or runner_cases.len() == 0 {
    eprint f"check-ci-evidence: {runner} --list failed: {listed.stderr.trim()}"
    exit 2
  }
  let code = env.get_or("CODE", "")?
  let problems = check(workflow.read_text()?, needs, runner_cases, code)
  if problems.len() > 0 {
    for problem in problems { eprint f"check-ci-evidence: {problem}" }
    exit 1
  }
  if code == "false" {
    print f"check-ci-evidence: filter skipped the build jobs; {runner_cases.len()} qualification cases are covered exactly once in the workflow; {MUSL_JOB} covers {MUSL_PLATFORMS.join(" ")}"
  } else {
    print f"check-ci-evidence: {needs.len()} jobs succeeded; {runner_cases.len()} qualification cases ran exactly once; {MUSL_JOB} covered {MUSL_PLATFORMS.join(" ")}"
  }
}
