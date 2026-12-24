Prefix: CTRS
Next: 265

### CTRS-262 · P1 · Free unpacked layers when an image is deleted

- **Area:** storage
- **Where:** crates/ctrs/src/daemon/engine.rs:1599-1609 (the only `retain_layers` call); crates/ctrs-init/src/linux/layers.rs `retain`
- **Problem:** Unpacked layers are collected only when the engine boots its VM or agent. An engine with a running container never sleeps, so `docker rmi` and `docker image prune` free no disk until a restart. On 2026-12-24, after deleting 83 images from a Mac engine with 8 left, `layers/` still held 89 GB of 93 GB used; a Linux host with 36 images left held 189 GB. `system df` shows the space as 0% reclaimable.
- **Recommendation:** Collect layers after an image delete or prune too. A pull unpacks layers before its image record exists, and `retain` deletes every `.tmp-` unpack, so the live collector must spare layers and unpacks held by a pull, load, build or container create, for example through the leases that protect blobs (CTRS-54). Test that deleting an image frees its unshared layers while another container runs, and that a concurrent pull of the same layers still succeeds.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-263 · P2 · Trim blocks that ext4 already marked as trimmed

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/trim.rs:152-167
- **Problem:** ext4 skips a block group it has flagged as trimmed, so FITRIM can leave `data.img` far larger than the used space with nothing left to discard. Writing large files into the free space, deleting them and running `fstrim` again returned the space to the Mac.
- **Recommendation:** Find how a flagged group still holds blocks in the sparse image, starting with discards that the virtio disk drops or that fail after the flag is set. Then clear the flags or retry those ranges. Test that the image shrinks to near the used space after a large delete.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-264 · P2 · Report volume data that a removal leaves behind

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/container.rs `remove_volume`; crates/ctrs/src/daemon/engine.rs `forget_volume`
- **Problem:** `volume rm` forgets the volume first and then ignores the agent's deletion error, and `RemoveVolume` has no reply. Nothing later looks for data without a record. A Linux host held a 68.8 GB directory under `volumes/` that `docker volume ls` does not list; how it was orphaned is unknown.
- **Recommendation:** Log a failed deletion and list unregistered volume directories in `ctrs engine status` and `system df`. Never delete them automatically, since they may hold user data.
- **Fix with:** root-cause
- **Effort:** S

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

