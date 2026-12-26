Prefix: CTRS
Next: 266

### CTRS-259 · P1 · Isolate guest-local named-volume overwrite costs

- **Area:** storage
- **Where:** docs/evidence/smol-studio-macos-m1-followup-2026-12-18.md §3.2
- **Problem:** The 1,000-file overwrite probe measured a 1.289 paired ratio on an ext4 named volume. The cost split between guest filesystem work, virtual block transport and APFS remains unknown.
- **Recommendation:** Use the truncation profile in the native performance roadmap. Trace guest ext4 allocation and virtio requests on a real build that rewrites existing files, then test coalescing only if it preserves truncation, ordering, Fsync and recovery. Compare the candidate with the same fleet build and durable SQLite transactions.
- **Fix with:** benchmark-checklist
- **Effort:** M

### CTRS-265 · P1 · Refuse agent data that another data directory's engine owns

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/mod.rs `host_dirs`; crates/ctrs/src/daemon/engine.rs `Engine::vm`
- **Problem:** On a Linux host the containers, layers and volumes are always under `/var/lib/ctrs`, and the records are under `CTRS_DATA_DIR`. An engine started with another data directory deletes every container and layer it has no record of, which is all of the first engine's, and a volume it removes by the same name loses the first engine's data. The OpenRC service and `sudo ctrs daemon` use different data directories.
- **Recommendation:** Record in `/var/lib/ctrs` which records it belongs to, and refuse to start the agent for others, before anything is deleted, with a message that names both directories and the way back.
- **Acceptance:** Two real daemons with different data directories over one `/var/lib/ctrs`: the second is refused and deletes nothing, and the first then starts its container and reads its file and its volume.
- **Fix with:** root-cause
- **Effort:** M

### CTRS-263 · P2 · Trim blocks that ext4 already marked as trimmed

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/trim.rs:152-167
- **Problem:** ext4 skips a block group it has flagged as trimmed, so FITRIM can leave `data.img` far larger than the used space with nothing left to discard. Writing large files into the free space, deleting them and running `fstrim` again returned the space to the Mac.
- **Recommendation:** Find how a flagged group still holds blocks in the sparse image, starting with discards that the virtio disk drops or that fail after the flag is set. Then clear the flags or retry those ranges. Test that the image shrinks to near the used space after a large delete.
- **Fix with:** root-cause
- **Effort:** S

