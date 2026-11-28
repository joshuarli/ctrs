import json
import os
from pathlib import Path
import sys
import time

import durable_job

root = Path.cwd()
lane, guest, fsync, full, portfolio = map(Path, sys.argv[1:])
logs = root / '.work/tmp/mac-storage-space'
payload = logs / 'payload.py'
python = Path(sys.executable).resolve()
paths = [python, payload, fsync, full, portfolio, guest / 'Image', guest / 'initramfs.cpio']
bench = lane / 'bench/native'
paths += [path for path in bench.rglob('*.py') if not path.name.startswith('test_')]
paths += [path for path in (bench / 'fixtures').rglob('*')
          if path.is_file() and '__pycache__' not in path.parts and path.suffix != '.py']
paths += [bench / 'assets.lock', bench / 'cases.toml', bench / 'schema.json',
          bench / 'diagnostics/storage-space.md']
receipts = [durable_job.receipt(path) for path in paths]
receipts.append(durable_job.receipt(guest / 'data.img', sparse=True))
inputs = logs / 'inputs.json'
inputs.write_text(json.dumps(receipts, indent=2) + '\n')
os.environ['CTRS_GUEST_DIR'] = str(guest)
for stage in ('allocation', 'enospc'):
    job = logs / f'{stage}-{time.time_ns()}'
    argv = [str(python), str(payload), '--stage', stage, '--fsync-binary', str(fsync), '--full-binary',
            str(full), '--portfolio-archive', str(portfolio)]
    deadline = time.time() + 900
    give_up = time.monotonic() + 930
    durable_job.launch(job, deadline, inputs, argv, interrupt_grace_seconds=120)
    print('Storage job directory', job, flush=True)
    status_path = job / 'status.json'
    while not status_path.exists():
        if time.monotonic() >= give_up:
            raise RuntimeError(f'indeterminate terminal status for {job}')
        time.sleep(5)
    status = json.loads(status_path.read_text())
    if status['state'] != 'exited' or status['exit_code'] != 0 or not status['cleanup_complete']:
        raise RuntimeError(f'{stage} storage diagnostic failed in {job}')
    result_paths = [Path(line.removeprefix('RESULTS ')) for line in
                    (job / 'stdout').read_text().splitlines() if line.startswith('RESULTS ')]
    result, = result_paths
    for mode in ('fsync', 'full'):
        receipt = json.loads((result / mode / 'result.json').read_text())
        if receipt['correctness'] is not True or receipt['errors'] or receipt['cleanup_errors']:
            raise ValueError(f'{stage} {mode} did not verify and clean up in {result}')
    print('Verified', stage, 'results', result, flush=True)
