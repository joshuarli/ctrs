import errno
import json
import os
from pathlib import Path
import stat
import sys

import durable_job
import resource_cells

source, target = map(Path, sys.argv[1:])
expected = '9ded055a953c718b93b45432714ab8e0d4bb3528e5b439f6d157525dfaa76de8'
limit = 256 * 1024**2
original = source.stat(follow_symlinks=False)
if not stat.S_ISREG(original.st_mode) or not 0 < original.st_blocks * 512 <= limit < original.st_size:
    raise ValueError('expected the sparse release data template')
source_receipt = durable_job.receipt(source, sparse=True)
if source_receipt['sha256'] != expected:
    raise ValueError('release data template differs from the pinned sparse image')


def extents(file):
    offset = total = 0
    while offset < original.st_size:
        try:
            start = os.lseek(file.fileno(), offset, os.SEEK_DATA)
        except OSError as exc:
            if exc.errno == errno.ENXIO:
                return
            raise
        end = os.lseek(file.fileno(), start, os.SEEK_HOLE)
        total += end - start
        if not offset <= start < end <= original.st_size or total > limit:
            raise ValueError('invalid or excessive disk extent')
        yield start, end
        offset = end


target.parent.mkdir(parents=True, exist_ok=False)
written = 0
with source.open('rb') as input_file, target.open('x+b') as output_file:
    output_file.truncate(original.st_size)
    for start, end in extents(input_file):
        output_file.seek(start)
        for offset in range(start, end, 1024**2):
            size = min(1024**2, end - offset)
            data = os.pread(input_file.fileno(), size, offset)
            if len(data) != size:
                raise ValueError('release data template truncated')
            output_file.write(data)
            written += size
    output_file.flush()
    os.fsync(output_file.fileno())

    # Allocated zero extents can differ. Verify all bytes in the union of both extent maps.
    for file in (input_file, output_file):
        for start, end in extents(file):
            for offset in range(start, end, 1024**2):
                size = min(1024**2, end - offset)
                src = os.pread(input_file.fileno(), size, offset)
                if len(src) != size or src != os.pread(output_file.fileno(), size, offset):
                    raise ValueError('disk copy differs from the release template')
durable_job.check_receipt(source_receipt)
dest = durable_job.receipt(target, sparse=True)
if dest['identity'][2] != original.st_size or dest['identity'][:2] == source_receipt['identity'][:2]:
    raise ValueError('disk copy identity or size differs from the expected private disk')
allocation = resource_cells.allocation_snapshot([target], include_private=True)
if (allocation['status'] != 'ok' or allocation['exclusive_allocation_status'] != 'ok'
        or not 0 < allocation['allocated_bytes'] == allocation['exclusive_allocated_bytes'] <= limit):
    raise ValueError('disk copy is not fully private and sparse')
print(json.dumps({'source_sparse_sha256': source_receipt['sha256'], 'copy_sparse_sha256': dest['sha256'],
                  'logical_content_matches': True, 'copied_extent_bytes': written, 'allocation': allocation}))
