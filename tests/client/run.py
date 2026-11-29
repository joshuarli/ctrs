#!/usr/bin/env python3
"""Four-cell runner for the native client slice (C1).

    tests/client/run.py --reference unix:///tmp/ref.sock --ctrs unix://$CTRS_SOCKET \
        [--docker /opt/homebrew/bin/docker] [--client target/debug/ctrs] [--out DIR] \
        [--registry HOST:PORT --registry-reset CMD [--tls-registry HOST:PORT]] \
        [--env KEY=VALUE]... [--client-env KEY=VALUE]... [--path DIR]... \
        [--group c1|c3|c4|c7|c8|c9|c10|c12|all] [--select REGEX]

Every case runs four times: the pinned Docker CLI and `ctrs client`, each
against the reference engine and the ctrs engine. Both engines get the same
small state first, made by the Docker CLI (the oracle), never by the client
under test. Cells, as docs/roadmap.md defines them:

  reference    Docker CLI x reference engine: the expected behavior.
  engine       Docker CLI x ctrs: compared with `reference`.
  client       ctrs client x reference: compared with `reference`.
  integrated   ctrs client x ctrs: compared with `engine` (the clients agree)
               and passes only when `engine` also matched `reference`.

Comparison is on exit status, stdout and stderr. Declared normalizations,
and nothing else: the client's name in usage and help text (`docker` reads
as `ctrs client`); relative times ("3 minutes ago", "Up 2 hours") and the
column padding they change; containerd's temporary mount names; the
addresses Go's fmt prints for pointers inside structs; across
engines also object IDs and absolute timestamps (event `time` fields
included). Per case, and declared in cases(): a client section that is the
client's own identity is left out ("server" part); rows Docker orders by Go
map iteration compare as a multiset, and so do the items of a line that
lists a Go map's keys (`info`'s Runtimes); output that prints the engine's own
identity (version, kernel, OS) is not compared across engines, so its
integrated cell is the clients' agreement on the ctrs engine. Results go to
DIR/results.tsv with every raw output beside it. Docker's CLI must be the
pinned 29.10.0; the runner refuses another. Scratch goes under TMPDIR, else
the checkout's .work/tmp (tests/client/scratch.py); each cell's TMPDIR is a
short name for a directory there, so plugin sockets fit macOS's limit.

Lane C3 cases (container lifecycle, streams, terminals and copies) are
tests/client/stream_cases.py's, which documents their fields. `--group`
runs one lane's cases; `--select` (or `--case`) those whose name matches
a regular expression.

Lane C4 cases (c4_cases) mutate state, so each cell gets the same start:
`setup` commands run by the Docker CLI before every cell and `cleanup`
after it; `once` runs once per engine before the case's cells (for event
windows both clients then read). `probes` are Docker CLI commands run
after the cell whose output is compared like the command's own, so a
case compares the command's effect and not only its words. A case may
feed stdin, start each cell from its own config.json and compare the
config.json the cell leaves, and compare tar archives (files the case
writes, or stdout) by member name, type, mode, owner, size and content
hash, without times. `{tmp}` in arguments is the cell's scratch
directory, `{fixtures}` tests/client/fixtures, `{registry}` the throwaway
registry. `ids` cases also normalize object IDs within one engine, for
IDs a cell makes afresh (an import's image, an anonymous volume), and
C4's `ids` cases absolute timestamps too (`times`);
`sizes` cases read byte sizes as <size> between the clients on one
engine, for an imported image whose size varies with the creation time
its config records; across engines sizes stay compared.
Lane C7 cases (c7_cases) use the same fields for container prune, search
(one live Docker Hub query per cell), pruneFilters and the config.json
formats. Every cell's PATH is the stub helper directory and the system
directories only; helpers named docker-credential-* resolve only from the
stubs, and a real helper on that PATH stops the run, so no case can reach
the owner's keychain.
Lane C10 cases (c10_cases) run `manifest` against `--registry` and a TLS
registry, `--tls-registry`, refilled with fixed images before every
cell; `--registry-reset` must empty both.
Lane C8 cases (c8_cases) print whole structs and `json` of engine objects
through Docker's Go types, `image inspect --platform`, and `-D` and `-l`
log lines, whose clock reads as <time> (`times`).
Lane C9 cases (c9_cases) call methods of Docker's Go types, name the
types errors report, and read config.json keys as Go matches them.
Lane C12 cases (c12_cases) read config.json's detachKeys on a terminal
in attach, start, exec and run.

Endpoints may be unix://, tcp:// or ssh:// hosts (lane C13). `--env`
adds a variable to every process the run starts, the setup and probes
included (DOCKER_TLS_VERIFY and DOCKER_CERT_PATH for a TLS endpoint);
`--client-env` adds one to the ctrs client cells only, after `--env`
(such as which remote `docker` an ssh wrapper logs in to); `--path`
puts a directory first on every PATH after the stub helpers (such as an
`ssh` wrapper that names a private ssh configuration). With
DOCKER_CERT_PATH set, the c1ctx context the cases may name carries that
directory's ca.pem, cert.pem and key.pem as its TLS material.
"""

import argparse
import base64
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import time
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path

import scratch
import stream_cases

PINNED_DOCKER = "29.10.0"
IMAGE = "alpine:3.22"
SECOND_IMAGE = "busybox:1.37"


@dataclass
class Case:
    name: str
    args: list[str]
    env: dict[str, str]
    # Which part of the output is compared: "all", or "server" (from the
    # "Server:" line on, for commands whose client section is the
    # client's own identity).
    part: str = "all"
    note: str = ""
    # Help text: the client's name is normalized in stdout too.
    help: bool = False
    # Rows Docker orders by Go map iteration (the repositories of one
    # image), which varies between runs: compared as a multiset of lines.
    unordered: bool = False
    # Lines that list a Go map's keys in Go's iteration order, which varies
    # between runs (`info`'s ` Runtimes:`): each such line's items after
    # the label are compared as a set.
    map_lines: tuple[str, ...] = ()
    # Output that prints the engine's own identity (version, OS, kernel):
    # the engine cell is not compared, and the integrated cell is the
    # clients' agreement on the ctrs engine.
    identity: bool = False
    # Stream and lifecycle cases (C3, tests/client/stream_cases.py): Docker
    # CLI commands run against the cell's engine before the case and after
    # it, whose output counts as the case's effect; signals sent to the
    # client as (seconds after start, name); a PTY script; local files made
    # in the case's working directory, whose tree after the case counts as
    # an effect; the client's peak RSS recorded.
    before: list[list[str]] = field(default_factory=list)
    after: list[list[str]] = field(default_factory=list)
    signals: list[tuple[float, str]] = field(default_factory=list)
    pty: list[tuple] | None = None
    local: dict[str, object] | None = None
    timeout: int = 120
    rss_limit_mib: int | None = None
    # Log and event timestamps normalized within one engine: each cell's
    # container is a new one.
    times: bool = False
    # A redrawn table (`stats`): stdout read as its distinct frames, since
    # how many frames a run draws depends on its timing.
    frames: bool = False
    # Rows of a table kept: each frame's header and the rows of containers
    # whose names begin with one of these. `stats -a` on the ctrs engine
    # also lists the containers that host the reference engine and the
    # registries, whose PID counts move while the reference engine works.
    rows: tuple[str, ...] = ()
    # Bytes on stdin. Text is expanded as the arguments are, and
    # `@file:PATH` sends that file.
    stdin: bytes | str | None = None
    # Object IDs normalized within one engine.
    ids: bool = False
    setup: list[list[str]] = field(default_factory=list)
    once: list[list[str]] = field(default_factory=list)
    cleanup: list[list[str]] = field(default_factory=list)
    probes: list[list[str]] = field(default_factory=list)
    config: str | None = None
    keep_config: bool = False
    tars: list[str] = field(default_factory=list)
    # stdout is a tar archive, compared as its listing
    # (stream_cases.tar_listing); member times are compared only with
    # tar_times, since an archive the engine builds afresh carries the
    # time it was made.
    stdout_tar: bool = False
    tar_times: bool = False
    registry: bool = False
    # Needs the TLS registry (`--tls-registry`) too.
    tls: bool = False
    plugin: bool = False
    # Sizes that vary between cells (an imported image's config holds its
    # creation time), read as <size>.
    sizes: bool = False
    group: str = "c1"


def cases() -> list[Case]:
    c = []

    def add(name: str, *args: str, env: dict[str, str] | None = None, part: str = "all", note: str = "", unordered: bool = False, identity: bool = False, map_lines: tuple[str, ...] = ()) -> None:
        c.append(Case(name, list(args), env or {}, part, note, unordered=unordered, identity=identity, map_lines=map_lines))

    for command in ["version", "info", "ps", "images", "inspect", "container ls", "image ls", "system info", "container inspect", "image inspect"]:
        c.append(Case(f"help {command}", [*command.split(), "--help"], {}, help=True))
    add("version", "version", part="server", note="client section is ctrs client's identity", identity=True)
    add("version format server", "version", "--format", "{{.Server.Version}} {{.Server.APIVersion}} {{.Server.MinAPIVersion}} {{.Server.Os}}/{{.Server.Arch}}", identity=True)
    add("version format json server", "version", "--format", "{{json .Server}}", identity=True)
    add("version negotiated api", "version", "--format", "{{.Client.APIVersion}} {{.Client.DefaultAPIVersion}}", identity=True)
    add("version DOCKER_API_VERSION", "version", "--format", "{{.Client.APIVersion}}", env={"DOCKER_API_VERSION": "1.44"})
    add("version DOCKER_API_VERSION above server", "version", "--format", "{{.Client.APIVersion}}", env={"DOCKER_API_VERSION": "1.99"}, identity=True)
    add("version bad format", "version", "--format", "{{.Client.Version}")
    add("info", "info", part="server", note="client section is ctrs client's identity and plugins", identity=True, map_lines=(" Runtimes:",))
    add("info format", "info", "--format", "{{.ServerVersion}} {{.OSType}} {{.Architecture}} {{.NCPU}} {{.Driver}}", identity=True)
    add("info format json plugins", "info", "--format", "{{json .Plugins}}")
    add("info format missing field", "info", "--format", "{{.Bogus}}")
    add("ps", "ps")
    add("ps all", "ps", "-a")
    add("ps quiet all", "ps", "-aq")
    add("ps no-trunc", "ps", "-a", "--no-trunc")
    add("ps size", "ps", "-s")
    add("ps last", "ps", "-n", "1")
    add("ps latest quiet", "ps", "-lq")
    add("ps format json", "ps", "-a", "--format", "json")
    add("ps format table", "ps", "-a", "--format", "table {{.Names}}\t{{.State}}\t{{.Label \"c1.role\"}}\t{{.Image}}")
    add("ps format raw", "ps", "-a", "--format", "raw")
    add("ps filter label", "ps", "-a", "--filter", "label=c1.role=web")
    add("ps filter status", "ps", "-a", "--filter", "status=exited", "--format", "{{.Names}}")
    add("ps filter name", "ps", "--filter", "name=c1-web", "--format", "{{.Names}} {{.Ports}}")
    add("ps bad template", "ps", "--format", "{{.Bogus}}")
    add("ps extra argument", "ps", "extra")
    add("ps unknown flag", "ps", "--bogus")
    add("ps bad int", "ps", "-n", "abc")
    add("ps bad filter", "ps", "-f", "nofilter")
    add("container ls alias", "container", "list", "-a", "--format", "{{.Names}}")
    add("images", "images")
    add("images all", "images", "-a", unordered=True)
    add("images quiet", "images", "-q", unordered=True)
    add("images digests", "images", "--digests", unordered=True)
    add("images no-trunc", "images", "--no-trunc", unordered=True)
    add("images tree", "images", "--tree")
    add("images repository", "images", "alpine", unordered=True)
    add("images format json", "images", "--format", "json", unordered=True)
    add("images format", "images", "--format", "{{.Repository}}:{{.Tag}} {{.Size}}", unordered=True)
    add("images filter reference", "images", "-f", "reference=c1/*", unordered=True)
    add("images too many", "images", "a", "b")
    add("images tree conflict", "images", "--tree", "-q")
    add("image ls alias", "image", "ls", "--format", "{{.Repository}}:{{.Tag}}", unordered=True)
    add("inspect container", "inspect", "c1-web")
    add("inspect format", "inspect", "-f", "{{.Name}} {{.State.Status}} {{.State.Running}} {{index .Config.Labels \"c1.role\"}}", "c1-web")
    add("inspect format json labels", "inspect", "-f", "{{json .Config.Labels}}", "c1-web")
    add("inspect format missing health", "inspect", "-f", "{{.State.Health}}", "c1-web")
    add("inspect format health status", "inspect", "-f", "{{.State.Health.Status}}", "c1-web")
    add("inspect json", "inspect", "--format", "json", "c1-web")
    add("inspect size", "inspect", "-s", "-f", "{{.SizeRootFs}}", "c1-web")
    add("inspect image", "inspect", "--type", "image", IMAGE)
    add("inspect image format", "inspect", "-f", "{{.Os}}/{{.Architecture}} {{.RepoTags}}", IMAGE)
    add("inspect several", "inspect", "-f", "{{.Id}}", "c1-web", IMAGE, "c1-missing")
    add("inspect missing", "inspect", "c1-missing")
    add("inspect bad type", "inspect", "--type", "bogus", "x")
    add("inspect no arguments", "inspect")
    add("container inspect", "container", "inspect", "-f", "{{.Name}}", "c1-web")
    add("container inspect missing", "container", "inspect", "c1-missing")
    add("image inspect", "image", "inspect", "-f", "{{.Id}}", IMAGE)
    add("image inspect missing", "image", "inspect", "c1-missing")
    add("context flag", "--context", "c1ctx", "ps", "-a", "--format", "{{.Names}}")
    add("context env", "ps", "-a", "--format", "{{.Names}}", env={"DOCKER_CONTEXT": "c1ctx"})
    add("context missing", "--context", "c1-nosuch", "ps")
    add("host and context", "-H", "unix:///nonexistent.sock", "--context", "c1ctx", "ps")
    add("missing socket", "-H", "unix:///nonexistent/c1.sock", "ps")
    add("bad host", "-H", "foo://bar", "ps")
    add("bad api version", "ps", env={"DOCKER_API_VERSION": "abc"})
    add("unknown command", "c1-bogus")
    add("unknown global flag", "--bogus", "ps")
    add("double dash", "--", "version", "--format", "{{.Server.Version}}", identity=True)
    return c


