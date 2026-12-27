Prefix: CTRS
Next: 280

### CTRS-259 · P1 · Isolate guest-local named-volume overwrite costs

- **Area:** storage
- **Where:** docs/evidence/smol-studio-macos-m1-followup-2026-12-18.md §3.2
- **Problem:** The 1,000-file overwrite probe measured a 1.289 paired ratio on an ext4 named volume. The cost split between guest filesystem work, virtual block transport and APFS remains unknown.
- **Recommendation:** Use the truncation profile in the native performance roadmap. Trace guest ext4 allocation and virtio requests on a real build that rewrites existing files, then test coalescing only if it preserves truncation, ordering, Fsync and recovery. Compare the candidate with the same fleet build and durable SQLite transactions.
- **Fix with:** benchmark-checklist
- **Effort:** M

### CTRS-263 · P2 · Confirm on a Mac that the disk image shrinks to the used space

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/trim.rs (`EVERY_GROUP`)
- **Problem:** ext4 marks a block group as trimmed once it is through it, so blocks freed in the group meanwhile were skipped by every later trim. The agent now trims every group again at most once an hour. That was shown on ext4 on a Linux loop device, not on `data.img` under Virtualization.framework, whose failed or dropped discards could also leave blocks in a marked group.
- **Recommendation:** Delete images and build caches on a Mac while a trim runs, wait for the log line `trim went over all`, and compare the image's size with the used space. Measure how long that trim takes on a large disk. Moving ext4's mark to before the group's discards, in a kernel patch, would close the gap at its source.
- **Fix with:** none
- **Effort:** S

### CTRS-270 · P3 · An image from a killed build stays under a made-up name

- **Area:** builds
- **Where:** crates/ctrs/src/daemon/mirror.rs (`push_repo`, `record_manifest`), crates/ctrs/src/daemon/builder.rs (`retag_pushed_names`, `discard_pushed`)
- **Problem:** What BuildKit pushes is recorded as an image named `b` and eight hex digits until the build ends. Only that build renames or drops it, so a daemon killed in between leaves the image, its layers and its name in `docker images`. Found by reading; not reproduced.
- **Recommendation:** Mark such records as temporary in the store and drop them when the daemon starts. Don't go by the name alone: a user's image may have one like it.
- **Fix with:** none
- **Effort:** S

### CTRS-271 · P4 · SIGTERM never reaches the agent

- **Area:** agent
- **Where:** crates/ctrs-init/src/linux/agent.rs (the signal set-up and its comment)
- **Problem:** The agent's comment says that SIGTERM or SIGINT stops it as `Shutdown` does. An agent that the Linux daemon started ignores both, so a daemon taking over from another waits its full five seconds before it kills the old agent.
- **Recommendation:** Decide which is meant. An agent that obeys would also end every container when a service manager or Ctrl-C signals the whole group. Then correct the comment or give the take-over a signal of its own.
- **Fix with:** none
- **Effort:** S

### CTRS-272 · P4 · A pulled layer is not checked against its diff ID

- **Area:** images
- **Where:** crates/ctrs-init/src/linux/layers.rs (unpacking)
- **Problem:** `docker load` checks the layers of a classic archive against the config. A pulled image and an OCI layout are checked only by the digests in their manifest. An image whose publisher put another diff ID in its config runs, where containerd refuses it.
- **Recommendation:** Hash the tar while it is unpacked, in the decoder's thread, and send the expected diff ID with the layer. Measure what the hash costs a pull first.
- **Fix with:** none
- **Effort:** M

### CTRS-273 · P4 · Many volumes or networks changed at once each wait for the disk

- **Area:** storage
- **Where:** crates/ctrs/src/daemon/volumes.rs, crates/ctrs/src/daemon/network.rs (`save`)
- **Problem:** Each change writes its record file and waits twice for the disk, with the list locked, so a listing waits too. Containers changed at the same time share one write (`Saves` in engine.rs); volumes and networks don't. With 5 ms for each flush, `docker volume prune` of 100 volumes took 1.1 seconds, and 17 ms before the files were flushed.
- **Recommendation:** Give both the same shared writes, with the list unlocked during one. A prune can remove all it found and save once.
- **Fix with:** none
- **Effort:** S

### CTRS-278 · P2 · `docker build --pull` keeps the base image that is here

- **Area:** build
- **Where:** crates/ctrs/src/daemon/mirror.rs (`find`), crates/ctrs/src/daemon/builder.rs (`Options::argv`), crates/ctrs/src/daemon/buildgrpc.rs (`plan_exports`)
- **Problem:** `--pull` has BuildKit ask the registry for a tag's digest again, and BuildKit asks the mirror first, which answers with the image that is here. A newer base image is never fetched, and nothing says so. Found by reading; not tried with BuildKit.
- **Recommendation:** Note `image-resolve-mode=pull` from the classic query and the solve's frontend attributes with the build's `Reading`. While only such builds run, answer a tag with 404, so that BuildKit goes on to the registry with the client's login; beside other builds, do so for images that were pulled and serve the ones only made here. First see with the real BuildKit that `docker build --pull` gives a changed tag's old image.
- **Fix with:** none
- **Effort:** M

### CTRS-279 · P2 · A local base image of a new registry is looked for in that registry

- **Area:** build
- **Where:** crates/ctrs/src/daemon/mirror.rs (`config`), crates/ctrs/src/daemon/builder.rs (`start_or_resume`)
- **Problem:** The builder's configuration names the registries that images here are from when it starts, and an idle builder is paused, not stopped. After `docker build -t ghcr.io/me/base .`, the first image of that registry, a build `FROM ghcr.io/me/base` goes to ghcr.io: it fails, or gets another image than the one here. Images of `localhost:5000` are never named. Found by reading; not tried with BuildKit.
- **Recommendation:** Keep the registries that the running builder was started with. When a build finds more here and no other build runs, start the builder again; beside another build, say which command does it. First see it with the real BuildKit.
- **Fix with:** none
- **Effort:** S
