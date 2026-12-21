Prefix: CTRS
Next: 262

### CTRS-259 · P1 · Isolate guest-local named-volume overwrite costs

- **Area:** storage
- **Where:** docs/evidence/smol-studio-macos-m1-followup-2026-12-18.md §3.2
- **Problem:** The 1,000-file overwrite probe measured a 1.289 paired ratio on an ext4 named volume. The cost split between guest filesystem work, virtual block transport and APFS remains unknown.
- **Recommendation:** Use the truncation profile in the native performance roadmap. Trace guest ext4 allocation and virtio requests on a real build that rewrites existing files, then test coalescing only if it preserves truncation, ordering, Fsync and recovery. Compare the candidate with the same fleet build and durable SQLite transactions.
- **Fix with:** benchmark-checklist
- **Effort:** M

### CTRS-260 · P2 · Stop the agent signalling a reaped process ID

- **Area:** agent
- **Where:** crates/ctrs-init/src/linux/agent.rs Kill handler (about lines 935-939)
- **Problem:** The agent's Kill handler signals p.run.pid even after that process has been reaped, while its exit report still waits behind slow output; the comment there says "have not reaped". In host-process mode on Linux the PID belongs to the host and may already be reused by an unrelated process, which would then receive the signal. Found in the review of ctrs#135.
- **Recommendation:** Record the reaping in the process entry when Reaped is sent and make Kill a no-op (or report success) for a reaped process. Add a test that kills a process whose exit report is held back by a stalled output reader and checks that no signal is sent.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-261 · P3 · Decide the cut of a waiting chunk under the output lock

- **Area:** daemon
- **Where:** crates/ctrs/src/daemon/output.rs Full::wait and clear(); api.rs pump end
- **Problem:** After clear() wakes both a waiting writer and the reader, the reader can drain the queue, see it closed and check rx.cut() before the waiter thread runs; the waiter then sets cut and drops its chunk, so that output is lost without an error frame. Very unlikely (the reader must write up to 4 MiB first) and limited to rm -f, kill or a lost VM. Found in the review of ctrs#135.
- **Recommendation:** In clear(), mark every reader that has a chunk waiting as cut while holding the lock, so the reader sees the cut before it can see the queue closed. Add a test that forces the reader to finish before the waiter thread runs.
- **Fix with:** root-cause
- **Effort:** S

