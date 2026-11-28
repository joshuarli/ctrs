from contextlib import contextmanager
import http.server
import json
from pathlib import Path
import secrets
import shutil
import threading
import time
import tomllib

import diagnostic_signals
import runner


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = Path(__file__).resolve().with_name('selective-ctrs')
assert runner.sha256_file(runner.CTRS_BIN) == '5fe4e8b2a8e2f0d8a1e4ddf7092d6c7a5aba1fc09c0e6538ec63052dd73201bf'
assert runner.guest_provenance()['guest_initramfs_sha256'] == '6f86391b71c9b0c27b07b50fda0da63e7a76925ae9c0ecc3571e2844999a9038'
assert shutil.disk_usage(runner.REPO).free >= 16 * 1024**3
run = 'w6-vsock-restore-' + secrets.token_hex(3)
directory = runner.RESULTS / run
directory.mkdir(parents=True)
print(directory, flush=True)
engine = runner.Engine('ctrs', run, resource_lane='installed-default')
name = run + '-app'
volume = run + '-state'
label = 'dev.ctrs.campaign.run=' + run
tag = 'npw6/restore:' + run.rsplit('-', 1)[1]
sentinel = 'preserved-' + secrets.token_hex(12)
source = runner.ensure_pinned_source(runner.W6_ZLIB_SOURCE, runner.W6_DIR)
expected = tomllib.loads((runner.BENCH / 'assets.lock').read_text())['artifacts']['w6']['zlib']
compiler = 'gcc:14.2.0-bookworm@sha256:b99b86a28812b1e6453a231a947dc43d76fe192788a12f344a9b568bf9f5d24c'
dockerfile = directory / 'Dockerfile'
shutil.copyfile(runner.W6_DIR / 'Dockerfile', dockerfile)
shutil.copyfile(source, directory / runner.W6_ZLIB_SOURCE['file'])
(directory / 'stamp.txt').write_text(run + '\n')

app = r'''
import json, os, sys, threading
from pathlib import Path
state = Path('/persist/sentinel')
if state.exists():
    assert state.read_text() == sys.argv[1]
else:
    with state.open('x') as output:
        output.write(sys.argv[1])
        output.flush()
        os.fsync(output.fileno())
with Path('/persist/boots.jsonl').open('a') as receipt:
    port, = [p.split('=', 1)[1] for p in Path('/proc/cmdline').read_text().split()
             if p.startswith('ctrs.build_mirror_port=')]
    row = {'boot_id': Path('/proc/sys/kernel/random/boot_id').read_text().strip(),
           'mirror_port': int(port)}
    receipt.write(json.dumps(row) + '\n')
    receipt.flush()
    os.fsync(receipt.fileno())
fd = os.open('/persist', os.O_DIRECTORY)
os.fsync(fd)
os.close(fd)
threading.Event().wait()
'''


class Control(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'restored-old-port-control')

    def log_message(self, format, *args):
        pass


@contextmanager
def occupied(port):
    with http.server.HTTPServer(('127.0.0.1', port), Control) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield
        finally:
            server.shutdown()
            thread.join()


def observe_boot(count):
    deadline = time.monotonic() + 20
    while True:
        read = engine.sh(['exec', name, 'cat', '/persist/boots.jsonl'], check=False, timeout=5)
        if read.returncode == 0 and len(read.stdout.splitlines()) == count:
            break
        if time.monotonic() >= deadline:
            output = engine.sh(['logs', '--tail', '10', name], check=False, timeout=5)
            raise RuntimeError(f'expected {count} boot receipts. Last app output: {output.stdout[-800:]} {output.stderr[-800:]}')
        time.sleep(.1)
    assert engine.sh(['exec', name, 'cat', '/persist/sentinel']).stdout == sentinel
    inspect, = json.loads(engine.sh(['container', 'inspect', name]).stdout)
    assert inspect['Config']['Labels']['dev.ctrs.campaign.run'] == run
    assert inspect['HostConfig']['RestartPolicy']['Name'] == 'always'
    assert any(m['Name'] == volume and m['Destination'] == '/persist' for m in inspect['Mounts'])
    return [json.loads(line) for line in read.stdout.splitlines()], inspect['Id']


def counters():
    result = runner.relay_counts(engine)
    assert result is not None
    return result


