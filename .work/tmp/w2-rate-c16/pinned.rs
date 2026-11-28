use std::mem::MaybeUninit;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::thread;

#[repr(C)]
struct Timespec {
    seconds: i64,
    nanoseconds: i64,
}

unsafe extern "C" {
    fn sched_getaffinity(pid: i32, len: usize, set: *mut u64) -> i32;
    fn sched_setaffinity(pid: i32, len: usize, set: *const u64) -> i32;
    fn prctl(option: i32, ...) -> i32;
    fn clock_gettime(clock: i32, ts: *mut Timespec) -> i32;
    fn clock_nanosleep(clock: i32, flags: i32, deadline: *const Timespec, remain: *mut Timespec) -> i32;
}

const MONOTONIC: i32 = 1;
const TIMER_ABSTIME: i32 = 1;
const INTERRUPTED: i32 = 4;
const NS_PER_SECOND: i64 = 1_000_000_000;

fn now_ns() -> i64 {
    let mut ts = MaybeUninit::uninit();
    assert_eq!(unsafe { clock_gettime(MONOTONIC, ts.as_mut_ptr()) }, 0);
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

fn pin_one_cpu() -> u32 {
    let mut set = [0u64; 16];
    assert_eq!(unsafe { sched_getaffinity(0, std::mem::size_of_val(&set), set.as_mut_ptr()) }, 0);
    let (block, word) = set.iter().copied().enumerate().find(|&(_, word)| word != 0)
        .expect("at least one permitted CPU");
    let cpu = word.trailing_zeros();
    set.fill(0);
    set[block] = 1u64 << cpu;
    assert_eq!(unsafe { sched_setaffinity(0, std::mem::size_of_val(&set), set.as_ptr()) }, 0);
    block as u32 * 64 + cpu
}

fn main() {
    let active = std::env::args().nth(1).expect("idle or busy");
    assert!(active == "idle" || active == "busy");
    let cpu = pin_one_cpu();
    let running = Arc::new(AtomicBool::new(true));
    let spin = (active == "busy").then(|| {
        let running = Arc::clone(&running);
        thread::spawn(move || {
            let mut spins = 0u64;
            while running.load(Ordering::Relaxed) {
                spins = std::hint::black_box(spins.wrapping_add(1));
            }
            spins
        })
    });
    let start = now_ns() + 250_000_000;
    let workers: Vec<_> = (0..16).map(|worker| {
        thread::spawn(move || {
            let slack = unsafe { prctl(30, 0u64, 0u64, 0u64, 0u64) };
            let lags: Vec<_> = (worker..10_000).step_by(16).map(|slot| {
                let due = start + slot * 2_000_000;
                wait(due);
                now_ns() - due
            }).collect();
            (slack, lags)
        })
    }).collect();
    let mut values = Vec::with_capacity(10_000);
    for worker in workers {
        let (slack, lags) = worker.join().expect("worker complete");
        assert_eq!(slack, 50_000);
        values.extend(lags);
    }
    running.store(false, Ordering::Relaxed);
    let spins = spin.map(|spin| spin.join().expect("spin complete")).unwrap_or(0);
    assert_eq!(spins > 0, active == "busy");
    values.sort_unstable();
    assert_eq!(values.len(), 10_000);
    assert!(values[0] >= 0);
    let late = values.iter().filter(|&&lag| lag > 10_000_000).count();
    println!(
        "{{\"timer_slack_ns\":[50000],\"samples\":{},\"p99_ms\":{},\"maximum_ms\":{},\"late\":{},\"cpu\":{cpu},\"spins\":{spins}}}",
        values.len(), values[9899] as f64 / 1e6, values[9999] as f64 / 1e6, late
    );
}
