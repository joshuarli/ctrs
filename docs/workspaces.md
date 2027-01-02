# Staging a workspace

`ctrs workspace` copies a host directory into a guest volume, and moves
changes either way when asked. Containers work on the guest's own disk, so
files they open use no host descriptors.

```sh
volume=$(ctrs workspace import alpine ./src) || exit 1
ctrs run --rm --network none -v "$volume:/src" -v build-cache:/cache alpine sh -c 'echo built > /src/out'
ctrs workspace apply alpine "$volume" ./src     # guest changes to the host
ctrs workspace update alpine "$volume" ./src    # host changes to the guest
ctrs workspace export alpine "$volume" ./all.tar
ctrs workspace rm "$volume"
```

The image must be local. It supplies the container that holds the mount.
`update` runs `rm` and `rmdir` from it, as root without a network, when
host files were removed. No other command starts a program from it. Choose a
trusted image that declares no volumes. `ctrs run` is still the external
Docker CLI, and no Docker context is changed.

## What crosses

Import sends everything under the directory, including ignored files and
secrets. Keep caches in an ordinary named volume, one per trust domain,
outside the staged tree.

`update` and `apply` compare both sides with the content they last agreed
on. They send file contents, the nine permission bits, directories, symbolic
links and removals, and print the number of changed paths. Owners, times,
set-ID bits, extended attributes and hard links between files do not cross.
Both sides are read and hashed in full. Only changed files are sent to the
guest. `apply` reads the guest twice, and writes only changed files.

A transfer is refused as a whole, before any file of either side changes, when

- a path changed differently on both sides, or a directory removed on one
  side has changes on the other
- a file became a directory or the reverse, or a device or pipe changed
- a container using the volume is running, or the volume changes while it is read.

To resolve a conflict make the path equal on both sides, or put one side
back. `export` shows the guest's copy without touching the tree.

`apply` treats the guest as untrusted. It also refuses changes inside
`.git`, which can make Git run commands on the host, symbolic links that
leave the directory (one that passes through a link the host already has can), and on macOS names that differ only in case. Run Git on
the host. Other files a build runs, such as a Makefile, are written as the
guest left them, so review them as you would a patch.

## Large dependencies

Each command reads the whole workspace, so keep dependencies that do not
change out of it. Import them once and mount that volume read-only beside the
source:

```sh
deps=$(ctrs workspace import node:26 ./offline-store) || exit 1
ctrs run --rm --network none -v "$volume:/src" -v "$deps:/deps:ro" -v build-cache:/cache node:26 sh /src/build
```

In one web build this made staging faster than a live bind. With the
dependencies inside the workspace it was about five times slower. See
[the measurements](evidence/workspace-fds.md#real-builds).

## Interruption

Nothing is copied when a container or the engine stops. An interrupted
`update` or `apply` may leave some paths transferred. Run the same command
again to finish it. That includes an `update` that failed because the guest's
disk was full, once there is space. An `update` killed while the engine was writing a file
can report that path as changed on both sides. Import a new volume then.

Each replaced host file is moved aside and compared again, so an edit made
after the comparison is put back and reported. An editor that keeps writing
to a file it opened earlier is not detected. Should a kill leave such an edit in
`.ctrs-ws-*.partial`, the next `apply` names the file and stops.

The agreed content is recorded in `workspaces/` under the ctrs state
directory, readable only by you. `workspace rm` removes it with the volume.
`docker volume rm` leaves the record, which is then safe to delete.
An interrupted import can leave a volume labelled `io.ctrs.workspace=1` and a
stopped container. An interrupted export can leave `.ctrs-*.partial`.

## Verification

`tests/workspace.xsh` runs every command against an engine, kills transfers
part way and finishes them. It needs an engine, so CI does not run it. The
comparison, refusal and host publication rules have ordinary unit tests.
