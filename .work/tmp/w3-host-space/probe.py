from contextlib import contextmanager
import errno
import json
import os
from pathlib import Path
import plistlib
import re
import secrets
import shutil
import subprocess
import sys
import time

import diagnostic_signals
import ownership
import runner
from diagnostics.storage_space_pilot import prepare_portfolio

MIB = 1024**2
CAPACITY = 1024**3
VZ_ASSETS = {
    'Image': '19657ca4cc150ae8d04d003ac494676bcc5845dd3a3a21cd6bfb17df605d4e6f',
    'initramfs.cpio': 'fb0f832b79eca9463d3aafb0bebdff8a5e620e2ff1779c896727fc91d3e32c87',
}
BINARIES = {
    'fsync': ('mac-layer-release', '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'),
    'full': ('mac-w3v4-full-sync', 'cf0b4e9ad1c22672e563798a3bc1397ff4490ffcef0a24cd22fa67fb6b20659c'),
}


def command(*args, timeout=60):
    return subprocess.run(args, check=True, capture_output=True, timeout=timeout).stdout


def save(path, data):
    path.write_text(json.dumps(data, indent=2) + '\n')


@contextmanager
def private_volume(directory, mount, evidence):
    image = directory / 'fault.sparseimage'
    command('/usr/bin/hdiutil', 'create', '-size', '1g', '-fs', 'APFS', '-type', 'SPARSE',
            '-volname', 'ctrs-w3-' + directory.name, str(image))
    mount.mkdir(parents=True)
    raw = command('/usr/bin/hdiutil', 'attach', '-plist', '-nobrowse', '-mountpoint',
                  str(mount), str(image))
    try:
        attached = plistlib.loads(raw)
        matches = [row for row in attached['system-entities'] if row.get('mount-point') == str(mount)]
        entity, = matches
        device = entity['dev-entry']
        if not re.fullmatch(r'/dev/disk\d+s\d+', device):
            raise ValueError('unexpected APFS device')
        mount_info = plistlib.loads(command('/usr/sbin/diskutil', 'info', '-plist', device))
        available = shutil.disk_usage(mount)
        if (mount.stat().st_dev == runner.REPO.stat().st_dev
                or mount_info.get('MountPoint') != str(mount)
                or mount_info.get('FilesystemType') != 'apfs'
                or not MIB * 800 < available.total <= CAPACITY):
            raise ValueError('backing directory is not the bounded private APFS mount')
        save(evidence / 'mount.json', {'device': device, 'mount': str(mount), 'capacity': available.total})
        yield
    finally:
        command('/usr/bin/hdiutil', 'detach', str(mount))
        image.unlink()


def seed(template, target):
    with template.open('rb') as original, target.open('xb') as disk:
        size = template.stat().st_size
        disk.truncate(size)
        offset = written = 0
        while offset < size:
            try:
                start = os.lseek(original.fileno(), offset, os.SEEK_DATA)
            except OSError as exc:
                if exc.errno == errno.ENXIO:
                    break
                raise
            end = os.lseek(original.fileno(), start, os.SEEK_HOLE)
            written += end - start
            if not offset <= start < end <= size or written > 256 * MIB:
                raise ValueError('unexpected sparse template extent')
            disk.seek(start)
            for at in range(start, end, MIB):
                length = min(MIB, end - at)
                chunk = os.pread(original.fileno(), length, at)
                if len(chunk) != length:
                    raise ValueError('short sparse template read')
                disk.write(chunk)
            offset = end
        disk.flush()
        os.fsync(disk.fileno())
    if target.stat().st_size != size:
        raise ValueError('short sparse destination')
    return written


def fill(path, expected_device):
    payload = os.urandom(4 * MIB)
    failures = []
    with path.open('xb', buffering=0) as handle:
        if os.fstat(handle.fileno()).st_dev != expected_device:
            raise ValueError('filler escaped the owned filesystem')
        for amount in (4 * MIB, 256 * 1024, 4096):
            while handle.tell() < CAPACITY:
                try:
                    handle.write(payload[:amount])
                    os.fsync(handle.fileno())
                except OSError as exc:
                    if exc.errno != errno.ENOSPC:
                        raise
                    failures.append(amount)
                    break
                if shutil.disk_usage(runner.REPO).free < 16 * 1024**3:
                    raise ValueError('host system free-space floor')
        if failures[-1:] != [4096]:
            raise ValueError('could not reproduce host ENOSPC')
    return {'failed_write_sizes': failures, 'remaining_bytes': shutil.disk_usage(path.parent).free,
            'allocated_bytes': path.stat().st_blocks * 512}


