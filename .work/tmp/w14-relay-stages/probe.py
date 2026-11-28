from contextlib import contextmanager
import hashlib
import json
from pathlib import Path
import secrets
import sys

import lifecycle
import ownership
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
    runner.DOCKER = runner.find_docker()
    phase = runner.resource_phase
    original_source = lifecycle.SOURCE
    anchor = 'class Server(socketserver.ThreadingTCPServer):\n'
    if original_source.count(anchor) != 1:
        raise ValueError('pinned workload server declaration changed')
    run_id = secrets.token_hex(4)
    print('run id', run_id, flush=True)
    binaries = {variant: logs / variant / 'ctrs' for variant in ('stock', 'candidate')}
    engine = runner.Engine('ctrs', f'w14-relay-stages-{run_id}', resource_lane='installed-default')
    try:
        for pair in range(1, 4):
            order = ('stock', 'candidate') if pair % 2 else ('candidate', 'stock')
            backlogs = (128,)
            for backlog in backlogs:
                lifecycle.SOURCE = original_source.replace(anchor, anchor + f'    request_queue_size = {backlog}\n')
                for variant in order:
                    name = 'ctrs'
                    runner.CTRS_BIN = binaries[variant]
                    ctx = runner.RunContext(f'w14-relay-stages-{run_id}-{pair}-{variant}')
                    ctx.resource_lane = 'installed-default'
                    ctx.design = 'w14-vsock-stage-attribution'
                    ctx.engines[name] = engine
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
                        if engine.name == 'ctrs':
                            if engine.proc is None or engine.proc.poll() is not None:
                                raise ValueError('requires an owned ctrs daemon')
                            observed = ownership.discover(engine.name, Path(engine.socket.removeprefix('unix://')), engine.dir)
                            procs = observed['required_processes']
                            if ([proc['executable']['sha256'] for proc in procs if proc['role'] == 'daemon'] !=
                                [runner.sha256_file(binaries[variant])] or
                                {asset['sha256'] for proc in procs if proc['role'] == 'vm' for asset in proc['boot_assets']} != {
                                    '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
                                    'fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87',
                                }):
                                raise ValueError('running ctrs binary or boot assets differ')
                            observation['running_identity'] = observed
                        relay_before = runner.relay_counts(engine)
                        with phase(engine, record, label):
                            yield
                        relay_after = runner.relay_counts(engine)
                        if engine.name == 'ctrs':
                            route = runner.relay_delta(relay_before, relay_after, 'published')
                            if route is None or sum(route.values()) != 3200:
                                raise ValueError(f'incomplete fresh relay attribution: {route}')
                            observation['published_relays'] = route
                            if variant == 'candidate':
                                before = relay_before['vsock_setup']
                                after = relay_after['vsock_setup']
                                if before.keys() != after.keys():
                                    raise ValueError('vsock stage names changed')
                                stage = {name: [end - start for start, end in zip(before[name], after[name], strict=True)]
                                         for name in before}
                                if (len(stage) != 4 or any(len(bins) != 48 or min(bins) < 0 or sum(bins) != route['vsock']
                                                           for bins in stage.values())):
                                    raise ValueError('vsock stage counts did not match fallback connections')
                                observation['stages'] = stage
                        observation['after'] = sample(engine, container)
                        before, after = observation['before'], observation['after']
                        if before['namespace'] != after['namespace']:
                            raise ValueError('server network namespace changed during the workload')
                        delta = {key: after['counters'][key] - before['counters'][key] for key in KEYS}
                        if min(delta.values()) < 0:
                            raise ValueError('server network counters decreased')
                        observation['delta'] = delta

                    runner.wait_for_quiet_host(4., 120.)
                    runner.resource_phase = measured
                    try:
                        result = runner.run_one(ctx, name, 'W14', 'warm', keep_warm=True, mode='fresh')
                    finally:
                        runner.resource_phase = phase
                        engine.stop()
                    metrics = result['metrics']
                    clients = metrics.get('clients', [])
                    row = {'trial': ctx.run_id, 'pair': pair, 'backlog': backlog, 'engine': name,
                           'trial_jsonl': str(ctx.jsonl), 'tcp': observation,
                           'rejection': reporting.host_contended(result),
                           'correct': result['correctness'], 'errors': result['validation_errors'], 'variant': variant,
                           'successes': metrics.get('successes'), 'p99_ms': metrics.get('latency_p99_ms'),
                           'at_least_900_ms': sum(value >= 900 for client in clients for value in client['latencies_ms'])}
                    with (logs / 'comparison.jsonl').open('a') as output:
                        output.write(json.dumps(row) + '\n')
                    print(json.dumps(row), flush=True)
                    if (not row['correct']['ok'] or row['errors'] or row['rejection'] or
                            row['successes'] != 3200 or any(observation.get('delta', {}).values()) or 'delta' not in observation):
                        raise RuntimeError(f'W14 diagnostic leg failed: {ctx.run_id}')
    finally:
        lifecycle.SOURCE = original_source
        engine.stop()


if __name__ == '__main__':
    main(*map(Path, sys.argv[1:]))
