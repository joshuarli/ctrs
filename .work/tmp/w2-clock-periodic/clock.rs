use std::mem::MaybeUninit;
use std::thread;

#[repr(C)]
struct Timespec {
    seconds: i64,
    nanoseconds: i64,
}

#[repr(C)]
struct IntervalTimer {
    interval: Timespec,
    first: Timespec,
}

unsafe extern "C" {
    fn timerfd_create(clock: i32, flags: i32) -> i32;
    fn timerfd_settime(fd: i32, flags: i32, value: *const IntervalTimer, old: *mut IntervalTimer) -> i32;
    fn read(fd: i32, data: *mut std::ffi::c_void, size: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn prctl(option: i32, ...) -> i32;
    fn clock_gettime(clock: i32, ts: *mut Timespec) -> i32;
    fn clock_nanosleep(clock: i32, flags: i32, deadline: *const Timespec, remain: *mut Timespec) -> i32;
}

const MONOTONIC: i32 = 1;
const TIMER_ABSTIME: i32 = 1;
const INTERRUPTED: i32 = 4;
const NS_PER_SECOND: i64 = 1_000_000_000;

fn clock_ns(clock: i32) -> i64 {
    let mut ts = MaybeUninit::uninit();
    assert_eq!(unsafe { clock_gettime(clock, ts.as_mut_ptr()) }, 0);
    let ts = unsafe { ts.assume_init() };
    ts.seconds * NS_PER_SECOND + ts.nanoseconds
}

fn wait(due: i64) {
    let deadline = Timespec {
        seconds: due / NS_PER_SECOND,
        nanoseconds: due % NS_PER_SECOND,
    };
    loop {
        let result = unsafe {
            clock_nanosleep(MONOTONIC, TIMER_ABSTIME, &deadline, std::ptr::null_mut())
        };
        match result {
            0 => return,
            INTERRUPTED => continue,
            _ => panic!("clock_nanosleep failed: {result}"),
        }
    }
}

fn periodic(start: i64) -> Vec<i64> {
    const PERIOD: i64 = 2_000_000;
    let fd = unsafe { timerfd_create(MONOTONIC, 0) };
    assert!(fd >= 0);
    let timer = IntervalTimer {
        interval: Timespec { seconds: 0, nanoseconds: PERIOD },
        first: Timespec { seconds: start / 1_000_000_000, nanoseconds: start % 1_000_000_000 },
    };
    assert_eq!(unsafe { timerfd_settime(fd, TIMER_ABSTIME, &timer, std::ptr::null_mut()) }, 0);
    let mut lags = Vec::with_capacity(10_000);
    while lags.len() < 10_000 {
        let mut expirations = 0_u64;
        let len = unsafe { read(fd, (&mut expirations as *mut u64).cast(), 8) };
        let now = clock_ns(MONOTONIC);
        assert!(len == 8 && expirations > 0);
        let count = expirations.min((10_000 - lags.len()) as u64);
        for _ in 0..count {
            lags.push(now - (start + lags.len() as i64 * PERIOD));
        }
    }
    assert_eq!(unsafe { close(fd) }, 0);
    lags
}

fn main() {
    let mode = std::env::args().nth(1).expect("configured timer");
    assert!(matches!(mode.as_str(), "sleep" | "periodic"));
    let use_periodic = mode == "periodic";
    let waiters = 1;
    let start = clock_ns(MONOTONIC) + 250_000_000;
    let workers: Vec<_> = (0..waiters).map(|worker| {
        thread::spawn(move || {
            let slack = unsafe { prctl(30, 0u64, 0u64, 0u64, 0u64) };
            let cpu_start = clock_ns(3);
            let lags = if use_periodic {
                periodic(start)
            } else {
                (worker..10_000).step_by(waiters as usize).map(|slot| {
                    let due = start + slot * 2_000_000;
                    wait(due);
                    clock_ns(MONOTONIC) - due
                }).collect()
            };
            (slack, lags, clock_ns(3) - cpu_start)
        })
    }).collect();
    let mut values = Vec::with_capacity(10_000);
    let mut cpu_ns = 0;
    for worker in workers {
        let (slack, lags, worker_cpu) = worker.join().expect("worker complete");
        assert_eq!(slack, 50_000);
        values.extend(lags);
        cpu_ns += worker_cpu;
    }
    values.sort_unstable();
    assert_eq!(values.len(), 10_000);
    assert!(values[0] >= 0);
    let late = values.iter().filter(|&&lag| lag > 10_000_000).count();
    println!(
        "{{\"waiters\":{waiters},\"mode\":\"{mode}\",\"worker_cpu_ns\":{cpu_ns},\"timer_slack_ns\":[50000],\"samples\":{},\"p99_ms\":{},\"maximum_ms\":{},\"late\":{}}}",
        values.len(), values[9899] as f64 / 1e6, values[9999] as f64 / 1e6, late
    );
}
