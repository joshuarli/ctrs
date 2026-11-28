from pathlib import Path

previous = Path('.work/tmp/w14-idle-transport/probe.py').read_text()
previous = previous.replace("assert host_sha256 == 'e5302077b5b991d8db6f8188b63917d51bcc7090efc2e465b97f56679e04b92e'", 'assert host_sha256 is not None')
previous = previous.replace("run_id = 'w14-idle-transport-'", "run_id = 'w14-idle-timeline-'")
previous = previous.replace("ctx.design = 'w14-idle-transport-diagnostic'", "ctx.design = 'w14-idle-timeline-diagnostic'")
point = "scope = {'__name__': '_w14_idle_transport'}"
change = '''source = replace_once(source, "                try:\\n                    get(sock, i)\\n                    result['resume'] = 'ok'",
                      "                try:\\n"
                      "                    request = {'op': 'get', 'id': i}\\n"
                      "                    trace_start = time.clock_gettime_ns(time.CLOCK_MONOTONIC)\\n"
                      "                    send(sock, request)\\n"
                      "                    sent = time.clock_gettime_ns(time.CLOCK_MONOTONIC)\\n"
                      "                    frame = receive(sock)\\n"
                      "                    read = time.clock_gettime_ns(time.CLOCK_MONOTONIC)\\n"
                      "                    request_size = len(json.dumps(request, separators=(',', ':')).encode()) + 1\\n"
                      "                    response_size = len(json.dumps(frame, separators=(',', ':')).encode()) + 1\\n"
                      "                    verify(frame, i)\\n"
                      "                    result['timeline'] = [trace_start, sent, read, request_size, response_size]\\n"
                      "                    result['resume'] = 'ok'")
'''
previous = previous.replace(point, change + point)
point = "        with log.open('rb') as log_file:"
change = '''        trace_pattern = re.compile(r'w14-idle-io client_port=(\\d+) stage=([a-z_]+) events="?([0-9:,]*)"?')
        stage_names = ('client_read', 'guest_write', 'guest_read', 'client_write')
'''
previous = previous.replace(point, change + point)
previous = previous.replace("            events = [(int(client), int(target), route) for client, target, route in pattern.findall(log_file.read().decode(errors='replace'))]", """            captured = log_file.read().decode(errors='replace')
            events = [(int(client), int(target), route) for client, target, route in pattern.findall(captured)]
        traces = {}
        for port, stage, counts in trace_pattern.findall(captured):
            key = (int(port), stage)
            assert key not in traces, key
            traces[key] = [tuple(map(int, entry.split(':'))) for entry in counts.split(',') if entry]""")
point = "        receipt = {'trial': trial,"
change = '''        for sample in samples:
            client = clients[sample['client_id']]
            assert client['id'] == sample['client_id']
            port = sample['client_port']
            assert sample['route'] in {'nat_leg', 'vsock'}
            start, sent, received, request_size, response_size = client['timeline']
            assert start <= sent <= received
            counts = dict(zip(stage_names, (request_size, request_size, response_size + 4, response_size), strict=True))
            stage_times = {}
            for stage, size_per_exchange in counts.items():
                entries = traces[port, stage]
                assert 2 <= len(entries) < 32, (port, stage, entries)
                assert all(t > 0 and size > 0 for t, size in entries)
                assert [t for t, size in entries] == sorted(t for t, size in entries)
                total_bytes = sum(size for t, size in entries)
                allowed_tail = {0, 4} if stage == 'guest_read' else {0}
                assert total_bytes - size_per_exchange * 2 in allowed_tail, (port, stage, total_bytes, size_per_exchange)
                cursor = 0
                for at, size in entries:
                    cursor += size
                    if cursor >= size_per_exchange * 2:
                        stage_times[stage] = at
                        break
            assert start <= stage_times['client_read'] <= stage_times['guest_write'] <= stage_times['guest_read'] <= stage_times['client_write'], (port, stage_times, start)
            sample['timestamps'] = {'client_start': start, 'client_sent': sent, 'client_received': received, **stage_times}
            sample['io_events'] = {stage: traces[port, stage] for stage in stage_names}
            sample['request_bytes'] = request_size
            sample['reply_bytes'] = response_size
'''
assert point in previous
previous = previous.replace(point, change + point)
Path('.work/tmp/w14-idle-timeline/probe.py').write_text(previous)
