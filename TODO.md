Prefix: CTRS
Next: 283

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

### CTRS-272 · P4 · A pulled layer is not checked against its diff ID

- **Area:** images
- **Where:** crates/ctrs-init/src/linux/layers.rs (unpacking)
- **Problem:** `docker load` checks the layers of a classic archive against the config. A pulled image and an OCI layout are checked only by the digests in their manifest. An image whose publisher put another diff ID in its config runs, where containerd refuses it.
- **Cost:** On x86 with SHA instructions, hashing the tar takes about 30% as long as decoding it from gzip (300 MB: 540 ms decoded, 690 ms decoded and hashed). Every pull would pay that in CPU time; in a thread of its own it need not take longer.
- **Recommendation:** Decide first whether refusing such an image is worth that. If so, hash the tar between the decoder and the untar, and have the guest answer with the diff ID: a layer is unpacked while it downloads, before the engine has the config to compare with. A layer unpacked earlier needs its diff ID kept beside it.
- **Fix with:** none
- **Effort:** M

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

### CTRS-281 · P3 · The engine reports no containerd image store

- **Area:** build
- **Where:** crates/ctrs/src/daemon/api.rs (`info`)
- **Problem:** `docker info --format '{{.DriverStatus}}'` prints `[]`, where Docker's containerd store has `[[driver-type io.containerd.snapshotter.v1]]`. Crabc's CI looks for it before it relies on image ids that are manifest digests, which ctrs has. buildx goes by it too: it refuses `--load` of several platforms or attestations from its docker-container driver, although `docker load` has kept such an image whole since CTRS-33.
- **Recommendation:** Report it, once builds of several platforms, with attestations and with `--output type=oci` have been run with the real buildx and BuildKit on both drivers: buildx asks a containerd store for more than it asks ctrs now.
- **Fix with:** none
- **Effort:** S

### CTRS-282 · P4 · A container on several networks has one address in /etc/hosts

- **Area:** network
- **Where:** crates/ctrs-init/src/linux/container.rs (`write_etc_files`)
- **Problem:** Docker adds a line with the container's name for each network it is on, at the start and at `docker network connect`, and takes it out at a disconnect (moby `Endpoint.sbJoin`, `addHostsEntries`). In ctrs the file has the first network's address alone, so `hostname -i` gives one address, and a program that listens on all addresses of its own name is not reached over the others.
- **Recommendation:** Write a line for each extra interface as it is set up, and change the file in place at a connect and disconnect, as it is bind-mounted. Leave a file alone that the container has changed.
- **Fix with:** none
- **Effort:** S
