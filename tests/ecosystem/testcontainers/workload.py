"""A representative Testcontainers workload, run inside a container on the
engine under test with the engine's socket at /var/run/docker.sock.

Postgres and Redis modules with real client round trips, a user network
with an alias reached from a second container, exec, logs, and one
container left running on purpose. The process then ends as a crashed
test run does, without its exit handlers (testcontainers-python's stops
Ryuk), so Ryuk must reap the session once its connection drops. Prints
PASS/FAIL lines, `session <id>` and `leaked <id>`; exits 1 on any failure.
"""
import os
import sys
import traceback
from collections.abc import Callable

import psycopg
from testcontainers.core.container import DockerContainer
from testcontainers.core.labels import SESSION_ID
from testcontainers.core.network import Network
from testcontainers.core.waiting_utils import wait_for_logs
from testcontainers.postgres import PostgresContainer
from testcontainers.redis import RedisContainer

ALPINE = os.environ['QUALIFY_ALPINE']
REDIS = os.environ['QUALIFY_REDIS']
POSTGRES = os.environ['QUALIFY_POSTGRES']

failures: list[str] = []


def check(name: str, ok: object, detail: object = '') -> None:
    if ok:
        print(f'PASS {name}', flush=True)
    else:
        failures.append(name)
        print(f'FAIL {name}: {detail}', flush=True)


def case(name: str, body: Callable[[], None]) -> None:
    try:
        body()
    except Exception:
        check(name, False, traceback.format_exc(limit=6))


def postgres() -> None:
    with PostgresContainer(POSTGRES, driver=None) as pg:
        url = pg.get_connection_url()
        with psycopg.connect(url, connect_timeout=20) as conn, conn.cursor() as cur:
            cur.execute('create table items (id serial primary key, name text not null)')
            cur.executemany('insert into items (name) values (%s)', [('a',), ('b',), ('c',)])
            conn.commit()
            cur.execute('select count(*), string_agg(name, \',\' order by id) from items')
            row = cur.fetchone()
        check('postgres-round-trip', row == (3, 'a,b,c'), row)
        code, out = pg.exec(['psql', '-U', pg.username, '-d', pg.dbname, '-tAc', 'select count(*) from items'])
        check('postgres-exec', code == 0 and out.strip() == b'3', (code, out))


def redis() -> None:
    with RedisContainer(REDIS) as r:
        client = r.get_client()
        client.set('key', 'value')
        check('redis-round-trip', client.get('key') == b'value', client.get('key'))
        check('redis-mapped-port', int(r.get_exposed_port(6379)) > 0, r.get_exposed_port(6379))


def network() -> None:
    with Network() as net:
        server = DockerContainer(REDIS).with_network(net).with_network_aliases('srv')
        with server:
            wait_for_logs(server, 'Ready to accept connections', timeout=60)
            name = server.get_wrapped_container().name
            with DockerContainer(REDIS).with_command(['sleep', '120']).with_network(net) as client:
                for check_name, host in (('network-name-dns', name), ('network-alias-dns', 'srv')):
                    code, out = client.exec(['redis-cli', '-h', host, 'ping'])
                    check(check_name, code == 0 and b'PONG' in out, (host, code, out))
                stdout, _ = server.get_logs()
                check('container-logs', b'Ready to accept connections' in stdout, stdout)


def leak() -> None:
    leaked = DockerContainer(ALPINE).with_command(['sleep', '600'])
    leaked.start()
    print(f'leaked {leaked.get_wrapped_container().id}', flush=True)


def main() -> int:
    print(f'session {SESSION_ID}', flush=True)
    case('postgres-round-trip', postgres)
    case('redis-round-trip', redis)
    case('network-name-dns', network)
    case('ryuk-leak-started', leak)
    print(f'{len(failures)} failed', flush=True)
    return 1 if failures else 0


if __name__ == '__main__':
    status = main()
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(status)
