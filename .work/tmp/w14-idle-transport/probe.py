import hashlib
import json
from pathlib import Path
import re
import secrets

import diagnostic_signals
import lifecycle
import reporting
import runner


diagnostic_signals.install_cleanup_signals()
work = Path(__file__).resolve().parent
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = work / 'ctrs'
host_sha256 = runner.sha256_file(runner.CTRS_BIN)
assert host_sha256 == 'e5302077b5b991d8db6f8188b63917d51bcc7090efc2e465b97f56679e04b92e'
boot_assets = {
    '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
    'fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87',
}
pattern = re.compile(r'w14-idle-route client_port=(\d+) target_port=(\d+) route="?([a-z_]+)"?')


def replace_once(text, before, after):
    if text.count(before) != 1:
        raise ValueError(f'fixture instrumentation anchor changed: {before}')
    return text.replace(before, after)


source = lifecycle.SOURCE
source = replace_once(source, 'def connect(host, port, timeout):',
                      'idle_route_probe = threading.local()\n\ndef connect(host, port, timeout):')
source = replace_once(source, "        return sock.makefile('rwb')",
                      "        idle_route_probe.client_port = sock.getsockname()[1]\n        return sock.makefile('rwb')")
source = replace_once(source, '                instance = get(sock, i)',
                      '''                initial_start = time.monotonic_ns()
                instance = get(sock, i)
                result['w14_port'] = idle_route_probe.client_port
                result['w14_priming_ns'] = time.monotonic_ns() - initial_start''')
source = replace_once(source, "                time.sleep(idle_seconds)\n                start = time.monotonic()",
                      "                time.sleep(idle_seconds)\n                start = time.monotonic()\n                result['w14_resume_start'] = start")
scope = {'__name__': '_w14_idle_transport'}
exec(compile(source, str(lifecycle.TOOL_PATH), 'exec'), scope)
lifecycle.tool.run = scope['run']

run_id = 'w14-idle-transport-' + secrets.token_hex(4)
engine = runner.Engine('ctrs', run_id, resource_lane='installed-default')
ctx = runner.RunContext(run_id)
ctx.resource_lane = 'installed-default'
ctx.design = 'w14-idle-transport-diagnostic'
ctx.engines['ctrs'] = engine
print(ctx.results_dir, flush=True)

try:
    engine.ensure_up()
    assert engine.proc is not None and engine.proc.poll() is None
    log = engine.dir / 'daemon.log'
    for trial in range(1, 6):
        runner.wait_for_quiet_host(4.0, 180.0)
        offset = log.stat().st_size
        rec = runner.run_one(ctx, 'ctrs', 'W14', 'warm', keep_warm=True, pair_id=trial, slot='a', mode='idle-resume')
        metrics = rec['metrics']
        assert rec['correctness']['ok'] and not rec['validation_errors'], rec['validation_errors']
        assert reporting.host_contended(rec) is None
        assert metrics['successes'] == 32 and metrics['leaked_sessions'] == 0
        assert rec['resources']['engine']['ncpu'] == 9
        owners = engine.measurement_identity['required_processes']
        assert [p['executable']['sha256'] for p in owners if p['role'] == 'daemon'] == [host_sha256]
        assert {asset['sha256'] for p in owners if p['role'] == 'vm' for asset in p['boot_assets']} == boot_assets
        with log.open('rb') as log_file:
            log_file.seek(offset)
            events = [(int(client), int(target), route) for client, target, route in pattern.findall(log_file.read().decode(errors='replace'))]
        clients = metrics['clients']
        assert len(clients) == 32 and {c['id'] for c in clients} == set(range(32))
        assigned = {c['w14_port'] for c in clients}
        matched = [(port, target, route) for port, target, route in events if port in assigned]
        assert len(assigned) == len(matched) == 32 and len({target for _, target, _ in matched}) == 1, (len(events), len(matched))
        by_port = {port: route for port, _, route in matched}
        ready_order = sorted(clients, key=lambda c: c['w14_resume_start'])
        samples = []
        for order, c in enumerate(ready_order):
            assert c['resume'] == 'ok' and c['successes'] == 1 and not c['errors']
            latency, = c['latencies_ms']
            samples.append({'client_id': c['id'], 'client_port': c['w14_port'], 'route': by_port[c['w14_port']],
                            'priming_ms': c['w14_priming_ns'] / 1e6, 'resume_ms': latency,
                            'start_order': order, 'start_shift_ms': (c['w14_resume_start'] - ready_order[0]['w14_resume_start']) * 1e3})
        receipt = {'trial': trial, 'trial_id': rec['trial_id'], 'fixture_probe_sha256': hashlib.sha256(source.encode()).hexdigest(), 'samples': samples}
        with (work / 'joined.jsonl').open('a') as output:
            output.write(json.dumps(receipt, sort_keys=True) + '\n')
        print(f'trial {trial}: matched {len(samples)} exact resume replies over {sorted(set(by_port.values()))}', flush=True)
finally:
    if engine.proc is not None:
        engine.proc.terminate()
        assert engine.proc.wait(timeout=30) == 0
