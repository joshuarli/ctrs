#!/usr/bin/env python3
"""Dev Containers qualification against the engine named by DOCKER_HOST.

Runs the Dev Containers CLI (pinned in devcontainer/runner.Dockerfile) in a
container on the engine with the engine's socket mounted, as a CI job or a
remote editor host would, against devcontainer/workspace: an image with a
local feature and a published one (common-utils, which creates the remote
user and installs bash), containerEnv, postCreateCommand and the default
workspace mount. The CLI runs on Linux here, so it also rebuilds the image
to match the remote user's UID to the workspace owner's. `devcontainer up`
must succeed and `devcontainer exec` must see each setting take effect,
including reads and writes through the mounted workspace.

Usage: DOCKER_HOST=unix:///path/to.sock tests/ecosystem/devcontainer.py
TMPDIR must be visible to the engine at the same path.
"""
import json
import shutil
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / 'lib'))
from qualify import Result, Suite, docker, run_main  # noqa: E402

HERE = Path(__file__).resolve().parent / 'devcontainer'
RUNNER = 'qualify-devcontainer-cli:0.91.0'


def main() -> int:
    s = Suite('devcontainer')
    s.identities()
    workspace = s.scratch / 'workspace'
    shutil.copytree(HERE / 'workspace', workspace)
    label = f'label=devcontainer.local_folder={workspace}'

    def cli(*args: str, timeout: float = 900) -> Result:
        return docker('run', '--rm', '-v', '/var/run/docker.sock:/var/run/docker.sock', '-v', f'{workspace}:{workspace}',
                      RUNNER, 'devcontainer', *args, '--workspace-folder', str(workspace), timeout=timeout)

    def inside(*cmd: str) -> Result:
        return docker('run', '--rm', '-v', '/var/run/docker.sock:/var/run/docker.sock', '-v', f'{workspace}:{workspace}',
                      RUNNER, 'devcontainer', 'exec', '--workspace-folder', str(workspace), *cmd, timeout=120)

    try:
        s.section('runner')
        built = docker('build', '-q', '-t', RUNNER, '-f', str(HERE / 'runner.Dockerfile'), str(HERE), timeout=900)
        if not s.expect_ok('runner-image', built):
            return s.finish()
        print('  ' + docker('run', '--rm', RUNNER, 'devcontainer', '--version').out.strip())
        s.section('devcontainer up')
        up = cli('up')
        lines = [line for line in up.out.strip().splitlines() if line.startswith('{')]
        result = json.loads(lines[-1]) if lines else {}
        s.check('up-succeeds', up.ok and result.get('outcome') == 'success', repr(up))
        if not result.get('containerId'):
            return s.finish()
        s.section('devcontainer exec')
        folder = result.get('remoteWorkspaceFolder', '')
        s.expect_equal('remote-workspace-folder', f'/workspaces/{workspace.name}', folder)
        s.expect_out('local-feature-applied', 'hello-from-feature', inside('cat', '/usr/local/share/qualify-feature-marker'))
        s.expect_out('published-feature-user', 'dev:', inside('getent', 'passwd', 'dev'))
        s.expect_out('published-feature-packages', 'bash-ok', inside('bash', '-c', 'echo bash-ok'))
        s.expect_equal('remote-user', 'dev', result.get('remoteUser'))
        s.expect_out('container-env', 'set', inside('printenv', 'QUALIFY_CONTAINER_ENV'))
        s.expect_out('post-create-command', 'post-create-ran', inside('cat', '/tmp/post-create'))
        s.expect_out('workspace-read', 'workspace file from the host', inside('cat', f'{folder}/host-marker'))
        wrote = inside('sh', '-c', f'echo written-in-container > {folder}/container-marker')
        target = workspace / 'container-marker'
        s.check('workspace-write-lands-on-host', wrote.ok and target.exists() and target.read_text() == 'written-in-container\n',
                repr(wrote))
        s.check('container-labelled-for-workspace', result['containerId'] in docker('ps', '-q', '--no-trunc', '--filter', label).out,
                docker('ps', '-a', '--filter', label).out)
    finally:
        ids = docker('ps', '-aq', '--filter', label).out.split()
        images = {(docker('inspect', '-f', '{{.Config.Image}}', i).out.strip()) for i in ids}
        if ids:
            docker('rm', '-f', *ids)
        for image in images:
            if image.startswith('vsc-'):
                docker('rmi', image)
    return s.finish()


if __name__ == '__main__':
    sys.exit(run_main(main))
