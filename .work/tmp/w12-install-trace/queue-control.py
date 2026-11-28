import hashlib
import os
from pathlib import Path
import secrets
import shutil

import diagnostic_signals
import runner
import workspace


diagnostic_signals.install_cleanup_signals()
runner.DOCKER = runner.find_docker()
runner.CTRS_BIN = runner.REPO / '.work/wt/mac-layer-release/target/release/ctrs'
assert runner.sha256_file(runner.CTRS_BIN) == '10667e6d929207167f1812e5fd41c7ad6474f12bc9d5a42788af5ae027c93d17'
assert shutil.disk_usage(runner.REPO).free >= 16 * 1024**3
workqueue = os.environ.get('W12_TRACE_WORKQUEUE') == '1'
kind = 'control' if __name__ == '__main__' else 'install'
run_id = ('w12-wq-' if workqueue else 'w12-queue-') + kind + '-' + secrets.token_hex(3)
ctx = runner.RunContext(run_id)
engine = runner.Engine('ctrs', run_id, resource_lane='installed-default')
receipt = ctx.results_dir
source = receipt / 'workspace'
source.mkdir()
print(receipt, flush=True)
probe_root = 'w12q' + run_id.rsplit('-', 1)[1]
helper = run_id + '-helper'
writer = run_id + '-writer'
label = 'dev.ctrs.campaign.run=' + run_id
marker = probe_root

setup = r'''
set -eu
T=/sys/kernel/tracing
[ -d "$T/events" ] || mount -t tracefs nodev "$T"
tag="$1"
cd "$T"
for symbol in virtio_fs_enqueue_req virtqueue_add_sgs virtqueue_get_buf fuse_request_end; do
    awk -v symbol="$symbol" '$3 == symbol {found=1} END {exit !found}' /proc/kallsyms
done
for file in /sys/fs/virtiofs/*/tag /sys/fs/virtiofs/*/*/cpu_list; do
    if [ -f "$file" ]; then printf '%s ' "$file"; cat "$file"; fi
done
printf 'p:%s/enqueue virtio_fs_enqueue_req queue=%%x0:x64 req=%%x1:x64\n' "$tag" >> kprobe_events
printf 'p:%s/submit virtqueue_add_sgs queue=%%x0:x64 req=%%x4:x64\n' "$tag" >> kprobe_events
printf 'r128:%s/retrieve virtqueue_get_buf req=$retval:x64\n' "$tag" >> kprobe_events
printf 'p:%s/finish fuse_request_end req=%%x0:x64\n' "$tag" >> kprobe_events
mkdir "instances/$tag"
cd "instances/$tag"
echo 0 > tracing_on
echo mono > trace_clock
echo 4096 > buffer_size_kb
echo 'req != 0' > "events/$tag/retrieve/filter"
for event in fuse/fuse_request_send fuse/fuse_request_end "$tag/enable"; do
    if [ "$event" = "$tag/enable" ]; then
        echo 1 > "events/$event"
    else
        echo 1 > "events/$event/enable"
    fi
done
echo 1 > tracing_on
'''

if workqueue:
    setup = setup.replace('echo 1 > tracing_on', r'''
function_address=$(awk '$3=="virtio_fs_requests_done_work" {print "0x"$1}' /proc/kallsyms)
[ "${#function_address}" = 18 ] && [ "$function_address" != 0x0000000000000000 ]
for event in workqueue_queue_work workqueue_execute_start workqueue_execute_end; do
    echo "function == $function_address" > "events/workqueue/$event/filter"
    echo 1 > "events/workqueue/$event/enable"
done
echo 1 > tracing_on
''')

collect = r'''
set -eu
T=/sys/kernel/tracing
tag="$1"
cd "$T/instances/$tag"
echo 0 > tracing_on
awk -F: '/^(overrun|commit overrun|dropped events):/ {sum+=$2} END {print "LOST " (sum+0)}' per_cpu/cpu*/stats
awk '$1 ~ /(^|\/)(enqueue|submit|retrieve|finish)$/ {print "PROBE", $0}' "$T/kprobe_profile"
cat trace
'''

clear = r'''
set -eu
T=/sys/kernel/tracing
tag="$1"
cd "$T"
if [ -d "instances/$tag" ]; then
    echo 0 > "instances/$tag/tracing_on"
    echo 0 > "instances/$tag/events/enable"
    rmdir "instances/$tag"
fi
for event in finish retrieve submit enqueue; do
    if awk -v name="$tag/$event" '$1~(":"name"$") {found=1} END {exit !found}' kprobe_events; then
        printf -- '-:%s/%s\n' "$tag" "$event" >> kprobe_events
    fi
done
'''

if __name__ == "__main__":
    try:
        engine.ensure_up()
        assert engine.proc is not None and engine.proc.poll() is None
        spec = workspace.source_contract()
        image = spec['prepared_image']['ctrs_id']
        helper_image = runner.prepare_pinned_stack(engine, receipt / 'helper-image.json')[0]['api']
        for name, tool_image, flags, command in (
            (helper, helper_image, ['--privileged'], ['python3', '-c', 'import time; time.sleep(120)']),
            (writer, image, ['--mount', f'type=bind,src={source},dst=/out'],
             ['node', '-e', 'setTimeout(() => {}, 120000)']),
        ):
            engine.sh(['run', '--detach', '--network', 'none', '--pull=never', '--name', name,
                       '--label', label, *flags, '--entrypoint', command[0], tool_image, *command[1:]])
        try:
            probe_setup = engine.sh(['exec', helper, 'sh', '-c', setup, 'sh', marker], check=False)
            (receipt / 'setup.txt').write_text(probe_setup.stdout + probe_setup.stderr)
            assert probe_setup.returncode == 0, probe_setup.stderr
            engine.sh(['exec', writer, 'node', '-e',
                       'const fs=require("fs"); for(let i=0;i<256;i++){fs.writeFileSync("/out/"+i,Buffer.alloc(1024,i),{flag:"wx"});}'
                       ])
            trace = engine.sh(['exec', helper, 'sh', '-c', collect, 'sh', marker]).stdout
            (receipt / 'control.trace').write_text(trace)
            assert trace.startswith('LOST 0\n')
            assert sorted(path.name for path in source.iterdir()) == sorted(str(i) for i in range(256))
            digest = hashlib.sha256()
            for i in range(256):
                contents = (source / str(i)).read_bytes()
                assert contents == bytes([i]) * 1024
                digest.update(contents)
            print('files=256 bytes=262144 sha256=' + digest.hexdigest(), flush=True)
        finally:
            engine.sh(['exec', helper, 'sh', '-c', clear, 'sh', marker])
    finally:
        if engine.proc is not None:
            try:
                for name in (writer, helper):
                    check = engine.sh(['inspect', '--format', '{{index .Config.Labels "dev.ctrs.campaign.run"}}',
                                       name], check=False)
                    if check.stdout.strip() == run_id:
                        engine.sh(['rm', '-f', name])
            finally:
                engine.stop()