def trial(results, scratch, mode, archive, template):
    worktree, digest = BINARIES[mode]
    runner.CTRS_BIN = runner.REPO / '.work/wt' / worktree / 'target/release/ctrs'
    if runner.sha256_file(runner.CTRS_BIN) != digest:
        raise ValueError('signed executable differs from the recorded release')
    command('/usr/bin/codesign', '--verify', '--strict', str(runner.CTRS_BIN))
    name = 'w3-' + secrets.token_hex(4)
    directory = results / mode
    directory.mkdir()
    work = scratch / mode
    work.mkdir()
    engine = runner.Engine('ctrs', name, fresh_dir=work / 'e', resource_lane='installed-default')
    mount = engine.dir / 'data/vm'
    disk, filler = mount / 'data.img', mount / 'host-fill'
    result = {'mode': mode, 'binary_sha256': digest, 'errors': [], 'workload_complete': False}
    postgres = name + '-postgres'
    volume = name + '-db'
    sql_args = ['psql', '-U', 'app', '-d', 'app', '-v', 'ON_ERROR_STOP=1',
                '-v', 'VERBOSITY=verbose', '-At', '-c']

    def sql(text, *, check=True, timeout=30):
        return engine.sh(['exec', postgres, *sql_args, text], check=check, timeout=timeout)

    def ready():
        deadline = time.monotonic() + 60
        while time.monotonic() < deadline:
            if sql('SELECT 1', check=False, timeout=8).returncode == 0:
                return
            time.sleep(1)
        raise TimeoutError('PostgreSQL readiness')

    def rows(count):
        actual = sql('SELECT id || chr(58) || value FROM marker ORDER BY id').stdout.splitlines()
        if actual != [f'{index}:exact-{index}' for index in range(1, count + 1)]:
            raise ValueError('committed marker set changed')
        return actual

    try:
        with private_volume(work, mount, directory):
            try:
                result['seed_extent_bytes'] = seed(template, disk)
                original = disk.stat()
                engine.ensure_up()
                if engine.proc is None:
                    raise ValueError('unexpected adopted daemon')
                pin = json.loads((runner.FIXTURES / 'w8-v6/portfolio.json').read_text())
                prepare_portfolio(engine, archive, pin)
                engine.sh(['volume', 'create', '--label', 'dev.ctrs.campaign.run=' + name, volume])
                engine.sh(['run', '--pull=never', '-d', '--name', postgres, '--network', 'none',
                           '--label', 'dev.ctrs.campaign.run=' + name, '-e', 'POSTGRES_USER=app',
                           '-e', 'POSTGRES_PASSWORD=app', '-e', 'POSTGRES_DB=app',
                           '-v', volume + ':/var/lib/postgresql/data', 'postgres:17-alpine'])
                ready()
                for setting in ('fsync', 'synchronous_commit', 'full_page_writes'):
                    if sql('SHOW ' + setting).stdout.strip() != 'on':
                        raise ValueError(f'PostgreSQL {setting} is disabled')
                sql("CREATE TABLE marker(id int PRIMARY KEY, value text); INSERT INTO marker SELECT n, 'exact-'||n FROM generate_series(1,100) n;")
                result['prefix'] = rows(100)
                guest_df = engine.sh(['exec', postgres, 'df', '-Pk', '/var/lib/postgresql/data']).stdout
                result['guest_df'] = guest_df
                if int(guest_df.splitlines()[-1].split()[3]) < 10 * 1024**2:
                    raise ValueError('guest filesystem has insufficient free space for the fault')
                live = ownership.discover('ctrs', Path(engine.socket.removeprefix('unix://')), engine.dir)
                save(directory / 'ownership-before.json', live)
                if not [(p['pid'], p['executable']['sha256']) for p in live['required_processes']
                        if p['role'] == 'daemon'] == [(engine.proc.pid, digest)]:
                    raise ValueError('running daemon identity differs from the plan')
                boot, = [p['boot_assets'] for p in live['required_processes'] if p['role'] == 'vm']
                if {Path(item['path']).name: item['sha256'] for item in boot} != VZ_ASSETS:
                    raise ValueError('running VM assets differ from the plan')
                result['host_free_before'] = shutil.disk_usage(mount).free
                result['host_fill'] = fill(filler, original.st_dev)
                save(directory / 'during-fault.json', result['host_fill'])
                try:
                    outcome = sql('CREATE TABLE pressure AS SELECT g, md5(g::text) AS payload FROM generate_series(1,2000000) g;',
                                  check=False, timeout=30)
                    result['fault'] = {'exit': outcome.returncode, 'stdout': outcome.stdout, 'stderr': outcome.stderr}
                except subprocess.TimeoutExpired as exc:
                    result['fault'] = {'timeout': exc.timeout, 'stderr': (exc.stderr or b'').decode(errors='replace')}
                finally:
                    filler.unlink()
                result['host_free_released'] = shutil.disk_usage(mount).free
                if result['fault'].get('exit') == 0:
                    raise ValueError('the database committed the pressure write')
                if result['host_free_released'] <= result['host_free_before'] - 64*MIB:
                    raise ValueError('releasing the fault did not restore host free space')
                engine.stop()
                current = disk.stat()
                if (current.st_dev, current.st_ino) != (original.st_dev, original.st_ino):
                    raise ValueError('guest backing inode changed')
                engine.ensure_up()
                if engine.proc is None:
                    raise ValueError('unexpected adopted recovery daemon')
                engine.sh(['start', postgres], timeout=45)
                ready()
                result['recovered_prefix'] = rows(100)
                result['pressure_table'] = sql("SELECT COALESCE(to_regclass('pressure')::text, 'absent')").stdout.strip()
                if result['pressure_table'] != 'absent':
                    raise ValueError('pressure table committed across recovery')
                sql("INSERT INTO marker SELECT n,'exact-'||n FROM generate_series(101,110) n;")
                result['recovered_and_new'] = rows(110)
                applied = sql('CREATE TABLE pressure AS SELECT g, md5(g::text) AS payload FROM generate_series(1,2000000) g;')
                if applied.stdout.strip() != 'SELECT 2000000':
                    raise ValueError('unpressured matching relation write did not commit')
                result['unpressured_matching_write'] = applied.stdout.strip()
                result['workload_complete'] = True
            finally:
                if filler.exists():
                    filler.unlink()
                engine.stop()
                if (engine.dir / 'run/docker.sock').exists():
                    raise ValueError('daemon socket remained after owned teardown')
                for path in (engine.dir / 'daemon.log', engine.dir / 'data/vm-console.log',
                             engine.dir / 'data/vm-console.log.prev'):
                    if path.is_file():
                        shutil.copyfile(path, directory / path.name)
        result['detached'] = True
    except BaseException as exc:
        result['errors'].append(repr(exc))
        raise
    finally:
        save(directory / 'result.json', result)


def main():
    diagnostic_signals.install_cleanup_signals()
    runner.DOCKER = runner.find_docker()
    run = 'w3host-' + secrets.token_hex(3)
    scratch = runner.REPO / '.work/tmp' / run
    scratch.mkdir()
    results = runner.RESULTS / run
    results.mkdir()
    guest = Path(os.environ['CTRS_GUEST_DIR'])
    template = guest / 'data.img'
    if runner.sha256_sparse_file(template) != '9ded055a953c718b93b45432714ab8e0d4bb3528e5b439f6d157525dfaa76de8':
        raise ValueError('guest disk template differs from the recorded release')
    archive = runner.WORK / 'inputs/w8-portfolio-v6/portfolio.tar'
    if runner.sha256_file(archive) != '8c2d09449cbc4002735068c825eb23a51ed3dd4f0fd44e7b9a12ff8291fb1cd7':
        raise ValueError('pinned archive differs')
    print('RESULTS', results, flush=True)
    for mode in sys.argv[1:]:
        if shutil.disk_usage(runner.REPO).free < 17.25 * 1024**3:
            raise ValueError('17.25 GiB startup floor for the bounded private disk')
        trial(results, scratch, mode, archive, template)


if __name__ == '__main__':
    main()