def c4_cases() -> list[Case]:
    """Lane C4: images and archives, networks, volumes, system commands,
    registry credentials. Resources are named c4-*; label c4.prune=yes
    marks what a prune case may remove, so a prune never touches other
    state on either engine."""
    c: list[Case] = []

    def add(name: str, *args: str, **kw) -> None:
        kw.setdefault("times", kw.get("ids", False))
        c.append(Case(name, list(args), kw.pop("env", {}), group="c4", **kw))

    run_sleep = lambda name, *extra: ["run", "-d", "--name", name, *extra, "{image}", "sleep", "86400"]
    rm = lambda *names: ["-", "rm", "-f", *names]
    rmi = lambda *names: ["-", "rmi", "-f", *names]
    auths = '{"auths": {"{registry}": {"auth": "{registry_auth}"}}}'
    prune_images = ["-", "image", "prune", "-f", "--filter", "label=c4.prune=yes"]
    import_labelled = ["import", "-c", "LABEL c4.prune=yes", "{fixtures}/rootfs.tar"]
    stub_store = lambda helper, key: ["@sh", "printf '%s' '{\"" + key + "\": {\"ServerURL\": \"" + key + "\", \"Username\": \"{registry_user}\", \"Secret\": \"{registry_password}\"}}' > {stubs}/store-docker-credential-" + helper + ".json"]
    push_app = ["@sh", "{docker} --config {tmp}/../oracle-config tag {image} {registry}/c4/app:1 && {docker} --config {tmp}/../oracle-config push -q {registry}/c4/app:1"]

    for command in ["pull", "push", "tag", "rmi", "history", "save", "load", "import", "export", "commit", "top", "update", "rename", "port", "diff", "pause", "unpause", "events", "login", "logout",
                    "image prune", "image rm", "network create", "network connect", "network disconnect", "network inspect", "network ls", "network prune", "network rm",
                    "volume create", "volume inspect", "volume ls", "volume prune", "volume rm", "volume update", "system df", "system prune", "system events",
                    "context ls", "context inspect", "context show", "context use"]:
        c.append(Case(f"help {command}", [*command.split(), "--help"], {}, help=True, group="c4"))

    # pull
    add("pull present", "pull", "{registry}/c4/app:1", registry=True, config=auths, setup=[push_app], note="ctrs says Downloaded newer image for an image it has")
    add("pull quiet", "image", "pull", "-q", "{registry}/c4/app:1", registry=True, config=auths, setup=[push_app])
    add("pull bad reference", "pull", "Alpine")
    add("pull all tags with tag", "pull", "-a", "{image}")
    add("pull bad platform", "pull", "--platform", "bogus", "{image}")
    add("pull platform", "pull", "-q", "--platform", "linux/arm64", "{registry}/c4/app:1", registry=True, config=auths, setup=[push_app, rmi("{registry}/c4/app:1")], probes=[["image", "inspect", "-f", "{{.Os}}/{{.Architecture}}", "{registry}/c4/app:1"]], cleanup=[rmi("{registry}/c4/app:1")])
    add("pull deprecated flag", "pull", "-q", "--disable-content-trust", "{registry}/c4/app:1", registry=True, config=auths, setup=[push_app])
    add("pull no auth", "pull", "{registry}/c4/app:1", registry=True, setup=[push_app])
    add("pull auths", "pull", "{registry}/c4/app:1", registry=True, config=auths, setup=[push_app, rmi("{registry}/c4/app:1")], probes=[["image", "inspect", "-f", "{{.Os}}/{{.Architecture}}", "{registry}/c4/app:1"]], cleanup=[rmi("{registry}/c4/app:1")])
    add("pull missing tag", "pull", "{registry}/c4/app:nosuch", registry=True, config=auths, setup=[push_app])
    add("pull default tag", "pull", "{registry}/c4/app", registry=True, config=auths, setup=[["@sh", "{docker} --config {tmp}/../oracle-config tag {image} {registry}/c4/app && {docker} --config {tmp}/../oracle-config push -q {registry}/c4/app"]], cleanup=[rmi("{registry}/c4/app")])
    add("pull all tags", "pull", "-a", "-q", "{registry}/c4/app", registry=True, config=auths, setup=[push_app, ["tag", "{image}", "{registry}/c4/app:2"], ["push", "-q", "{registry}/c4/app:2"]], probes=[["images", "--format", "{{.Repository}}:{{.Tag}}", "{registry}/c4/app"]], cleanup=[rmi("{registry}/c4/app:1", "{registry}/c4/app:2")], unordered=True)
    add("pull credsStore", "pull", "-q", "{registry}/c4/app:1", registry=True, config='{"credsStore": "c4stub"}', setup=[push_app, rmi("{registry}/c4/app:1"), stub_store("c4stub", "{registry}")], keep_config=True, cleanup=[rmi("{registry}/c4/app:1")])
    add("pull credHelpers", "pull", "-q", "{registry}/c4/app:1", registry=True, config='{"credHelpers": {"{registry}": "c4stub"}, "auths": {"other.invalid": {"auth": "eDp5"}}}', setup=[push_app, rmi("{registry}/c4/app:1"), stub_store("c4stub", "{registry}")], keep_config=True, cleanup=[rmi("{registry}/c4/app:1")])
    add("pull default store", "pull", "-q", "{registry}/c4/app:1", registry=True, setup=[push_app, rmi("{registry}/c4/app:1"), stub_store("osxkeychain" if sys.platform == "darwin" else "secretservice", "{registry}")], keep_config=True, cleanup=[rmi("{registry}/c4/app:1")], note="no config.json: Docker's default store, a stub here")
    add("pull DOCKER_AUTH_CONFIG", "pull", "-q", "{registry}/c4/app:1", registry=True, env={"DOCKER_AUTH_CONFIG": '{"auths": {"{registry}": {"auth": "{registry_auth}"}}}'}, setup=[push_app, rmi("{registry}/c4/app:1")], keep_config=True, cleanup=[rmi("{registry}/c4/app:1")])
    add("pull bad DOCKER_AUTH_CONFIG", "pull", "-q", "{registry}/c4/app:1", registry=True, env={"DOCKER_AUTH_CONFIG": '{"auths": {"{registry}": {"password": "x"}}}'}, config=auths, setup=[push_app, rmi("{registry}/c4/app:1")], cleanup=[rmi("{registry}/c4/app:1")])

    # push
    tag_app = ["tag", "{image}", "{registry}/c4/app:1"]
    add("push", "push", "{registry}/c4/app:1", registry=True, config=auths, setup=[tag_app], probes=[["@sh", "curl -s -u {registry_user}:{registry_password} http://{registry}/v2/c4/app/tags/list"]], cleanup=[rmi("{registry}/c4/app:1")])
    add("push quiet", "push", "-q", "{registry}/c4/app:1", registry=True, config=auths, setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])
    add("push default tag", "push", "-q", "{registry}/c4/app", registry=True, config=auths, setup=[["tag", "{image}", "{registry}/c4/app"]], cleanup=[rmi("{registry}/c4/app")])
    add("push all tags", "push", "-a", "-q", "{registry}/c4/app", registry=True, config=auths, setup=[tag_app, ["tag", "{image}", "{registry}/c4/app:2"]], probes=[["@sh", "curl -s -u {registry_user}:{registry_password} http://{registry}/v2/c4/app/tags/list"]], cleanup=[rmi("{registry}/c4/app:1", "{registry}/c4/app:2")])
    add("push all tags with tag", "push", "-a", "{registry}/c4/app:1", registry=True, config=auths, setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])
    add("push no auth", "push", "{registry}/c4/app:1", registry=True, setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])
    add("push digest", "push", "{registry}/c4/app@sha256:" + "0" * 64, registry=True, config=auths)
    add("push missing image", "push", "{registry}/c4/nosuch:1", registry=True, config=auths)
    add("push platform", "push", "-q", "--platform", "linux/arm64", "{registry}/c4/app:1", registry=True, config=auths, setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])
    add("push bad platform", "push", "--platform", "bogus", "{registry}/c4/app:1", registry=True, config=auths, setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])
    add("push credsStore", "push", "-q", "{registry}/c4/app:1", registry=True, config='{"credsStore": "c4stub"}', setup=[tag_app, stub_store("c4stub", "{registry}")], keep_config=True, cleanup=[rmi("{registry}/c4/app:1")])
    add("push missing helper", "push", "-q", "{registry}/c4/app:1", registry=True, config='{"credsStore": "c4-nosuch"}', setup=[tag_app], cleanup=[rmi("{registry}/c4/app:1")])

    # tag, rmi
    add("tag", "tag", "{image}", "c4/tag:1", probes=[["images", "--format", "{{.Repository}}:{{.Tag}}", "c4/tag"]], cleanup=[rmi("c4/tag:1")])
    add("tag default", "image", "tag", "{image}", "c4/tag", probes=[["images", "--format", "{{.Repository}}:{{.Tag}}", "c4/tag"]], cleanup=[rmi("c4/tag:latest")])
    add("tag missing source", "tag", "c4-nosuch:1", "c4/tag:1")
    add("tag bad target", "tag", "{image}", "Bad/Name")
    add("tag digest target", "tag", "{image}", "c4/tag@sha256:" + "0" * 64)
    add("tag arguments", "tag", "{image}")
    add("rmi", "rmi", "c4/rm:1", setup=[["tag", "{image}", "c4/rm:1"]], probes=[["images", "-q", "c4/rm"]])
    add("rmi missing", "rmi", "c4-nosuch:1")
    add("rmi force missing", "rmi", "-f", "c4-nosuch:1")
    add("rmi several", "image", "rm", "c4/rm:1", "c4-nosuch:1", setup=[["tag", "{image}", "c4/rm:1"]], probes=[["images", "-q", "c4/rm"]])
    add("rmi in use", "rmi", "c4/inuse:1", setup=[rm("c4-inuse"), ["tag", "{image}", "c4/inuse:1"], ["run", "-d", "--name", "c4-inuse", "c4/inuse:1", "sleep", "86400"]], probes=[["images", "-q", "c4/inuse"]], cleanup=[rm("c4-inuse"), rmi("c4/inuse:1")])
    add("rmi platform", "image", "remove", "--platform", "linux/arm64", "c4/rm:1", setup=[["tag", "{image}", "c4/rm:1"]], cleanup=[rmi("c4/rm:1")])
    add("rmi no arguments", "rmi")

    # history
    add("history", "history", "{image}")
    add("history no-trunc", "history", "--no-trunc", "{image}")
    add("history quiet", "history", "-q", "{image}")
    add("history not human", "image", "history", "-H=false", "{image}")
    add("history json", "history", "--format", "json", "{image}")
    add("history format", "history", "--format", "{{.ID}}|{{.CreatedBy}}|{{.Size}}|{{.Comment}}", "{image}")
    add("history missing", "history", "c4-nosuch:1")
    add("history platform", "history", "-q", "--platform", "linux/arm64", "{image}")

    # save, load, import, export
    add("save file", "save", "-o", "{tmp}/s.tar", "{second}", tars=["{tmp}/s.tar"])
    add("save stdout", "save", "{second}", stdout_tar=True)
    add("save several", "image", "save", "-o", "{tmp}/s.tar", "{image}", "{second}", tars=["{tmp}/s.tar"])
    add("save missing", "save", "-o", "{tmp}/s.tar", "c4-nosuch:1", tars=["{tmp}/s.tar"])
    add("save bad directory", "save", "-o", "/nonexistent/c4/s.tar", "{image}")
    add("save platform", "save", "--platform", "linux/arm64", "-o", "{tmp}/s.tar", "{image}", tars=["{tmp}/s.tar"])
    add("save bad platform", "save", "--platform", "bogus", "-o", "{tmp}/s.tar", "{image}")
    load_setup = [["save", "-o", "{tmp}/l.tar", "{second}"]]
    add("load file", "load", "-i", "{tmp}/l.tar", setup=load_setup)
    add("load stdin", "image", "load", stdin="@file:{tmp}/l.tar", setup=load_setup)
    add("load quiet", "load", "-q", "-i", "{tmp}/l.tar", setup=load_setup)
    add("load missing file", "load", "-i", "{tmp}/nope.tar")
    add("load not a tar", "load", "-i", "{fixtures}/notatar.txt")
    add("load platform", "load", "--platform", "linux/arm64", "-i", "{tmp}/l.tar", setup=load_setup)
    add("load empty stdin", "load", stdin="")
    inspect_imp = ["image", "inspect", "-f", "{{.Comment}}|{{.Os}}/{{.Architecture}}|{{len .RootFS.Layers}}|{{json .Config.Env}}|{{json .Config.Cmd}}|{{json .Config.Labels}}", "c4/imp:1"]
    add("import file", "import", "{fixtures}/rootfs.tar", "c4/imp:1", ids=True, probes=[inspect_imp], cleanup=[rmi("c4/imp:1")])
    add("import stdin", "image", "import", "-", "c4/imp:1", stdin="@file:{fixtures}/rootfs.tar", ids=True, probes=[inspect_imp], cleanup=[rmi("c4/imp:1")])
    add("import message and changes", "import", "-m", "c4 message", "-c", "ENV C4=1", "-c", 'CMD ["/bin/c4"]', "{fixtures}/rootfs.tar", "c4/imp:1", ids=True, probes=[inspect_imp], cleanup=[rmi("c4/imp:1")])
    add("import platform", "import", "--platform", "linux/amd64", "{fixtures}/rootfs.tar", "c4/imp:1", ids=True, probes=[inspect_imp], cleanup=[rmi("c4/imp:1")])
    add("import untagged", *import_labelled, ids=True, probes=[["images", "-a", "--filter", "label=c4.prune=yes", "--format", "{{.Repository}}:{{.Tag}}"]], cleanup=[prune_images])
    add("import missing file", "import", "{tmp}/nope.tar")
    add("import bad reference", "import", "{fixtures}/rootfs.tar", "Bad/Ref")
    add("import not a tar", "import", "{fixtures}/notatar.txt", "c4/imp:1", cleanup=[rmi("c4/imp:1")])
    export_setup = [rm("c4-exp"), ["create", "--name", "c4-exp", "{image}"]]
    add("export file", "export", "-o", "{tmp}/e.tar", "c4-exp", setup=export_setup, tars=["{tmp}/e.tar"], cleanup=[rm("c4-exp")])
    add("export stdout", "container", "export", "c4-exp", setup=export_setup, stdout_tar=True, cleanup=[rm("c4-exp")])
    add("export missing", "export", "-o", "{tmp}/e.tar", "c4-nosuch", tars=["{tmp}/e.tar"])

    # commit
    commit_setup = [rm("c4-com"), ["run", "--name", "c4-com", "{image}", "sh", "-c", "echo c4 > /c4"]]
    inspect_com = ["image", "inspect", "-f", "{{.Comment}}|{{.Author}}|{{json .Config.Env}}|{{json .Config.Cmd}}", "c4/com:1"]
    add("commit", "commit", "-m", "c4 commit", "-a", "C4 <c4@example.com>", "-c", "ENV C4=1", "c4-com", "c4/com:1", ids=True, setup=commit_setup, probes=[inspect_com, ["run", "--rm", "c4/com:1", "cat", "/c4"]], cleanup=[rm("c4-com"), rmi("c4/com:1")])
    add("commit untagged", "container", "commit", "-c", "LABEL c4.prune=yes", "c4-com", ids=True, setup=commit_setup, cleanup=[rm("c4-com"), prune_images])
    add("commit no pause", "commit", "--no-pause", "c4-com", "c4/com:1", ids=True, setup=commit_setup, cleanup=[rm("c4-com"), rmi("c4/com:1")])
    add("commit deprecated pause", "commit", "-p", "c4-com", "c4/com:1", ids=True, setup=commit_setup, cleanup=[rm("c4-com"), rmi("c4/com:1")])
    add("commit pause conflict", "commit", "--pause=false", "--no-pause", "c4-com")
    add("commit missing", "commit", "c4-nosuch")
    add("commit digest", "commit", "c4-com", "c4/com@sha256:" + "0" * 64, setup=commit_setup, cleanup=[rm("c4-com")])
    add("commit bad change", "commit", "-c", "BOGUS x", "c4-com", setup=commit_setup, cleanup=[rm("c4-com")])

    # image prune
    add("image prune label", "image", "prune", "-f", "--filter", "label=c4.prune=yes", ids=True, setup=[import_labelled], probes=[["images", "-a", "-q", "--filter", "label=c4.prune=yes"]], cleanup=[prune_images], sizes=True)
    add("image prune declined", "image", "prune", stdin="n\n")
    add("image prune all declined", "image", "prune", "-a", stdin="N\n")
    add("image prune confirmed", "image", "prune", "--filter", "label=c4.prune=yes", stdin="y\n", ids=True, setup=[import_labelled], cleanup=[prune_images], sizes=True)
    add("image prune no input", "image", "prune")
    add("image prune bad filter", "image", "prune", "-f", "--filter", "nofilter")

    # network
    net_rm = ["-", "network", "rm", "c4net"]
    net_inspect = ["network", "inspect", "-f", "{{.Driver}} {{.Scope}} {{.Internal}} {{.Attachable}} {{.EnableIPv6}} {{json .Labels}} {{json .Options}} {{range .IPAM.Config}}{{.Subnet}} {{.Gateway}} {{.IPRange}} {{json .AuxiliaryAddresses}}{{end}}", "c4net"]
    add("network create", "network", "create", "--label", "c4.net=1", "c4net", ids=True, setup=[net_rm], probes=[net_inspect], cleanup=[net_rm])
    add("network create subnet", "network", "create", "--subnet", "10.252.1.0/24", "--gateway", "10.252.1.1", "--ip-range", "10.252.1.128/25", "--aux-address", "c4=10.252.1.5", "--internal", "--attachable", "-o", "com.docker.network.bridge.enable_icc=false", "c4net", ids=True, setup=[net_rm], probes=[net_inspect], cleanup=[net_rm])
    add("network create ipv6", "network", "create", "--ipv6", "--subnet", "fd00:c4::/64", "c4net", ids=True, setup=[net_rm], probes=[net_inspect], cleanup=[net_rm])
    add("network create duplicate", "network", "create", "c4net", setup=[net_rm, ["network", "create", "c4net"]], cleanup=[net_rm])
    add("network create no name", "network", "create")
    add("network create bad subnet", "network", "create", "--subnet", "bogus", "c4net")
    add("network create gateway without subnet", "network", "create", "--gateway", "10.252.1.1", "c4net")
    add("network create range outside subnet", "network", "create", "--subnet", "10.252.1.0/24", "--ip-range", "10.253.0.0/24", "c4net")
    add("network create overlapping subnets", "network", "create", "--subnet", "10.252.0.0/16", "--subnet", "10.252.1.0/24", "c4net")
    add("network create bad gateway", "network", "create", "--gateway", "bogus", "c4net")
    add("network create bad label", "network", "create", "--label", "", "c4net")
    add("network create bad driver", "network", "create", "-d", "c4-nosuch", "c4net", cleanup=[net_rm])
    add("network ls", "network", "ls", "--format", "{{.Name}} {{.Driver}} {{.Scope}} {{.IPv4}} {{.IPv6}} {{.Internal}}")
    add("network ls table", "network", "ls")
    add("network ls quiet filter", "network", "ls", "-q", "-f", "name=c4net", setup=[net_rm, ["network", "create", "c4net"]], cleanup=[net_rm], ids=True)
    add("network ls filter", "network", "list", "-f", "label=c4.net", "--format", "{{.Name}}|{{.Labels}}|{{.Label \"c4.net\"}}", setup=[net_rm, ["network", "create", "--label", "c4.net=1", "c4net"]], cleanup=[net_rm])
    add("network ls json", "network", "ls", "-f", "name=c4net", "--format", "json", setup=[net_rm, ["network", "create", "c4net"]], cleanup=[net_rm], ids=True)
    add("network ls no-trunc", "network", "ls", "--no-trunc", "-f", "name=c4net", setup=[net_rm, ["network", "create", "c4net"]], cleanup=[net_rm], ids=True)
    add("network ls bad filter", "network", "ls", "-f", "c4bogus=1")
    add("network ls driver filter", "network", "ls", "-f", "driver=null", "--format", "{{.Name}}")
    add("network inspect", "network", "inspect", "c4net", setup=[net_rm, ["network", "create", "--subnet", "10.252.3.0/24", "c4net"]], cleanup=[net_rm], ids=True)
    add("network inspect format", "network", "inspect", "-f", "{{.Name}} {{.Driver}} {{.Scope}} {{.Internal}}", "bridge", "none")
    add("network inspect missing", "network", "inspect", "c4-nosuch")
    add("network inspect verbose", "network", "inspect", "-v", "-f", "{{.Name}}", "bridge")
    connect_setup = [rm("c4-netc"), net_rm, ["network", "create", "--subnet", "10.252.2.0/24", "c4net"], run_sleep("c4-netc")]
    connect_probe = ["inspect", "-f", "{{with index .NetworkSettings.Networks \"c4net\"}}{{.IPAddress}} {{json .Aliases}} {{json .DriverOpts}}{{else}}not connected{{end}}", "c4-netc"]
    add("network connect", "network", "connect", "--alias", "c4alias", "--ip", "10.252.2.50", "c4net", "c4-netc", setup=connect_setup, probes=[connect_probe], cleanup=[rm("c4-netc"), net_rm])
    add("network connect driver opt", "network", "connect", "--driver-opt", "c4=1", "c4net", "c4-netc", setup=connect_setup, probes=[connect_probe], cleanup=[rm("c4-netc"), net_rm])
    add("network connect missing container", "network", "connect", "c4net", "c4-nosuch", setup=[net_rm, ["network", "create", "c4net"]], cleanup=[net_rm])
    add("network connect missing network", "network", "connect", "c4-nosuch", "c1-web")
    add("network connect bad ip", "network", "connect", "--ip", "bogus", "c4net", "c4-netc")
    add("network connect bad driver opt", "network", "connect", "--driver-opt", "novalue", "c4net", "c4-netc", setup=connect_setup, cleanup=[rm("c4-netc"), net_rm])
    add("network disconnect", "network", "disconnect", "c4net", "c4-netc", setup=[*connect_setup, ["network", "connect", "c4net", "c4-netc"]], probes=[connect_probe], cleanup=[rm("c4-netc"), net_rm])
    add("network disconnect not connected", "network", "disconnect", "c4net", "c4-netc", setup=connect_setup, cleanup=[rm("c4-netc"), net_rm], ids=True)
    add("network disconnect force", "network", "disconnect", "-f", "c4net", "c4-netc", setup=[*connect_setup, ["network", "connect", "c4net", "c4-netc"]], probes=[connect_probe], cleanup=[rm("c4-netc"), net_rm])
    add("network rm", "network", "rm", "c4net", setup=[net_rm, ["network", "create", "c4net"]], probes=[["network", "ls", "-q", "-f", "name=c4net"]])
    add("network rm missing", "network", "rm", "c4-nosuch")
    add("network rm force missing", "network", "rm", "-f", "c4-nosuch")
    add("network rm several", "network", "remove", "c4-nosuch", "c4net", setup=[net_rm, ["network", "create", "c4net"]], probes=[["network", "ls", "-q", "-f", "name=c4net"]])
    add("network rm in use", "network", "rm", "c4net", setup=[*connect_setup, ["network", "connect", "c4net", "c4-netc"]], cleanup=[rm("c4-netc"), net_rm], ids=True)
    add("network rm predefined", "network", "rm", "bridge")
    prune_net = ["network", "create", "--label", "c4.prune=yes", "c4net-p"]
    add("network prune label", "network", "prune", "-f", "--filter", "label=c4.prune=yes", setup=[["-", "network", "rm", "c4net-p"], prune_net], probes=[["network", "ls", "-q", "-f", "name=c4net-p"]], cleanup=[["-", "network", "rm", "c4net-p"]])
    add("network prune declined", "network", "prune", stdin="n\n")
    add("network prune confirmed", "network", "prune", "--filter", "label=c4.prune=yes", stdin="y\n", setup=[["-", "network", "rm", "c4net-p"], prune_net], cleanup=[["-", "network", "rm", "c4net-p"]])

    # volume
    vol_rm = ["-", "volume", "rm", "-f", "c4vol"]
    vol_inspect = ["volume", "inspect", "-f", "{{.Name}} {{.Driver}} {{.Scope}} {{json .Labels}} {{json .Options}}", "c4vol"]
    add("volume create", "volume", "create", "--label", "c4.vol=1", "c4vol", setup=[vol_rm], probes=[vol_inspect], cleanup=[vol_rm])
    add("volume create options", "volume", "create", "-o", "type=tmpfs", "-o", "device=tmpfs", "-o", "o=size=1m", "c4vol", setup=[vol_rm], probes=[vol_inspect], cleanup=[vol_rm])
    add("volume create name flag", "volume", "create", "--name", "c4vol", setup=[vol_rm], probes=[vol_inspect], cleanup=[vol_rm])
    add("volume create anonymous", "volume", "create", "--label", "c4.prune=yes", ids=True, cleanup=[["volume", "prune", "-a", "-f", "--filter", "label=c4.prune=yes"]])
    add("volume create name conflict", "volume", "create", "--name", "c4vol", "c4vol2")
    add("volume create bad label", "volume", "create", "--label", " ", "c4vol")
    add("volume create bad driver", "volume", "create", "-d", "c4-nosuch", "c4vol")
    add("volume create existing", "volume", "create", "c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume create cluster", "volume", "create", "--group", "c4", "c4vol")
    add("volume ls", "volume", "ls", "-f", "name=c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume ls quiet", "volume", "ls", "-q", "-f", "name=c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume ls format", "volume", "list", "-f", "label=c4.vol", "--format", "{{.Name}}|{{.Driver}}|{{.Scope}}|{{.Labels}}|{{.Label \"c4.vol\"}}|{{.Links}}|{{.Size}}|{{.Group}}|{{.Status}}", setup=[vol_rm, ["volume", "create", "--label", "c4.vol=1", "c4vol"]], cleanup=[vol_rm])
    add("volume ls json", "volume", "ls", "-f", "name=c4vol", "--format", "json", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume ls dangling", "volume", "ls", "-q", "-f", "dangling=false", "-f", "name=c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume ls cluster", "volume", "ls", "--cluster")
    add("volume ls bad filter", "volume", "ls", "-f", "c4bogus=1")
    add("volume inspect", "volume", "inspect", "c4vol", setup=[vol_rm, ["volume", "create", "--label", "c4.vol=1", "c4vol"]], cleanup=[vol_rm], ids=True)
    add("volume inspect format", "volume", "inspect", "-f", "{{.Name}}:{{.Driver}}", "c4vol", "c4-nosuch", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume inspect missing", "volume", "inspect", "c4-nosuch")
    add("volume rm", "volume", "rm", "c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], probes=[["volume", "ls", "-q", "-f", "name=c4vol"]])
    add("volume rm missing", "volume", "rm", "c4-nosuch")
    add("volume rm force missing", "volume", "rm", "-f", "c4-nosuch")
    add("volume rm several", "volume", "remove", "c4vol", "c4-nosuch", setup=[vol_rm, ["volume", "create", "c4vol"]])
    add("volume rm in use", "volume", "rm", "c4vol", setup=[rm("c4-volc"), vol_rm, ["volume", "create", "c4vol"], run_sleep("c4-volc", "-v", "c4vol:/v")], cleanup=[rm("c4-volc"), vol_rm], ids=True)
    prune_vol = ["volume", "create", "--label", "c4.prune=yes", "c4vol-p"]
    add("volume prune all label", "volume", "prune", "-a", "-f", "--filter", "label=c4.prune=yes", setup=[["-", "volume", "rm", "c4vol-p"], prune_vol], probes=[["volume", "ls", "-q", "-f", "name=c4vol-p"]], cleanup=[["-", "volume", "rm", "c4vol-p"]])
    add("volume prune named kept", "volume", "prune", "-f", "--filter", "label=c4.prune=yes", setup=[["-", "volume", "rm", "c4vol-p"], prune_vol], probes=[["volume", "ls", "-q", "-f", "name=c4vol-p"]], cleanup=[["-", "volume", "rm", "c4vol-p"]])
    add("volume prune declined", "volume", "prune", stdin="n\n")
    add("volume prune all declined", "volume", "prune", "-a", stdin="n\n")
    add("volume prune all filter conflict", "volume", "prune", "-a", "-f", "--filter", "all=1")
    add("volume update", "volume", "update", "c4vol", setup=[vol_rm, ["volume", "create", "c4vol"]], cleanup=[vol_rm])
    add("volume update missing", "volume", "update", "c4-nosuch")

    # system
    state = "the ctrs engine also hosts the reference devbox, so its counts differ"
    add("system df", "system", "df", identity=True, note=state)
    add("system df verbose", "system", "df", "-v", identity=True, unordered=True, note=state + "; the engine lists volumes in map order")
    add("system df json", "system", "df", "--format", "json", identity=True, note=state)
    add("system df types", "system", "df", "--format", "{{.Type}}")
    add("system df raw", "system", "df", "--format", "raw", identity=True, note=state)
    add("system prune declined", "system", "prune", stdin="n\n")
    add("system prune all volumes declined", "system", "prune", "-a", "--volumes", stdin="n\n")
    add("system prune filter declined", "system", "prune", "--filter", "label=c4.prune=yes", "--filter", "until=24h", stdin="n\n")
    add("system prune volumes until", "system", "prune", "-f", "--volumes", "--filter", "until=1h")
    add("system prune label", "system", "prune", "-f", "--filter", "label=c4.prune=yes", ids=True,
        setup=[["-", "@sh", "curl -s -o /dev/null --unix-socket ${DOCKER_HOST#unix://} -X POST 'http://x/build/prune?all=1'"], rm("c4-prune"), ["-", "network", "rm", "c4net-p"], ["create", "--name", "c4-prune", "--label", "c4.prune=yes", "{image}"], prune_net, import_labelled],
        probes=[["ps", "-a", "-q", "-f", "label=c4.prune=yes"], ["network", "ls", "-q", "-f", "label=c4.prune=yes"], ["images", "-a", "-q", "-f", "label=c4.prune=yes"]],
        cleanup=[rm("c4-prune"), ["-", "network", "rm", "c4net-p"], prune_images], sizes=True)

    # events
    ev_once = [rm("c4-ev"), ["create", "--name", "c4-ev", "--label", "c4.ev=1", "{image}", "true"], ["rm", "c4-ev"]]
    add("events window", "events", "--since", "{since}", "--until", "{until}", "--filter", "container=c4-ev", "--format", "{{.Type}} {{.Action}} {{.Actor.Attributes.name}} {{.Scope}}", once=ev_once)
    add("events pretty", "events", "--since", "{since}", "--until", "{until}", "--filter", "container=c4-ev", once=ev_once)
    add("events json", "system", "events", "--since", "{since}", "--until", "{until}", "-f", "container=c4-ev", "--format", "json", once=ev_once)
    add("events label filter", "events", "--since", "{since}", "--until", "{until}", "-f", "label=c4.ev=1", "-f", "event=create", "--format", "{{.Action}} {{index .Actor.Attributes \"c4.ev\"}}", once=ev_once)
    add("events network", "events", "--since", "{since}", "--until", "{until}", "-f", "type=network", "-f", "network=c4net-ev", "--format", "{{.Type}} {{.Action}} {{.Actor.Attributes.name}}", once=[["-", "network", "rm", "c4net-ev"], ["network", "create", "c4net-ev"], ["network", "rm", "c4net-ev"]])
    add("events bad format", "events", "--format", "{{.Status}}")
    add("events bad template", "events", "--format", "{{.Type")
    add("events bad since", "events", "--since", "c4-bogus")
    add("events bad until", "events", "--until", "2026-13-45")
    add("events bad filter", "events", "--until", "1s", "--filter", "nofilter")

    # top, update, rename, port, diff, pause
    add("top", "top", "c1-web")
    add("top ps options", "container", "top", "c1-web", "-o", "pid,comm")
    add("top missing", "top", "c4-nosuch")
    add("top stopped", "top", "c1-exited")
    upd_setup = [rm("c4-upd"), run_sleep("c4-upd")]
    upd_probe = ["inspect", "-f", "{{.HostConfig.Memory}} {{.HostConfig.MemorySwap}} {{.HostConfig.MemoryReservation}} {{.HostConfig.NanoCpus}} {{.HostConfig.CpuShares}} {{.HostConfig.PidsLimit}} {{.HostConfig.RestartPolicy.Name}}:{{.HostConfig.RestartPolicy.MaximumRetryCount}}", "c4-upd"]
    add("update", "update", "--memory", "64m", "--memory-swap", "128m", "--memory-reservation", "32m", "--cpus", "0.5", "--cpu-shares", "512", "--pids-limit", "50", "--restart", "on-failure:2", "c4-upd", setup=upd_setup, probes=[upd_probe], cleanup=[rm("c4-upd")])
    add("update restart", "container", "update", "--restart", "always", "c4-upd", setup=upd_setup, probes=[upd_probe], cleanup=[rm("c4-upd")])
    add("update no flags", "update", "c4-upd")
    add("update bad memory", "update", "--memory", "c4bogus", "c4-upd")
    add("update bad cpus", "update", "--cpus", "c4bogus", "c4-upd")
    add("update bad restart", "update", "--restart", ":3", "c4-upd")
    add("update several", "update", "--memory", "64m", "c4-upd", "c4-nosuch", setup=upd_setup, probes=[upd_probe], cleanup=[rm("c4-upd")], ids=True)
    add("update kernel memory", "update", "--kernel-memory", "10m", "c4-upd", setup=upd_setup, cleanup=[rm("c4-upd")])
    add("rename", "rename", "c4-ren", "c4-ren2", setup=[rm("c4-ren", "c4-ren2"), ["create", "--name", "c4-ren", "{image}"]], probes=[["inspect", "-f", "{{.Name}}", "c4-ren2"]], cleanup=[rm("c4-ren", "c4-ren2")])
    add("rename missing", "container", "rename", "c4-nosuch", "c4-ren2")
    add("rename blank", "rename", "c1-web", " ")
    add("rename taken", "rename", "c1-exited", "c1-web")
    add("port", "port", "c1-web")
    add("port private", "port", "c1-web", "80")
    add("port protocol", "container", "port", "c1-web", "80/tcp")
    add("port unpublished", "port", "c1-web", "81")
    add("port bad", "port", "c1-web", "c4bogus")
    add("port missing", "port", "c4-nosuch")
    add("diff", "diff", "c4-diff", unordered=True, note="the engine's change order varies between calls", setup=[rm("c4-diff"), ["run", "--name", "c4-diff", "{image}", "sh", "-c", "echo c4 > /c4new; rm /etc/motd; mkdir -p /c4dir; echo x >> /etc/profile"]], cleanup=[rm("c4-diff")])
    add("diff missing", "container", "diff", "c4-nosuch")
    pause_probe = ["inspect", "-f", "{{.State.Status}} {{.State.Paused}}", "c4-pause"]
    add("pause", "pause", "c4-pause", setup=[rm("c4-pause"), run_sleep("c4-pause")], probes=[pause_probe], cleanup=[rm("c4-pause")])
    add("unpause", "container", "unpause", "c4-pause", setup=[rm("c4-pause"), run_sleep("c4-pause"), ["pause", "c4-pause"]], probes=[pause_probe], cleanup=[rm("c4-pause")])
    add("pause several", "container", "pause", "c4-nosuch", "c4-pause", setup=[rm("c4-pause"), run_sleep("c4-pause")], probes=[pause_probe], cleanup=[rm("c4-pause")])
    add("unpause not paused", "unpause", "c1-web")

    # login, logout
    add("login password stdin", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", registry=True, keep_config=True)
    add("login wrong password", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="c4-wrong\n", registry=True, keep_config=True)
    add("login password flag", "login", "-u", "{registry_user}", "-p", "{registry_password}", "{registry}", registry=True, keep_config=True)
    add("login stored", "login", "{registry}", config=auths, registry=True, keep_config=True)
    add("login stored invalid", "login", "{registry}", config='{"auths": {"{registry}": {"auth": "YzR1c2VyOmM0LXdyb25n"}}}', registry=True, keep_config=True)
    add("login no tty", "login", "{registry}", registry=True)
    add("login stdin without user", "login", "--password-stdin", "{registry}", stdin="x\n", registry=True)
    add("login conflicting", "login", "-u", "u", "-p", "x", "--password-stdin", "{registry}", registry=True)
    add("login empty password", "login", "-u", "{registry_user}", "--password-stdin", "{registry}", stdin="\n", registry=True)
    add("login credsStore", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", config='{"credsStore": "c4stub", "psFormat": "{{.ID}}"}', registry=True, keep_config=True)
    add("login credHelpers", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", config='{"credHelpers": {"{registry}": "c4stub"}, "auths": {"other.invalid": {"auth": "eDp5"}}}', registry=True, keep_config=True)
    add("login default store", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", registry=True, keep_config=True, note="no config.json: Docker's default store, a stub here")
    add("login DOCKER_AUTH_CONFIG", "login", "{registry}", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", env={"DOCKER_AUTH_CONFIG": '{"auths": {}}'}, registry=True, keep_config=True)
    add("login keeps other entries", "login", "http://{registry}/v2/", "-u", "{registry_user}", "--password-stdin", stdin="{registry_password}\n", config='{"auths": {"other.invalid": {"auth": "eDp5"}}, "psFormat": "{{.Names}}", "HttpHeaders": {"X-C4": "1"}}', registry=True, keep_config=True)
    add("logout", "logout", "{registry}", config='{"auths": {"{registry}": {"auth": "{registry_auth}"}, "other.invalid": {"auth": "eDp5"}}}', keep_config=True)
    add("logout not logged in", "logout", "{registry}", keep_config=True, config='{"auths": {"other.invalid": {"auth": "eDp5"}}}')
    add("logout url", "logout", "https://{registry}/v2/", config='{"auths": {"{registry}": {"auth": "{registry_auth}"}, "http://{registry}": {"auth": "{registry_auth}"}}}', keep_config=True)
    add("logout credsStore", "logout", "{registry}", config='{"credsStore": "c4stub", "auths": {"{registry}": {}}}', setup=[stub_store("c4stub", "{registry}")], keep_config=True)
    add("logout missing helper", "logout", "{registry}", config='{"credsStore": "c4-nosuch", "auths": {"{registry}": {}}}', keep_config=True)
    add("logout docker hub", "logout", config='{"auths": {"https://index.docker.io/v1/": {"auth": "eDp5"}}}', keep_config=True)
    add("logout arguments", "logout", "a", "b")

    # Plugins get the configuration the client selected, so buildx pushes
    # with the same credentials (and helper) as a native push.
    tags = ["@sh", "curl -s -u {registry_user}:{registry_password} http://{registry}/v2/c4/plug/tags/list"]
    build = ["buildx", "build", "--quiet", "--push", "--build-arg", "MARK=c4", "-t", "{registry}/c4/plug:1", "{fixtures}/buildctx"]
    plug = dict(registry=True, plugin=True, ids=True, probes=[tags], cleanup=[rmi("{registry}/c4/plug:1")])
    add("buildx push auths", *build, config=auths, **plug)
    add("buildx push credsStore", *build, config='{"credsStore": "c4stub"}', setup=[stub_store("c4stub", "{registry}")], keep_config=True, **plug)
    add("buildx push DOCKER_AUTH_CONFIG", *build, config="{}", env={"DOCKER_AUTH_CONFIG": '{"auths": {"{registry}": {"auth": "{registry_auth}"}}}'}, **plug)
    add("buildx push no credentials", *build, config="{}", **plug)
    add("buildx push selected config", "--config", "{tmp}/selected", *build, config="{}",
        setup=[["@sh", "mkdir -p {tmp}/selected/cli-plugins && ln -s {plugins}/docker-buildx {tmp}/selected/cli-plugins/docker-buildx && printf '%s' '" + auths + "' > {tmp}/selected/config.json"]], **plug)
    return c


def c7_cases() -> list[Case]:
    """Lane C7: container prune, search, the config.json formats and
    pruneFilters. Every prune that removes anything is restricted by a
    label filter on the command line, so a client that ignored
    pruneFilters could still remove only the case's own c7-* objects."""
    c: list[Case] = []

    def add(name: str, *args: str, **kw) -> None:
        kw.setdefault("times", kw.get("ids", False))
        c.append(Case(name, list(args), kw.pop("env", {}), group="c7", **kw))

    rm = lambda *names: ["-", "rm", "-f", *names]
    labelled = lambda name, *labels: ["create", "--name", name, *[a for label in labels for a in ("--label", label)], "{image}", "true"]
    names = ["ps", "-a", "--filter", "name=c7-", "--format", "{{.Names}}"]
    for command in ("container prune", "search"):
        c.append(Case(f"help {command}", [*command.split(), "--help"], {}, help=True, group="c7"))
    prune_setup = [rm("c7-prune-a", "c7-prune-b"), labelled("c7-prune-a", "c7.prune=yes"), labelled("c7-prune-b", "c7.prune=yes", "c7.keep=1")]
    prune_cleanup = [rm("c7-prune-a", "c7-prune-b")]
    add("container prune label", "container", "prune", "-f", "--filter", "label=c7.prune=yes", "--filter", "label!=c7.keep", ids=True, setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune confirmed", "container", "prune", "--filter", "label=c7.prune=yes", "--filter", "label!=c7.keep", stdin="y\n", ids=True, setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune declined", "container", "prune", stdin="n\n", setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune no input", "container", "prune", setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune until", "container", "prune", "-f", "--filter", "label=c7.prune=yes", "--filter", "until=24h", setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune running kept", "container", "prune", "-f", "--filter", "label=c7.prune=yes", setup=[rm("c7-prune-run"), ["run", "-d", "--name", "c7-prune-run", "--label", "c7.prune=yes", "{image}", "sleep", "86400"]], probes=[names], cleanup=[rm("c7-prune-run")])
    add("container prune pruneFilters label!", "container", "prune", "-f", "--filter", "label=c7.prune=yes", config='{"pruneFilters": ["label!=c7.keep"]}', ids=True, setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune pruneFilters until", "container", "prune", "-f", "--filter", "label=c7.prune=yes", config='{"pruneFilters": ["until=24h"]}', setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    add("container prune pruneFilters yields to the flag", "container", "prune", "-f", "--filter", "label=c7.prune=yes", "--filter", "label!=c7.keep", config='{"pruneFilters": ["label=c7.keep"]}', ids=True, setup=prune_setup, probes=[names], cleanup=prune_cleanup, unordered=True)
    net_rm = ["-", "network", "rm", "c7net-a", "c7net-b"]
    net_setup = [net_rm, ["network", "create", "--label", "c7.prune=yes", "c7net-a"], ["network", "create", "--label", "c7.prune=yes", "--label", "c7.keep=1", "c7net-b"]]
    add("network prune pruneFilters", "network", "prune", "-f", "--filter", "label=c7.prune=yes", config='{"pruneFilters": ["label!=c7.keep"]}', setup=net_setup, probes=[["network", "ls", "--filter", "name=c7net-", "--format", "{{.Name}}"]], cleanup=[net_rm], unordered=True)
    vol_rm = ["-", "volume", "rm", "-f", "c7vol-a", "c7vol-b"]
    vol_setup = [vol_rm, ["volume", "create", "--label", "c7.prune=yes", "c7vol-a"], ["volume", "create", "--label", "c7.prune=yes", "--label", "c7.keep=1", "c7vol-b"]]
    add("volume prune pruneFilters", "volume", "prune", "-a", "-f", "--filter", "label=c7.prune=yes", config='{"pruneFilters": ["label!=c7.keep"]}', setup=vol_setup, probes=[["volume", "ls", "--filter", "name=c7vol-", "--format", "{{.Name}}"]], cleanup=[vol_rm], unordered=True)
    add("container prune bad filter", "container", "prune", "-f", "--filter", "nofilter")
    add("ps psFormat", "ps", "-a", "--filter", "name=c1-", config='{"psFormat": "{{.Names}}|{{.Image}}"}')
    add("ps psFormat overridden", "ps", "-a", "--filter", "name=c1-", "--format", "{{.Names}}", config='{"psFormat": "{{.Image}}"}')
    add("images imagesFormat", "images", "--filter", "reference=c1/*", config='{"imagesFormat": "{{.Repository}}:{{.Tag}}"}')
    add("network ls networksFormat", "network", "ls", "--filter", "name=bridge", config='{"networksFormat": "{{.Name}}|{{.Driver}}"}')
    add("volume ls volumesFormat", "volume", "ls", "--filter", "name=c7vol-a", config='{"volumesFormat": "{{.Name}}|{{.Driver}}"}', setup=[vol_rm, ["volume", "create", "c7vol-a"]], cleanup=[vol_rm])
    stats_before = [stream_cases.rm("c7-stats-up", "c7-stats-down"), stream_cases.sh("c7-stats-up", "sleep 60"), ["create", "--name", "c7-stats-down", IMAGE, "true"]]
    add("stats all streaming", "stats", "-a", "--format", "{{.Name}}", before=stats_before, after=[stream_cases.rm("c7-stats-up", "c7-stats-down")], signals=[(3.0, "SIGINT")], frames=True)
    add("stats all streaming table", "stats", "-a", "--format", "table {{.Name}}\t{{.PIDs}}", before=stats_before, after=[stream_cases.rm("c7-stats-up", "c7-stats-down")], signals=[(3.0, "SIGINT")], frames=True, rows=("c1-", "c7-stats-"))
    add("search live", "search", "--limit", "2", "--no-trunc", "--format", "{{.Name}}|{{.IsOfficial}}", "alpine", note="Docker Hub, live; one call per cell")
    add("search bad limit", "search", "--limit", "x", "alpine")
    return c


def c8_cases() -> list[Case]:
    """Lane C8: whole structs and `json` in templates as Docker's Go types
    print and encode them, `image inspect --platform` (API 1.49), and the
    lines logrus writes at the levels `-D` and `-l` set (`times`: each
    line's clock)."""
    c: list[Case] = []

    def add(name: str, *args: str, **kw) -> None:
        c.append(Case(name, list(args), kw.pop("env", {}), group="c8", **kw))

    add("inspect structs", "inspect", "-f", "{{.State.Status}} {{.Config.Labels}} {{.Mounts}} {{.HostConfig.RestartPolicy}} {{.HostConfig.LogConfig}} {{json .Config.Labels}} {{json .HostConfig.RestartPolicy}} {{json .HostConfig.LogConfig}}", "c1-web")
    add("container inspect json fields", "container", "inspect", "-f", "{{json .State.Running}} {{json .Config.Cmd}} {{json .HostConfig.PortBindings}} {{.NetworkSettings.Ports}} {{.HostConfig.PortBindings}} {{json .Config.ExposedPorts}}", "c1-web")
    add("inspect state struct", "inspect", "-f", "{{.State}} {{.State.Running}} {{.State.Health}} {{print .State.ExitCode}}", "c1-exited")
    add("image inspect structs", "image", "inspect", "-f", "{{.RootFS}} {{json .RootFS}} {{.Config.Cmd}} {{json .Config.Env}} {{json .Config.Labels}} {{.Os}}", "{image}")
    add("image inspect platform", "image", "inspect", "--platform", "linux/arm64", "-f", "{{.Os}}/{{.Architecture}}/{{.Variant}}", "{image}")
    add("image inspect platform empty", "image", "inspect", "--platform", "", "-f", "{{.Os}}", "{image}")
    add("image inspect platform bad", "image", "inspect", "--platform", "bogus/x/y/z", "{image}")
    add("info structs", "info", "--format", "{{.Plugins}} {{json .Swarm}} {{.Swarm}} {{json .RegistryConfig.Mirrors}} {{.ContainerdCommit.ID | len | printf \"%d\"}}")
    add("debug run", "-D", "run", "--rm", "{image}", "echo", "c8", times=True)
    add("debug run stdin", "-D", "run", "--rm", "-i", "{image}", "cat", stdin="c8 data\n", times=True)
    add("log level debug run", "-l", "debug", "run", "--rm", "{image}", "true", times=True)
    add("debug stats missing", "-D", "stats", "--no-stream", "c8-missing", times=True)
    add("log level fatal stats missing", "-l", "fatal", "stats", "--no-stream", "c8-missing")
    add("ps format size read", "ps", "-a", "--filter", "name=c1-", "--format", "{{.Names}} {{if .Size}}sized{{end}}")
    return c


def c9_cases() -> list[Case]:
    """Lane C9: methods of Docker's Go types in templates, the types their
    errors name, and config.json keys matched as Go's encoding/json matches
    them."""
    c: list[Case] = []

    def add(name: str, *args: str, **kw) -> None:
        c.append(Case(name, list(args), kw.pop("env", {}), group="c9", **kw))

    net_rm = ["-", "network", "rm", "c9net"]
    net = dict(setup=[net_rm, ["network", "create", "--subnet", "10.253.9.0/24", "--gateway", "10.253.9.1", "c9net"]], cleanup=[net_rm])
    add("network inspect methods", "network", "inspect", "--format", "{{.Created.IsZero}} {{.Created.Location}} {{range .IPAM.Config}}{{.Subnet.Bits}} {{.Subnet.Addr.Is4}} {{.Subnet.Masked}} {{.Subnet.Contains .Gateway}} {{.Gateway.IsPrivate}} {{.Gateway.Next}} {{.Gateway.As4}}{{end}}", "c9net", **net)
    add("network inspect time methods", "network", "inspect", "--format", "{{.Created.Unix | printf \"%d\" | len}} {{.Created.Before .Created}} {{.Created.Sub .Created}} {{.Created.UTC.Location}}", "c9net", **net)
    add("container inspect methods", "container", "inspect", "--format", "{{.HostConfig.NetworkMode.IsBridge}} {{.HostConfig.NetworkMode.NetworkName}} {{.HostConfig.RestartPolicy.IsNone}} {{.HostConfig.IpcMode.IsPrivate}} {{range $p, $b := .NetworkSettings.Ports}}{{$p.Num}}/{{$p.Proto}} {{range $b}}{{.HostIP.Is4}} {{.HostIP.IsLoopback}}{{end}}{{end}}", "c1-web")
    add("container inspect method error", "container", "inspect", "--format", "{{.State.StartedAt.Unix}}", "c1-web")
    add("info type names", "info", "--format", "{{.NCPU.X}}")
    add("info named string argument", "info", "--format", "{{lower .Isolation}}")
    add("info error node", "info", "--format", "{{json.Name}}")
    add("ps psFormat in another case", "ps", "-a", "--filter", "name=c1-", config='{"PSFORMAT": "{{.Names}}|{{.Image}}"}', unordered=True)
    return c


def c12_cases() -> list[Case]:
    """Lane C12: config.json's detachKeys for attach, start, exec and run on
    a terminal, the flag before it, and an invalid one refused where Docker
    checks it."""
    c: list[Case] = []

    def add(name: str, *args: str, **kw) -> None:
        c.append(Case(name, list(args), kw.pop("env", {}), group="c12", **kw))

    def rm(*names: str) -> list[str]:
        return ["rm", "-f", *names]

    keys = '{"detachKeys": "ctrl-x"}'
    bogus = '{"detachKeys": "bogus"}'
    running = lambda name: ["run", "-dit", "--name", name, IMAGE, "cat"]
    state = lambda name: [["inspect", "-f", "{{.State.Running}}", name], rm(name)]
    echo = [("sleep", 1.0), ("send", b"inside\r"), ("expect", "inside\r\ninside")]
    add("c12 pty attach config detach keys", "attach", "c12-attach", config=keys, before=[rm("c12-attach"), running("c12-attach")], after=state("c12-attach"), pty=[*echo, ("send", b"\x18")])
    add("c12 pty attach flag before config", "attach", "--detach-keys", "ctrl-y", "c12-attachy", config=keys, before=[rm("c12-attachy"), running("c12-attachy")], after=state("c12-attachy"), pty=[*echo, ("send", b"\x18\x19")])
    add("c12 pty start config detach keys", "start", "-ai", "c12-start", config=keys, before=[rm("c12-start"), ["create", "-it", "--name", "c12-start", IMAGE, "cat"]], after=state("c12-start"), pty=[*echo, ("send", b"\x18")])
    add("c12 pty exec config detach keys", "exec", "-it", "c12-exec", "cat", config=keys, before=[rm("c12-exec"), running("c12-exec")], after=[["exec", "c12-exec", "true"], rm("c12-exec")], pty=[("sleep", 1.0), ("send", b"ab\r"), ("expect", "ab\r\nab"), ("send", b"\x18")])
    add("c12 pty run config detach keys", "run", "-it", "--name", "c12-run", IMAGE, "sh", config=keys, before=[rm("c12-run")], after=state("c12-run"), pty=[("expect", "# "), ("send", b"\x18")])
    add("c12 attach invalid config detach keys", "attach", "c12-bad", config=bogus, before=[rm("c12-bad"), running("c12-bad")], after=[rm("c12-bad")])
    add("c12 start invalid config detach keys", "start", "c12-bad", config=bogus, before=[rm("c12-bad"), ["create", "--name", "c12-bad", IMAGE, "true"]], after=state("c12-bad"))
    add("c12 exec invalid config detach keys", "exec", "c12-bad", "echo", "ran", config=bogus, before=[rm("c12-bad"), running("c12-bad")], after=[rm("c12-bad")])
    return c


def c10_cases() -> list[Case]:
    """Lane C10: manifest inspect, create, annotate, push and rm against
    the htpasswd registry over plain HTTP ({registry}) and a second one
    with the same users over TLS with a self-signed certificate
    ({tls_registry}), both emptied and then filled with
    tests/client/registry_seed.py's fixed images before every cell. The
    commands do not use the engine, so the cells show that neither
    client's answer depends on it. Local lists are made by the Docker CLI
    in the cell's own config directory; probes print the cell's manifest
    store and what a push left in the registry."""
    c: list[Case] = []
    seed = ["@sh", "python3 -I {fixtures}/../registry_seed.py http://{registry} {registry_user}:{registry_password} && python3 -I {fixtures}/../registry_seed.py https://{tls_registry} {registry_user}:{registry_password}"]
    auths = '{"auths": {"{registry}": {"auth": "{registry_auth}"}, "{tls_registry}": {"auth": "{registry_auth}"}}}'

    def add(name: str, *args: str, **kw) -> None:
        kw.setdefault("config", auths)
        kw["setup"] = [seed, *kw.get("setup", [])]
        c.append(Case(name, list(args), kw.pop("env", {}), group="c10", registry=True, tls=True, **kw))

    def made(*args: str) -> list[str]:
        return ["@sh", "{docker} --config {tmp}/config manifest " + " ".join(args) + " >/dev/null"]

    store = ["@sh", "cd {tmp}/config/manifests 2>/dev/null || { echo no store; exit 0; }; for d in *; do for f in \"$d\"/*; do echo \"== $f\"; cat \"$f\"; echo; done; done"]
    pushed = lambda repo, ref, scheme="http", where="{registry}": ["@sh", f"curl -sk -u {{registry_user}}:{{registry_password}} -H 'Accept: application/vnd.docker.distribution.manifest.list.v2+json' -H 'Accept: application/vnd.oci.image.index.v1+json' -H 'Accept: application/vnd.docker.distribution.manifest.v2+json' -H 'Accept: application/vnd.oci.image.manifest.v1+json' {scheme}://{where}/v2/{repo}/manifests/{ref}; echo"]
    app = "{registry}/c10/app"
    tls_app = "{tls_registry}/c10/app"
    for command in ("manifest", "manifest inspect", "manifest create", "manifest annotate", "manifest push", "manifest rm"):
        c.append(Case(f"help {command}", [*command.split(), "--help"], {}, help=True, group="c10"))
    c.append(Case("help manifest command", ["help", "manifest", "push"], {}, help=True, group="c10"))
    c.append(Case("manifest alone", ["manifest"], {}, group="c10"))
    c.append(Case("manifest unknown command", ["manifest", "bogus"], {}, group="c10"))
    for name, args in [("inspect no argument", []), ("inspect three arguments", ["a", "b", "c"])]:
        c.append(Case(f"manifest {name}", ["manifest", "inspect", *args], {}, group="c10"))
    c.append(Case("manifest create one argument", ["manifest", "create", "x"], {}, group="c10"))
    c.append(Case("manifest annotate one argument", ["manifest", "annotate", "x"], {}, group="c10"))
    c.append(Case("manifest push two arguments", ["manifest", "push", "a", "b"], {}, group="c10"))
    c.append(Case("manifest rm no argument", ["manifest", "rm"], {}, group="c10"))
    c.append(Case("manifest inspect bad flag", ["manifest", "inspect", "--bogus", "x"], {}, group="c10"))
    c.append(Case("manifest annotate bad os-features", ["manifest", "annotate", "a", "b", "--os-features", 'x"y'], {}, group="c10"))
    c.append(Case("manifest inspect bad reference", ["manifest", "inspect", "bad@@ref"], {}, group="c10"))

    add("manifest inspect plain http", "manifest", "inspect", f"{app}:schema2")
    add("manifest inspect schema2", "manifest", "inspect", "--insecure", f"{app}:schema2")
    add("manifest inspect schema2 verbose", "manifest", "inspect", "--insecure", "-v", f"{app}:schema2")
    add("manifest inspect oci verbose", "manifest", "inspect", "--insecure", "--verbose", f"{app}:oci")
    add("manifest inspect windows verbose", "manifest", "inspect", "--insecure", "-v", f"{app}:win")
    add("manifest inspect artifact verbose", "manifest", "inspect", "--insecure", "-v", f"{app}:artifact")
    add("manifest inspect final newline", "manifest", "inspect", "--insecure", f"{app}:spaced")
    add("manifest inspect config gone", "manifest", "inspect", "--insecure", f"{app}:noconfig")
    add("manifest inspect index", "manifest", "inspect", "--insecure", f"{app}:index")
    add("manifest inspect index verbose", "manifest", "inspect", "--insecure", "-v", f"{app}:index")
    add("manifest inspect list", "manifest", "inspect", "--insecure", f"{app}:list")
    add("manifest inspect list verbose", "manifest", "inspect", "--insecure", "-v", f"{app}:list")
    add("manifest inspect missing tag", "manifest", "inspect", "--insecure", f"{app}:nosuch")
    add("manifest inspect by digest", "manifest", "inspect", "--insecure", f"{app}@sha256:411b67a7744f6c6b2bd7598c0751dce3f368e2ef35185b10e3d489569e944e67")
    add("manifest inspect no credentials", "manifest", "inspect", "--insecure", f"{app}:schema2", config="{}")
    add("manifest inspect wrong password", "manifest", "inspect", "--insecure", f"{app}:schema2", config='{"auths": {"{registry}": {"auth": "YzR1c2VyOmM0LXdyb25n"}}}')
    add("manifest inspect tls untrusted", "manifest", "inspect", f"{tls_app}:schema2")
    add("manifest inspect tls insecure", "manifest", "inspect", "--insecure", "-v", f"{tls_app}:oci")
    add("manifest inspect refused", "manifest", "inspect", "127.0.0.1:1/c10/app:1")

    add("manifest create", "manifest", "create", "--insecure", "{registry}/c10/list:1", f"{app}:schema2", f"{app}:oci", probes=[store])
    add("manifest create exists", "manifest", "create", "--insecure", "{registry}/c10/list:1", f"{app}:win", setup=[made("create", "--insecure", "{registry}/c10/list:1", f"{app}:schema2")], probes=[store])
    add("manifest create amend", "manifest", "create", "--amend", "--insecure", "{registry}/c10/list:1", f"{app}:win", setup=[made("create", "--insecure", "{registry}/c10/list:1", f"{app}:schema2")], probes=[store])
    add("manifest create from a list", "manifest", "create", "--insecure", "{registry}/c10/list:1", f"{app}:index", probes=[store])
    add("manifest create plain http", "manifest", "create", "{registry}/c10/list:1", f"{app}:schema2", probes=[store])
    add("manifest create bad list name", "manifest", "create", "bad@@ref", f"{app}:schema2")

    two = [made("create", "--insecure", "{registry}/c10/list:1", f"{app}:schema2", f"{app}:oci")]
    add("manifest annotate", "manifest", "annotate", "{registry}/c10/list:1", f"{app}:oci", "--os-features", "x,y,x", "--os-version", "1.2", "--variant", "v9", setup=two, probes=[store])
    add("manifest annotate missing", "manifest", "annotate", "{registry}/c10/list:1", f"{app}:win", "--os", "linux", setup=two)
    add("manifest annotate invalid arch", "manifest", "annotate", "{registry}/c10/list:1", f"{app}:oci", "--arch", "a b", setup=two, probes=[store])
    add("manifest annotate no platform", "manifest", "annotate", "{registry}/c10/a:1", f"{app}:artifact", "--variant", "v1", setup=[made("create", "--insecure", "{registry}/c10/a:1", f"{app}:artifact")], probes=[store])
    add("manifest inspect local list", "manifest", "inspect", "{registry}/c10/list:1", setup=two)
    add("manifest inspect local list verbose", "manifest", "inspect", "-v", "{registry}/c10/list:1", setup=two)
    add("manifest inspect local entry", "manifest", "inspect", "{registry}/c10/list:1", f"{app}:oci", setup=two)
    add("manifest inspect local entry missing", "manifest", "inspect", "{registry}/c10/list:1", f"{app}:win", setup=two)

    add("manifest push same repository", "manifest", "push", "--insecure", f"{app}:both", setup=[made("create", "--insecure", f"{app}:both", f"{app}:schema2", f"{app}:oci")], probes=[pushed("c10/app", "both")])
    add("manifest push other repository", "manifest", "push", "--insecure", "{registry}/c10/list:1", setup=two, probes=[pushed("c10/list", "1"), store])
    add("manifest push purge", "manifest", "push", "--insecure", "--purge", "{registry}/c10/list:1", setup=two, probes=[pushed("c10/list", "1"), store])
    add("manifest push windows", "manifest", "push", "--insecure", "{registry}/c10/w:1", setup=[made("create", "--insecure", "{registry}/c10/w:1", f"{app}:win", f"{app}:schema2")], probes=[pushed("c10/w", "1")])
    add("manifest push plain http", "manifest", "push", "{registry}/c10/list:1", setup=two, probes=[pushed("c10/list", "1")])
    add("manifest push tls", "manifest", "push", "--insecure", "{tls_registry}/c10/list:1", setup=[made("create", "--insecure", "{tls_registry}/c10/list:1", f"{tls_app}:oci", f"{tls_app}:win")], probes=[pushed("c10/list", "1", "https", "{tls_registry}")])
    add("manifest push no platform", "manifest", "push", "--insecure", "{registry}/c10/a:1", setup=[made("create", "--insecure", "{registry}/c10/a:1", f"{app}:artifact")])
    add("manifest push other registry", "manifest", "push", "--insecure", "{tls_registry}/c10/x:1", setup=[made("create", "--insecure", "{tls_registry}/c10/x:1", f"{app}:oci")])
    add("manifest push missing", "manifest", "push", "--insecure", "{registry}/c10/nosuch:1")

    add("manifest rm", "manifest", "rm", "{registry}/c10/list:1", setup=two, probes=[store])
    add("manifest rm missing and bad", "manifest", "rm", "{registry}/c10/list:1", "{registry}/c10/nosuch:1", "bad@@ref", setup=two, probes=[store])
    return c


DURATION = re.compile(r"\b(\d+|About an?|Less than a) (second|seconds|minute|minutes|hour|hours|day|days|week|weeks|month|months|year|years)\b")
PADDING = re.compile(r" {2,}")
HEX_ID = re.compile(r"\b[0-9a-f]{64}\b|\b[0-9a-f]{12}\b")
TEMP_MOUNT = re.compile(r"containerd-mount\d+")
SIZE = re.compile(r"\b\d+(\.\d+)?[kMGT]?B\b")
JSON_TIME = re.compile(r'"(time|timeNano)":\d+')
# The address Go's fmt prints for a pointer inside a struct, which differs
# from run to run.
GO_POINTER = re.compile(r"\b0x[0-9a-f]{6,}\b")
TIMESTAMP = re.compile(r"\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:?\d{2})?( [A-Z]{2,5})?")


def program_name(text: str) -> str:
    text = re.sub(r"^docker: ", "ctrs client: ", text, flags=re.M).replace("unknown command: docker ", "unknown command: ctrs client ")
    text = text.replace("'docker ", "'ctrs client ").replace("Usage:  docker ", "Usage:  ctrs client ").replace('"docker image ', '"ctrs client image ')
    text = re.sub(r"^  docker (\S)", r"  ctrs client \1", text, flags=re.M)
    text = re.sub(r"^\tdocker ", "\tctrs client ", text, flags=re.M)
    text = re.sub(r"^    docker manifest ", "    ctrs client manifest ", text, flags=re.M).replace("**docker manifest**", "**ctrs client manifest**")
    return text.replace(", docker ", ", ctrs client ")


def normalize(text: str, ids: bool, times: bool) -> str:
    text = DURATION.sub("<duration>", text)
    text = GO_POINTER.sub("0xADDRESS", text)
    text = TEMP_MOUNT.sub("containerd-mount<n>", text)
    if ids:
        text = HEX_ID.sub("<id>", text)
    if times:
        text = TIMESTAMP.sub("<time>", text)
        text = JSON_TIME.sub(r'"\1":<time>', text)
    return PADDING.sub("  ", text)


def map_keys_sorted(line: str, labels: tuple[str, ...]) -> str:
    for label in labels:
        if line.startswith(label + " "):
            return label + " " + " ".join(sorted(line[len(label) + 1:].split(" ")))
    return line


def server_part(text: str) -> str:
    at = text.find("Server:")
    return text[at:] if at >= 0 else text


@dataclass
class Run:
    code: int
    out: str
    err: str
    raw: bytes = b""
    effects: str = ""
    rss: int = 0


def run(argv: list[str], env: dict[str, str], timeout: int = 120, stdin: bytes | None = None, cwd: str | None = None, signals: list[tuple[float, str]] | None = None) -> Run:
    if not signals:
        p = subprocess.run(argv, env=env, capture_output=True, timeout=timeout, check=False, input=stdin if stdin is not None else b"", cwd=cwd)
        return Run(p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace"), p.stdout)
    return stream_cases.run_signalled(argv, env, timeout, stdin, cwd, signals, Run)


def config_view(text: str) -> str:
    """A config.json's meaning: its JSON with keys sorted, an empty
    `auths` the same as none."""
    try:
        doc = json.loads(text)
    except json.JSONDecodeError:
        return text
    if isinstance(doc, dict) and doc.get("auths") == {}:
        del doc["auths"]
    return json.dumps(doc, sort_keys=True, indent=1)


def sha256(path: str) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def setup(docker: str, host: str, env: dict[str, str], port: int) -> None:
    def d(*args: str, check: bool = True) -> Run:
        r = run([docker, "-H", host, *args], env, timeout=600)
        if check and r.code != 0:
            raise SystemExit(f"setup failed on {host}: docker {' '.join(args)}: {r.err.strip()}")
        return r

    d("rm", "-f", "c1-web", "c1-exited", check=False)
    for image in (IMAGE, SECOND_IMAGE):
        if d("image", "inspect", image, check=False).code != 0:
            d("pull", "-q", image)
    d("tag", IMAGE, "c1/tagged:1")
    d("run", "-d", "--name", "c1-web", "--label", "c1.role=web", "-p", f"127.0.0.1:{port}:80", IMAGE, "sleep", "86400")
    d("run", "--name", "c1-exited", "--label", "c1.role=job", IMAGE, "true")


def make_context(config_dir: Path, host: str, cert_path: str = "") -> None:
    name = "c1ctx"
    meta = config_dir / "contexts" / "meta" / hashlib.sha256(name.encode()).hexdigest()
    meta.mkdir(parents=True, exist_ok=True)
    (meta / "meta.json").write_text(json.dumps({"Name": name, "Metadata": {}, "Endpoints": {"docker": {"Host": host, "SkipTLSVerify": False}}}))
    tls = config_dir / "contexts" / "tls" / hashlib.sha256(name.encode()).hexdigest()
    shutil.rmtree(tls, ignore_errors=True)
    if cert_path and host.startswith("tcp://"):
        (tls / "docker").mkdir(parents=True)
        for file in ("ca.pem", "cert.pem", "key.pem"):
            shutil.copy(Path(cert_path) / file, tls / "docker" / file)


def compare(a: Run, b: Run, case: Case, across_engines: bool) -> bool:
    def view(r: Run) -> tuple[int, str, str, str]:
        out, err = r.out, program_name(r.err)
        if case.help:
            out = program_name(out)
        if case.part == "server":
            out = server_part(out)
        ids, times = across_engines or case.ids, across_engines or case.times
        out, err = normalize(out, ids, times), normalize(err, ids, times)
        if case.sizes and not across_engines:
            out, err = SIZE.sub("<size>", out), SIZE.sub("<size>", err)
        if case.unordered:
            out = "\n".join(sorted(out.split("\n")))
        if case.map_lines:
            out = "\n".join(map_keys_sorted(line, case.map_lines) for line in out.split("\n"))
        if case.rows:
            out = stream_cases.keep_rows(out, case.rows)
        if case.frames:
            out = stream_cases.frames(out)
        return r.code, out, err, normalize(program_name(r.effects), ids, times)

    return view(a) == view(b)


STUB_HELPER = """#!{python}
# A throwaway docker-credential helper: it keeps credentials in a JSON file
# beside it and logs each call, so no case reaches a real credential store.
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
store = os.path.join(here, "store-" + os.path.basename(__file__) + ".json")
action, data = sys.argv[1], sys.stdin.read()
with open(os.path.join(here, "calls.log"), "a") as log:
    log.write(os.path.basename(__file__) + " " + action + " " + (json.loads(data).get("ServerURL", "") if action == "store" else data.strip()) + "\\n")
creds = json.load(open(store)) if os.path.exists(store) else {{}}
if action == "get":
    if data.strip() not in creds:
        print("credentials not found in native keychain")
        sys.exit(1)
    print(json.dumps(creds[data.strip()]))
elif action == "store":
    entry = json.loads(data)
    creds[entry["ServerURL"]] = entry
elif action == "erase":
    creds.pop(data.strip(), None)
elif action == "list":
    print(json.dumps({{k: v["Username"] for k, v in creds.items()}}))
json.dump(creds, open(store, "w"))
"""


def stub_helpers(directory: Path) -> None:
    """The stub helpers every cell's PATH starts with: `osxkeychain` (the
    macOS default store), `pass` and `secretservice` (the Linux defaults)
    and `c4stub`."""
    directory.mkdir(parents=True, exist_ok=True)
    for name in ("osxkeychain", "pass", "secretservice", "c4stub"):
        helper = directory / f"docker-credential-{name}"
        helper.write_text(STUB_HELPER.format(python=sys.executable))
        helper.chmod(0o755)


def refuse_real_helpers(path: str, stubs: Path) -> None:
    for entry in path.split(os.pathsep):
        if not entry or Path(entry).resolve() == stubs.resolve():
            continue
        try:
            found = [n for n in os.listdir(entry) if n.startswith("docker-credential-")]
        except OSError:
            continue
        if found:
            raise SystemExit(f"run.py: PATH entry {entry} holds credential helpers ({', '.join(found)}); remove it from PATH so no case can reach a real credential store")


def refuse_without_entrypoint(client: Path) -> None:
    """Plugins run the client again through the `ctrs-client` link beside
    it; without that link every plugin case would fail on its own."""
    link = client.with_name("ctrs-client")
    if not link.exists():
        raise SystemExit(f"run.py: --plugins needs the ctrs-client link beside the client: {link} is missing; `cargo xtask host` makes it")
    if not link.samefile(client):
        raise SystemExit(f"run.py: --plugins needs the ctrs-client link beside the client: {link} is not {client}; replace it with `ln -sf ctrs {link}`")


def oracle(docker: str, host: str, command: list[str], env: dict[str, str]) -> Run:
    """A setup, probe or cleanup step: Docker CLI arguments, `@sh COMMAND`
    for a shell command (with DOCKER_HOST set to the engine), and a
    leading `-` marks a step whose failure is expected."""
    if command[:1] == ["-"]:
        command = command[1:]
    if command[:1] == ["@sh"]:
        return run(["/bin/sh", "-c", command[1]], dict(env, DOCKER_HOST=host), timeout=600)
    return run([docker, "-H", host, *command], env, timeout=600)


def expand(words: list[str], values: dict[str, str]) -> list[str]:
    out = []
    for w in words:
        for k, v in values.items():
            w = w.replace("{" + k + "}", v)
        out.append(w)
    return out


def stdin_bytes(stdin: bytes | str | None, values: dict[str, str]) -> bytes | None:
    if not isinstance(stdin, str):
        return stdin
    text = expand([stdin], values)[0]
    return Path(text[len("@file:"):]).read_bytes() if text.startswith("@file:") else text.encode()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--reference", required=True, help="unix://, tcp:// or ssh:// endpoint of the reference Docker Engine")
    parser.add_argument("--ctrs", required=True, help="unix://, tcp:// or ssh:// endpoint of the ctrs engine")
    parser.add_argument("--docker", default="/opt/homebrew/bin/docker")
    parser.add_argument("--client", default="target/debug/ctrs")
    parser.add_argument("--out", default=".work/client-cells")
    parser.add_argument("--keep", action="store_true", help="leave the test containers")
    parser.add_argument("--group", default="all", help="c1, c3, c4, c7, c8, c9, c10, c12 or all")
    parser.add_argument("--select", "--case", dest="select", default="", help="run only the cases whose name matches this regular expression")
    parser.add_argument("--port", type=int, help="host port c1-web publishes; defaults to an available port")
    parser.add_argument("--registry", default="", help="host:port of a throwaway htpasswd registry both engines reach, for the push, pull and login cases")
    parser.add_argument("--registry-user", default="c4user:c4pass", help="its user:password")
    parser.add_argument("--tls-registry", default="", help="host:port of a second throwaway htpasswd registry, over TLS with a self-signed certificate and the same user, for the manifest cases")
    parser.add_argument("--registry-reset", default="", help="shell command that empties the registry, run before each registry cell")
    parser.add_argument("--plugins", default="", help="directory holding the pinned docker-buildx, for the plugin credential cases")
    parser.add_argument("--env", action="append", default=[], metavar="KEY=VALUE", help="a variable every process the run starts gets")
    parser.add_argument("--client-env", action="append", default=[], metavar="KEY=VALUE", help="a variable the ctrs client cells get, after --env")
    parser.add_argument("--path", action="append", default=[], metavar="DIR", help="a directory put first on PATH, after the stub helpers")
    args = parser.parse_args()

    with socket.socket() as web_socket, socket.socket() as case_socket:
        web_socket.bind(("127.0.0.1", args.port or 0))
        case_socket.bind(("127.0.0.1", 0))
        web_port = web_socket.getsockname()[1]
        case_port = case_socket.getsockname()[1]

    for host in (args.reference, args.ctrs):
        if not host.startswith(("unix://", "tcp://", "ssh://")):
            raise SystemExit(f"run.py: {host}: only unix://, tcp:// and ssh:// endpoints are qualified")
    def assignments(flag: str, given: list[str]) -> dict[str, str]:
        pairs = {}
        for item in given:
            key, sep, value = item.partition("=")
            if not key or not sep:
                parser.error(f"{flag} {item}: expected KEY=VALUE")
            pairs[key] = value
        return pairs

    extra_env = assignments("--env", args.env)
    client_env = assignments("--client-env", args.client_env)
    if args.plugins:
        refuse_without_entrypoint(Path(args.client).resolve())
        args.plugins = str(Path(args.plugins).resolve())
    out = Path(args.out)
    if out.exists():
        shutil.rmtree(out)
    out.mkdir(parents=True)
    short = scratch.Short("c1cells-", short=args.group != "c1" or bool(args.plugins))
    work = short.target
    (work / "tmp").mkdir()
    config_dir = work / "docker-config"
    config_dir.mkdir()
    stubs = work / "helpers"
    stub_helpers(stubs)
    if args.plugins:
        (config_dir / "cli-plugins").mkdir()
        (config_dir / "cli-plugins" / "docker-buildx").symlink_to((Path(args.plugins) / "docker-buildx").resolve())
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DOCKER_", "CTRS_SOCKET"))}
    env.update({"DOCKER_CONFIG": str(config_dir), "TZ": "UTC", "TMPDIR": str(short.path / "tmp"), "HOME": str(work), "PATH": os.pathsep.join([str(stubs), *(str(Path(d).resolve()) for d in args.path), "/usr/bin", "/bin", "/usr/sbin", "/sbin"])})
    env.update(extra_env)
    refuse_real_helpers(env["PATH"], stubs)

    version = run([args.docker, "--version"], env)
    if PINNED_DOCKER not in version.out:
        raise SystemExit(f"run.py: {args.docker} is {version.out.strip()}, not Docker CLI {PINNED_DOCKER}")
    client = str(Path(args.client).resolve())
    rev = subprocess.run(["git", "rev-parse", "--short", "HEAD"], capture_output=True, text=True, check=False).stdout.strip()
    dirty = subprocess.run(["git", "status", "--porcelain", "--untracked-files=no"], capture_output=True, text=True, check=False).stdout.strip()
    identity = {
        "env": extra_env,
        "client_env": client_env,
        "docker_cli": version.out.strip(),
        "docker_cli_sha256": sha256(os.path.realpath(args.docker)),
        "client": client,
        "client_sha256": sha256(client),
        "source": rev + ("+dirty" if dirty else ""),
        "registry": args.registry,
        "tls_registry": args.tls_registry,
    }
    engines = {"reference": args.reference, "ctrs": args.ctrs}
    for label, host in engines.items():
        v = run([args.docker, "-H", host, "version", "--format", "{{.Server.Platform.Name}}|{{.Server.Version}}|{{.Server.APIVersion}}"], env)
        if v.code != 0:
            raise SystemExit(f"run.py: {label} engine at {host} does not answer: {v.err.strip()}")
        identity[f"{label}_engine"] = f"{host} {v.out.strip()}"
        setup(args.docker, host, env, web_port)
    (out / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")

    user, _, password = args.registry_user.partition(":")
    registry_auth = base64.b64encode(f"{user}:{password}".encode()).decode()
    # Setup, probes and cleanup run with credentials of their own, so the
    # Docker CLI never looks for a default credential store or calls a
    # stub the case observes.
    oracle_config = work / "oracle-config"
    oracle_config.mkdir()
    (oracle_config / "config.json").write_text(json.dumps({"auths": {args.registry or "c4-oracle.invalid": {"auth": registry_auth}}}))
    selected = [c for c in cases() + stream_cases.cases(Case) + c4_cases() + c7_cases() + c8_cases() + c9_cases() + c10_cases() + c12_cases() if (args.group == "all" or c.group == args.group) and re.search(args.select, c.name)]
    rows = []
    totals: dict[str, list[int]] = {cell: [0, 0] for cell in ("engine", "client", "integrated")}
    for case in selected:
        if case.registry and not args.registry:
            print(f"{case.name:40} skipped: no --registry")
            continue
        if case.tls and not args.tls_registry:
            print(f"{case.name:40} skipped: no --tls-registry")
            continue
        if case.plugin and not args.plugins:
            print(f"{case.name:40} skipped: no --plugins")
            continue
        results: dict[str, Run] = {}
        for label, host in engines.items():
            make_context(config_dir, host, extra_env.get("DOCKER_CERT_PATH", ""))
            values = {"fixtures": str(Path(__file__).resolve().parent / "fixtures"), "registry": args.registry, "tls_registry": args.tls_registry, "registry_user": user, "registry_password": password, "registry_auth": registry_auth, "stubs": str(stubs), "image": IMAGE, "second": SECOND_IMAGE, "docker": args.docker, "plugins": args.plugins, "case_port": str(case_port)}
            if case.once:
                values["since"] = str(int(time.time()) - 1)
                for command in case.once:
                    r = oracle(args.docker, host, expand(command, values), dict(env, DOCKER_CONFIG=str(oracle_config)))
                    if r.code != 0 and command[:1] != ["-"]:
                        print(f"  once on {label}: {' '.join(command)}: {r.err.strip()}", file=sys.stderr)
                values["until"] = str(int(time.time()) + 1)
                time.sleep(2)
            for who, argv in (("docker", [args.docker]), ("client", [client, "client"])):
                cell = work / f"cell-{len(rows)}-{label}-{who}"
                cell.mkdir()
                values["tmp"] = str(cell)
                cell_config = cell / "config"
                shutil.copytree(config_dir, cell_config, symlinks=True)
                if case.config is not None:
                    (cell_config / "config.json").write_text(expand([case.config], values)[0])
                for f in stubs.glob("store-*.json"):
                    f.unlink()
                (stubs / "calls.log").unlink(missing_ok=True)
                case_env = {k: expand([v], values)[0] for k, v in case.env.items()}
                oracle_env = dict(env, DOCKER_CONFIG=str(cell_config), **case_env)
                cell_env = dict(env, **(client_env if who == "client" else {}), DOCKER_CONFIG=str(cell_config), **case_env)
                if case.registry and args.registry_reset:
                    subprocess.run(args.registry_reset, shell=True, capture_output=True, check=False)
                for command in case.setup:
                    r = oracle(args.docker, host, expand(command, values), dict(oracle_env, DOCKER_CONFIG=str(oracle_config)))
                    if r.code != 0 and command[:1] != ["-"]:
                        print(f"  setup on {label}: {' '.join(command)}: {r.err.strip()}", file=sys.stderr)
                uses_host = not any(a in ("-H", "--context") for a in case.args) and "DOCKER_CONTEXT" not in case.env
                full = argv + (["-H", host] if uses_host else []) + expand(case.args, values)
                if case.before or case.after or case.local is not None or case.pty is not None or case.signals:
                    r = stream_cases.run_cell(case, full, cell_env, args.docker, host, work, Run, run, oracle_env)
                else:
                    r = run(full, cell_env, stdin=stdin_bytes(case.stdin, values), timeout=600)
                    if case.stdout_tar:
                        r.out = stream_cases.tar_listing(r.raw, case.tar_times)
                extra = []
                for probe in case.probes:
                    pr = oracle(args.docker, host, expand(probe, values), dict(oracle_env, DOCKER_CONFIG=str(oracle_config)))
                    extra.append(f"probe {' '.join(probe)}: {pr.code}\n{pr.out}{pr.err}")
                for path in case.tars:
                    target = Path(expand([path], values)[0])
                    listing = stream_cases.tar_listing(target.read_bytes(), case.tar_times) if target.exists() else "<no file>\n"
                    mode = oct(target.stat().st_mode & 0o777) if target.exists() else "-"
                    extra.append(f"file {path} {mode}:\n{listing}")
                if case.keep_config:
                    cfg = cell_config / "config.json"
                    extra.append("config.json:\n" + (config_view(cfg.read_text()) if cfg.exists() else "<none>") + "\n")
                    calls = stubs / "calls.log"
                    extra.append("helper calls:\n" + (calls.read_text() if calls.exists() else ""))
                    for store in sorted(stubs.glob("store-*.json")):
                        extra.append(f"{store.name}: {json.dumps(json.loads(store.read_text()), sort_keys=True)}\n")
                r.effects += "".join(extra).replace(str(cell), "{tmp}")
                r.out, r.err = r.out.replace(str(cell), "{tmp}"), r.err.replace(str(cell), "{tmp}")
                for command in case.cleanup:
                    oracle(args.docker, host, expand(command, values), dict(oracle_env, DOCKER_CONFIG=str(oracle_config)))
                results[f"{who}-{label}"] = r
                slug = re.sub(r"[^a-z0-9]+", "-", case.name.lower()).strip("-")
                for stream, text in (("out", r.out), ("err", r.err), ("effects", r.effects)):
                    (out / f"{slug}.{who}-{label}.{stream}").write_text(text)
                (out / f"{slug}.{who}-{label}.code").write_text(f"{r.code}\n")
                if case.rss_limit_mib is not None:
                    (out / f"{slug}.{who}-{label}.rss").write_text(f"{r.rss}\n")
        for cell in work.glob("cell-*"):
            shutil.rmtree(cell, ignore_errors=True)
        shutil.rmtree(work / "local", ignore_errors=True)
        ref = results["docker-reference"]
        engine_ok = case.identity or compare(ref, results["docker-ctrs"], case, across_engines=True)
        client_ok = compare(ref, results["client-reference"], case, across_engines=False)
        if case.rss_limit_mib is not None:
            for label in engines:
                peak = results[f"client-{label}"].rss
                if peak > case.rss_limit_mib << 20:
                    client_ok = False
                print(f"  rss {label}: docker {results[f'docker-{label}'].rss >> 20} MiB, ctrs client {peak >> 20} MiB (limit {case.rss_limit_mib} MiB)")
        agree_ok = compare(results["docker-ctrs"], results["client-ctrs"], case, across_engines=False)
        integrated_ok = agree_ok and engine_ok
        for cell, ok in (("engine", engine_ok), ("client", client_ok), ("integrated", integrated_ok)):
            totals[cell][0 if ok else 1] += 1
        integrated = "pass" if integrated_ok else ("engine gap" if agree_ok else "fail")
        engine = "identity" if case.identity else ("pass" if engine_ok else "differs")
        rows.append([case.name, str(ref.code), engine, "pass" if client_ok else "fail", integrated, case.note])
        print(f"{case.name:40} ref={ref.code:<3} engine={engine:8} client={'pass' if client_ok else 'FAIL':5} integrated={integrated}", flush=True)

    with open(out / "results.tsv", "w") as f:
        f.write("case\treference exit\tengine (docker x ctrs)\tclient (ctrs client x reference)\tintegrated (ctrs client x ctrs)\tnote\n")
        for row in rows:
            f.write("\t".join(row) + "\n")
    print(json.dumps(identity, indent=2))
    for cell, (ok, bad) in totals.items():
        print(f"{cell}: {ok} pass, {bad} not")
    if not args.keep:
        for host in engines.values():
            run([args.docker, "-H", host, "rm", "-f", "c1-web", "c1-exited"], env)
    short.close()
    return 0 if totals["client"][1] == 0 else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except KeyboardInterrupt:
        print("run.py: interrupted; the test containers c1-web and c1-exited may remain on both engines (the next run removes them)", file=sys.stderr)
        signal.signal(signal.SIGINT, signal.SIG_DFL)
        os.kill(os.getpid(), signal.SIGINT)
