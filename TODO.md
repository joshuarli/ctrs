Prefix: CTRS
Next: 260

### CTRS-259 · P1 · Isolate guest-local named-volume overwrite costs

- **Area:** storage
- **Where:** docs/evidence/smol-studio-macos-m1-followup-2026-12-18.md §3.2
- **Problem:** The 1,000-file overwrite probe measured a 1.289 paired ratio on an ext4 named volume. The cost split between guest filesystem work, virtual block transport and APFS remains unknown.
- **Recommendation:** Use the truncation profile in the native performance roadmap. Trace guest ext4 allocation and virtio requests on a real build that rewrites existing files, then test coalescing only if it preserves truncation, ordering, Fsync and recovery. Compare the candidate with the same fleet build and durable SQLite transactions.
- **Fix with:** benchmark-checklist
- **Effort:** M

### CTRS-248 · P3 · buildx --load from a docker-container builder fails after a long layer export

- **Area:** engine · build
- **Where:** image load path used by docker buildx --load (docker-container driver) on threadripper, ctrs release-772088ff
- **Problem:** On threadripper (load 100-190), `docker buildx build --builder <docker-container builder, cpu-quota 8 CPUs> --load` failed three times at the final step with `ERROR: no active session for <id>: context deadline exceeded` after `exporting layers` took 92 s, 340 s and 925 s (laputa-systems/stuff docker/musl build-graviola-native stage, about 3 GB; laputa-systems/asterinas osdk-final, about 4 GB), every build step having succeeded. The same osdk-final build with --load through the default ctrs builder on m1-max loaded normally. Whether the session expires in the buildx client or the load stream into ctrs stalls is not yet established.
- **Recommendation:** Reproduce with a multi-GB image through a docker-container builder on a Linux host, compare with Docker Engine on the same host, and fix the load path (or document the limit) so --load succeeds; acceptance: an e2e case loads a 4 GB image from a docker-container builder. An unqualified hypothesis is parked on branch `fix/ctrs-248-load-session`; see the [D2 checkpoint](docs/roadmap.md#d2-long-linux-buildx-load-checkpoint).
- **Fix with:** reference-parity
- **Effort:** M

### CTRS-150 · P4 · Client TLS diagnostics differ for macOS platform errors and direct non-TLS replies

- **Area:** client · registry
- **Where:** `crates/ctrs-image/src/http_client.rs` (`send`, `handshake`, `classify_tls`); `crates/ctrs/src/docker_client/registry_client.rs` (TLS error formatting)
- **Problem:** C12 matched Go for webpki-verified failures and proxied non-TLS replies, and CTRS-150 closed the direct non-TLS reply (a second handshake reads its first bytes). Some macOS platform-verifier failures (a name mismatch, a chain Security.framework rejects other than as `errSecNotTrusted`) still lack Go-compatible details. Only macOS can reproduce them, so they stay unproven and unfixed.
- **Recommendation:** When the owner's macOS laptop is connected, use smolith's verifier to match Docker's remaining platform errors. Keep the existing decision against a direct `h12tiny-tls-system` dependency.
- **Fix with:** reference-parity
- **Effort:** S
