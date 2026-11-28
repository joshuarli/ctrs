from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import secrets
import sys

import lifecycle
import reporting
import runner


KEYS = ('ListenOverflows', 'ListenDrops', 'TCPTimeouts', 'SyncookiesSent')


def counters(output):
    lines = [line.split()[1:] for line in output.splitlines() if line.startswith('TcpExt:')]
    if len(lines) != 2 or len(lines[0]) != len(lines[1]) or len(set(lines[0])) != len(lines[0]):
        raise ValueError('invalid TcpExt counters')
    fields = dict(zip(*lines, strict=True))
    values = {key: int(fields[key]) for key in KEYS}
    if any(value < 0 for value in values.values()):
        raise ValueError('negative TcpExt counter')
    return values


def sample(engine, container):
    text = engine.sh(['exec', container, 'sh', '-ec',
                      'readlink /proc/self/ns/net; cat /proc/net/netstat'], timeout=15).stdout
    namespace, separator, netstat = text.partition('\n')
    if not separator or not namespace.startswith('net:[') or not namespace.endswith(']'):
        raise ValueError('missing server network namespace identity')
    return {'namespace': namespace, 'counters': counters(netstat)}


def main(root, release, scratch, logs):
    runner.WORK = scratch
    runner.RESULTS = root / '.work/native-perf/results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    runner.CTRS_BIN = release / 'target/release/ctrs'
    runner.DOCKER = runner.find_docker()
    phase = runner.resource_phase
    original_source = lifecycle.SOURCE
    anchor = 'class Server(socketserver.ThreadingTCPServer):\n'
    if original_source.count(anchor) != 1:
        raise ValueError('pinned workload server declaration changed')
    run_id = secrets.token_hex(4)
    engines = {name: runner.Engine(name, f'w14-backlog-{run_id}', resource_lane='installed-default')
               for name in ('ctrs', 'orbstack')}
    try:
        for pair, (engine_order, backlogs) in enumerate(
                ((('ctrs', 'orbstack'), (5, 128)), (('orbstack', 'ctrs'), (128, 5))), 1):
            for backlog in backlogs:
                lifecycle.SOURCE = original_source.replace(anchor, anchor + f'    request_queue_size = {backlog}\n')
                for name in engine_order:
                    ctx = runner.RunContext(f'w14-backlog-{run_id}-{pair}-{backlog}-{name}')
                    ctx.resource_lane = 'installed-default'
                    ctx.design = 'w14-fresh-backlog-diagnostic'
                    ctx.engines[name] = engines[name]
                    observation = {}

                    @contextmanager
                    def measured(engine, record, label):
                        if label != 'lifecycle':
                            with phase(engine, record, label):
                                yield
                            return
                        record['workload_params']['server_backlog'] = backlog
                        record['paired_inputs']['effective_server_sha256'] = hashlib.sha256(
                            lifecycle.SOURCE.encode()).hexdigest()
                        ids = engine.sh(['ps', '-q', '--no-trunc', '--filter',
                            f'label=dev.ctrs.campaign.run={ctx.run_id}'], timeout=15).stdout.splitlines()
                        container, = ids
                        observation['before'] = sample(engine, container)
                        with phase(engine, record, label):
                            yield
                        observation['after'] = sample(engine, container)
                        before, after = observation['before'], observation['after']
                        if before['namespace'] != after['namespace']:
                            raise ValueError('server network namespace changed during the workload')
                        delta = {key: after['counters'][key] - before['counters'][key] for key in KEYS}
                        if min(delta.values()) < 0:
                            raise ValueError('server network counters decreased')
                        observation['delta'] = delta

                    runner.wait_for_quiet_host(4., 1800.)
                    runner.resource_phase = measured
                    try:
                        result = runner.run_one(ctx, name, 'W14', 'warm', keep_warm=True, mode='fresh')
                    finally:
                        runner.resource_phase = phase
                    metrics = result['metrics']
                    clients = metrics.get('clients', [])
                    row = {'trial': ctx.run_id, 'pair': pair, 'backlog': backlog, 'engine': name,
                           'trial_jsonl': str(ctx.jsonl), 'tcp': observation,
                           'rejection': reporting.host_contended(result),
                           'correct': result['correctness'], 'errors': result['validation_errors'],
                           'successes': metrics.get('successes'), 'p99_ms': metrics.get('latency_p99_ms'),
                           'at_least_900_ms': sum(value >= 900 for client in clients for value in client['latencies_ms'])}
                    with (logs / 'comparison.jsonl').open('a') as output:
                        output.write(json.dumps(row) + '\n')
                    print(json.dumps(row), flush=True)
                    if (not row['correct']['ok'] or row['errors'] or row['rejection'] or
                            row['successes'] != 3200 or 'delta' not in observation):
                        raise RuntimeError(f'W14 diagnostic leg failed: {ctx.run_id}')
    finally:
        lifecycle.SOURCE = original_source
        engines['ctrs'].stop()


if __name__ == '__main__':
    main(*map(Path, sys.argv[1:]))
