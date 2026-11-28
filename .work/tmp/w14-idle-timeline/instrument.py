from pathlib import Path

p = Path('.work/wt/w14-idle-timeline/crates/ctrs/src/daemon/ports.rs')
s = p.read_text()
helper = '''fn idle_trace_time() -> u64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `now` is writable stack storage and CLOCK_MONOTONIC is a valid clock ID.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) } != 0 {
        return 0;
    }
    now.tv_sec as u64 * 1_000_000_000 + now.tv_nsec as u64
}

struct IdleTimeline<'a, T> {
    inner: &'a mut T,
    client_port: u16,
    stage: &'static str,
    events: Vec<(u64, usize)>,
}

impl<'a, T> IdleTimeline<'a, T> {
    fn new(inner: &'a mut T, client_port: u16, stage: &'static str) -> Self {
        Self { inner, client_port, stage, events: Vec::with_capacity(8) }
    }

    fn record(&mut self, count: usize) {
        if count != 0 && self.events.len() < 32 {
            self.events.push((idle_trace_time(), count));
        }
    }
}

impl<T: Read> Read for IdleTimeline<'_, T> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(bytes)?;
        self.record(count);
        Ok(count)
    }
}

impl<T: Write> Write for IdleTimeline<'_, T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.record(count);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T> Drop for IdleTimeline<'_, T> {
    fn drop(&mut self) {
        let events = self.events.iter().map(|(at, count)| format!("{at}:{count}")).collect::<Vec<_>>().join(",");
        crate::diag::info!("w14-idle-io", client_port = self.client_port, stage = self.stage, events = events);
    }
}

'''
needle = 'fn relay(client: TcpStream,'
s = s.replace(needle, helper + needle, 1)
begin = s.index(needle)
end = s.index('/// How long a Linux host waits', begin)
region = s[begin:end]
region = region.replace('let r = copy(&mut client_read, &mut to_guest);', '''let r = copy(&mut IdleTimeline::new(&mut client_read, client_port, "client_read"),
                     &mut IdleTimeline::new(&mut to_guest, client_port, "guest_write"));''')
old = 'let down_res = if framed { copy_frames(&mut from_guest, &mut client_write) } else { copy(&mut from_guest, &mut client_write).map(|_| false) };'
new = '''let down_res = {
        let mut source = IdleTimeline::new(&mut from_guest, client_port, "guest_read");
        let mut sink = IdleTimeline::new(&mut client_write, client_port, "client_write");
        if framed { copy_frames(&mut source, &mut sink) } else { copy(&mut source, &mut sink).map(|_| false) }
    };'''
assert region.count(old) == 1
region = region.replace(old, new)
old = 'fn relay_leg(client: TcpStream, leg: TcpStream, mut to_guest: std::fs::File, ip: [u8; 4], port: u16) -> io::Result<()> {'
assert region.count(old) == 1
region = region.replace(old, old + '\n    let client_port = client.peer_addr()?.port();')
region = region.replace('let down = copy_frames(&mut leg_read, &mut client_write);', '''let down = copy_frames(&mut IdleTimeline::new(&mut leg_read, client_port, "guest_read"),
                           &mut IdleTimeline::new(&mut client_write, client_port, "client_write"));''')
assert region.count('client_read, client_port, "client_read"') == 2
s = s[:begin] + region + s[end:]
p.write_text(s)
