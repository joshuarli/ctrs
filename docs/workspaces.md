# Staging a workspace

`ctrs workspace` uses the local ctrs socket and an already present Linux
image to mount a volume in a stopped transfer container. No process from
that image runs. Choose a trusted image without declared volumes or paths
overlapping `/workspace`. Use a trusted, quiescent source tree and a
private output directory. Everything under the source is sent, including
ignored files and secrets. No Docker context is changed.

```sh
volume=$(ctrs workspace import alpine ./src) || exit 1
ctrs run --rm --network none -v "$volume:/src:ro" -v build-cache:/cache alpine ls /src
ctrs workspace export alpine "$volume" ./result.tar
```

Use a fresh ordinary named volume for each independent cache trust domain.
Keep caches outside the staged tree. Mount the workspace read-write only
when changes should persist in the guest. Stop writers before exporting.
The example's image must exist locally. The external Docker CLI still
handles `ctrs run`.

Import creates a new local volume and prints its name on success. The
transfer streams through the container archive API. The CLI rejects driver
options, including bind-backed volumes. Export streams a full tar with a
`workspace/` root to a private temporary file and links it into place only
if the output name is unused. It never extracts guest-controlled names
on the host. Treat the archive as untrusted. Neither command synchronizes
in the background, and stopping a VM does not copy anything back.

This first implementation needs a new volume for each import. It cannot
merge changes or detect active writers. After interruption inspect stopped
containers and volumes labelled `io.ctrs.workspace=1` before removing
anything. Failed exports leave the guest volume intact. A killed client
can leave a hidden `.ctrs-*.partial` file. Normal Docker volume removal
and pruning rules apply. Keep a separate backup of important work.
