import hashlib
import json
from pathlib import Path
import platform
import subprocess
import sys
import tempfile

import transfer
from diagnostics import w13_host_headroom


TOOL_SHA = '3d68494d8c26206f13b33e7f1f68bf3d2820647780309cc12f8801d3ff0e423c'


def candidate_source(tool, receiver):
    source = tool.read_bytes()
    if hashlib.sha256(source).hexdigest() != TOOL_SHA:
        raise ValueError('W13 source changed')
    start = source.index(b'def receive(')
    end = source.index(b'def serve(', start)
    return source[:start] + receiver.read_bytes() + b'\n\n' + source[end:]


def main(logs):
    baseline = transfer.TOOL
    receiver = Path(__file__).with_name('receive.py')
    candidate = logs / 'native-receiver.py'
    candidate.write_bytes(candidate_source(baseline, receiver))
    variants = {'baseline': baseline, 'candidate': candidate}
    size = 1 << 30
    with tempfile.TemporaryDirectory(prefix='w13-memcmp-') as temporary:
        root = Path(temporary)
        for streams in (1, 4):
            artifact = root / 'artifact.bin'
            part = size // streams
            digest = subprocess.run([sys.executable, str(baseline), 'prepare', str(artifact), str(part)],
                                    capture_output=True, text=True, timeout=120, check=True).stdout.strip()
            for attempt in range(1, 6):
                directions = ('upload', 'download') if attempt % 2 else ('download', 'upload')
                order = ('baseline', 'candidate') if attempt % 2 else ('candidate', 'baseline')
                for direction in directions:
                    for variant in order:
                        tool = variants[variant]
                        transfer.TOOL = tool
                        receipt = root / 'receiver.json'
                        result = w13_host_headroom.measure(artifact, receipt, direction, streams, part, digest)
                        row = {'variant': variant, 'tool_sha256': hashlib.sha256(tool.read_bytes()).hexdigest(),
                               'python': platform.python_version(), 'arch': platform.machine(),
                               'streams': streams, 'attempt': attempt, 'size_bytes': size,
                               'direction': direction, 'sha256_per_stream': digest, **result}
                        print(json.dumps(row), flush=True)
                        if not result['ok'] or result['verified_bytes'] != size:
                            raise ValueError('W13 exact loopback transfer failed')
                        receipt.unlink()
            artifact.unlink()
    transfer.TOOL = baseline


if __name__ == '__main__':
    main(Path(sys.argv[1]))
