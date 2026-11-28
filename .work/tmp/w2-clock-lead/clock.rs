use std::mem::MaybeUninit;
use std::thread;

#[repr(C)]
struct Timespec {
    seconds: i64,
    nanoseconds: i64,
}

unsafe extern "C" {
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

fn main() {
    let lead_ns: i64 = std::env::args().nth(1).expect("configured lead")
        .parse().expect("valid lead");
    assert!(matches!(lead_ns, 0 | 500_000));
    let waiters = 1;
    let start = clock_ns(MONOTONIC) + 250_000_000;
    let workers: Vec<_> = (0..waiters).map(|worker| {
        thread::spawn(move || {
            let slack = unsafe { prctl(30, 0u64, 0u64, 0u64, 0u64) };
            let cpu_start = clock_ns(3);
            let lags: Vec<_> = (worker..10_000).step_by(waiters as usize).map(|slot| {
                let due = start + slot * 2_000_000;
                wait(due - lead_ns);
                let mut now = clock_ns(MONOTONIC);
                while now < due {
                    std::hint::spin_loop();
                    now = clock_ns(MONOTONIC);
                }
                now - due
            }).collect();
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
        "{{\"waiters\":{waiters},\"lead_ns\":{lead_ns},\"worker_cpu_ns\":{cpu_ns},\"timer_slack_ns\":[50000],\"samples\":{},\"p99_ms\":{},\"maximum_ms\":{},\"late\":{}}}",
        values.len(), values[9899] as f64 / 1e6, values[9999] as f64 / 1e6, late
    );
}
