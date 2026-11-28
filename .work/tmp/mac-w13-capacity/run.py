from pathlib import Path
import itertools
import json
import sys

import reporting
import runner


def load_run(log):
    prefix = 'results: '
    results, = [Path(line.removeprefix(prefix)) for line in log.read_text().splitlines()
                if line.startswith(prefix)]
    return [json.loads(line) for line in results.read_text().splitlines()]


def admission(rows):
    pairs = [list(rows) for _, rows in itertools.groupby(rows, key=lambda row: row['pair_id'])]
    eligible = [pair for pair in pairs if len(pair) == 2
                and {row['engine'] for row in pair} == {'ctrs', 'orbstack'}
                and all(row['correctness']['ok'] and not row['validation_errors']
                        and reporting.host_contended(row) is None for row in pair)]
    if len(eligible) != 1:
        raise ValueError('require one complete, correct and uncontended Mac admission pair')
    a, b = pair = eligible[0]
    if not a.get('paired_inputs') or a['paired_inputs'] != b.get('paired_inputs'):
        raise ValueError('W13 paired inputs differ')
    measurements = {}
    for row in pair:
        metrics = row['metrics']
        capacity = metrics['capacity_controls']
        attempts = metrics['attempts']
        if (metrics['fixture_version'] != 'w13-v3' or len(attempts) != 3
                or set(capacity) != {'host', 'container'}
                or not all(receipt['ok'] and receipt['verified_bytes'] == 1073741824
                           for receipt in [*capacity.values(), *attempts])
                or any(type(attempt['tool_limited']) is not bool for attempt in attempts)):
            raise ValueError('missing or incorrect W13 transfer or control receipts')
        measurements[row['engine']] = {
            'trial_id': row['trial_id'],
            'host_control_bytes_per_second': capacity['host']['goodput_bytes_per_second'],
            'guest_control_bytes_per_second': capacity['container']['goodput_bytes_per_second'],
            'path_bytes_per_second': [attempt['goodput_bytes_per_second'] for attempt in attempts],
            'tool_limited_attempts': sum(attempt['tool_limited'] for attempt in attempts),
        }
    return measurements, len(pairs)


if __name__ == '__main__':
    root, release, scratch, logs = map(Path, sys.argv[1:5])
    path, direction, streams, pairs = sys.argv[5:]
    runner.WORK = scratch
    runner.RESULTS = root / '.work/native-perf/results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    runner.CTRS_BIN = release / 'target/release/ctrs'
    case = {'path': path, 'direction': direction, 'stream_count': int(streams)}
    if pairs == 'verify':
        measurements, attempted_pairs = admission(load_run(logs))
        value = case | {'measurements': measurements, 'attempted_pairs': attempted_pairs}
        print(json.dumps(value))
    else:
        sys.argv = [runner.__file__, 'baseline', '--case', 'W13', '--transfer-path', path,
                    '--direction', direction, '--streams', streams, '--size-bytes', '1073741824',
                    '--repeats', '3', '--a', 'ctrs', '--b', 'orbstack', '--resource-lane',
                    'installed-default', '--pairs', pairs, '--pair-quiet-load', '4',
                    '--max-pairs', '2' if pairs == '1' else '16']
        raise SystemExit(runner.main())
