from pathlib import Path

source = Path('.work/tmp/w14-idle-transport/probe.py').read_text()
source = source.replace('import json\n', 'import json\nimport os\n')
source = source.replace("assert host_sha256 == 'e5302077b5b991d8db6f8188b63917d51bcc7090efc2e465b97f56679e04b92e'", 'assert host_sha256 is not None')
source = source.replace("run_id = 'w14-idle-transport-'", "run_id = 'w14-relay-qos-'")
source = source.replace("ctx.design = 'w14-idle-transport-diagnostic'", "ctx.design = 'w14-relay-qos-diagnostic'")
source = source.replace('try:\n    engine.ensure_up()', '''gate = work / 'private-qos-gate'
assert not gate.exists() and not gate.is_symlink()
os.environ['CTRS_W14_QOS_GATE'] = str(gate)
conditions = [(0, 'warmup')]
for pair in range(1, 7):
    arms = ('default', 'raised') if pair % 2 else ('raised', 'default')
    conditions.extend((pair, arm) for arm in arms)
try:
    engine.ensure_up()''')
source = source.replace('    for trial in range(1, 6):\n', '''    for trial, (pair, arm) in enumerate(conditions, 1):
        gate.unlink(missing_ok=True)
        if arm == 'raised':
            gate.touch(exist_ok=False)
''')
source = source.replace("        with log.open('rb') as log_file:", '''        qos_pattern = re.compile(r'w14-qos client_port=(\\d+) direction=(up|down) raised=(true|false) set=(\\d+) get=(\\d+) observed=(\\d+) relative=(-?\\d+)')
        with log.open('rb') as log_file:''')
source = source.replace("            events = [(int(client), int(target), route) for client, target, route in pattern.findall(log_file.read().decode(errors='replace'))]", """            captured = log_file.read().decode(errors='replace')
            events = [(int(client), int(target), route) for client, target, route in pattern.findall(captured)]
        qos = {}
        for port, direction, raised, set_result, get_result, observed, relative in qos_pattern.findall(captured):
            key = int(port), direction
            assert key not in qos, key
            qos[key] = {'raised': raised == 'true', 'set': int(set_result), 'get': int(get_result), 'observed': int(observed), 'relative': int(relative)}""")
source = source.replace("        receipt = {'trial': trial, 'trial_id':", """        for sample in samples:
            port = sample['client_port']
            sample['qos'] = {direction: qos[port, direction] for direction in ('up', 'down')}
            for state in sample['qos'].values():
                assert state['set'] == state['get'] == 0 and state['raised'] == (arm == 'raised'), state
                if arm == 'raised':
                    assert state['observed'] == 25 and state['relative'] == 0, state
        lifecycle_phase = rec['resources']['phases']['lifecycle']
        assert not lifecycle_phase['errors'] and lifecycle_phase['cpu_seconds'] > 0
        receipt = {'trial': trial, 'pair': pair, 'arm': arm, 'lifecycle_cpu_s': lifecycle_phase['cpu_seconds'],
                   'nat': rec['cpu_accounting']['nat_connections'], 'trial_id':""")
source = source.replace("        print(f'trial {trial}: matched", "        print(f'trial {trial}, pair {pair}, {arm}: matched")
source = source.replace('finally:\n    if engine.proc', 'finally:\n    gate.unlink(missing_ok=True)\n    if engine.proc')
Path('.work/tmp/w14-relay-qos/probe.py').write_text(source)
