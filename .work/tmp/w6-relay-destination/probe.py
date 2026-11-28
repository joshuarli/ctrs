from collections import Counter
import http.server
import json
from pathlib import Path
import re
import secrets
import shutil
import threading
import tomllib

import diagnostic_signals
import runner


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = Path(__file__).resolve().with_name('ctrs')
run = 'w6-relay-destination-' + secrets.token_hex(3)
directory = runner.RESULTS / run
directory.mkdir(parents=True)
print(directory, flush=True)
engine = runner.Engine('ctrs', run, resource_lane='installed-default')
source = runner.ensure_pinned_source(runner.W6_ZLIB_SOURCE, runner.W6_DIR)
expected = tomllib.loads((runner.BENCH / 'assets.lock').read_text())['artifacts']['w6']['zlib']
compiler = 'gcc:14.2.0-bookworm@sha256:b99b86a28812b1e6453a231a947dc43d76fe192788a12f344a9b568bf9f5d24c'
tag = 'npw6/relay-diag:' + run.rsplit('-', 1)[1]
dockerfile = directory / 'Dockerfile'
shutil.copyfile(runner.W6_DIR / 'Dockerfile', dockerfile)
shutil.copyfile(source, directory / runner.W6_ZLIB_SOURCE['file'])
(directory / 'stamp.txt').write_text(run + '\n')
log = engine.dir / 'daemon.log'


def boundary():
    return log.stat().st_size, runner.relay_counts(engine)


def counts(before, after):
    routes = Counter()
    with log.open('rb') as stream:
        stream.seek(before[0])
        for line in stream.read(after[0] - before[0]).splitlines():
            if b'campaign host-bound NAT destination' in line:
                parts = re.findall(rb'\b(mirror|other)\b', line)
                assert len(parts) == 1, line
                routes[parts[0].decode()] += 1
    a, b = before[1], after[1]
    assert sum(routes.values()) == b['host_bound']['nat'] - a['host_bound']['nat']
    assert a['host_bound']['vsock'] == b['host_bound']['vsock']
    assert a['published'] == b['published']
    return dict(routes)


class Control(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'ordinary-loopback')

    def log_message(self, format, *args):
        pass


try:
    engine.ensure_up()
    assert engine.proc is not None and engine.proc.poll() is None
    compiler_info, = json.loads(engine.sh(['image', 'inspect', compiler]).stdout)
    assert compiler_info['Architecture'] == 'arm64' and compiler.split('@', 1)[1] in ' '.join(compiler_info['RepoDigests'])
    refs, images = runner.prepare_pinned_stack(engine, directory / 'pinned-compose.json')
    runner.wake_vm(engine)
    before = boundary()
    build = engine.sh(runner.build_args(engine, 'default', [
        '--no-cache', '--progress=rawjson', '--platform', 'linux/arm64',
        '-t', tag, '-f', str(dockerfile), str(directory),
    ]), timeout=120, check=False)
    after = boundary()
    (directory / 'build.stderr').write_text(build.stderr)
    assert build.returncode == 0, build.stderr[-1000:]
    compile_vertex = runner._buildkit_vertex(build.stderr, dockerfile.read_text().strip().splitlines()[-1], cached=False)
    assert compile_vertex
    output = engine.sh(['run', '--rm', '--network', 'none', tag, 'sha256sum', '/src/libz.a']).stdout.split()[0]
    assert output == expected
    build_routes = counts(before, after)
    assert build_routes
    with http.server.HTTPServer(('127.0.0.1', 0), Control) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            start_control = boundary()
            client = engine.sh(['run', '--rm', '--pull=never', '--add-host', 'host.docker.internal:host-gateway',
                                '--entrypoint', 'python3', refs['api'], '-c',
                                'import sys, urllib.request; print(urllib.request.urlopen(sys.argv[1], timeout=10).read().decode())',
                                f'http://host.docker.internal:{server.server_port}/'], timeout=30)
            end_control = boundary()
            assert client.stdout.strip() == 'ordinary-loopback'
            control_routes = counts(start_control, end_control)
            assert control_routes == {'other': 1}
        finally:
            server.shutdown()
            thread.join()
    receipt = {'build_routes': build_routes, 'control_routes': control_routes, 'artifact': output,
               'compiler': compiler, 'host_sha256': runner.sha256_file(runner.CTRS_BIN),
               'guest': runner.guest_provenance(), 'build_counter_before': before[1], 'build_counter_after': after[1],
               'control_counter_before': start_control[1], 'control_counter_after': end_control[1]}
    (directory / 'routing.json').write_text(json.dumps(receipt, indent=2) + '\n')
    print('exact zlib output, routes', build_routes, 'control', control_routes, flush=True)
finally:
    try:
        if engine.proc is not None and engine.proc.poll() is None:
            if engine.sh(['image', 'inspect', tag], check=False).returncode == 0:
                engine.sh(['image', 'rm', tag])
    finally:
        engine.stop()
