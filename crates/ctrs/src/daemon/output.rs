//! A process's output on its way to each reader attached to it: a client
//! of the API, or the engine itself.

use std::collections::VecDeque;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ctrs_proto::Stream;

use super::vmlink::Carrier;

/// A chunk of a process's output and the stream it was written to.
pub type Chunk = (Stream, Vec<u8>);

/// Output a reader may have queued. A reader holds up to one chunk more
/// while its process's connection waits for room, and the API pump one
/// more while it writes it, each at most `ctrs_proto::MAX_OUTPUT_CHUNK`:
/// 5 MiB a reader at most.
pub const QUEUE_BYTES: usize = 4 << 20;

/// How long a reader that takes nothing can hold up a process's output
/// once the process has exited or been stopped, killed or removed. Docker
/// gives attached streams 2 s after an exit. Then the reader's stream ends.
pub const GRACE: Duration = Duration::from_secs(2);

/// Who reads a process's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// A client of the API, which can stop reading at any time.
    Client,
    /// The engine, which reads to the end and must not lose output.
    Engine,
}

#[derive(Debug, Default)]
struct State {
    chunks: VecDeque<Chunk>,
    /// What `chunks` hold.
    bytes: usize,
    /// How many chunks the reader has taken.
    taken: u64,
    /// Nothing more will be queued: the process exited or is gone.
    closed: bool,
    /// The reader fell behind and its stream ends after what is queued.
    cut: bool,
    /// The reader went away.
    gone: bool,
    /// After this a reader without room is cut, not waited for.
    deadline: Option<Instant>,
}

impl State {
    fn has_room(&self, len: usize) -> bool {
        self.bytes == 0 || self.bytes + len <= QUEUE_BYTES
    }

    fn push(&mut self, chunk: Chunk) {
        self.bytes += chunk.1.len();
        self.chunks.push_back(chunk);
    }
}

#[derive(Debug, Default)]
struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn change(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.lock());
        self.changed.notify_all();
    }
}

/// One reader's output: the chunks in order, then the end.
#[derive(Debug)]
pub struct Output(Arc<Queue>);

impl Output {
    /// A stream that has already ended.
    pub fn ended() -> Output {
        let queue = Queue::default();
        queue.lock().closed = true;
        Output(Arc::new(queue))
    }

    /// The next chunk, waiting at most `wait` for it.
    pub fn recv_timeout(&self, wait: Duration) -> Result<Chunk, RecvTimeoutError> {
        self.recv_until(Some(Instant::now() + wait))
    }

    fn recv_until(&self, until: Option<Instant>) -> Result<Chunk, RecvTimeoutError> {
        let mut s = self.0.lock();
        loop {
            if let Some(chunk) = s.chunks.pop_front() {
                s.bytes -= chunk.1.len();
                s.taken += 1;
                drop(s);
                self.0.changed.notify_all();
                return Ok(chunk);
            }
            if s.closed || s.cut {
                return Err(RecvTimeoutError::Disconnected);
            }
            s = match until {
                None => self.0.changed.wait(s).unwrap_or_else(|e| e.into_inner()),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(RecvTimeoutError::Timeout);
                    }
                    self.0.changed.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0
                }
            };
        }
    }
}

impl Iterator for Output {
    type Item = Chunk;

    fn next(&mut self) -> Option<Chunk> {
        self.recv_until(None).ok()
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.0.change(|s| {
            s.gone = true;
            s.chunks.clear();
            s.bytes = 0;
        });
    }
}

#[derive(Debug)]
struct Client {
    queue: Arc<Queue>,
    reader: Reader,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.queue.change(|s| s.closed = true);
    }
}

/// The readers attached to a process's output.
#[derive(Debug, Default)]
pub struct Attached {
    clients: Vec<Client>,
    deadline: Option<Instant>,
}

impl Attached {
    pub fn subscribe(&mut self, reader: Reader) -> Output {
        let queue = Arc::new(Queue::default());
        queue.lock().deadline = self.deadline;
        self.clients.push(Client { queue: queue.clone(), reader });
        Output(queue)
    }

    /// Ends every reader's stream after what is queued for it.
    pub fn clear(&mut self) {
        self.clients.clear();
    }

    /// From `at` on, a reader without room is cut rather than waited for:
    /// the process is done or being stopped.
    pub fn abandon(&mut self, at: Instant) {
        let at = self.deadline.map_or(at, |d| d.min(at));
        self.deadline = Some(at);
        for c in &self.clients {
            c.queue.change(|s| s.deadline = Some(at));
        }
    }

    /// Queues a chunk for every reader with room. Returns the readers that
    /// have none on the process's own connection, which the caller waits
    /// for with the engine unlocked, and whether a reader was cut. Output on
    /// the shared connection never waits: there a client without room is
    /// cut and the engine's own readers are queued whatever they hold.
    pub fn offer(&mut self, stream: Stream, data: &[u8], carrier: Carrier) -> (Vec<Full>, bool) {
        let mut full = Vec::new();
        let mut cut = false;
        self.clients.retain(|c| {
            let mut s = c.queue.lock();
            if s.gone || s.cut {
                return false;
            }
            let keep = if s.has_room(data.len()) || (c.reader == Reader::Engine && carrier == Carrier::Shared) {
                s.push((stream, data.to_vec()));
                true
            } else if carrier == Carrier::Own && s.deadline.is_none_or(|d| Instant::now() < d) {
                full.push(Full { queue: c.queue.clone(), chunk: (stream, data.to_vec()) });
                return true;
            } else {
                s.cut = true;
                cut = true;
                false
            };
            drop(s);
            c.queue.changed.notify_all();
            keep
        });
        (full, cut)
    }
}

