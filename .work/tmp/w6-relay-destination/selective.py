import http.server
import json
import os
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
withhold_listener = os.environ.get('CTRS_TEST_MIRROR_VSOCK_UNAVAILABLE') == '1'
runner.CTRS_BIN = Path(__file__).resolve().with_name('withhold-listener-ctrs' if withhold_listener else 'selective-ctrs')
run = ('w6-vsock-fallback-' if withhold_listener else 'w6-selective-vsock-') + secrets.token_hex(3)
directory = runner.RESULTS / run
directory.mkdir(parents=True)
print(directory, flush=True)
engine = runner.Engine('ctrs', run, resource_lane='installed-default')
source = runner.ensure_pinned_source(runner.W6_ZLIB_SOURCE, runner.W6_DIR)
expected = tomllib.loads((runner.BENCH / 'assets.lock').read_text())['artifacts']['w6']['zlib']
tag = 'npw6/selective-vsock:' + run.rsplit('-', 1)[1]
dockerfile = directory / 'Dockerfile'
shutil.copyfile(runner.W6_DIR / 'Dockerfile', dockerfile)
shutil.copyfile(source, directory / runner.W6_ZLIB_SOURCE['file'])
(directory / 'stamp.txt').write_text(run + '\n')


class Control(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'ordinary-loopback')

    def log_message(self, format, *args):
        pass


def counters():
    result = runner.relay_counts(engine)
    assert result
    return result


with http.server.HTTPServer(('127.0.0.1', 47391), Control) as server:
    thread = threading.Thread(target=server.serve_forever)
    thread.start()
    try:
        log = engine.dir / 'daemon.log'
        log_offset = log.stat().st_size
        engine.ensure_up()
        assert engine.proc is not None and engine.proc.poll() is None
        refs, _ = runner.prepare_pinned_stack(engine, directory / 'pinned-compose.json')
        cmdline = engine.sh(['run', '--rm', '--privileged', '--network', 'none', '--pull=never',
                            '--entrypoint', 'cat', refs['api'], '/proc/cmdline']).stdout
        args = [arg for arg in cmdline.split() if arg.startswith('ctrs.build_mirror_port=')]
        arg, = args
        port = int(arg.rsplit('=', 1)[1])
        assert 0 < port < 65536 and port != server.server_port
        deadline = time.monotonic() + 20
        while True:
            with log.open('rb') as stream:
                stream.seek(log_offset)
                if b'NAT host relay listening' in stream.read():
                    break
            assert time.monotonic() < deadline
            time.sleep(.1)
        before = counters()
        build = engine.sh(runner.build_args(engine, 'default', [
            '--no-cache', '--progress=rawjson', '--platform', 'linux/arm64',
            '-t', tag, '-f', str(dockerfile), str(directory),
        ]), timeout=120, check=False)
        after = counters()
        (directory / 'build.stderr').write_text(build.stderr)
        assert build.returncode == 0, build.stderr[-800:]
        assert runner._buildkit_vertex(build.stderr, dockerfile.read_text().strip().splitlines()[-1], cached=False)
        output = engine.sh(['run', '--rm', '--network', 'none', tag, 'sha256sum', '/src/libz.a']).stdout.split()[0]
        assert output == expected
        assert before['published'] == after['published']
        selected, unused = ('nat', 'vsock') if withhold_listener else ('vsock', 'nat')
        assert after['host_bound'][selected] > before['host_bound'][selected]
        assert after['host_bound'][unused] == before['host_bound'][unused]
        before_control = counters()
        client = engine.sh(['run', '--rm', '--pull=never', '--add-host', 'host.docker.internal:host-gateway',
                            '--entrypoint', 'python3', refs['api'], '-c',
                            'import sys, urllib.request; print(urllib.request.urlopen(sys.argv[1], timeout=10).read().decode())',
                            f'http://host.docker.internal:{server.server_port}/'], timeout=30)
        after_control = counters()
        assert client.stdout.strip() == 'ordinary-loopback'
        assert before_control['published'] == after_control['published']
        assert after_control['host_bound']['nat'] - before_control['host_bound']['nat'] == 1
        assert after_control['host_bound']['vsock'] == before_control['host_bound']['vsock']
        receipt = {'listener_withheld': withhold_listener, 'mirror_port': port, 'control_port': server.server_port, 'artifact': output,
                   'host_sha256': runner.sha256_file(runner.CTRS_BIN), 'guest': runner.guest_provenance(),
                   'build_before': before, 'build_after': after, 'control_before': before_control,
                   'control_after': after_control}
        (directory / 'routing.json').write_text(json.dumps(receipt, indent=2) + '\n')
        print(f"exact zlib output, {after['host_bound'][selected] - before['host_bound'][selected]} build {selected}, one control NAT", flush=True)
    finally:
        try:
            if engine.proc is not None and engine.proc.poll() is None:
                if engine.sh(['image', 'inspect', tag], check=False).returncode == 0:
                    engine.sh(['image', 'rm', tag])
        finally:
            try:
                engine.stop()
            finally:
                server.shutdown()
                thread.join()
