import json
from pathlib import Path
import sys

import ownership
import runner

binary, store, result = map(Path, sys.argv[1:])
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = binary
engine = runner.Engine('ctrs', 'w11-balloon-features', fresh_dir=store, resource_lane='installed-default')
api = json.loads((result / 'ctrs-host/refs.json').read_text())['api']
container_script = r'''
uname -r
for dev in /sys/bus/virtio/devices/virtio*; do
    test -r "$dev/device" || continue
    test "$(cat "$dev/device")" = 0x0005 || continue
    printf '%s ' "${dev##*/}"
    cat "$dev/features"
done
'''
try:
    engine.ensure_up()
    if engine.proc is None or engine.proc.poll() is not None:
        raise ValueError('balloon probe requires its owned daemon')
    runner.wake_vm(engine)
    running = ownership.discover('ctrs', Path(engine.socket.removeprefix('unix://')), store)
    rows = engine.sh(['run', '--rm', '--network', 'none', '--pull=never', '--entrypoint', 'sh', api, '-ec', container_script], timeout=30).stdout.splitlines()
    release, feature_row = rows
    device, features = feature_row.split()
    assert len(features) >= 6 and set(features) <= {'0', '1'}
    print(json.dumps({'release': release, 'device': device, 'features': features,
                      'free_page_hint': features[3] == '1', 'reporting': features[5] == '1',
                      'processes': [{'role': p['role'], 'sha256': p['executable']['sha256'], 'boot_assets': p.get('boot_assets', [])}
                                    for p in running['required_processes']]}, sort_keys=True))
finally:
    if engine.proc is not None:
        engine.proc.terminate()
        assert engine.proc.wait(timeout=30) == 0