/// A reader with no room for a chunk on its process's own connection.
#[derive(Debug)]
pub struct Full {
    queue: Arc<Queue>,
    chunk: Chunk,
}

impl Full {
    /// Waits for room for the chunk, with the engine unlocked. A reader
    /// that goes takes nothing more. One still without room once its
    /// process is gone or past the deadline `Attached::abandon` set, or,
    /// with `stall`, after taking nothing for [`GRACE`], is cut: its
    /// stream ends after what is queued. Returns whether it was cut.
    pub fn wait(self, stall: bool) -> bool {
        let Full { queue, chunk } = self;
        let mut s = queue.lock();
        let (mut taken, mut since) = (s.taken, Instant::now());
        loop {
            if s.gone || s.cut {
                return false;
            }
            if s.has_room(chunk.1.len()) {
                s.push(chunk);
                drop(s);
                queue.changed.notify_all();
                return false;
            }
            let now = Instant::now();
            if s.taken != taken {
                (taken, since) = (s.taken, now);
            }
            let until = s.deadline.into_iter().chain(stall.then(|| since + GRACE)).min();
            if s.closed || until.is_some_and(|t| now >= t) {
                s.cut = true;
                drop(s);
                queue.changed.notify_all();
                return true;
            }
            s = match until {
                Some(t) => queue.changed.wait_timeout(s, t - now).unwrap_or_else(|e| e.into_inner()).0,
                None => queue.changed.wait(s).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(byte: u8, len: usize) -> Vec<u8> {
        vec![byte; len]
    }

    /// #135: output on the shared connection never waits. A client without
    /// room there is cut, so its stream ends after what was queued rather
    /// than going on with a hole; the engine's own readers lose nothing.
    #[test]
    fn a_full_client_on_the_shared_connection_is_cut_and_the_engines_readers_lose_nothing() {
        let mut attached = Attached::default();
        let client = attached.subscribe(Reader::Client);
        let engine = attached.subscribe(Reader::Engine);
        let size = 1 << 20;
        let sent = QUEUE_BYTES / size + 3;
        let mut cuts = 0;
        for i in 0..sent {
            let (full, cut) = attached.offer(Stream::Stdout, &chunk(i as u8, size), Carrier::Shared);
            assert!(full.is_empty(), "nothing waits on the shared connection");
            cuts += usize::from(cut);
        }
        assert_eq!(cuts, 1, "the client is cut once");
        attached.clear();
        let got: Vec<u8> = client.map(|(_, d)| d[0]).collect();
        assert_eq!(got, (0..(QUEUE_BYTES / size) as u8).collect::<Vec<u8>>(), "what fit, then the end");
        let got: Vec<u8> = engine.map(|(_, d)| d[0]).collect();
        assert_eq!(got, (0..sent as u8).collect::<Vec<u8>>(), "the engine's reader has it all");
    }

    /// Small chunks count by their bytes: many of them fit.
    #[test]
    fn the_queue_is_bounded_by_bytes_not_chunks() {
        let mut attached = Attached::default();
        let client = attached.subscribe(Reader::Client);
        for _ in 0..1000 {
            let (full, cut) = attached.offer(Stream::Stdout, b"line\n", Carrier::Shared);
            assert!(full.is_empty() && !cut);
        }
        attached.clear();
        assert_eq!(client.count(), 1000);
    }

    /// The reader going, or its process going, frees a waiting connection.
    #[test]
    fn a_waiter_is_freed_when_the_reader_or_the_process_goes() {
        for reader_goes in [true, false] {
            let mut attached = Attached::default();
            let client = attached.subscribe(Reader::Client);
            assert!(attached.offer(Stream::Stdout, &chunk(1, QUEUE_BYTES), Carrier::Own).0.is_empty());
            let (mut full, _) = attached.offer(Stream::Stdout, &chunk(2, 1), Carrier::Own);
            let full = full.pop().expect("no room");
            let waiter = std::thread::spawn(move || full.wait(false));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiter.is_finished());
            if reader_goes {
                drop(client);
                assert!(!waiter.join().unwrap(), "nothing to cut once the reader is gone");
            } else {
                attached.clear();
                assert!(waiter.join().unwrap(), "cut: its process is gone");
                assert_eq!(client.map(|(_, d)| d[0]).collect::<Vec<u8>>(), [1], "what was queued, then the end");
            }
        }
    }

    /// An agent that does not say when it reaps a process: a reader that
    /// takes nothing for `GRACE` is cut.
    #[test]
    fn without_word_of_the_reaping_a_reader_that_takes_nothing_is_cut_after_the_grace() {
        let mut attached = Attached::default();
        let client = attached.subscribe(Reader::Client);
        assert!(attached.offer(Stream::Stdout, &chunk(1, QUEUE_BYTES), Carrier::Own).0.is_empty());
        let (mut full, _) = attached.offer(Stream::Stdout, &chunk(2, 1), Carrier::Own);
        let started = Instant::now();
        assert!(full.pop().expect("no room").wait(true), "cut");
        assert!(started.elapsed() >= GRACE && started.elapsed() < GRACE * 2, "after {:?}", started.elapsed());
        assert_eq!(client.count(), 1);
    }
}
