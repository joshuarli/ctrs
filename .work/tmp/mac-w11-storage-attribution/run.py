from pathlib import Path
import json
import sys
import time

import mixed_cycle
import mixed_pilot
import runner

QUERY = """
SELECT json_build_object(
  'database_bytes', pg_database_size(current_database()),
  'items_bytes', pg_total_relation_size('public.items'),
  'items_heap_bytes', pg_relation_size('public.items'),
  'wal_bytes_written', (SELECT wal_bytes::bigint FROM pg_stat_wal),
  'live_items_estimate', stats.n_live_tup,
  'dead_items_estimate', stats.n_dead_tup)
FROM pg_stat_user_tables AS stats
WHERE stats.relid = 'public.items'::regclass
"""


def memory_snapshot(engine, db):
    started = time.monotonic()
    required = {'MemTotal', 'MemAvailable', 'Cached', 'SReclaimable', 'AnonPages'}
    raw = engine.sh(['exec', db, 'cat', '/proc/meminfo'], timeout=30).stdout
    fields = {}
    for line in raw.splitlines():
        key, _, value = line.partition(':')
        if key in required | {'Balloon'}:
            number, unit = value.split()
            if unit != 'kB' or (amount := int(number)) < 0 or key in fields:
                raise ValueError(f'invalid guest memory field {key}')
            fields[key] = amount
    if not required <= fields.keys():
        raise ValueError('incomplete guest memory sample')
    host = None
    if engine.name == 'ctrs':
        if 'Balloon' not in fields:
            raise ValueError('ctrs guest balloon page count is missing')
        integer_fields = ('CtrsMemoryCeiling', 'CtrsMemoryTarget', 'CtrsMemoryUsed', 'CtrsOomKills')
        info = engine.docker_json('/info', background=True)
        if (not info or info.get('CtrsVmAwake') is not True or
                any(type(info.get(key)) is not int or info[key] < 0 for key in integer_fields)):
            raise ValueError('ctrs host memory state is unavailable')
        stall = info.get('CtrsMemoryStall')
        if type(stall) not in (int, float) or not 0 <= stall <= 100:
            raise ValueError('ctrs memory stall percentage is invalid')
        host = {key: info[key] for key in (*integer_fields, 'CtrsMemoryStall')}
    return {'started_monotonic': started, 'finished_monotonic': time.monotonic(),
            'meminfo_kib': fields, 'ctrs_info': host}


def snapshot(engine, db):
    started = time.monotonic()
    raw = engine.sh(['exec', db, 'psql', '-U', 'app', '-d', 'app', '-v',
                     'ON_ERROR_STOP=1', '-At', '-c', QUERY], timeout=30).stdout
    stats = json.loads(raw)
    fields = {'database_bytes', 'items_bytes', 'items_heap_bytes', 'wal_bytes_written',
              'live_items_estimate', 'dead_items_estimate'}
    if stats.keys() != fields or not all(type(value) is int and value >= 0 for value in stats.values()):
        raise ValueError('PostgreSQL storage counters must be nonnegative integers')
    sizes = engine.sh(['exec', db, 'sh', '-ec',
                       'test -d "$PGDATA/pg_wal"; df -Pk "$PGDATA" | tail -n 1; '
                       'du -sk "$PGDATA"; du -sk "$PGDATA/pg_wal"'], timeout=30).stdout.splitlines()
    filesystem, pgdata, wal = sizes
    device, total, used, available, _, mount = filesystem.split(maxsplit=5)
    if (engine.name == 'ctrs' and device != '/dev/vda') or not mount.startswith('/'):
        raise ValueError('database volume did not resolve to a guest filesystem device')
    usage = {'device': device, 'mount': mount, 'total_kib': int(total), 'used_kib': int(used),
             'available_kib': int(available), 'pgdata_allocated_kib': int(pgdata.split()[0]),
             'wal_allocated_kib': int(wal.split()[0])}
    if (usage['total_kib'] <= 0 or min(usage[k] for k in usage if k.endswith('_kib')) < 0
            or not 0 < usage['wal_allocated_kib'] <= usage['pgdata_allocated_kib']):
        raise ValueError('missing or invalid database storage sizes')
    memory = memory_snapshot(engine, db)
    return {'started_monotonic': started, 'finished_monotonic': time.monotonic(),
            'postgres': stats, 'guest_filesystem': usage, 'memory': memory}


def main(root, release, private, role, backings):
    runner.WORK = root / '.work/native-perf'
    runner.RESULTS = runner.WORK / 'results'
    runner.HOLD = root / '.work/tmp/hold'
    runner.HOLDS = root / '.work/tmp/holds'
    original = mixed_cycle.cleanup_cycle_items
    observe = mixed_cycle.mixed_resources.observe
    database = None
    cleanup_samples = observation_samples = 0

    def sample_around_cleanup(engine, db, writes, directory):
        nonlocal database, cleanup_samples
        before = snapshot(engine, db)
        original(engine, db, writes, directory)
        after = snapshot(engine, db)
        device = ('device', 'mount', 'total_kib')
        if any(before['guest_filesystem'][key] != after['guest_filesystem'][key] for key in device):
            raise ValueError('W11 database backing identity changed during cleanup')
        mixed_cycle.save(directory / 'storage-attribution.json',
                         {'pre_cleanup': before, 'post_cleanup': after, 'driver_sha256': runner.sha256_file(Path(__file__))})
        database = engine, db
        cleanup_samples += 1

    def observe_with_memory(plan, cycle, directory):
        nonlocal observation_samples
        observed = observe(plan, cycle, directory)
        mixed_cycle.save(directory / 'memory-after-observation.json', memory_snapshot(*database))
        observation_samples += observed['interval']['status'] == 'ok'
        return observed

    mixed_cycle.mixed_resources.observe = observe_with_memory
    mixed_cycle.cleanup_cycle_items = sample_around_cleanup
    work = time.time() + 360.
    sys.argv = [mixed_pilot.__file__, '--portfolio-layout', str(runner.WORK / 'inputs/w8-portfolio-v6/layout'),
                '--worker-layout', str(runner.WORK / 'inputs/w11-worker-v5/layout'),
                '--ctrs-binary', str(release / 'target/release/ctrs'), '--engines', role,
                '--work-deadline-epoch', str(work), '--drain-deadline-epoch', str(work + 180.),
                '--cleanup-deadline-epoch', str(work + 360.), '--resource-observation-seconds', '32']
    if role == 'ctrs':
        sys.argv.extend(('--ctrs-root', str(private)))
    else:
        for file in backings:
            sys.argv.extend(('--orbstack-storage-file', file))
    result = mixed_pilot.main()
    if result == 0 and (observation_samples != cleanup_samples or observation_samples < 6):
        raise ValueError(f'incomplete W11 attribution receipts: {cleanup_samples} cleanup samples, '
                         f'{observation_samples} valid host observations with memory samples')
    raise SystemExit(result)


if __name__ == '__main__':
    main(*map(Path, sys.argv[1:4]), sys.argv[4], sys.argv[5:])