created = False
with occupied(47391):
    try:
        engine.ensure_up()
        assert engine.proc is not None and engine.proc.poll() is None
        expect_stock = engine.sh(['image', 'inspect', compiler])
        assert expect_stock.returncode == 0
        refs, pins = runner.prepare_pinned_stack(engine, directory / 'first-pins.json')
        engine.sh(['volume', 'create', '--label', label, volume])
        created = True
        engine.sh(['run', '--detach', '--network', 'none', '--pull=never', '--restart', 'always',
                   '--name', name, '--label', label, '--mount', f'type=volume,src={volume},dst=/persist',
                   '--entrypoint', 'python3', refs['api'], '-c', app, sentinel])
        first, container = observe_boot(1)
        first_pid = engine.proc.pid
        old_port = first[0]['mirror_port']
        assert old_port != 47391
        engine.stop()
        assert not Path(engine.socket.removeprefix('unix://')).exists()
        with occupied(old_port):
            engine.ensure_up()
            assert engine.proc is not None and engine.proc.poll() is None and engine.proc.pid != first_pid
            restored, same_container = observe_boot(2)
            assert same_container == container and restored[0] == first[0]
            assert restored[1]['boot_id'] != restored[0]['boot_id']
            assert restored[1]['mirror_port'] not in (47391, old_port)
            _, restart_pins = runner.prepare_pinned_stack(engine, directory / 'restart-pins.json')
            assert pins == restart_pins
            print('saved container restored exact state and received a different registry port', flush=True)
            build_before = counters()
            build = engine.sh(runner.build_args(engine, 'default', [
                '--no-cache', '--progress=rawjson', '--platform', 'linux/arm64',
                '-t', tag, '-f', str(dockerfile), str(directory),
            ]), timeout=120, check=False)
            build_after = counters()
            (directory / 'build.stderr').write_text(build.stderr)
            assert build.returncode == 0, build.stderr[-800:]
            assert runner._buildkit_vertex(build.stderr, dockerfile.read_text().strip().splitlines()[-1], cached=False)
            digest = engine.sh(['run', '--rm', '--network', 'none', tag, 'sha256sum', '/src/libz.a']).stdout.split()[0]
            assert digest == expected
            assert build_after['host_bound']['nat'] == build_before['host_bound']['nat']
            assert build_after['host_bound']['vsock'] - build_before['host_bound']['vsock'] == 37
            assert build_before['published'] == build_after['published']
            control_before = counters()
            body = engine.sh(['run', '--rm', '--pull=never', '--add-host', 'host.docker.internal:host-gateway',
                              '--entrypoint', 'python3', refs['api'], '-c',
                              'import sys,urllib.request; print(urllib.request.urlopen(sys.argv[1],timeout=10).read().decode())',
                              f'http://host.docker.internal:{old_port}/']).stdout.strip()
            control_after = counters()
            assert body == 'restored-old-port-control'
            assert control_after['host_bound']['nat'] - control_before['host_bound']['nat'] == 1
            assert control_after['host_bound']['vsock'] == control_before['host_bound']['vsock']
            (directory / 'restore.json').write_text(json.dumps({
                'boots': restored, 'container_restored': True, 'sentinel_preserved': True,
                'artifact': digest, 'build_before': build_before, 'build_after': build_after,
                'control_before': control_before, 'control_after': control_after,
            }, indent=2) + '\n')
            print('zlib digest matched, 37 build vsock connections, retired mirror port used NAT', flush=True)
    finally:
        try:
            if created and engine.proc is None:
                engine.ensure_up()
            if engine.proc is not None and engine.proc.poll() is None:
                label_format = '{{index .Config.Labels "dev.ctrs.campaign.run"}}'
                owner = engine.sh(['container', 'inspect', '--format', label_format, name], check=False)
                if owner.stdout.strip() == run:
                    engine.sh(['container', 'rm', '-f', name])
                if created:
                    owner = engine.sh(['volume', 'inspect', '--format',
                                       '{{index .Labels "dev.ctrs.campaign.run"}}', volume])
                    assert owner.stdout.strip() == run
                    engine.sh(['volume', 'rm', volume])
                if engine.sh(['image', 'inspect', tag], check=False).returncode == 0:
                    engine.sh(['image', 'rm', tag])
        finally:
            engine.stop()
