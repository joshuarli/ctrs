#!/bin/zsh
set -euo pipefail
root=$PWD
logs="$root/.work/tmp/mac-w3v4-full-sync"
full="$root/.work/wt/mac-w3v4-full-sync"
release="$root/.work/wt/mac-layer-release"
portfolio="$root/.work/native-perf/inputs/w8-portfolio-v6/portfolio.tar"
export PATH="/opt/homebrew/bin:$PATH" TMPDIR="$root/.work/tmp" PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1
unset CTRS_CPUS CTRS_MEMORY_MIB DOCKER_CONTEXT DOCKER_TLS_VERIFY BUILDX_BUILDER
printf 'Waiting for W7 with WAL timing enabled on both sync modes.\n'
while [[ "$(ps -p 36465 -o lstart= | xargs)" == "Sun Nov 22 11:37:37 2026" ]]; do
    sleep 10
done
test "$(git -C "$release" rev-parse HEAD)" = 99db1aa77c2d4c8416461b71ed756e41f9b41f05
test "$(git -C "$full" rev-parse --short HEAD)" = 8a233fe
test -z "$(git -C "$full" status --porcelain)"
test "$(git -C "$full" diff --name-only 99db1aa HEAD)" = crates/ctrs-vmm/src/apple.rs
test "$(git -C "$full" diff 99db1aa HEAD | rg -c '^[+-].*VZDiskImageSynchronizationMode::')" = 2
printf '%s  %s\n' \
  8c2d09449cbc4002735068c825eb23a51ed3dd4f0fd44e7b9a12ff8291fb1cd7 "$portfolio" \
  10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17 "$release/target/release/ctrs" \
  19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f "$release/guest/out/Image" \
  fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87 "$release/guest/out/initramfs.cpio" | shasum -a 256 -c
(
  cd "$full"
  RUSTC_WRAPPER="" CARGO_ENCODED_RUSTFLAGS="" CARGO_TARGET_DIR="$full/target" cargo xtask host
)
for binary in "$release/target/release/ctrs" "$full/target/release/ctrs"; do
    codesign --verify --strict "$binary"
    codesign --display --xml --entitlements - "$binary" > "$logs/entitlements.plist"
    test "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.security.virtualization' "$logs/entitlements.plist")" = true
done
shasum -a 256 "$release/target/release/ctrs" "$full/target/release/ctrs" > "$logs/binaries.sha256"
harness="$root/.work/wt/mac-w3v4-sync-harness"
test "$(git -C "$harness" rev-parse HEAD)" = dd74021ed0ae3d86e60f59b467346cbd035e0b3b
test -z "$(git -C "$harness" status --porcelain)"
export CTRS_GUEST_DIR="$release/guest/out" PYTHONPATH="$harness/bench/native"
scratch=$(mktemp -d "$TMPDIR/fs3.XXXXXX")
printf 'Private W3-v4 diagnostic directory %s\n' "$scratch"
exec python3 - "$root" "$release" "$full" "$portfolio" "$scratch" <<'PY'
import json
from pathlib import Path
import sys

import reporting
import runner

root, release, full, archive, scratch = map(Path, sys.argv[1:])
runner.WORK = scratch
runner.RESULTS = root / '.work/native-perf/results'
runner.HOLD = root / '.work/tmp/hold'
runner.HOLDS = root / '.work/tmp/holds'
runner.DOCKER = runner.find_docker()
run = 'w3v4-sync-' + scratch.name.rsplit('.', 1)[-1]
records = []
for pair, order in enumerate((('fsync', 'full'), ('full', 'fsync'), ('fsync', 'full')), 1):
    for mode in order:
        runner.CTRS_BIN = (release if mode == 'fsync' else full) / 'target/release/ctrs'
        ctx = runner.RunContext(f'{run}-{pair}-{mode}')
        ctx.resource_lane = 'installed-default'
        ctx.design = 'storage-sync-diagnostic'
        engine = runner.Engine('ctrs', ctx.run_id, fresh_dir=scratch / mode,
                               resource_lane=ctx.resource_lane)
        ctx.engines['ctrs'] = engine
        try:
            engine.ensure_up()
            contract = json.loads((runner.FIXTURES / 'w8-v6/portfolio.json').read_text())
            reference = contract['images']['np-v6/postgres']['config']
            inspect = engine.sh(['image', 'inspect', reference], check=False)
            if inspect.returncode:
                engine.sh(['image', 'load', '--input', str(archive)], timeout=900)
            runner.wait_for_quiet_host(4., 1800.)
            result = runner.run_one(ctx, 'ctrs', 'W3-v4', 'warm', keep_warm=True)
            if (not result['correctness']['ok'] or result['validation_errors']
                    or not result['correctness']['checks'].get('rw_wal_stats')):
                raise RuntimeError(f'W3-v4 {mode} verification failed in {ctx.jsonl}: {result["validation_errors"]}')
            contention = reporting.host_contended(result)
            receipt = {'pair': pair, 'mode': mode, 'trials': str(ctx.jsonl),
                       'binary_sha256': runner.sha256_file(runner.CTRS_BIN),
                       'contention': contention, 'metrics': result['metrics']}
            records.append(receipt)
            (scratch / 'comparison.json').write_text(json.dumps(records, indent=2) + '\n')
            print(json.dumps(receipt), flush=True)
        finally:
            engine.stop()
PY
