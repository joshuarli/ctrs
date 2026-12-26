Prefix: CTRS
Next: 270

### CTRS-259 · P1 · Isolate guest-local named-volume overwrite costs

- **Area:** storage
- **Where:** docs/evidence/smol-studio-macos-m1-followup-2026-12-18.md §3.2
- **Problem:** The 1,000-file overwrite probe measured a 1.289 paired ratio on an ext4 named volume. The cost split between guest filesystem work, virtual block transport and APFS remains unknown.
- **Recommendation:** Use the truncation profile in the native performance roadmap. Trace guest ext4 allocation and virtio requests on a real build that rewrites existing files, then test coalescing only if it preserves truncation, ordering, Fsync and recovery. Compare the candidate with the same fleet build and durable SQLite transactions.
- **Fix with:** benchmark-checklist
- **Effort:** M

### CTRS-263 · P2 · Trim blocks that ext4 already marked as trimmed

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/trim.rs:152-167
- **Problem:** ext4 skips a block group it has flagged as trimmed, so FITRIM can leave `data.img` far larger than the used space with nothing left to discard. Writing large files into the free space, deleting them and running `fstrim` again returned the space to the Mac.
- **Recommendation:** Find how a flagged group still holds blocks in the sparse image, starting with discards that the virtio disk drops or that fail after the flag is set. Then clear the flags or retry those ranges. Test that the image shrinks to near the used space after a large delete.
- **Fix with:** root-cause
- **Effort:** S

### CTRS-267 · P2 · Decide whether record files are flushed to disk on every save

- **Area:** storage
- **Where:** crates/ctrs/src/daemon/mod.rs (`write_private`), crates/ctrs/src/daemon/engine.rs (`Engine::save`)
- **Problem:** `containers.json`, `volumes.json` and `networks.json` are renamed into place without a flush, unlike `images.json`. On ext4 mounted with `noauto_da_alloc`, the disk as a power cut would leave it had a `containers.json` of 0 bytes; with ext4's defaults it was whole. Containers keep their data then, but their list has to be repaired by hand.
- **Recommendation:** The owner decides, as every container start and exit saves. Measure a start with a full flush and, on macOS, with a barrier (`F_BARRIERFSYNC`), which keeps the order and costs less. Then flush the file before the rename and the directory after it.
- **Fix with:** benchmark-checklist
- **Effort:** S

### CTRS-268 · P4 · Delete the files of a container whose create was refused

- **Area:** storage
- **Where:** crates/ctrs/src/daemon/engine.rs (`Engine::create`, after `check`)
- **Problem:** A create refused because its working directory is a file in the image drops the container's record, but `containers/<id>` stays on the guest's disk until the agent's next start.
- **Recommendation:** Send the agent `Remove` for the ID when `check` fails, and test it with the agent stand-in of `crates/ctrs/tests/layer_collection.rs`.
- **Fix with:** none
- **Effort:** S
