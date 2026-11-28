import hashlib
import json
import os
from pathlib import Path
import sys
import time

from diagnostics import mixed_pilot
import mixed_cycle
import resource_cells
import runner


WAL_QUERY = """
SELECT json_build_object(
    'current_segment', pg_walfile_name(pg_current_wal_lsn()),
    'insert_lsn', pg_current_wal_insert_lsn(),
    'segment_bytes', pg_size_bytes(current_setting('wal_segment_size')),
    'segments', (SELECT json_agg(json_build_object('name', name, 'bytes', size) ORDER BY name)
                 FROM pg_ls_waldir() WHERE name ~ '^[0-9A-F]{24}$'),
    'checkpointer', (SELECT to_jsonb(c) FROM pg_stat_checkpointer c));
"""


def read_wal(engine, db):
    started = time.monotonic()
    result = json.loads(engine.sh(['exec', db, 'psql', '-U', 'app', '-d', 'app', '-v', 'ON_ERROR_STOP=1',
                                  '-At', '-c', WAL_QUERY], timeout=30).stdout)
    segments = result['segments']
    if not segments or len({segment['name'] for segment in segments}) != len(segments):
        raise ValueError('incomplete or duplicate PostgreSQL WAL segment inventory')
    if not any(segment['name'] == result['current_segment'] for segment in segments):
        raise ValueError('active PostgreSQL WAL segment absent from inventory')
    return {'started_monotonic': started, 'finished_monotonic': time.monotonic(), 'postgres': result}


def main(root, release, private, operation):
    if operation not in ('sample', 'trim'):
        raise ValueError('expected sample or trim')
    disk = private / 'data/vm/data.img'
    identity = disk.lstat()
    if disk.is_symlink():
        raise ValueError('private backing file is a symlink')
    runner.WORK = root / '.work/native-perf'
    runner.RESULTS = runner.WORK / 'results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    original = mixed_cycle.run
    observe = mixed_cycle.mixed_resources.observe
    cleanup = mixed_cycle.cleanup_cycle_items
    helper = Path(mixed_pilot.__file__).with_name('storage_trim_guest.py').read_text()
    observer_sha = hashlib.sha256(Path(__file__).read_bytes()).hexdigest()

    def snapshot():
        state = resource_cells.allocation_snapshot([disk], include_private=True)
        if state['status'] != 'ok' or state['exclusive_allocation_status'] != 'ok':
            raise ValueError('private backing allocation is unavailable')
        file, = state['files']
        if ((file['device'], file['inode']) != (identity.st_dev, identity.st_ino)
                ):
            raise ValueError('private backing identity changed')
        return state

    def trial(engine, ctx, refs, *args, **kwargs):
        if (engine.name != 'ctrs' or engine.dir.resolve() != private.resolve() or
                engine.proc is None or engine.proc.poll() is not None):
            raise ValueError('trim is restricted to the owned daemon and private backing file')
        snapshot()
        volume = ctx.run_id + '-trim-volume'
        label = f'dev.ctrs.campaign.run={ctx.run_id}'
        engine.sh(['volume', 'create', '--label', label, volume], timeout=30)
        database = None

        def guest(action):
            output = engine.sh(['run', '--rm', '--privileged', '--network', 'none', '--pull=never',
                '--label', label, '--mount', f'type=volume,src={volume},dst=/probe',
                '--entrypoint', 'python3', refs['api'], '-c', helper, action], timeout=90).stdout
            return json.loads(output)

        def record_database(local_engine, db, writes, directory):
            nonlocal database
            if local_engine is not engine:
                raise ValueError('mixed workload changed engine')
            cleanup(local_engine, db, writes, directory)
            mounts = engine.sh(['exec', db, 'sh', '-ec', 'printf "%s\\n" "$PGDATA"; cat /proc/self/mountinfo'], timeout=30).stdout.splitlines()
            pgdata, *mounts = mounts
            owner = [row.split(' - ', 1)[1].split() for row in mounts if row.split()[4] == pgdata]
            (filesystem, device, options), = owner
            if (filesystem, device) != ('ext4', '/dev/vda') or 'discard' not in options.split(','):
                raise ValueError('W11 did not mount PostgreSQL on the discard backing')
            mixed_cycle.save(directory / 'discard-mount.json', {'device': device, 'options': options})
            database = db

        try:
            seed = guest('seed')

            def measure(plan, cycle, directory):
                if database is None or list(map(Path, plan['owned_files'])) != [disk]:
                    raise ValueError('missing owned database or backing plan')
                before = snapshot()
                receipt = guest(operation)
                after = snapshot()
                mixed_cycle.save(directory / 'trim-cycle.json', {
                    'cycle': cycle, 'operation': operation, 'observer_sha256': observer_sha,
                    'before': before, 'guest': receipt, 'after': after})
                if receipt['device'] != seed['device'] or receipt['sentinel_sha256'] != seed['sentinel_sha256']:
                    raise ValueError('trim probe changed the seeded sentinel or filesystem')
                rows = engine.sh(['exec', database, 'psql', '-U', 'app', '-d', 'app', '-v',
                    'ON_ERROR_STOP=1', '-At', '-c', 'SELECT json_agg(json_build_array(name,payload)) FROM items'],
                    timeout=30).stdout
                if not runner.exact_w2_items(json.loads(rows), []):
                    raise ValueError('database seed differs after the storage intervention')
                mixed_cycle.save(directory / 'trim-retained-items.json', json.loads(rows))
                wal_before = read_wal(engine, database)
                backing_before = snapshot()
                observed = observe(plan, cycle, directory)
                wal_after = read_wal(engine, database)
                mixed_cycle.save(directory / 'wal-boundaries.json', {'cycle': cycle,
                    'wal_before': wal_before, 'backing_before': backing_before,
                    'wal_after': wal_after, 'backing_after': observed['allocation']})
                return observed

            mixed_cycle.cleanup_cycle_items = record_database
            mixed_cycle.mixed_resources.observe = measure
            result = original(engine, ctx, refs, *args, **kwargs)
            if not result['correctness']['ok'] or len(result['cycles']) < 6:
                raise ValueError('require at least six exact W11 mixed cycles')
            return result
        finally:
            mixed_cycle.cleanup_cycle_items = cleanup
            mixed_cycle.mixed_resources.observe = observe
            info, = json.loads(engine.sh(['volume', 'inspect', volume], timeout=30).stdout)
            if info['Name'] != volume or info['Labels'].get('dev.ctrs.campaign.run') != ctx.run_id:
                raise ValueError('trim probe volume ownership changed')
            engine.sh(['volume', 'rm', volume], timeout=30)

    work = time.time() + 350
    drain = work + 75
    finish = drain + 75
    mixed_cycle.run = trial
    try:
        sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
                    '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'), '--ctrs-binary',
                    str(release), '--engines', 'ctrs',
                    '--work-deadline-epoch', str(work), '--drain-deadline-epoch', str(drain),
                    '--cleanup-deadline-epoch', str(finish), '--resource-observation-seconds', '32',
                    '--ctrs-root', str(private), '--expected-boot-assets', os.environ['W11_BOOT_ASSETS']]
        return mixed_pilot.main()
    finally:
        mixed_cycle.run = original


if __name__ == '__main__':
    sys.exit(main(*map(Path, sys.argv[1:4]), sys.argv[4]))
