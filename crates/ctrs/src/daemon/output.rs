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

/// Output an engine reader may have queued on the guest's shared
/// connection, which never waits. Beyond it the reader is cut.
pub const SHARED_ENGINE_BYTES: usize = 256 << 20;

/// How long a client that takes nothing can hold up a process's output
/// once the process has been reaped, or stopped, killed or removed. Docker
/// gives attached streams 2 s after an exit. Then its stream is cut.
pub const GRACE: Duration = Duration::from_secs(2);

/// How long after its process was reaped a client that keeps reading, but
/// slowly, can hold up the process's exit before its stream is cut.
pub const REAPED_CAP: Duration = Duration::from_secs(60);

/// Who reads a process's output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reader {
    /// A client of the API, which can stop reading at any time.
    Client,
    /// The engine, which reads to the end and must not lose output.
    Engine,
}

#[derive(Debug)]
struct State {
    reader: Reader,
    chunks: VecDeque<Chunk>,
    /// What `chunks` hold.
    bytes: usize,
    /// When the reader last took a chunk or wrote out part of one, or
    /// subscribed.
    taken: Instant,
    /// Nothing more will be queued: the process exited or is gone.
    closed: bool,
    /// The stream ended early: what is queued is read, then nothing more.
    cut: bool,
    /// Chunks offered on the own connection but not yet settled by Full::wait.
    waiting: usize,
    /// A close marked the first cut; one waiter reports it to the engine.
    close_cut: bool,
    /// The reader went away.
    gone: bool,
    /// The process was stopped, killed or removed: a client without room
    /// after this is cut.
    deadline: Option<Instant>,
    /// When the process was reaped.
    reaped: Option<Instant>,
}

impl State {
    fn new(reader: Reader, deadline: Option<Instant>, reaped: Option<Instant>) -> State {
        State { reader, chunks: VecDeque::new(), bytes: 0, taken: Instant::now(), closed: false, cut: false, waiting: 0, close_cut: false, gone: false, deadline, reaped }
    }

    fn has_room(&self, len: usize, limit: usize) -> bool {
        self.bytes == 0 || self.bytes + len <= limit
    }

    fn push(&mut self, chunk: Chunk) {
        self.bytes += chunk.1.len();
        self.chunks.push_back(chunk);
    }

    /// When a client without room is cut: at the deadline, or once its
    /// process was reaped, when it has taken nothing for [`GRACE`] or at
    /// [`REAPED_CAP`]. Never for the engine's own readers.
    fn cut_at(&self) -> Option<Instant> {
        if self.reader == Reader::Engine {
            return None;
        }
        let reaped = self.reaped.map(|r| (self.taken.max(r) + GRACE).min(r + REAPED_CAP));
        self.deadline.into_iter().chain(reaped).min()
    }
}

#[derive(Debug)]
struct Queue {
    state: Mutex<State>,
    changed: Condvar,
}

