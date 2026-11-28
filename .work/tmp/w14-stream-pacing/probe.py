import hashlib
import json
from pathlib import Path
import secrets
from statistics import median
import sys

import lifecycle
import reporting
import runner


def replace(source, old, new):
    if source.count(old) != 1:
        raise ValueError('streaming instrumentation anchor changed')
    return source.replace(old, new)


def instrument_source(source, cadence):
    sleep = {
        'relative': "time.sleep(req['interval'])",
        'absolute': "time.sleep(max(0., start + (i + 1) * req['interval'] - time.monotonic()))",
    }[cadence]
    source = replace(source,
        "                    for i in range(req['chunks']):\n"
        "                        time.sleep(req['interval'])\n"
        "                        send(self.wfile, response(req['id'], i))\n",
        "                    start = time.monotonic()\n"
        "                    for i in range(req['chunks']):\n"
        f"                        {sleep}\n"
        "                        frame = response(req['id'], i)\n"
        "                        frame['send_ns'] = time.monotonic_ns()\n"
        "                        send(self.wfile, frame)\n")
    return replace(source,
        "                    verify(receive(sock), i, j)\n"
        "                    result['chunks_received'] += 1\n"
        "                    result['lateness_ms'].append(lateness(time.monotonic(), start, j, interval))\n",
        "                    frame = receive(sock)\n"
        "                    arrival_ns = time.monotonic_ns()\n"
        "                    stamps = result.setdefault('stream_timestamps', [])\n"
        "                    send_ns = frame.pop('send_ns')\n"
        "                    if type(send_ns) is not int or send_ns <= 0 or (stamps and\n"
        "                            (send_ns <= stamps[-1][0] or arrival_ns <= stamps[-1][1])):\n"
        "                        raise ValueError('invalid stream timestamps')\n"
        "                    verify(frame, i, j)\n"
        "                    stamps.append([send_ns, arrival_ns])\n"
        "                    result['chunks_received'] += 1\n"
        "                    result['lateness_ms'].append(lateness(arrival_ns / 1e9, start, j, interval))\n")


def summarize(clients):
    ids = {client['id'] for client in clients}
    if len(clients) != 32 or ids != set(range(32)):
        raise ValueError('missing verified streams')
    drift = []
    for client in clients:
        stamps = client['stream_timestamps']
        if len(stamps) != 50:
            raise ValueError('missing verified chunks')
        first_send, first_arrival = stamps[0]
        last_send, last_arrival = stamps[-1]
        sender = (last_send - first_send) / 1e6 - 49 * 20
        receiver = (last_arrival - first_arrival) / 1e6 - 49 * 20
        drift.append((sender, receiver, receiver - sender))
    return dict(zip(('sender_ms', 'receiver_ms', 'residual_ms'),
                    (median(values) for values in zip(*drift, strict=True)), strict=True))


def main(root, release, scratch, logs):
    runner.WORK = scratch
    runner.RESULTS = root / '.work/native-perf/results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    runner.CTRS_BIN = release / 'target/release/ctrs'
    runner.DOCKER = runner.find_docker()
    original_source = lifecycle.SOURCE
    original_run = lifecycle.tool.run
    run_id = secrets.token_hex(4)
    engines = {name: runner.Engine(name, f'w14-pacing-{run_id}', resource_lane='installed-default')
               for name in ('ctrs', 'orbstack')}
    try:
        for block, (order, cadences) in enumerate(
                ((('ctrs', 'orbstack'), ('relative', 'absolute')),
                 (('orbstack', 'ctrs'), ('absolute', 'relative'))), 1):
            for cadence in cadences:
                source = instrument_source(original_source, cadence)
                source_sha = hashlib.sha256(source.encode()).hexdigest()
                effective = {'__name__': '_w14_stream_pacing'}
                exec(compile(source, str(lifecycle.TOOL_PATH), 'exec'), effective)
                lifecycle.SOURCE = source
                lifecycle.tool.run = effective['run']
                for name in order:
                    ctx = runner.RunContext(f'w14-pacing-{run_id}-{block}-{cadence}-{name}')
                    ctx.resource_lane = 'installed-default'
                    ctx.design = 'w14-stream-pacing-diagnostic'
                    ctx.engines[name] = engines[name]
                    runner.wait_for_quiet_host(4., 1800.)
                    result = runner.run_one(ctx, name, 'W14', 'warm', keep_warm=True, mode='streaming')
                    metrics = result['metrics']
                    row = {'trial': ctx.run_id, 'block': block, 'cadence': cadence,
                           'engine': name, 'effective_protocol_sha256': source_sha,
                           'trial_jsonl': str(ctx.jsonl), 'inputs': result['paired_inputs'],
                           'rejection': reporting.host_contended(result),
                           'correctness': result['correctness'], 'errors': result['validation_errors'],
                           'streams': metrics['successes'], 'chunks': metrics.get('chunks_received'),
                           'p99_ms': metrics.get('chunk_lateness_p99_ms')}
                    if (not row['rejection'] and row['correctness']['ok'] and not row['errors']
                            and row['streams'] == 32 and row['chunks'] == 1600):
                        row['drift'] = summarize(metrics['clients'])
                    with (logs / 'comparison.jsonl').open('a') as output:
                        output.write(json.dumps(row) + '\n')
                    if 'drift' not in row:
                        raise RuntimeError(f'W14 streaming diagnostic leg failed: {ctx.run_id}')
    finally:
        lifecycle.SOURCE = original_source
        lifecycle.tool.run = original_run
        engines['ctrs'].stop()


if __name__ == '__main__':
    main(*map(Path, sys.argv[1:]))
