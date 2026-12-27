Prefix: CTRS
Next: 285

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

### CTRS-283 · P3 · A stopped container's files may not be on the disk yet when `docker stop` answers

- **Area:** storage
- **Where:** crates/ctrs-init/src/linux/agent.rs (`Exited`, then `container::teardown`), crates/ctrs-init/src/linux/sys.rs (`umount_apart`)
- **Problem:** The agent tells of an exit before it unmounts the container's root, and the last unmount is what saves the files. With 1.5 GB just written, `docker stop` took 0.003 s and left 1.3 to 1.5 GB unsaved. In Docker the unmount comes first: moby's `handleContainerExit` (daemon/monitor.go) calls `Cleanup`, which unmounts, before `SetStopped`, which `docker stop`, `wait` and `run` wait for. So there all that a container wrote, its volumes on the same disk too, survives a loss of power right after. Here the last writes of a program that did not sync can be lost, for as long as the disk takes to write them.
- **Cost:** The last unmount writes out all that is unsaved on the disk, of every container. Each `docker run` and `docker stop` would wait for that beside a container that writes much.
- **Recommendation:** Decide first whether that is worth it. If so, tell of the exit once the child that holds the last references has ended. `syncfs` can't save one container's files alone, it takes the whole disk too; that would need an `fsync` of each file.
- **Fix with:** none
- **Effort:** M

### CTRS-284 · P2 · 32-bit programs crash on a Linux host

- **Area:** security
- **Where:** crates/ctrs-init/src/linux/seccomp.rs (`head`), docs/security.md ("Only the native architecture's syscalls run")
- **Problem:** Every filter, `--privileged`'s too, answers EPERM to each syscall of another architecture. That was made for the VM, whose processor has no 32-bit mode. On an amd64 Linux host a 32-bit program can make no syscall, not even the one that ends it, and dies with SIGSEGV (exit code 139, no message), where Docker runs it: `linux/386` images, SteamCMD and the game servers made with it, 32-bit Wine. The same goes for `linux/arm/v7` images on an arm64 host whose processor runs them. The create warns of no mismatch, as an amd64 host is taken to run 386 images.
- **Cost:** The default filter needs the denied syscalls by their numbers there too, i386 and arm. An i386 program can make sockets through `socketcall`, whose arguments a filter can't read, so the refusals of vsock and AF_ALG don't hold for it. Docker accepts that and says so in its profile. Refusing the call would break the network of programs with an older glibc.
- **Recommendation:** Decide first whether 32-bit programs are to run on Linux hosts. If so, only there, never in the VM. If not, refuse such an image at the create with a reason.
- **Fix with:** none
- **Effort:** M