impl Queue {
    fn new(state: State) -> Arc<Queue> {
        Arc::new(Queue { state: Mutex::new(state), changed: Condvar::new() })
    }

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
        let mut state = State::new(Reader::Client, None, None);
        state.closed = true;
        Output(Queue::new(state))
    }

    /// The next chunk, waiting at most `wait` for it.
    pub fn recv_timeout(&self, wait: Duration) -> Result<Chunk, RecvTimeoutError> {
        self.recv_until(Some(Instant::now() + wait))
    }

    /// The reader has written out part of a chunk it took: it counts as
    /// taking output, though it has taken no chunk since.
    pub fn progress(&self) {
        self.0.lock().taken = Instant::now();
    }

    /// Whether the stream was cut, ending before its process's output did:
    /// the reader fell behind, or its process went while it had no room.
    pub fn cut(&self) -> bool {
        self.0.lock().cut
    }

    fn recv_until(&self, until: Option<Instant>) -> Result<Chunk, RecvTimeoutError> {
        let mut s = self.0.lock();
        loop {
            if let Some(chunk) = s.chunks.pop_front() {
                s.bytes -= chunk.1.len();
                s.taken = Instant::now();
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
        self.queue.change(|s| {
            // Closing and marking any lost waiting chunk must be atomic:
            // the API pump can observe EOF before that waiter runs again.
            if s.waiting != 0 && !s.gone && !s.cut {
                s.cut = true;
                s.close_cut = true;
            }
            s.closed = true;
        });
    }
}

/// The readers attached to a process's output.
#[derive(Debug, Default)]
pub struct Attached {
    clients: Vec<Client>,
    deadline: Option<Instant>,
    reaped: Option<Instant>,
}

impl Attached {
    pub fn subscribe(&mut self, reader: Reader) -> Output {
        let queue = Queue::new(State::new(reader, self.deadline, self.reaped));
        self.clients.push(Client { queue: queue.clone(), reader });
        Output(queue)
    }

    /// Ends every reader's stream after what is queued for it.
    pub fn clear(&mut self) {
        self.clients.clear();
    }

    /// The process was stopped, killed or removed: from `at` on, a client
    /// without room is cut rather than waited for.
    pub fn abandon(&mut self, at: Instant) {
        let at = self.deadline.map_or(at, |d| d.min(at));
        self.deadline = Some(at);
        for c in &self.clients {
            c.queue.change(|s| s.deadline = Some(at));
        }
    }

    /// The agent reaped the process at `at`.
    pub fn reaped(&mut self, at: Instant) {
        let at = *self.reaped.get_or_insert(at);
        for c in &self.clients {
            c.queue.change(|s| s.reaped = Some(at));
        }
    }

    /// The process starts again: what `abandon` and `reaped` said of the
    /// last run no longer holds.
    pub fn rearm(&mut self) {
        (self.deadline, self.reaped) = (None, None);
        for c in &self.clients {
            c.queue.change(|s| (s.deadline, s.reaped) = (None, None));
        }
    }

    /// Queues a chunk for every reader with room. Returns the readers that
    /// have none on the process's own connection, which the caller waits
    /// for with the engine unlocked, and whether a reader was cut. Output on
    /// the shared connection never waits: there a client without room is
    /// cut, and an engine reader once it holds [`SHARED_ENGINE_BYTES`].
    pub fn offer(&mut self, stream: Stream, data: &[u8], carrier: Carrier) -> (Vec<Full>, bool) {
        let mut full = Vec::new();
        let mut cut = false;
        self.clients.retain(|c| {
            let mut s = c.queue.lock();
            if s.gone || s.cut {
                return false;
            }
            let limit = if (c.reader, carrier) == (Reader::Engine, Carrier::Shared) { SHARED_ENGINE_BYTES } else { QUEUE_BYTES };
            let keep = if s.has_room(data.len(), limit) {
                s.push((stream, data.to_vec()));
                true
            } else if carrier == Carrier::Own && s.cut_at().is_none_or(|t| Instant::now() < t) {
                s.waiting += 1;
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
    /// process is gone, or a client past the time `State::cut_at` gives,
    /// is cut: its stream ends after what is queued. Returns whether it was.
    pub fn wait(self) -> bool {
        let Full { queue, chunk } = self;
        let mut s = queue.lock();
        loop {
            if s.gone || s.cut {
                s.waiting -= 1;
                return !s.gone && std::mem::take(&mut s.close_cut);
            }
            if !s.closed && s.has_room(chunk.1.len(), QUEUE_BYTES) {
                s.waiting -= 1;
                s.push(chunk);
                drop(s);
                queue.changed.notify_all();
                return false;
            }
            let now = Instant::now();
            let until = s.cut_at();
            if s.closed || until.is_some_and(|t| now >= t) {
                s.waiting -= 1;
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

    /// Fills a reader's queue on its own connection and returns the next
    /// chunk's wait.
    fn filled(attached: &mut Attached) -> Full {
        assert!(attached.offer(Stream::Stdout, &chunk(1, QUEUE_BYTES), Carrier::Own).0.is_empty());
        let (mut full, cut) = attached.offer(Stream::Stdout, &chunk(2, 1), Carrier::Own);
        assert!(!cut);
        full.pop().expect("no room")
    }

    /// #135: output on the shared connection never waits. A client without
    /// room there is cut, so its stream ends after what was queued rather
    /// than going on with a hole, and says it was cut; the engine's own
    /// readers lose nothing.
    #[test]
    fn a_full_client_on_the_shared_connection_is_cut_and_the_engines_readers_lose_nothing() {
        let mut attached = Attached::default();
        let mut client = attached.subscribe(Reader::Client);
        let mut engine = attached.subscribe(Reader::Engine);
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
        let got: Vec<u8> = client.by_ref().map(|(_, d)| d[0]).collect();
        assert_eq!(got, (0..(QUEUE_BYTES / size) as u8).collect::<Vec<u8>>(), "what fit, then the end");
        assert!(client.cut(), "the client's stream says it was cut");
        let got: Vec<u8> = engine.by_ref().map(|(_, d)| d[0]).collect();
        assert_eq!(got, (0..sent as u8).collect::<Vec<u8>>(), "the engine's reader has it all");
        assert!(!engine.cut());
    }

    /// #135: an engine reader on the shared connection is queued up to
    /// `SHARED_ENGINE_BYTES`, then cut, and says so.
    #[test]
    fn an_engine_reader_on_the_shared_connection_is_cut_past_its_bound() {
        let mut attached = Attached::default();
        let engine = attached.subscribe(Reader::Engine);
        attached.clients[0].queue.lock().bytes = SHARED_ENGINE_BYTES;
        let (full, cut) = attached.offer(Stream::Stdout, b"x", Carrier::Shared);
        assert!(full.is_empty() && cut);
        assert!(engine.cut());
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
            let mut client = attached.subscribe(Reader::Client);
            let full = filled(&mut attached);
            let waiter = std::thread::spawn(move || full.wait());
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiter.is_finished());
            if reader_goes {
                drop(client);
                assert!(!waiter.join().unwrap(), "nothing to cut once the reader is gone");
            } else {
                attached.clear();
                assert!(waiter.join().unwrap(), "cut: its process is gone");
                assert_eq!(client.by_ref().map(|(_, d)| d[0]).collect::<Vec<u8>>(), [1], "what was queued, then the end");
                assert!(client.cut());
            }
        }
    }

    /// #135: a chunk waiting for room when its process's readers are ended
    /// is not queued for a reader that has finished, which is cut instead.
    #[test]
    fn a_waiting_chunk_goes_to_no_ended_reader() {
        let mut attached = Attached::default();
        let mut client = attached.subscribe(Reader::Client);
        let full = filled(&mut attached);
        assert_eq!(client.next().map(|(_, d)| d[0]), Some(1), "room now");
        attached.clear();
        assert!(full.wait(), "cut: its process is gone");
        assert!(client.next().is_none() && client.cut());
    }

    /// #135: after the reaping, a client that keeps taking output, however
    /// slowly, is not cut, until `REAPED_CAP`; one that takes nothing for
    /// `GRACE` is.
    #[test]
    fn after_the_reaping_only_a_client_that_takes_nothing_for_the_grace_is_cut() {
        let mut attached = Attached::default();
        let mut slow = attached.subscribe(Reader::Client);
        let size = 1 << 20;
        for i in 0..(QUEUE_BYTES / size) as u8 {
            assert!(attached.offer(Stream::Stdout, &chunk(i, size), Carrier::Own).0.is_empty());
        }
        attached.reaped(Instant::now());
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            for (_, d) in slow.by_ref() {
                got.push(d[0]);
                std::thread::sleep(GRACE / 5);
            }
            (got, slow.cut())
        });
        let more = (QUEUE_BYTES / size) as u8 + 4;
        for i in (QUEUE_BYTES / size) as u8..more {
            let (full, cut) = attached.offer(Stream::Stdout, &chunk(i, size), Carrier::Own);
            assert!(!cut);
            for f in full {
                assert!(!f.wait(), "a client that keeps reading is not cut");
            }
        }
        attached.clear();
        let (got, cut) = reader.join().unwrap();
        assert_eq!(got, (0..more).collect::<Vec<u8>>());
        assert!(!cut);

        let reaped = Instant::now() - REAPED_CAP + Duration::from_secs(1);
        let mut state = State::new(Reader::Client, None, Some(reaped));
        state.taken = Instant::now();
        assert_eq!(state.cut_at(), Some(reaped + REAPED_CAP), "however recently it read, at the cap");
        state.taken = reaped - Duration::from_secs(5);
        assert_eq!(state.cut_at(), Some(reaped + GRACE), "having read nothing since the reaping, after the grace");
    }

    /// #135: the engine's own readers on their own connection wait for
    /// room however long they take: no deadline or reaping cuts them.
    #[test]
    fn an_engine_reader_is_waited_for_past_any_deadline() {
        let mut attached = Attached::default();
        let mut engine = attached.subscribe(Reader::Engine);
        let full = filled(&mut attached);
        attached.abandon(Instant::now());
        attached.reaped(Instant::now());
        let waiter = std::thread::spawn(move || full.wait());
        std::thread::sleep(GRACE + Duration::from_millis(300));
        assert!(!waiter.is_finished(), "still waiting for the engine's reader");
        assert_eq!(engine.next().map(|(_, d)| d[0]), Some(1));
        assert!(!waiter.join().unwrap(), "not cut");
        attached.clear();
        assert_eq!(engine.by_ref().map(|(_, d)| d[0]).collect::<Vec<u8>>(), [2]);
        assert!(!engine.cut());
    }

    /// #135: a container's readers live across its runs. What a stop or
    /// the reaping said of one run does not cut a reader of the next.
    #[test]
    fn a_new_run_is_not_abandoned_by_the_last() {
        let mut attached = Attached::default();
        attached.abandon(Instant::now());
        attached.reaped(Instant::now());
        attached.clear();
        let early = attached.subscribe(Reader::Client);
        attached.rearm();
        let late = attached.subscribe(Reader::Client);
        let (mut full, cut) = {
            assert!(attached.offer(Stream::Stdout, &chunk(1, QUEUE_BYTES), Carrier::Own).0.is_empty());
            attached.offer(Stream::Stdout, &chunk(2, 1), Carrier::Own)
        };
        assert!(!cut, "neither reader is cut");
        assert_eq!(full.len(), 2, "both are waited for");
        for queue in [&early.0, &late.0] {
            assert_eq!(queue.lock().cut_at(), None);
        }
        full.clear();
    }

    /// CTRS-261: the API reader can drain and observe EOF before the
    /// waiting connection runs again. The cut must already be visible.
    #[test]
    fn clearing_a_waiting_chunk_reports_cut_before_the_waiter_runs() {
        let mut attached = Attached::default();
        let mut client = attached.subscribe(Reader::Client);
        let mut unaffected = attached.subscribe(Reader::Engine);
        let (full, cut) = attached.offer(Stream::Stdout, &chunk(1, QUEUE_BYTES), Carrier::Own);
        assert!(full.is_empty() && !cut);
        assert_eq!(unaffected.next().map(|(_, d)| d[0]), Some(1));
        let (mut full, cut) = attached.offer(Stream::Stdout, b"x", Carrier::Own);
        assert_eq!(full.len(), 1);
        assert!(!cut);
        let waiting = full.pop().unwrap();
        attached.clear();

        // Deliberately don't call wait until after the API pump would
        // have consumed EOF and checked cut.
        assert_eq!(client.next().map(|(_, d)| d[0]), Some(1));
        assert!(client.next().is_none() && client.cut(), "cut must precede EOF");
        assert_eq!(unaffected.next().map(|(_, d)| d), Some(b"x".to_vec()));
        assert!(unaffected.next().is_none() && !unaffected.cut(), "normal EOF is not a cut");
        assert!(waiting.wait(), "cut is still reported to the connection");
    }

    /// A previous shared-connection cut has already been reported by offer.
    #[test]
    fn clearing_does_not_report_a_cut_twice() {
        let mut attached = Attached::default();
        let mut client = attached.subscribe(Reader::Client);
        let waiting = filled(&mut attached);
        let (full, cut) = attached.offer(Stream::Stdout, b"x", Carrier::Shared);
        assert!(full.is_empty() && cut);
        attached.clear();
        assert_eq!(client.by_ref().map(|(_, d)| d[0]).collect::<Vec<_>>(), [1]);
        assert!(client.cut());
        assert!(!waiting.wait(), "already reported by offer");
    }
}
