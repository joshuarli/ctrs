//! Wire protocol between the ctrs host and the guest agent.
//!
//! Every frame is `len: u32 LE | kind: u16 LE | payload`, where `len` counts
//! `kind` plus `payload`. Encoding writes into a caller-owned buffer and
//! decoding borrows from one, so steady-state traffic never allocates.
//!
//! Strings are `u32 len | bytes`; string lists are `u32 count | strings`.
//! A [`Msg::LayerBegin`] frame is followed by exactly `size` raw bytes of the
//! layer blob, outside any frame, so bulk data is never copied into frames.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::vec::Vec;

/// vsock port the host listens on; the guest dials it once it is ready.
pub const HOST_PORT: u32 = 1024;

/// Largest frame either side will accept. Anything bigger is a protocol error,
/// which keeps a misbehaving peer from making us allocate without bound. More
/// than the environment and arguments of a program can take (6 MiB on Linux),
/// or the daemon takes of a request (8 MiB): a [`Run`](Msg::Run) carries both.
/// Whoever makes a frame of what a user gave checks it against [`max_frame`]:
/// one that is too long ends the connection, and every container with it.
pub const MAX_FRAME: usize = 16 << 20;

/// [`MAX_FRAME`] of an agent from before protocol 24.
pub const OLD_MAX_FRAME: usize = 1 << 20;

/// The largest frame that an agent which speaks `agent` accepts.
pub fn max_frame(agent: u16) -> usize {
    if agent < LONG_FRAMES_SINCE { OLD_MAX_FRAME } else { MAX_FRAME }
}

/// A usage measurement failed; this cannot be a normal `KIND NAME BYTES` line.
pub const USAGE_ERROR: &str = "!";
/// How Docker's refusal of an exec in a paused container ends, after its id.
/// The daemon refuses one itself; the agent, one that came as it was paused.
pub const PAUSED: &str = "is paused, unpause the container before exec";

/// Bytes before the payload: length plus kind.
pub const HEADER: usize = 6;

/// Largest `Output` chunk; keeps frames well under `MAX_FRAME` while making a
/// bulk stream cost one frame per few hundred KiB, not per 64 KiB.
pub const MAX_OUTPUT_CHUNK: usize = 512 * 1024;
/// Stdin bytes the host may have sent a process beyond what the guest has
/// reported consumed (`InputConsumed`). The guest buffers at most this much
/// for a process that is not reading; the host blocks the client instead.
pub const INPUT_WINDOW: usize = 4 << 20;

/// The wire version. The host refuses an agent with another one: 3 added
/// `InputConsumed`, which the host waits on, so an older agent would leave
/// a client's stdin blocked after `INPUT_WINDOW` bytes. 4 added
/// `UsageQuery`, which has no reply: an older agent's "unexpected" error
/// would be taken as the reply to the next request. 5 added `LayerFetch`,
/// the virtiofs layer source an older agent would answer "unexpected" to.
/// 6 added `HostFsEvents`, which an older agent would answer "unexpected" to.
/// 7 added the `Rescan` event kind, which a 6 agent fails to decode.
/// 8 added `HostRelay`, which an older agent would answer "unexpected" to.
/// 9 put a kind byte after the token on the `HostRelay` listener, for the
/// published-port legs the agent opens there; an 8 agent's header is short.
/// 10 added cpusets, memory reservation, swap and block IO weight to
/// [`Limits`], which a 9 agent reads short and would drop from `Update`.
/// 11 added the owner to [`CopySpec`], which a 10 agent ignores, so it
/// would leave the archive's owners where `docker cp -a` names a user.
/// 12 added `RelayDial`, which an 11 agent would answer "bad frame" to,
/// taken as the reply to the next request.
/// 13 added `LayerBegin` as the first frame on a [`COPY_PORT`]
/// connection: a layer streamed while the host downloads it. A 12 agent
/// answers it with `Error` on that connection alone, and the host does not
/// send it to one.
/// 14 added `Reaped`, which a 13 host would take for the reply to the next
/// request; a 13 host refuses a 14 agent.
/// 15 added `CollectLayers` as the first frame on a [`COPY_PORT`]
/// connection. A 14 agent answers it with `Error` on that connection alone,
/// and the host does not send it to one: such an agent frees unused layers
/// when it starts, from `RetainLayers`.
/// 16 added `VolumeRemoved`, which a 15 host would take for the reply to
/// the next request; a 15 host refuses a 16 agent.
/// 17 added the mounts to [`CopySpec`], a trailing field a 16 agent ignores:
/// it copies into a stopped container's root below its volumes.
/// 18 added `LayerFetch` as the first frame on a [`COPY_PORT`] connection. A
/// 17 agent answers it with `Error` there, and the host does not send it one.
/// 19 added `copy_op::REMOVED`, which the host does not ask of an 18 agent.
/// 20 added `Names`, which the host does not send to a 19 agent.
/// 21 added `Keep`, which the host does not send to a 20 agent.
/// 22 added [`net_opts::LINK`] and `HostsAddress`. A 21 agent ignores the one,
/// so the host writes a link into /etc/hosts there, and is not sent the other.
/// 23 answers `Run` and `Exec` with `Ack`, and says later whether the program
/// started, with `Started` or the added `NotStarted`. A 22 host would take
/// those for the reply to the next request; it refuses a 23 agent.
/// 24 takes and sends frames of up to [`MAX_FRAME`]; they had 1 MiB before.
/// 25 takes `TopQuery` as the first frame on a [`COPY_PORT`] connection.
pub const PROTOCOL: u16 = 25;

/// The first protocol whose agent takes `LayerBegin` as the first frame on
/// a [`COPY_PORT`] connection.
pub const COPY_PORT_STREAMS_SINCE: u16 = 13;

/// The first protocol whose agent takes `CollectLayers`.
pub const COLLECT_LAYERS_SINCE: u16 = 15;

/// The first protocol whose agent answers `RemoveVolume` with
/// `VolumeRemoved`.
pub const VOLUME_REMOVED_SINCE: u16 = 16;

/// The first protocol whose agent mounts a stopped container's volumes for a
/// copy ([`CopySpec::mounts`]).
pub const COPY_MOUNTS_SINCE: u16 = 17;

/// The first protocol whose agent takes `LayerFetch` as the first frame on a
/// [`COPY_PORT`] connection.
pub const COPY_PORT_FETCHES_SINCE: u16 = 18;

/// The first protocol whose agent takes [`copy_op::REMOVED`].
pub const REMOVED_SINCE: u16 = 19;

/// The first protocol whose agent takes `Names`.
pub const NAMES_SINCE: u16 = 20;

/// The first protocol whose agent takes `Keep`.
pub const KEEP_SINCE: u16 = 21;

/// The first protocol whose agent's DNS knows links, and that takes
/// `HostsAddress`.
pub const LINKS_SINCE: u16 = 22;

/// The first protocol whose agent goes on with other requests while a program
/// starts: `Started` and `NotStarted` are no replies there.
pub const STARTS_APART_SINCE: u16 = 23;

/// The first protocol whose agent takes frames longer than [`OLD_MAX_FRAME`].
pub const LONG_FRAMES_SINCE: u16 = 24;

/// The first protocol whose agent answers `TopQuery` on a [`COPY_PORT`]
/// connection, apart from its other requests.
pub const TOP_APART_SINCE: u16 = 25;

/// The oldest agent this host works with. Everything an agent from
/// `MIN_AGENT_PROTOCOL` up to [`PROTOCOL`] lacks is something the host
/// asks for on a connection of its own, only of an agent that has it, or,
/// for `Reaped` and `VolumeRemoved`, does without.
pub const MIN_AGENT_PROTOCOL: u16 = 12;

/// On a Linux host the daemon tells the agent whose records it keeps, in its
/// environment: their directory, and the id in that directory's
/// [`RECORDS_ID_FILE`]. An agent refuses data that belongs to others, with
/// `Error` in place of its `Hello`.
pub const RECORDS_DIR_ENV: &str = "CTRS_RECORDS_DIR";
pub const RECORDS_ID_ENV: &str = "CTRS_RECORDS_ID";
pub const RECORDS_ID_FILE: &str = "engine.id";

/// Why data without an owner looks like another engine's, set only then: one
/// of the two below. The agent refuses such data until it is handed over.
pub const RECORDS_DOUBT_ENV: &str = "CTRS_RECORDS_DOUBT";
/// No agent ever started with these records.
pub const DOUBT_NEW: &str = "new";
/// None of the containers in the data is in these records, which have some
/// that ran.
pub const DOUBT_UNMATCHED: &str = "unmatched";

/// Whether a host speaking [`PROTOCOL`] works with an agent that speaks
/// `agent`: never a newer one, whose additions it cannot know.
pub fn agent_supported(agent: u16) -> bool {
    (MIN_AGENT_PROTOCOL..=PROTOCOL).contains(&agent)
}

/// The most different layers an image may have: overlayfs stacks 500
/// directories, and one is the container's init layer.
pub const MAX_LAYERS: usize = 499;

/// The most a layer of `compressed` bytes may expand to. The blob's digest
/// covers only its compressed bytes, so a tiny, digest-valid layer could
/// otherwise expand without limit onto the disk (on a Linux host or in WSL,
/// the host's own). 256x the compressed size, never below 1 GiB nor above
/// 64 GiB. The agent refuses a layer past it, and the host makes none.
pub fn expansion_cap(compressed: u64) -> u64 {
    compressed.saturating_mul(256).clamp(1 << 30, 64 << 30)
}

/// The byte a host sends after a streamed layer's last blob byte on a
/// [`COPY_PORT`] connection, once the blob has passed its digest check: the
/// guest installs the layer only then. Any other byte, or the end of the
/// stream, discards it.
pub const LAYER_COMMIT: u8 = 0xC0;

// A view decoded from one frame and used in place, never stored: boxing
// the big variants would cost an allocation per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Msg<'a> {
    /// Guest → host, sent once on connect.
    Hello(Hello),
    /// Either direction; the peer answers with `Pong` carrying the same value.
    Ping(u64),
    Pong(u64),
    /// Host → guest: flush and power off.
    Shutdown,
    /// Guest → host: a human-readable failure. In place of `Hello`, why the
    /// agent does not start.
    Error(&'a str),
    /// Host → guest: report current resource use.
    StatsRequest,
    /// Guest → host: answer to `StatsRequest`.
    Stats(Stats),
    /// Host → guest: is this layer already unpacked? Answered by `LayerStatus`.
    LayerQuery(&'a str),
    LayerStatus(bool),
    /// Host → guest: the layer blob is a file the guest reads itself over
    /// the Mac's virtiofs share (faster than the conn's byte stream).
    /// `path` is the guest-side absolute path under `/mnt/mac`. Answered
    /// by `LayerStored` like `LayerBegin`, or `Error` when unreadable. Also
    /// the first frame on a [`COPY_PORT`] connection (protocol 18).
    LayerFetch(LayerFetch<'a>),
    /// Host → guest: the next `size` raw bytes on the stream are this layer's
    /// blob. Answered by `LayerStored` or `Error`. Also the first frame on a
    /// [`COPY_PORT`] connection (protocol 13): the blob follows as the host
    /// downloads it, then [`LAYER_COMMIT`], and the guest answers on that
    /// connection.
    LayerBegin(LayerBegin<'a>),
    LayerStored(LayerStored),
    /// Host → guest: start a container. Answered by `Ack`, or by `Error` when
    /// nothing was started. After the `Ack` comes `Started`, any number of
    /// `Output` and `Exited`, or `NotStarted` alone, each with the
    /// container's `id` and between the replies to other requests. An agent
    /// from before protocol 23 answers with `Started` or `Error`.
    Run(RunSpec<'a>),
    /// Guest → host: the program runs, or still has not begun after 10 s.
    Started { id: &'a str, pid: u32 },
    /// Guest → host, in place of `Started` (protocol 23): why it does not.
    NotStarted { id: &'a str, error: &'a str },
    /// A chunk of a process's output. `time_ns` is the guest's wall clock (Unix
    /// nanoseconds) when it read the chunk, a trailing field: 0 from an agent that
    /// does not stamp, which the host then stamps itself, and ignored by a host
    /// that does not read it. The Mac clock resolves 1 us, the guest's 1 ns, and
    /// Docker's log timestamps are nanoseconds.
    Output { id: &'a str, stream: Stream, data: &'a [u8], time_ns: u64 },
    Exited(Exited<'a>),
    /// Guest → host, no reply: a process whose output and exit go on its own
    /// connection ([`EXEC_PORT`]) was reaped. Its `Exited` follows on that
    /// connection after its output, which a slow reader can hold up.
    Reaped { id: &'a str },
    /// Host → guest: send `signal` to the container's process. No reply;
    /// the effect shows up as `Exited`.
    Kill { id: &'a str, signal: u32 },
    /// Host → guest: delete a stopped container's writable layer. No reply.
    Remove { id: &'a str },
    /// Host → guest: set the wall clock (Unix nanoseconds). No reply. Sent
    /// on connect; the guest has no other source of real time.
    SetTime(u64),
    /// Host → guest: bytes for a process's stdin (container or exec). No reply.
    Input { id: &'a str, data: &'a [u8] },
    /// Host → guest: end of stdin. No reply.
    CloseStdin { id: &'a str },
    /// Host → guest: terminal size for a TTY process. No reply.
    Resize { id: &'a str, rows: u16, cols: u16 },
    /// Guest → host: the process took `bytes` more of its stdin, so the
    /// host may send that much more (see `INPUT_WINDOW`). Unsolicited.
    InputConsumed { id: &'a str, bytes: u32 },
    /// Host → guest: forward a published port in the kernel (nftables
    /// DNAT) instead of relaying it. Answered by `Ack` or `Error`. In the VM
    /// TCP only, and only from the uplink's gateway (see `UplinkQuery`).
    Publish(Publish<'a>),
    /// Host → guest: drop every `Publish` for this id. No reply.
    Unpublish { id: &'a str },
    /// Host → guest: run another process inside a running container.
    /// Answered like `Run`, all with `exec_id`.
    Exec(ExecSpec<'a>),
    /// Host → guest: delete every stopped container's files except these.
    /// Sent once after connecting. No reply.
    Retain(StrList<'a>),
    /// Host → guest: delete every unpacked layer except these (by blob
    /// digest), and any left half-written. Sent once after connecting,
    /// before anything runs. No reply.
    RetainLayers(StrList<'a>),
    /// Host → guest, first frame on a connection to [`COPY_PORT`] (protocol
    /// 15), at any time: delete every unpacked layer except these (by blob
    /// digest). Unlike `RetainLayers` it leaves unpacks under way alone. The
    /// guest answers `Ack` on that connection once no other layer is in its
    /// store any more, or `Error`, then deletes their files and closes the
    /// connection when that is done.
    CollectLayers(StrList<'a>),
    /// Asks how much disk the guest's layers, containers and volumes use.
    UsageQuery,
    /// The reply: one `KIND NAME BYTES` line per entry, KIND `l` (an
    /// unpacked layer, by blob hex), `c` (a container's writable layer, by
    /// id), `i` (a container's init layer, by id) or `v` (a volume, by
    /// name). BYTES is what it takes on disk. A reader skips a KIND it does
    /// not know.
    Usage(StrList<'a>),
    /// Guest → host: memory is tight right now (a PSI trigger fired); grow
    /// the VM's memory. No reply.
    MemoryPressure,
    /// Host → guest: delete a named volume's data. Answered by
    /// `VolumeRemoved`, which is not a reply in turn (protocol 16; an older
    /// agent answers nothing).
    RemoveVolume { name: &'a str },
    /// Guest → host, for each `RemoveVolume`: the volume's data is gone, or
    /// was never there. With `error`, why some or all of it still is.
    /// What stays after an `error` is now the data of a volume by the name
    /// `left`, so that a new one by the old name starts empty; it is where it
    /// was if that is empty, as from an agent that does not say.
    VolumeRemoved { name: &'a str, error: Option<&'a str>, left: &'a str },
    /// Host → guest, first frame on a connection to [`COPY_PORT`]: copy
    /// files into or out of a container (`docker cp`). `layers` lets the
    /// guest mount a container that is not running. For `copy_op::IN` raw
    /// tar bytes follow until the host shuts its side, then the guest answers
    /// `CopyDone` or `Error`. For `OUT` and `STAT` the guest answers
    /// `CopyStat` or `Error`; for `OUT` raw tar bytes follow until it closes.
    Copy(CopySpec<'a>),
    /// Guest → host: the copied path's metadata, and its target if a link.
    CopyStat { entry: FsEntry<'a>, link: &'a str },
    CopyDone,
    /// Host → guest: change a running container's limits. Answered by `Ack` or `Error`.
    Update { id: &'a str, limits: Limits },
    /// Host → guest: freeze (pause) or thaw a container. Answered by `Ack` or `Error`.
    Freeze { id: &'a str, frozen: bool },
    /// Host → guest: the running container `id` was started with
    /// [`run_flags::REMOVE`], and is to stay when this run of it exits: it is
    /// started again. Answered by `Ack`, or `Error` when it no longer runs.
    Keep { id: &'a str },
    /// Host → guest: a container's resource use. Answered by `ContainerStats` or `Error`.
    StatsQuery { id: &'a str },
    ContainerStats(ContainerStats),
    /// Host → guest: the container's processes. Answered by `Top` or `Error`.
    /// `ps_args` is the `ps` command line `docker top` runs, already split;
    /// a query without it is answered as `-ef` was, with no titles line.
    /// From protocol 25 on it is also the first frame on a [`COPY_PORT`]
    /// connection, whose only reply is the answer.
    TopQuery { id: &'a str, ps_args: Option<StrList<'a>> },
    /// With `ps_args`: the titles, then one process each, tab-separated.
    /// Without: tab-separated `uid pid ppid c stime tty time cmd`.
    Top(StrList<'a>),
    /// Host → guest: plug a running container into another bridge network
    /// as `ifname`. Answered by `Ack` or `Error`.
    NetAttach { id: &'a str, ifname: &'a str, net: NetSpec<'a> },
    /// Host → guest: unplug it again. Answered by `Ack` or `Error`.
    NetDetach { id: &'a str, ifname: &'a str, bridge: &'a str, ip: [u8; 4] },
    /// Host → guest: the names of the container `id`, which has `ip` on
    /// `bridge`, are these from now on, for the network's DNS. Answered by
    /// `Ack`, also when it does not have that address (any more): another may
    /// have it. `id` is a trailing field, empty from a host that leaves it
    /// out, whose names are for whoever has the address.
    Names { bridge: &'a str, ip: [u8; 4], names: StrList<'a>, id: &'a str },
    /// Host → guest: what /etc/hosts of the container `id` calls `name` first
    /// on a line has the address `ip` from now on (a `--link` whose container
    /// came back with another). Answered by `Ack`, also when it is gone.
    HostsAddress { id: &'a str, name: &'a str, ip: [u8; 4] },
    /// Host → guest: the TCP sockets a running container listens on.
    /// Answered by `Listening` or `Error`; an older agent answers `Error`.
    ListenQuery { id: &'a str },
    /// The container's `/proc/net/tcp` and `tcp6` lines in state LISTEN, as
    /// the kernel writes them.
    Listening(StrList<'a>),
    /// Host → guest: route `dst/prefix` through `via` in the VM (or remove
    /// that route), so the host's relay can reach addresses that live behind
    /// a container, such as a Kubernetes node's pods and services. Answered
    /// by `Ack` or `Error`; an older agent answers `Error`.
    Route { dst: [u8; 4], prefix: u8, via: [u8; 4], add: bool },
    /// Host → guest, in the VM: the uplink's address and the gateway it
    /// leased from (the Mac's side of the NAT network). Answered by `Uplink`,
    /// or `Error` with no lease yet; an older agent answers `Error`.
    UplinkQuery,
    Uplink { ip: [u8; 4], gateway: [u8; 4] },
    /// Host → guest: a network was removed; delete its bridge, and with it
    /// the bridge's addresses and routes, its DNS server and, with the last
    /// IPv6 network, the IPv6 NAT table. No reply; an older agent ignores it.
    RemoveBridge { bridge: &'a str },
    HostFsEvents { events: FsEvents<'a> },
    /// Host → guest, no reply: the daemon accepts `host.docker.internal`
    /// connections on the VM's NAT network at `addr:port`. Each connection
    /// opens with `token`, then the target's IPv4 address and big-endian port.
    HostRelay { addr: [u8; 4], port: u16, token: [u8; 16] },
    /// Host → guest, no reply: connect to the container at `ip:port` and
    /// dial the host's [`RELAY_DIAL_PORT`], sending `token` first. The
    /// connection then carries a published-port client's bytes up and the
    /// container's back in `u32 BE len | bytes` frames, ended by an empty
    /// frame, or a `u32::MAX` length alone when the connect was refused.
    /// Virtualization.framework stops every vsock connection of a VM while
    /// it cannot write a host-initiated connection's guest bytes into that
    /// connection's full host socket; for a guest-initiated one it holds
    /// back only that connection's bytes.
    RelayDial { token: [u8; 16], ip: [u8; 4], port: u16 },
    /// Success, for requests with nothing else to say.
    Ack,
}

/// vsock port of the guest's copy service: one connection per copy, per
/// or per streamed layer, as its first frame says.
pub const COPY_PORT: u32 = 1028;

/// vsock port the host listens on for per-exec output connections: the
/// guest dials it as each exec starts, introduces itself with
/// `u32 BE len | id`, then carries that exec's `Output` and `Exited`
/// frames so bulk streams bypass the multiplexed control connection.
pub const EXEC_PORT: u32 = 1031;

/// vsock port of the host's DNS relay (VM only). The agent sends a lookup
/// the VM's gateway resolver didn't answer as `u16 len | query`, as DNS over
/// TCP frames it, and gets `u16 len | reply` back: one lookup per connection.
pub const DNS_RELAY_PORT: u32 = 1037;

/// vsock port the host listens on for the connections `Msg::RelayDial` asks for.
pub const RELAY_DIAL_PORT: u32 = 1038;


pub mod copy_op {
    pub const IN: u8 = 1;
    pub const OUT: u8 = 2;
    pub const STAT: u8 = 3;
    /// The next three answer `CopyDone` (or `Error`), then send raw data
    /// until the connection closes.
    /// `docker diff`: lines of `A path`, `C path`, `D path`.
    pub const DIFF: u8 = 4;
    /// `docker export`: the whole filesystem, without mounts, as a tar.
    pub const EXPORT: u8 = 5;
    /// `docker commit`: the writable layer as an OCI layer tar (whiteouts as
    /// `.wh.` files).
    pub const COMMIT: u8 = 6;
    /// Fills the new volumes in `mounts` from the image of a container that
    /// is about to start, with `layers`, and answers `Ack`. Asked for only
    /// after [`super::VOLUMES_TO_FILL`].
    pub const FILL: u8 = 7;
    /// Answers `Ack` once nothing is left on the disk of what the guest was
    /// told to remove by one of the names in `layers`, container IDs and
    /// volume names, or `Error` if some of it stays (protocol 19).
    pub const REMOVED: u8 = 8;
}

pub mod copy_flags {
    /// Keep the archive's owners; otherwise root owns everything.
    pub const KEEP_OWNERS: u32 = 1;
    /// Refuse to replace a directory with a file or the reverse.
    pub const NO_OVERWRITE_DIR_NON_DIR: u32 = 2;
    /// `IN`: the archive comes as chunks, each `len: u32 LE | bytes`, and an
    /// empty one ends it. The guest then knows where it ends without the
    /// host half-closing the connection: Virtualization.framework on an
    /// Intel Mac with macOS 14 passes a half-close on as a full one, and the
    /// guest's answer fails with EPIPE.
    pub const CHUNKED: u32 = 4;
    /// `OUT`, `EXPORT`, `DIFF` and `COMMIT`: after its first frame the guest
    /// sends at most [`super::COPY_WINDOW`] bytes more than the host has
    /// acknowledged, and the host acknowledges with the `u64 BE` count of
    /// those bytes it has taken so far. Virtualization.framework stops every
    /// vsock connection of a VM, and the vCPU that kicks its queue, while it
    /// cannot write one connection's guest bytes into that connection's full
    /// host socket; so the host reads a copy without pause, and the window
    /// holds the guest back instead.
    pub const WINDOWED: u32 = 8;
}

pub const COPY_WINDOW: u64 = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopySpec<'a> {
    pub op: u8,
    pub id: &'a str,
    pub path: &'a str,
    pub flags: u32,
    pub layers: StrList<'a>,
    /// `IN`: the container user (`user`, `uid`, `user:group` or
    /// `uid:gid`, as its config names it) who owns every unpacked member,
    /// looked up in the container's /etc/passwd and /etc/group, as
    /// `docker cp -a` gives a container with a user. Empty: the archive's
    /// owners, as `KEEP_OWNERS` says.
    pub owner: &'a str,
    /// What the container mounts, as [`RunSpec::mounts`] lists it, for the
    /// guest to mount first when the container is not running. Empty for a
    /// copy of its root alone.
    pub mounts: StrList<'a>,
}

/// Encodes a `Copy` frame from the sender's side.
pub fn encode_copy<S: AsRef<str>, M: AsRef<str>>(out: &mut Vec<u8>, op: u8, id: &str, path: &str, flags: u32, layers: &[S], owner: &str, mounts: &[M]) {
    frame(out, kind::COPY, |o| {
        o.push(op);
        put_str(o, id);
        put_str(o, path);
        put_u32(o, flags);
        StrList::put(o, layers);
        put_str(o, owner);
        StrList::put(o, mounts);
    });
}

/// One file's metadata, as `docker cp` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsEntry<'a> {
    pub name: &'a str,
    /// `st_mode`: type and permission bits.
    pub mode: u32,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: i64,
    /// Nanoseconds past `mtime`: same-second rewrites still look changed.
    pub mtime_nsec: u32,
    /// Inode number, unique within the container's filesystems.
    pub ino: u64,
}

fn put_entry(out: &mut Vec<u8>, e: &FsEntry<'_>) {
    put_str(out, e.name);
    put_u32(out, e.mode);
    put_u64(out, e.size);
    put_u64(out, e.mtime as u64);
    put_u32(out, e.mtime_nsec);
    put_u64(out, e.ino);
}

fn read_entry<'a>(r: &mut Reader<'a>) -> Result<FsEntry<'a>, DecodeError> {
    Ok(FsEntry { name: r.str()?, mode: r.u32()?, size: r.u64()?, mtime: r.u64()? as i64, mtime_nsec: r.u32()?, ino: r.u64()? })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExecSpec<'a> {
    pub container_id: &'a str,
    pub exec_id: &'a str,
    pub argv: StrList<'a>,
    pub env: StrList<'a>,
    pub cwd: &'a str,
    pub user: &'a str,
    /// `run_flags::TTY` and `run_flags::STDIN` apply.
    pub flags: u32,
    /// As for the container: 0 means Docker's default set.
    pub caps: u64,
    /// The container's `HostOpts` lines; an exec uses `rlimit` and `group`.
    pub opts: StrList<'a>,
}

/// Live guest resource use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// CLOCK_BOOTTIME when sampled, in nanoseconds.
    pub uptime_ns: u64,
    pub mem_total_kib: u64,
    pub mem_available_kib: u64,
    /// Resident memory of the guest agent (PID 1) itself.
    pub agent_rss_kib: u64,
    /// What the guest holds and cannot give back: anonymous, shared and
    /// kernel memory, from cgroup v2 accounting, which leaves out the page
    /// cache and the balloon's own pages. 0 from an agent that cannot tell.
    pub mem_used_kib: u64,
    /// Share of the last 10 s in which every task waited on memory (PSI
    /// "full avg10"), in hundredths of a percent: high means the guest is
    /// thrashing, out of memory in all but name. 0 from an older agent.
    pub mem_stall: u64,
    /// Processes the kernel has killed for memory since boot (/proc/vmstat oom_kill).
    pub oom_kills: u64,
}

/// What the guest knows about its own boot, in nanoseconds of CLOCK_BOOTTIME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hello {
    pub protocol: u16,
    /// When PID 1 started running.
    pub init_start_ns: u64,
    /// When the agent was ready to serve requests.
    pub ready_ns: u64,
    /// MemTotal and MemAvailable from /proc/meminfo, in KiB.
    pub mem_total_kib: u64,
    pub mem_available_kib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerBegin<'a> {
    pub digest: &'a str,
    pub media_type: &'a str,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerFetch<'a> {
    /// Guest-absolute path of the blob on the virtiofs share.
    pub path: &'a str,
    pub digest: &'a str,
    pub media_type: &'a str,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerStored {
    pub unpacked_bytes: u64,
    pub elapsed_ns: u64,
}

pub mod run_flags {
    /// Remove the container's writable layer and cgroup once it exits.
    pub const REMOVE: u32 = 1;
    /// Give the container its own network namespace with only loopback.
    pub const NET_NONE: u32 = 2;
    /// Run on a pseudo-terminal created inside the container; output arrives
    /// as `Stdout` only, and `Resize` applies.
    pub const TTY: u32 = 4;
    /// Keep stdin open for `Input` (otherwise it is /dev/null).
    pub const STDIN: u32 = 8;
    /// Point /etc/resolv.conf at the bridge gateway (the agent's DNS for
    /// user-defined networks) instead of the VM's upstream resolver.
    pub const DNS_GATEWAY: u32 = 16;
    /// Share the VM's network namespace (`--network host`).
    pub const NET_HOST: u32 = 32;
    /// `--privileged`: every capability, the VM's devices, writable /sys and cgroups.
    pub const PRIVILEGED: u32 = 64;
    /// `--security-opt seccomp=unconfined`: no default syscall filter, only
    /// the host boundary (no vsock sockets, no io_uring), as with `PRIVILEGED`.
    pub const NO_SECCOMP: u32 = 128;
    /// `--security-opt no-new-privileges`.
    pub const NO_NEW_PRIVS: u32 = 256;
    /// `--read-only`: the root filesystem is mounted read-only.
    pub const READONLY_ROOTFS: u32 = 512;
    /// `--init`: PID 1 is a small init (the agent's own code) that runs the
    /// program as its child, forwards signals to it, reaps orphans and exits
    /// with the program's status, as tini does for Docker.
    pub const INIT: u32 = 1 << 16;
    /// Start nothing and answer `Error` with [`super::VOLUMES_TO_FILL`] if a
    /// new volume has yet to be filled from the image, which can take long
    /// and would hold up every other answer. An agent from before
    /// `copy_op::FILL` ignores this and fills it during the start.
    pub const FILL_APART: u32 = 1 << 17;
}

/// What a `Run` with [`run_flags::FILL_APART`] fails with.
pub const VOLUMES_TO_FILL: &str = "new volumes are to be filled first";

/// Docker's default `MaskedPaths`: what leaks host memory or kernel
/// addresses, hidden in every unprivileged container.
pub const DEFAULT_MASKED_PATHS: [&str; 12] = [
    "/proc/acpi",
    "/proc/asound",
    "/proc/interrupts",
    "/proc/kcore",
    "/proc/keys",
    "/proc/latency_stats",
    "/proc/sched_debug",
    "/proc/scsi",
    "/proc/timer_list",
    "/proc/timer_stats",
    "/sys/devices/virtual/powercap",
    "/sys/firmware",
];

/// Docker's default `ReadonlyPaths`: settings that are not namespaced, such
/// as `kernel.core_pattern`, a path to code run on the host.
pub const DEFAULT_READONLY_PATHS: [&str; 5] = ["/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"];

/// A container's network, as `Run` carries it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NetSpec<'a> {
    /// Bridge to join; empty for `none` or `host` (see the flags).
    pub bridge: &'a str,
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    /// Extra /etc/hosts lines (`host.docker.internal`, `--add-host`, links).
    pub extra_hosts: StrList<'a>,
    /// Names other containers on this network can resolve it by (its name,
    /// aliases, short id). Empty on the default bridge, as with Docker.
    pub dns_names: StrList<'a>,
    /// More settings, each `key=value` (see [`net_opts`]). Sent last in the
    /// frame, so an agent that predates them reads an empty list.
    pub opts: StrList<'a>,
}

/// Keys of [`NetSpec::opts`].
pub mod net_opts {
    /// `netns=<container id>`: join that running container's network
    /// namespace instead of getting one (`--network container:<id>`).
    pub const NETNS: &str = "netns";
    /// `mac=02:42:ac:11:00:02`: the container side's MAC address.
    pub const MAC: &str = "mac";
    /// `nameserver=1.1.1.1` (`--dns`): with `DNS_GATEWAY` the gateway's DNS
    /// forwards this container's queries there; otherwise it goes into
    /// resolv.conf.
    pub const NAMESERVER: &str = "nameserver";
    /// `search=example.com` (`--dns-search`), one per domain.
    pub const SEARCH: &str = "search";
    /// `option=ndots:2` (`--dns-option`), one per option.
    pub const OPTION: &str = "option";
    /// `domainname=example.com` (`--domainname`).
    pub const DOMAINNAME: &str = "domainname";
    /// `ip6=fd00:1::2/64`: the container's IPv6 address and prefix on an
    /// IPv6 network (`--ipv6`), given with [`GW6`].
    pub const IP6: &str = "ip6";
    /// `gw6=fd00:1::1`: that network's IPv6 gateway, the bridge's address.
    pub const GW6: &str = "gw6";
    /// `internal=1`: the network is `--internal`: no default route, so
    /// nothing beyond it is reached (and fails at once).
    pub const INTERNAL: &str = "internal";
    /// `noipv4=1`: an IPv6-only network. The container's IPv4 address is
    /// only the name the guest keeps it by: neither it nor the bridge gets
    /// one, and DNS has no A record for it.
    pub const NO_IPV4: &str = "noipv4";
    /// `mtu=1400` (`com.docker.network.driver.mtu`): the MTU of the
    /// container's interface on the network, which its bridge takes on.
    pub const MTU: &str = "mtu";
    /// `isolated=1` (`com.docker.network.bridge.enable_icc=false`): the
    /// container's bridge port is isolated, so it reaches no other
    /// container on the network, only the bridge and what is beyond it.
    pub const ISOLATED: &str = "isolated";
    /// `nomasquerade=1` (`com.docker.network.bridge.enable_ip_masquerade=false`):
    /// what the network's containers send beyond the engine host keeps
    /// their own addresses.
    pub const NO_MASQUERADE: &str = "nomasquerade";
    /// `bridgenoipv4=1` (`com.docker.network.bridge.inhibit_ipv4`, or no
    /// IPv4 gateway): the bridge gets no IPv4 address; a gateway, if there
    /// is one, is only the containers' default route.
    pub const BRIDGE_NO_IPV4: &str = "bridgenoipv4";
    /// `defaultbridge=ctrs0,172.17.0.1/16`: the default network's bridge
    /// with its address, given to a container on other networks alone: the
    /// guest makes it if it isn't there, as in Docker it always is.
    pub const DEFAULT_BRIDGE: &str = "defaultbridge";
    /// `hostloopback=init`: TCP connections that processes in the named
    /// child of the container's cgroup make to 127.0.0.0/8 reach the engine
    /// host's loopback instead of the container's: the Mac's 127.0.0.1, or
    /// a Linux host's own. The guest makes that cgroup before the container
    /// starts; the container's other processes keep their own loopback.
    pub const HOST_LOOPBACK: &str = "hostloopback";
    /// `ifname=web0`: the interface's name in the container, when it is
    /// not `eth<n>` (`com.docker.network.endpoint.ifname`, or the next free
    /// number Docker would give it).
    pub const IFNAME: &str = "ifname";
    /// `sysctl=net.ipv4.conf.IFNAME.forwarding=1`, one per setting
    /// (`com.docker.network.endpoint.sysctls`): written for the interface,
    /// whose name takes the fourth part's place, before it comes up.
    pub const SYSCTL: &str = "sysctl";
    /// `attach=<hex>`, one per extra network of a start: a `NetAttach`
    /// frame, as [`super::to_hex`] spells it, for the guest to plug the
    /// container into before its program runs. One that fails fails the
    /// start.
    pub const ATTACH: &str = "attach";
    /// `link=db:database`, one per link of the endpoint (`--link` on a
    /// user-defined network): the container alone finds `db`, as that
    /// network's DNS knows it at the time, by the name `database` too.
    pub const LINK: &str = "link";
    /// `linklocal=169.254.34.68/16`, one per address (`--link-local-ip`):
    /// one more for the interface.
    pub const LINK_LOCAL: &str = "linklocal";

    /// The values given for `key`, in order.
    pub fn values<'a>(opts: super::StrList<'a>, key: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        let mut r = super::Reader { buf: opts.raw, pos: 0 };
        (0..opts.count).map_while(move |_| r.str().ok()).filter_map(move |o| o.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v))
    }
}

/// `bytes` in lowercase hex, for a frame carried in an option line.
pub fn to_hex(bytes: &[u8]) -> alloc::string::String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes.iter().flat_map(|b| [DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 0xf)]]).map(char::from).collect()
}

/// The bytes [`to_hex`] spelled, or None for anything else.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    let nibble = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let s = s.as_bytes();
    if s.len() % 2 != 0 {
        return None;
    }
    s.chunks(2).map(|p| Some((nibble(p[0])? << 4) | nibble(p[1])?)).collect()
}

/// The device group of the guest's container bridges, whatever a network
/// names its bridge: its firewall rules match them by it.
pub const BRIDGE_GROUP: u32 = 0x6374_7273;

/// The host side of a container's veth on the extra network `NetAttach`
/// names `eth<slot>`, as the guest makes it: 15 bytes at most, the
/// kernel's limit for an interface name.
pub fn extra_veth(id: &str, slot: u32) -> alloc::string::String {
    alloc::format!("kx{}{slot}", &id[..id.len().min(9)])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunSpec<'a> {
    pub id: &'a str,
    /// Layer digests from the top layer down to the base.
    pub layers: StrList<'a>,
    pub argv: StrList<'a>,
    pub env: StrList<'a>,
    pub cwd: &'a str,
    /// `user`, `uid`, `user:group` or `uid:gid`; empty means root.
    pub user: &'a str,
    pub hostname: &'a str,
    pub flags: u32,
    pub net: NetSpec<'a>,
    /// Bind mounts, each `source\ttarget\tflags`: `source` is a path in the
    /// guest; `flags` is a comma list (`ro`).
    pub mounts: StrList<'a>,
    pub limits: Limits,
    /// Capabilities to keep, one bit each; 0 means Docker's default set.
    pub caps: u64,
    /// HostConfig settings applied at start, one per line, tab-separated:
    /// `rlimit res soft hard`, `sysctl ns path value`, `device host
    /// container perms`, `devrule type major minor perms`, `group name`.
    /// Empty from an older daemon.
    pub opts: StrList<'a>,
}

/// cgroup limits (`--memory`, `--cpus`, `--cpu-shares`, `--pids-limit`,
/// `--cpuset-cpus`, `--memory-reservation`, `--memory-swap`,
/// `--blkio-weight`). Zero and empty mean no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Limits {
    pub memory_max: u64,
    /// CPU time allowed per `cpu_period` microseconds (`--cpus 1.5` is 150000/100000).
    pub cpu_quota: u64,
    pub cpu_period: u32,
    /// cgroup v2 `cpu.weight`, 1–10000 (Docker's shares, converted).
    pub cpu_weight: u32,
    pub pids_max: u32,
    /// `--shm-size` in bytes; 0 means 64 MiB.
    pub shm_size: u64,
    /// `cpuset.cpus`; empty keeps every CPU the parent cgroup has.
    pub cpuset_cpus: CpuSet,
    /// `cpuset.mems`; empty keeps every memory node.
    pub cpuset_mems: CpuSet,
    /// `memory.low`: memory the kernel reclaims from this container only
    /// after everything unprotected (`--memory-reservation`).
    pub memory_low: u64,
    pub swap: Swap,
    /// `--blkio-weight`, 10–1000.
    pub blkio_weight: u16,
}

/// `memory.swap.max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Swap {
    /// Left as the kernel creates it: unlimited.
    #[default]
    Unset,
    Unlimited,
    Bytes(u64),
}

/// CPU or memory-node numbers below [`CpuSet::CAPACITY`], as cgroup
/// `cpuset` files and Docker's `--cpuset-cpus` list them: `0-3,8`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CpuSet([u64; 16]);

/// Why a cpuset list did not parse, in Docker's words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuSetError {
    /// Not numbers and ranges: `invalid format`.
    Format,
    /// A range that runs backwards: `invalid range format`.
    Range,
    /// A number at or above [`CpuSet::CAPACITY`].
    TooLarge,
}

impl CpuSet {
    pub const CAPACITY: u32 = 1024;

    /// Every number below `n`.
    pub fn first(n: u32) -> CpuSet {
        let mut s = CpuSet::default();
        for i in 0..n.min(Self::CAPACITY) {
            s.0[(i / 64) as usize] |= 1 << (i % 64);
        }
        s
    }

    /// `0-3,8`, as Docker's `parsers.ParseUintList` reads it; empty is the empty set.
    pub fn parse(list: &str) -> Result<CpuSet, CpuSetError> {
        let mut s = CpuSet::default();
        if list.is_empty() {
            return Ok(s);
        }
        let number = |n: &str| -> Result<u32, CpuSetError> {
            if n.is_empty() || !n.bytes().all(|b| b.is_ascii_digit()) {
                return Err(CpuSetError::Format);
            }
            let v: u64 = n.parse().map_err(|_| CpuSetError::TooLarge)?;
            if v >= u64::from(Self::CAPACITY) {
                return Err(CpuSetError::TooLarge);
            }
            Ok(v as u32)
        };
        for part in list.split(',') {
            let (lo, hi) = match part.split_once('-') {
                Some((a, b)) => (number(a)?, number(b)?),
                None => {
                    let n = number(part)?;
                    (n, n)
                }
            };
            if hi < lo {
                return Err(CpuSetError::Range);
            }
            for i in lo..=hi {
                s.0[(i / 64) as usize] |= 1 << (i % 64);
            }
        }
        Ok(s)
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|w| *w == 0)
    }

    pub fn is_subset(&self, of: &CpuSet) -> bool {
        self.0.iter().zip(of.0.iter()).all(|(a, b)| a & !b == 0)
    }

    fn contains(&self, i: u32) -> bool {
        i < Self::CAPACITY && self.0[(i / 64) as usize] & (1 << (i % 64)) != 0
    }

    /// The list as the kernel writes it: ranges where numbers run on.
    pub fn list(&self) -> alloc::string::String {
        use core::fmt::Write;
        let mut out = alloc::string::String::new();
        let mut i = 0;
        while i < Self::CAPACITY {
            if !self.contains(i) {
                i += 1;
                continue;
            }
            let start = i;
            while i + 1 < Self::CAPACITY && self.contains(i + 1) {
                i += 1;
            }
            if !out.is_empty() {
                out.push(',');
            }
            let _ = if start == i { write!(out, "{start}") } else { write!(out, "{start}-{i}") };
            i += 1;
        }
        out
    }
}

fn put_limits(out: &mut Vec<u8>, l: &Limits) {
    put_u64(out, l.memory_max);
    put_u64(out, l.cpu_quota);
    put_u32(out, l.cpu_period);
    put_u32(out, l.cpu_weight);
    put_u32(out, l.pids_max);
    put_u64(out, l.shm_size);
    for set in [&l.cpuset_cpus, &l.cpuset_mems] {
        for w in set.0 {
            put_u64(out, w);
        }
    }
    put_u64(out, l.memory_low);
    match l.swap {
        Swap::Unset => out.push(0),
        Swap::Unlimited => out.push(1),
        Swap::Bytes(n) => {
            out.push(2);
            put_u64(out, n);
        }
    }
    out.extend_from_slice(&l.blkio_weight.to_le_bytes());
}

fn read_limits(r: &mut Reader<'_>) -> Result<Limits, DecodeError> {
    let mut l = Limits { memory_max: r.u64()?, cpu_quota: r.u64()?, cpu_period: r.u32()?, cpu_weight: r.u32()?, pids_max: r.u32()?, shm_size: r.u64()?, ..Limits::default() };
    for set in [&mut l.cpuset_cpus, &mut l.cpuset_mems] {
        for w in set.0.iter_mut() {
            *w = r.u64()?;
        }
    }
    l.memory_low = r.u64()?;
    l.swap = match r.u8()? {
        0 => Swap::Unset,
        1 => Swap::Unlimited,
        2 => Swap::Bytes(r.u64()?),
        _ => return Err(DecodeError::Truncated),
    };
    l.blkio_weight = r.u16()?;
    Ok(l)
}

/// One container's resource use, read from its cgroup and network namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ContainerStats {
    /// CLOCK_BOOTTIME when sampled, in nanoseconds.
    pub read_ns: u64,
    pub mem_current: u64,
    /// 0 when unlimited.
    pub mem_max: u64,
    /// `inactive_file` from memory.stat: page cache Docker leaves out of usage.
    pub mem_inactive_file: u64,
    pub cpu_usage_usec: u64,
    pub cpu_user_usec: u64,
    pub cpu_system_usec: u64,
    /// Whole-VM CPU time from /proc/stat, in clock ticks (USER_HZ).
    pub system_ticks: u64,
    pub online_cpus: u32,
    pub pids: u32,
    pub rx_bytes: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub tx_packets: u64,
    pub io_read_bytes: u64,
    pub io_write_bytes: u64,
    /// `cpu.stat`'s `nr_periods`, `nr_throttled` and `throttled_usec`:
    /// trailing fields, 0 from an agent that does not send them.
    pub cpu_periods: u64,
    pub cpu_throttled_periods: u64,
    pub cpu_throttled_usec: u64,
}

fn put_container_stats(o: &mut Vec<u8>, s: &ContainerStats) {
    for v in [s.read_ns, s.mem_current, s.mem_max, s.mem_inactive_file, s.cpu_usage_usec, s.cpu_user_usec, s.cpu_system_usec, s.system_ticks] {
        put_u64(o, v);
    }
    put_u32(o, s.online_cpus);
    put_u32(o, s.pids);
    for v in [s.rx_bytes, s.rx_packets, s.tx_bytes, s.tx_packets, s.io_read_bytes, s.io_write_bytes, s.cpu_periods, s.cpu_throttled_periods, s.cpu_throttled_usec] {
        put_u64(o, v);
    }
}

fn read_container_stats(r: &mut Reader<'_>) -> Result<ContainerStats, DecodeError> {
    Ok(ContainerStats {
        read_ns: r.u64()?,
        mem_current: r.u64()?,
        mem_max: r.u64()?,
        mem_inactive_file: r.u64()?,
        cpu_usage_usec: r.u64()?,
        cpu_user_usec: r.u64()?,
        cpu_system_usec: r.u64()?,
        system_ticks: r.u64()?,
        online_cpus: r.u32()?,
        pids: r.u32()?,
        rx_bytes: r.u64()?,
        rx_packets: r.u64()?,
        tx_bytes: r.u64()?,
        tx_packets: r.u64()?,
        io_read_bytes: r.u64()?,
        io_write_bytes: r.u64()?,
        cpu_periods: if r.remaining() >= 8 { r.u64()? } else { 0 },
        cpu_throttled_periods: if r.remaining() >= 8 { r.u64()? } else { 0 },
        cpu_throttled_usec: if r.remaining() >= 8 { r.u64()? } else { 0 },
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout = 1,
    Stderr = 2,
}

/// One published port to forward in the kernel: `host_ip:host_port` (host
/// ip 0.0.0.0 = every local address) to `to_ip:to_port` in a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Publish<'a> {
    pub id: &'a str,
    pub udp: bool,
    pub host_ip: [u8; 4],
    pub host_port: u16,
    pub to_ip: [u8; 4],
    pub to_port: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exited<'a> {
    pub id: &'a str,
    /// Exit status, or 128 + signal number if it was killed.
    pub code: i32,
    /// Guest-side time from receiving `Run` until the process was cloned.
    pub setup_ns: u64,
    /// Guest-side time from clone until the exit was reaped.
    pub run_ns: u64,
    /// The kernel killed a process in the container's cgroup for memory.
    pub oom_killed: bool,
}

/// A list of strings borrowed from a frame. Iterate it; it never allocates.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct StrList<'a> {
    count: u32,
    /// The encoded strings, each `u32 len | bytes`.
    raw: &'a [u8],
}

impl core::fmt::Debug for StrList<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> StrList<'a> {
    pub fn len(&self) -> usize {
        self.count as usize
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = &'a str> + 'a {
        let mut r = Reader { buf: self.raw, pos: 0 };
        (0..self.count).map_while(move |_| r.str().ok())
    }

    /// Encodes `items` as a list. Used by senders, which hold plain slices.
    pub fn put<S: AsRef<str>>(out: &mut Vec<u8>, items: &[S]) {
        out.extend_from_slice(&(items.len() as u32).to_le_bytes());
        for s in items {
            put_str(out, s.as_ref());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FsEventKind {
    Modified = b'm',
    Created = b'c',
    Removed = b'r',
    /// The host may have missed changes under this directory.
    Rescan = b's',
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsEvent<'a> { pub kind: FsEventKind, pub path: &'a str }

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct FsEvents<'a> { count: u32, raw: &'a [u8] }

impl core::fmt::Debug for FsEvents<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> FsEvents<'a> {
    pub fn iter(&self) -> impl Iterator<Item = FsEvent<'a>> + 'a {
        let mut r = Reader { buf: self.raw, pos: 0 };
        (0..self.count).map(move |_| FsEvent { kind: event_kind(r.u8().unwrap()).unwrap(), path: r.str().unwrap() })
    }
}

fn event_kind(value: u8) -> Result<FsEventKind, DecodeError> {
    match value {
        b'm' => Ok(FsEventKind::Modified), b'c' => Ok(FsEventKind::Created),
        b'r' => Ok(FsEventKind::Removed), b's' => Ok(FsEventKind::Rescan),
        other => Err(DecodeError::UnknownEventKind(other)),
    }
}

pub fn encode_host_fs_events(out: &mut Vec<u8>, events: &[FsEvent<'_>]) -> usize {
    let mut size = HEADER + 4;
    let count = events.iter().take_while(|event| {
        let next = size + 5 + event.path.len();
        if next > OLD_MAX_FRAME { false } else { size = next; true }
    }).count();
    if count == 0 { return 0; }
    frame(out, kind::HOST_FS_EVENTS, |o| {
        put_u32(o, count as u32);
        for event in &events[..count] { o.push(event.kind as u8); put_str(o, event.path); }
    });
    count
}

mod kind {
    pub const HELLO: u16 = 1;
    pub const PING: u16 = 2;
    pub const PONG: u16 = 3;
    pub const SHUTDOWN: u16 = 4;
    pub const ERROR: u16 = 5;
    pub const STATS_REQUEST: u16 = 6;
    pub const STATS: u16 = 7;
    pub const LAYER_QUERY: u16 = 8;
    pub const LAYER_STATUS: u16 = 9;
    pub const LAYER_BEGIN: u16 = 10;
    pub const LAYER_STORED: u16 = 11;
    pub const RUN: u16 = 12;
    pub const STARTED: u16 = 13;
    pub const OUTPUT: u16 = 14;
    pub const EXITED: u16 = 15;
    pub const KILL: u16 = 16;
    pub const REMOVE: u16 = 17;
    pub const SET_TIME: u16 = 18;
    pub const INPUT: u16 = 19;
    pub const CLOSE_STDIN: u16 = 20;
    pub const RESIZE: u16 = 21;
    pub const EXEC: u16 = 22;
    pub const RETAIN: u16 = 23;
    pub const MEMORY_PRESSURE: u16 = 30;
    pub const REMOVE_VOLUME: u16 = 31;
    pub const COPY: u16 = 32;
    pub const COPY_STAT: u16 = 33;
    pub const COPY_DONE: u16 = 34;
    pub const UPDATE: u16 = 35;
    pub const FREEZE: u16 = 36;
    pub const STATS_QUERY: u16 = 37;
    pub const CONTAINER_STATS: u16 = 38;
    pub const TOP_QUERY: u16 = 39;
    pub const TOP: u16 = 40;
    pub const NET_ATTACH: u16 = 41;
    pub const NET_DETACH: u16 = 42;
    pub const ACK: u16 = 43;
    pub const INPUT_CONSUMED: u16 = 44;
    pub const PUBLISH: u16 = 45;
    pub const UNPUBLISH: u16 = 46;
    pub const LISTEN_QUERY: u16 = 47;
    pub const LISTENING: u16 = 48;
    pub const ROUTE: u16 = 49;
    pub const UPLINK_QUERY: u16 = 70;
    pub const UPLINK: u16 = 71;
    pub const REMOVE_BRIDGE: u16 = 72;
    pub const RETAIN_LAYERS: u16 = 73;
    pub const USAGE_QUERY: u16 = 74;
    pub const USAGE: u16 = 75;
    pub const LAYER_FETCH: u16 = 76;
    pub const HOST_FS_EVENTS: u16 = 77;
    pub const HOST_RELAY: u16 = 78;
    pub const RELAY_DIAL: u16 = 79;
    pub const REAPED: u16 = 80;
    pub const COLLECT_LAYERS: u16 = 81;
    pub const VOLUME_REMOVED: u16 = 82;
    pub const NAMES: u16 = 83;
    pub const KEEP: u16 = 84;
    pub const HOSTS_ADDRESS: u16 = 85;
    pub const NOT_STARTED: u16 = 86;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    TooLarge(usize),
    UnknownKind(u16),
    Truncated,
    BadUtf8,
    UnknownEventKind(u8),
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

/// Encodes an `Exec` frame straight from the sender's slices.
pub fn encode_exec<S: AsRef<str>>(
    out: &mut Vec<u8>,
    container_id: &str,
    exec_id: &str,
    argv: &[S],
    env: &[S],
    cwd: &str,
    user: &str,
    flags: u32,
    caps: u64,
    opts: &[S],
) {
    frame(out, kind::EXEC, |out| {
        put_str(out, container_id);
        put_str(out, exec_id);
        StrList::put(out, argv);
        StrList::put(out, env);
        put_str(out, cwd);
        put_str(out, user);
        put_u32(out, flags);
        put_u64(out, caps);
        StrList::put(out, opts);
    });
}

/// Encodes a `NetAttach` frame from the sender's side.
pub fn encode_net_attach<S: AsRef<str>>(out: &mut Vec<u8>, id: &str, ifname: &str, bridge: &str, ip: [u8; 4], prefix: u8, gateway: [u8; 4], dns_names: &[S], opts: &[S]) {
    frame(out, kind::NET_ATTACH, |o| {
        put_str(o, id);
        put_str(o, ifname);
        put_str(o, bridge);
        put_net_tail(o, ip, prefix, gateway);
        StrList::put::<&str>(o, &[]);
        StrList::put(o, dns_names);
        StrList::put(o, opts);
    });
}

/// Encodes a `Usage` reply from the sender's lines.
pub fn encode_usage<S: AsRef<str>>(out: &mut Vec<u8>, lines: &[S]) {
    frame(out, kind::USAGE, |out| StrList::put(out, lines));
}

/// Encodes a `TopQuery` that asks for `ps` run with `ps_args`.
pub fn encode_top_query<S: AsRef<str>>(out: &mut Vec<u8>, id: &str, ps_args: &[S]) {
    frame(out, kind::TOP_QUERY, |out| {
        put_str(out, id);
        StrList::put(out, ps_args);
    });
}

/// Encodes a `Top` reply from the sender's lines.
pub fn encode_top<S: AsRef<str>>(out: &mut Vec<u8>, lines: &[S]) {
    frame(out, kind::TOP, |out| StrList::put(out, lines));
}

/// Encodes a `Listening` reply from the sender's lines.
pub fn encode_listening<S: AsRef<str>>(out: &mut Vec<u8>, lines: &[S]) {
    frame(out, kind::LISTENING, |out| StrList::put(out, lines));
}

/// Encodes a `Names` frame from the sender's names.
pub fn encode_names<S: AsRef<str>>(out: &mut Vec<u8>, id: &str, bridge: &str, ip: [u8; 4], names: &[S]) {
    frame(out, kind::NAMES, |out| {
        put_str(out, bridge);
        out.extend_from_slice(&ip);
        StrList::put(out, names);
        put_str(out, id);
    });
}

/// Encodes a `Retain` frame from the sender's ids.
pub fn encode_retain<S: AsRef<str>>(out: &mut Vec<u8>, ids: &[S]) {
    frame(out, kind::RETAIN, |out| StrList::put(out, ids));
}

/// Encodes a `RetainLayers` frame from the sender's layer digests.
pub fn encode_retain_layers<S: AsRef<str>>(out: &mut Vec<u8>, digests: &[S]) {
    frame(out, kind::RETAIN_LAYERS, |out| StrList::put(out, digests));
}

/// Encodes a `CollectLayers` frame from the sender's layer digests.
pub fn encode_collect_layers<S: AsRef<str>>(out: &mut Vec<u8>, digests: &[S]) {
    frame(out, kind::COLLECT_LAYERS, |out| StrList::put(out, digests));
}

/// A container's network, from the sender's side.
#[derive(Debug, Clone, Copy)]
pub struct Net<'a, S> {
    pub bridge: &'a str,
    pub ip: [u8; 4],
    pub prefix: u8,
    pub gateway: [u8; 4],
    pub extra_hosts: &'a [S],
    pub dns_names: &'a [S],
    /// `key=value` settings; see [`net_opts`].
    pub opts: &'a [S],
}

fn put_net_tail(out: &mut Vec<u8>, ip: [u8; 4], prefix: u8, gateway: [u8; 4]) {
    out.extend_from_slice(&ip);
    out.push(prefix);
    out.extend_from_slice(&gateway);
}

/// Encodes a `Run` frame straight from the sender's slices, without first
/// building a `RunSpec` (whose lists borrow from an encoded frame).
pub fn encode_run<S: AsRef<str>>(
    out: &mut Vec<u8>,
    id: &str,
    layers: &[S],
    argv: &[S],
    env: &[S],
    cwd: &str,
    user: &str,
    hostname: &str,
    flags: u32,
    net: Net<'_, S>,
    mounts: &[S],
    limits: &Limits,
    caps: u64,
    opts: &[S],
) {
    frame(out, kind::RUN, |out| {
        put_str(out, id);
        StrList::put(out, layers);
        StrList::put(out, argv);
        StrList::put(out, env);
        put_str(out, cwd);
        put_str(out, user);
        put_str(out, hostname);
        put_u32(out, flags);
        put_str(out, net.bridge);
        put_net_tail(out, net.ip, net.prefix, net.gateway);
        StrList::put(out, net.extra_hosts);
        StrList::put(out, net.dns_names);
        StrList::put(out, mounts);
        put_limits(out, limits);
        put_u64(out, caps);
        StrList::put(out, net.opts);
        StrList::put(out, opts);
    });
}

fn frame(out: &mut Vec<u8>, kind: u16, body: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    out.extend_from_slice(&[0; HEADER]);
    body(out);
    let len = (out.len() - start - 4) as u32;
    out[start..start + 4].copy_from_slice(&len.to_le_bytes());
    out[start + 4..start + HEADER].copy_from_slice(&kind.to_le_bytes());
}

impl Msg<'_> {
    /// Appends one encoded frame to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        match *self {
            Msg::HostFsEvents { events } => frame(out, kind::HOST_FS_EVENTS, |o| { put_u32(o, events.count); o.extend_from_slice(events.raw); }),
            Msg::HostRelay { addr, port, token } => frame(out, kind::HOST_RELAY, |o| { o.extend_from_slice(&addr); o.extend_from_slice(&port.to_le_bytes()); o.extend_from_slice(&token); }),
            Msg::RelayDial { token, ip, port } => frame(out, kind::RELAY_DIAL, |o| { o.extend_from_slice(&token); o.extend_from_slice(&ip); o.extend_from_slice(&port.to_le_bytes()); }),
            Msg::Hello(h) => frame(out, kind::HELLO, |o| {
                o.extend_from_slice(&h.protocol.to_le_bytes());
                for v in [h.init_start_ns, h.ready_ns, h.mem_total_kib, h.mem_available_kib] {
                    put_u64(o, v);
                }
            }),
            Msg::Ping(v) => frame(out, kind::PING, |o| put_u64(o, v)),
            Msg::Pong(v) => frame(out, kind::PONG, |o| put_u64(o, v)),
            Msg::Shutdown => frame(out, kind::SHUTDOWN, |_| {}),
            Msg::Error(s) => frame(out, kind::ERROR, |o| o.extend_from_slice(s.as_bytes())),
            Msg::StatsRequest => frame(out, kind::STATS_REQUEST, |_| {}),
            Msg::Stats(st) => frame(out, kind::STATS, |o| {
                for v in [st.uptime_ns, st.mem_total_kib, st.mem_available_kib, st.agent_rss_kib, st.mem_used_kib, st.mem_stall, st.oom_kills] {
                    put_u64(o, v);
                }
            }),
            Msg::LayerQuery(d) => frame(out, kind::LAYER_QUERY, |o| put_str(o, d)),
            Msg::LayerStatus(have) => frame(out, kind::LAYER_STATUS, |o| o.push(have as u8)),
            Msg::LayerBegin(l) => frame(out, kind::LAYER_BEGIN, |o| {
                put_str(o, l.digest);
                put_str(o, l.media_type);
                put_u64(o, l.size);
            }),
            Msg::LayerFetch(l) => frame(out, kind::LAYER_FETCH, |o| {
                put_str(o, l.path);
                put_str(o, l.digest);
                put_str(o, l.media_type);
                put_u64(o, l.size);
            }),
            Msg::LayerStored(l) => frame(out, kind::LAYER_STORED, |o| {
                put_u64(o, l.unpacked_bytes);
                put_u64(o, l.elapsed_ns);
            }),
            Msg::Run(r) => frame(out, kind::RUN, |o| {
                put_str(o, r.id);
                for list in [r.layers, r.argv, r.env] {
                    put_u32(o, list.count);
                    o.extend_from_slice(list.raw);
                }
                put_str(o, r.cwd);
                put_str(o, r.user);
                put_str(o, r.hostname);
                put_u32(o, r.flags);
                put_str(o, r.net.bridge);
                put_net_tail(o, r.net.ip, r.net.prefix, r.net.gateway);
                for list in [r.net.extra_hosts, r.net.dns_names, r.mounts] {
                    put_u32(o, list.count);
                    o.extend_from_slice(list.raw);
                }
                put_limits(o, &r.limits);
                put_u64(o, r.caps);
                put_u32(o, r.net.opts.count);
                o.extend_from_slice(r.net.opts.raw);
                put_u32(o, r.opts.count);
                o.extend_from_slice(r.opts.raw);
            }),
            Msg::NotStarted { id, error } => frame(out, kind::NOT_STARTED, |o| {
                put_str(o, id);
                put_str(o, error);
            }),
            Msg::Started { id, pid } => frame(out, kind::STARTED, |o| {
                put_str(o, id);
                put_u32(o, pid);
            }),
            Msg::Output { id, stream, data, time_ns } => frame(out, kind::OUTPUT, |o| {
                put_str(o, id);
                o.push(stream as u8);
                put_bytes(o, data);
                put_u64(o, time_ns);
            }),
            Msg::Kill { id, signal } => frame(out, kind::KILL, |o| {
                put_str(o, id);
                put_u32(o, signal);
            }),
            Msg::Remove { id } => frame(out, kind::REMOVE, |o| put_str(o, id)),
            Msg::SetTime(ns) => frame(out, kind::SET_TIME, |o| put_u64(o, ns)),
            Msg::Input { id, data } => frame(out, kind::INPUT, |o| {
                put_str(o, id);
                put_bytes(o, data);
            }),
            Msg::CloseStdin { id } => frame(out, kind::CLOSE_STDIN, |o| put_str(o, id)),
            Msg::Resize { id, rows, cols } => frame(out, kind::RESIZE, |o| {
                put_str(o, id);
                o.extend_from_slice(&rows.to_le_bytes());
                o.extend_from_slice(&cols.to_le_bytes());
            }),
            Msg::Exec(e) => frame(out, kind::EXEC, |o| {
                put_str(o, e.container_id);
                put_str(o, e.exec_id);
                for list in [e.argv, e.env] {
                    put_u32(o, list.count);
                    o.extend_from_slice(list.raw);
                }
                put_str(o, e.cwd);
                put_str(o, e.user);
                put_u32(o, e.flags);
                put_u64(o, e.caps);
                put_u32(o, e.opts.count);
                o.extend_from_slice(e.opts.raw);
            }),
            Msg::Retain(ids) => frame(out, kind::RETAIN, |o| {
                put_u32(o, ids.count);
                o.extend_from_slice(ids.raw);
            }),
            Msg::UsageQuery => frame(out, kind::USAGE_QUERY, |_| {}),
            Msg::Usage(lines) => frame(out, kind::USAGE, |o| {
                put_u32(o, lines.count);
                o.extend_from_slice(lines.raw);
            }),
            Msg::RetainLayers(ids) => frame(out, kind::RETAIN_LAYERS, |o| {
                put_u32(o, ids.count);
                o.extend_from_slice(ids.raw);
            }),
            Msg::CollectLayers(ids) => frame(out, kind::COLLECT_LAYERS, |o| {
                put_u32(o, ids.count);
                o.extend_from_slice(ids.raw);
            }),
            Msg::MemoryPressure => frame(out, kind::MEMORY_PRESSURE, |_| {}),
            Msg::RemoveVolume { name } => frame(out, kind::REMOVE_VOLUME, |o| put_str(o, name)),
            Msg::RemoveBridge { bridge } => frame(out, kind::REMOVE_BRIDGE, |o| put_str(o, bridge)),
            Msg::Copy(c) => frame(out, kind::COPY, |o| {
                o.push(c.op);
                put_str(o, c.id);
                put_str(o, c.path);
                put_u32(o, c.flags);
                put_u32(o, c.layers.count);
                o.extend_from_slice(c.layers.raw);
                put_str(o, c.owner);
                put_u32(o, c.mounts.count);
                o.extend_from_slice(c.mounts.raw);
            }),
            Msg::CopyStat { entry, link } => frame(out, kind::COPY_STAT, |o| {
                put_entry(o, &entry);
                put_str(o, link);
            }),
            Msg::CopyDone => frame(out, kind::COPY_DONE, |_| {}),
            Msg::Update { id, limits } => frame(out, kind::UPDATE, |o| {
                put_str(o, id);
                put_limits(o, &limits);
            }),
            Msg::Keep { id } => frame(out, kind::KEEP, |o| put_str(o, id)),
            Msg::HostsAddress { id, name, ip } => frame(out, kind::HOSTS_ADDRESS, |o| {
                put_str(o, id);
                put_str(o, name);
                o.extend_from_slice(&ip);
            }),
            Msg::Freeze { id, frozen } => frame(out, kind::FREEZE, |o| {
                put_str(o, id);
                o.push(u8::from(frozen));
            }),
            Msg::StatsQuery { id } => frame(out, kind::STATS_QUERY, |o| put_str(o, id)),
            Msg::ContainerStats(st) => frame(out, kind::CONTAINER_STATS, |o| put_container_stats(o, &st)),
            Msg::TopQuery { id, ps_args } => frame(out, kind::TOP_QUERY, |o| {
                put_str(o, id);
                if let Some(args) = ps_args {
                    put_u32(o, args.count);
                    o.extend_from_slice(args.raw);
                }
            }),
            Msg::Top(lines) => frame(out, kind::TOP, |o| {
                put_u32(o, lines.count);
                o.extend_from_slice(lines.raw);
            }),
            Msg::ListenQuery { id } => frame(out, kind::LISTEN_QUERY, |o| put_str(o, id)),
            Msg::Listening(lines) => frame(out, kind::LISTENING, |o| {
                put_u32(o, lines.count);
                o.extend_from_slice(lines.raw);
            }),
            Msg::NetAttach { id, ifname, net } => frame(out, kind::NET_ATTACH, |o| {
                put_str(o, id);
                put_str(o, ifname);
                put_str(o, net.bridge);
                put_net_tail(o, net.ip, net.prefix, net.gateway);
                for list in [net.extra_hosts, net.dns_names, net.opts] {
                    put_u32(o, list.count);
                    o.extend_from_slice(list.raw);
                }
            }),
            Msg::NetDetach { id, ifname, bridge, ip } => frame(out, kind::NET_DETACH, |o| {
                put_str(o, id);
                put_str(o, ifname);
                put_str(o, bridge);
                o.extend_from_slice(&ip);
            }),
            Msg::Names { bridge, ip, names, id } => frame(out, kind::NAMES, |o| {
                put_str(o, bridge);
                o.extend_from_slice(&ip);
                put_u32(o, names.count);
                o.extend_from_slice(names.raw);
                put_str(o, id);
            }),
            Msg::Route { dst, prefix, via, add } => frame(out, kind::ROUTE, |o| {
                o.extend_from_slice(&dst);
                o.push(prefix);
                o.extend_from_slice(&via);
                o.push(add as u8);
            }),
            Msg::UplinkQuery => frame(out, kind::UPLINK_QUERY, |_| {}),
            Msg::Uplink { ip, gateway } => frame(out, kind::UPLINK, |o| {
                o.extend_from_slice(&ip);
                o.extend_from_slice(&gateway);
            }),
            Msg::Ack => frame(out, kind::ACK, |_| {}),
            Msg::InputConsumed { id, bytes } => frame(out, kind::INPUT_CONSUMED, |o| {
                put_str(o, id);
                put_u32(o, bytes);
            }),
            Msg::Publish(p) => frame(out, kind::PUBLISH, |o| {
                put_str(o, p.id);
                put_u32(o, u32::from(p.udp));
                put_u32(o, u32::from_be_bytes(p.host_ip));
                put_u32(o, u32::from(p.host_port));
                put_u32(o, u32::from_be_bytes(p.to_ip));
                put_u32(o, u32::from(p.to_port));
            }),
            Msg::Unpublish { id } => frame(out, kind::UNPUBLISH, |o| put_str(o, id)),
            Msg::Reaped { id } => frame(out, kind::REAPED, |o| put_str(o, id)),
            Msg::VolumeRemoved { name, error, left } => frame(out, kind::VOLUME_REMOVED, |o| {
                put_str(o, name);
                o.push(error.is_some() as u8);
                put_str(o, error.unwrap_or_default());
                put_str(o, left);
            }),
            Msg::Exited(e) => frame(out, kind::EXITED, |o| {
                put_str(o, e.id);
                put_u32(o, e.code as u32);
                put_u64(o, e.setup_ns);
                put_u64(o, e.run_ns);
                o.push(e.oom_killed as u8);
            }),
        }
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self.buf.get(self.pos..end).ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().map_err(|_| DecodeError::Truncated)?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| DecodeError::Truncated)?))
    }

    fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    fn str(&mut self) -> Result<&'a str, DecodeError> {
        core::str::from_utf8(self.bytes()?).map_err(|_| DecodeError::BadUtf8)
    }

    /// Validates a list and returns it as a borrowed view.
    fn list(&mut self) -> Result<StrList<'a>, DecodeError> {
        let count = self.u32()?;
        let start = self.pos;
        for _ in 0..count {
            self.str()?;
        }
        Ok(StrList { count, raw: &self.buf[start..self.pos] })
    }

    fn rest(&mut self) -> &'a [u8] {
        let s = &self.buf[self.pos..];
        self.pos = self.buf.len();
        s
    }

    fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }
}

/// Returns the total size of the frame at the start of `buf` once its header
/// is available, so readers can size exactly one read for the body.
pub fn frame_len(header: &[u8; 4]) -> Result<usize, DecodeError> {
    let len = u32::from_le_bytes(*header) as usize;
    if len < 2 || len + 4 > MAX_FRAME {
        return Err(DecodeError::TooLarge(len));
    }
    Ok(len + 4)
}

/// Decodes one complete frame (header included).
pub fn decode(frame: &[u8]) -> Result<Msg<'_>, DecodeError> {
    if frame.len() < HEADER {
        return Err(DecodeError::Truncated);
    }
    let kind = u16::from_le_bytes([frame[4], frame[5]]);
    let mut r = Reader { buf: &frame[HEADER..], pos: 0 };
    Ok(match kind {
        kind::HOST_FS_EVENTS => {
            let count = r.u32()?;
            let start = r.pos;
            for _ in 0..count { event_kind(r.u8()?)?; r.str()?; }
            Msg::HostFsEvents { events: FsEvents { count, raw: &r.buf[start..r.pos] } }
        },
        kind::HOST_RELAY => Msg::HostRelay {
            addr: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
            port: r.u16()?,
            token: r.take(16)?.try_into().map_err(|_| DecodeError::Truncated)?,
        },
        kind::RELAY_DIAL => Msg::RelayDial {
            token: r.take(16)?.try_into().map_err(|_| DecodeError::Truncated)?,
            ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
            port: r.u16()?,
        },
        kind::HELLO => Msg::Hello(Hello {
            protocol: r.u16()?,
            init_start_ns: r.u64()?,
            ready_ns: r.u64()?,
            mem_total_kib: r.u64()?,
            mem_available_kib: r.u64()?,
        }),
        kind::PING => Msg::Ping(r.u64()?),
        kind::PONG => Msg::Pong(r.u64()?),
        kind::SHUTDOWN => Msg::Shutdown,
        kind::ERROR => Msg::Error(core::str::from_utf8(r.rest()).map_err(|_| DecodeError::BadUtf8)?),
        kind::STATS_REQUEST => Msg::StatsRequest,
        kind::STATS => Msg::Stats(Stats {
            uptime_ns: r.u64()?,
            mem_total_kib: r.u64()?,
            mem_available_kib: r.u64()?,
            agent_rss_kib: r.u64()?,
            // An agent from before the field sends four words.
            mem_used_kib: if r.remaining() >= 8 { r.u64()? } else { 0 },
            mem_stall: if r.remaining() >= 8 { r.u64()? } else { 0 },
            oom_kills: if r.remaining() >= 8 { r.u64()? } else { 0 },
        }),
        kind::LAYER_QUERY => Msg::LayerQuery(r.str()?),
        kind::LAYER_STATUS => Msg::LayerStatus(r.u8()? != 0),
        kind::LAYER_BEGIN => Msg::LayerBegin(LayerBegin { digest: r.str()?, media_type: r.str()?, size: r.u64()? }),
        kind::LAYER_FETCH => Msg::LayerFetch(LayerFetch { path: r.str()?, digest: r.str()?, media_type: r.str()?, size: r.u64()? }),
        kind::LAYER_STORED => Msg::LayerStored(LayerStored { unpacked_bytes: r.u64()?, elapsed_ns: r.u64()? }),
        kind::RUN => Msg::Run({
            let mut run = RunSpec {
                id: r.str()?,
                layers: r.list()?,
                argv: r.list()?,
                env: r.list()?,
                cwd: r.str()?,
                user: r.str()?,
                hostname: r.str()?,
                flags: r.u32()?,
                net: NetSpec {
                    bridge: r.str()?,
                    ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
                    prefix: r.u8()?,
                    gateway: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
                    extra_hosts: r.list()?,
                    dns_names: r.list()?,
                    opts: StrList::default(),
                },
                mounts: r.list()?,
                limits: read_limits(&mut r)?,
                caps: r.u64()?,
                opts: StrList::default(),
            };
            // Last, and absent from an older daemon.
            if r.remaining() >= 4 {
                run.net.opts = r.list()?;
            }
            if r.remaining() >= 4 {
                run.opts = r.list()?;
            }
            run
        }),
        kind::STARTED => Msg::Started { id: r.str()?, pid: r.u32()? },
        kind::NOT_STARTED => Msg::NotStarted { id: r.str()?, error: r.str()? },
        kind::OUTPUT => {
            let id = r.str()?;
            let stream = match r.u8()? {
                1 => Stream::Stdout,
                _ => Stream::Stderr,
            };
            let data = r.bytes()?;
            // Absent from an older agent.
            let time_ns = if r.remaining() >= 8 { r.u64()? } else { 0 };
            Msg::Output { id, stream, data, time_ns }
        }
        kind::EXITED => Msg::Exited(Exited {
            id: r.str()?,
            code: r.u32()? as i32,
            setup_ns: r.u64()?,
            run_ns: r.u64()?,
            // An older agent doesn't say.
            oom_killed: r.remaining() >= 1 && r.u8()? != 0,
        }),
        kind::KILL => Msg::Kill { id: r.str()?, signal: r.u32()? },
        kind::REMOVE => Msg::Remove { id: r.str()? },
        kind::SET_TIME => Msg::SetTime(r.u64()?),
        kind::INPUT => Msg::Input { id: r.str()?, data: r.bytes()? },
        kind::CLOSE_STDIN => Msg::CloseStdin { id: r.str()? },
        kind::RESIZE => Msg::Resize { id: r.str()?, rows: r.u16()?, cols: r.u16()? },
        kind::EXEC => Msg::Exec(ExecSpec {
            container_id: r.str()?,
            exec_id: r.str()?,
            argv: r.list()?,
            env: r.list()?,
            cwd: r.str()?,
            user: r.str()?,
            flags: r.u32()?,
            caps: r.u64()?,
            opts: if r.remaining() >= 4 { r.list()? } else { StrList { count: 0, raw: &[] } },
        }),
        kind::RETAIN => Msg::Retain(r.list()?),
        kind::RETAIN_LAYERS => Msg::RetainLayers(r.list()?),
        kind::COLLECT_LAYERS => Msg::CollectLayers(r.list()?),
        kind::USAGE_QUERY => Msg::UsageQuery,
        kind::USAGE => Msg::Usage(r.list()?),
        kind::MEMORY_PRESSURE => Msg::MemoryPressure,
        kind::REMOVE_VOLUME => Msg::RemoveVolume { name: r.str()? },
        kind::REMOVE_BRIDGE => Msg::RemoveBridge { bridge: r.str()? },
        kind::COPY => Msg::Copy(CopySpec { op: r.u8()?, id: r.str()?, path: r.str()?, flags: r.u32()?, layers: r.list()?, owner: r.str()?, mounts: if r.remaining() >= 4 { r.list()? } else { StrList::default() } }),
        kind::COPY_STAT => Msg::CopyStat { entry: read_entry(&mut r)?, link: r.str()? },
        kind::COPY_DONE => Msg::CopyDone,
        kind::UPDATE => Msg::Update { id: r.str()?, limits: read_limits(&mut r)? },
        kind::KEEP => Msg::Keep { id: r.str()? },
        kind::HOSTS_ADDRESS => Msg::HostsAddress { id: r.str()?, name: r.str()?, ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)? },
        kind::FREEZE => Msg::Freeze { id: r.str()?, frozen: r.u8()? != 0 },
        kind::STATS_QUERY => Msg::StatsQuery { id: r.str()? },
        kind::CONTAINER_STATS => Msg::ContainerStats(read_container_stats(&mut r)?),
        kind::TOP_QUERY => Msg::TopQuery { id: r.str()?, ps_args: if r.remaining() >= 4 { Some(r.list()?) } else { None } },
        kind::TOP => Msg::Top(r.list()?),
        kind::LISTEN_QUERY => Msg::ListenQuery { id: r.str()? },
        kind::LISTENING => Msg::Listening(r.list()?),
        kind::NET_ATTACH => Msg::NetAttach {
            id: r.str()?,
            ifname: r.str()?,
            net: NetSpec {
                bridge: r.str()?,
                ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
                prefix: r.u8()?,
                gateway: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
                extra_hosts: r.list()?,
                dns_names: r.list()?,
                opts: if r.remaining() >= 4 { r.list()? } else { StrList::default() },
            },
        },
        kind::ROUTE => Msg::Route {
            dst: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
            prefix: r.u8()?,
            via: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?,
            add: r.u8()? != 0,
        },
        kind::NAMES => Msg::Names { bridge: r.str()?, ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?, names: r.list()?, id: if r.remaining() == 0 { "" } else { r.str()? } },
        kind::NET_DETACH => Msg::NetDetach { id: r.str()?, ifname: r.str()?, bridge: r.str()?, ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)? },
        kind::UPLINK_QUERY => Msg::UplinkQuery,
        kind::UPLINK => Msg::Uplink { ip: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)?, gateway: r.take(4)?.try_into().map_err(|_| DecodeError::Truncated)? },
        kind::ACK => Msg::Ack,
        kind::INPUT_CONSUMED => Msg::InputConsumed { id: r.str()?, bytes: r.u32()? },
        kind::PUBLISH => Msg::Publish(Publish {
            id: r.str()?,
            udp: r.u32()? != 0,
            host_ip: r.u32()?.to_be_bytes(),
            host_port: r.u32()? as u16,
            to_ip: r.u32()?.to_be_bytes(),
            to_port: r.u32()? as u16,
        }),
        kind::UNPUBLISH => Msg::Unpublish { id: r.str()? },
        kind::REAPED => Msg::Reaped { id: r.str()? },
        kind::VOLUME_REMOVED => {
            let (name, failed, error) = (r.str()?, r.u8()? != 0, r.str()?);
            Msg::VolumeRemoved { name, error: failed.then_some(error), left: if r.remaining() >= 4 { r.str()? } else { "" } }
        }
        other => return Err(DecodeError::UnknownKind(other)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(m: Msg<'_>) {
        let mut buf = Vec::new();
        m.encode(&mut buf);
        assert_eq!(frame_len(buf[..4].try_into().unwrap()).unwrap(), buf.len());
        assert_eq!(decode(&buf).unwrap(), m);
    }

    #[test]
    fn host_fs_events_round_trip_and_unknown_kind() {
        let events = [FsEvent { kind: FsEventKind::Created, path: "/private/a" }, FsEvent { kind: FsEventKind::Modified, path: "/private/b" }, FsEvent { kind: FsEventKind::Rescan, path: "/private" }];
        let mut buf = Vec::new();
        assert_eq!(encode_host_fs_events(&mut buf, &events), 3);
        let Msg::HostFsEvents { events: decoded } = decode(&buf).unwrap() else { panic!() };
        assert_eq!(decoded.iter().collect::<Vec<_>>(), events);
        round(Msg::HostFsEvents { events: decoded });
        round(Msg::HostRelay { addr: [192, 168, 64, 1], port: 50123, token: [7; 16] });
        round(Msg::RelayDial { token: [9; 16], ip: [172, 17, 0, 2], port: 8080 });
        let long = "x".repeat(OLD_MAX_FRAME - HEADER - 4 - 5);
        let batch = [FsEvent { kind: FsEventKind::Modified, path: &long }, FsEvent { kind: FsEventKind::Removed, path: "/b" }];
        let mut limited = Vec::new();
        assert_eq!(encode_host_fs_events(&mut limited, &batch), 1);
        assert_eq!(limited.len(), OLD_MAX_FRAME, "any agent takes it");
        buf[10] = b'x';
        assert_eq!(decode(&buf), Err(DecodeError::UnknownEventKind(b'x')));
    }

    #[test]
    fn round_trip() {
        round(Msg::Hello(Hello { protocol: PROTOCOL, init_start_ns: 1, ready_ns: 2, mem_total_kib: 3, mem_available_kib: 4 }));
        round(Msg::Ping(7));
        round(Msg::Pong(7));
        round(Msg::Shutdown);
        round(Msg::Error("boom"));
        round(Msg::StatsRequest);
        let full = Stats { uptime_ns: 5, mem_total_kib: 6, mem_available_kib: 7, agent_rss_kib: 8, mem_used_kib: 9, mem_stall: 9173, oom_kills: 2 };
        round(Msg::Stats(full));
        // Older agents' Stats, without the later words, still decode.
        let mut buf = Vec::new();
        Msg::Stats(full).encode(&mut buf);
        let no_memory_words = Stats { mem_stall: 0, oom_kills: 0, ..full };
        assert_eq!(decode(&buf[..buf.len() - 16]).unwrap(), Msg::Stats(no_memory_words));
        assert_eq!(decode(&buf[..buf.len() - 24]).unwrap(), Msg::Stats(Stats { mem_used_kib: 0, ..no_memory_words }));
        round(Msg::LayerQuery("sha256:ab"));
        round(Msg::LayerStatus(true));
        round(Msg::LayerBegin(LayerBegin { digest: "sha256:ab", media_type: "x+gzip", size: 9 }));
        round(Msg::LayerFetch(LayerFetch { path: "/mnt/mac/x/blobs/sha256/ab", digest: "sha256:ab", media_type: "x+gzip", size: 9 }));
        round(Msg::LayerStored(LayerStored { unpacked_bytes: 1, elapsed_ns: 2 }));
        round(Msg::Started { id: "c1", pid: 42 });
        round(Msg::NotStarted { id: "c1", error: "no such file or directory" });
        round(Msg::Output { id: "c1", stream: Stream::Stderr, data: b"hi\n", time_ns: 1_792_800_000_123_456_789 });
        round(Msg::Output { id: "c1", stream: Stream::Stdout, data: b"", time_ns: 0 });
        round(Msg::Exited(Exited { id: "c1", code: -1, setup_ns: 3, run_ns: 4, oom_killed: false }));
        round(Msg::Exited(Exited { id: "c1", code: 137, setup_ns: 3, run_ns: 4, oom_killed: true }));
        // An older agent's Exited, without the flag, reads as not killed for memory.
        let mut buf = Vec::new();
        Msg::Exited(Exited { id: "c1", code: 137, setup_ns: 3, run_ns: 4, oom_killed: true }).encode(&mut buf);
        assert_eq!(decode(&buf[..buf.len() - 1]).unwrap(), Msg::Exited(Exited { id: "c1", code: 137, setup_ns: 3, run_ns: 4, oom_killed: false }));
        round(Msg::Kill { id: "c1", signal: 15 });
        round(Msg::Remove { id: "c1" });
        round(Msg::SetTime(1_792_800_000_000_000_000));
        round(Msg::Input { id: "c1", data: b"ls\n" });
        round(Msg::CloseStdin { id: "c1" });
        round(Msg::Resize { id: "c1", rows: 40, cols: 120 });
        round(Msg::InputConsumed { id: "c1", bytes: 65_536 });
        round(Msg::Publish(Publish { id: "c1", udp: true, host_ip: [0, 0, 0, 0], host_port: 8080, to_ip: [172, 17, 0, 2], to_port: 80 }));
        round(Msg::Unpublish { id: "c1" });
        round(Msg::Reaped { id: "c1" });
    }

    #[test]
    fn run_spec_lists_survive_encoding() {
        let mut buf = Vec::new();
        let net = Net { bridge: "ctrs0", ip: [172, 17, 0, 2], prefix: 16, gateway: [172, 17, 0, 1], extra_hosts: &["1.2.3.4 x"], dns_names: &["web"], opts: &["netns=c0", "nameserver=8.8.8.8"] };
        let limits = Limits { memory_max: 256 << 20, cpu_quota: 150_000, cpu_period: 100_000, cpu_weight: 100, pids_max: 64, shm_size: 1 << 20, cpuset_cpus: CpuSet::parse("1,3").unwrap(), swap: Swap::Bytes(1 << 20), ..Limits::default() };
        encode_run(&mut buf, "c1", &["sha256:top", "sha256:base"], &["echo", "hi"], &["A=1"], "/", "", "c1", 3, net, &["/a\t/b\tro"], &limits, 0b101, &["rlimit\t7\t1024\t2048"]);
        let Msg::Run(r) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(r.id, "c1");
        assert_eq!(r.layers.iter().collect::<Vec<_>>(), ["sha256:top", "sha256:base"]);
        assert_eq!(r.argv.iter().collect::<Vec<_>>(), ["echo", "hi"]);
        assert_eq!(r.env.len(), 1);
        assert_eq!((r.cwd, r.user, r.hostname, r.flags), ("/", "", "c1", 3));
        assert_eq!((r.net.bridge, r.net.ip, r.net.prefix, r.net.gateway), ("ctrs0", [172, 17, 0, 2], 16, [172, 17, 0, 1]));
        assert_eq!(r.net.extra_hosts.iter().collect::<Vec<_>>(), ["1.2.3.4 x"]);
        assert_eq!(r.mounts.iter().collect::<Vec<_>>(), ["/a\t/b\tro"]);
        assert_eq!(r.net.opts.iter().collect::<Vec<_>>(), ["netns=c0", "nameserver=8.8.8.8"]);
        assert_eq!(net_opts::values(r.net.opts, net_opts::NAMESERVER).collect::<Vec<_>>(), ["8.8.8.8"]);
        assert_eq!(r.opts.iter().collect::<Vec<_>>(), ["rlimit\t7\t1024\t2048"]);
        // Re-encoding the borrowed view gives identical bytes.
        let mut again = Vec::new();
        Msg::Run(r).encode(&mut again);
        assert_eq!(buf, again);
    }

    #[test]
    fn exec_and_retain_survive_encoding() {
        let mut buf = Vec::new();
        encode_exec(&mut buf, "c1", "e1", &["sh", "-c", "id"], &["A=1"], "/", "root", run_flags::TTY, 0, &["group\tvideo"]);
        let Msg::Exec(e) = decode(&buf).unwrap() else { panic!() };
        assert_eq!((e.container_id, e.exec_id, e.cwd, e.user, e.flags), ("c1", "e1", "/", "root", run_flags::TTY));
        assert_eq!(e.argv.iter().collect::<Vec<_>>(), ["sh", "-c", "id"]);
        assert_eq!(e.opts.iter().collect::<Vec<_>>(), ["group\tvideo"]);
        // An older daemon's Exec, without the list, decodes with none.
        let Msg::Exec(old) = decode(&buf[..buf.len() - 4 - 4 - "group\tvideo".len()]).unwrap() else { panic!() };
        assert!(old.opts.is_empty());
        let mut again = Vec::new();
        Msg::Exec(e).encode(&mut again);
        assert_eq!(buf, again);

        buf.clear();
        encode_retain(&mut buf, &["a", "b"]);
        let Msg::Retain(ids) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(ids.iter().collect::<Vec<_>>(), ["a", "b"]);

        buf.clear();
        encode_retain_layers(&mut buf, &["sha256:aa"]);
        let Msg::RetainLayers(ids) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(ids.iter().collect::<Vec<_>>(), ["sha256:aa"]);
        let mut again = Vec::new();
        Msg::RetainLayers(ids).encode(&mut again);
        assert_eq!(buf, again);

        buf.clear();
        encode_collect_layers(&mut buf, &["sha256:aa", "sha256:bb"]);
        let Msg::CollectLayers(ids) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(ids.iter().collect::<Vec<_>>(), ["sha256:aa", "sha256:bb"]);
        again.clear();
        Msg::CollectLayers(ids).encode(&mut again);
        assert_eq!(buf, again);
    }

    #[test]
    fn fs_messages_survive_encoding() {
        round(Msg::MemoryPressure);
        round(Msg::RemoveVolume { name: "pgdata" });
        round(Msg::VolumeRemoved { name: "pgdata", error: None, left: "" });
        round(Msg::VolumeRemoved { name: "pgdata", error: Some("still mounted"), left: "pgdata.removed-1" });
        round(Msg::RemoveBridge { bridge: "ctrs3" });
        round(Msg::CopyStat { entry: FsEntry { name: "hosts", mode: 0o100644, size: 9, mtime: 3, mtime_nsec: 4, ino: 5 }, link: "" });
        round(Msg::CopyDone);
        round(Msg::Update { id: "c1", limits: Limits { memory_max: 1, cpu_quota: 2, cpu_period: 3, cpu_weight: 4, pids_max: 5, shm_size: 6, ..Limits::default() } });
        for swap in [Swap::Unset, Swap::Unlimited, Swap::Bytes(7)] {
            let all = Limits { cpuset_cpus: CpuSet::parse("0,63-64,1023").unwrap(), cpuset_mems: CpuSet::first(1), memory_low: 8, swap, blkio_weight: 500, ..Limits::default() };
            round(Msg::Update { id: "c1", limits: all });
        }
        round(Msg::Freeze { id: "c1", frozen: true });
        round(Msg::Keep { id: "c1" });
        round(Msg::StatsQuery { id: "c1" });
        round(Msg::ContainerStats(ContainerStats { read_ns: 1, mem_current: 2, online_cpus: 4, rx_bytes: 9, io_write_bytes: 11, cpu_periods: 12, cpu_throttled_usec: 13, ..Default::default() }));
        round(Msg::TopQuery { id: "c1", ps_args: None });
        let mut buf = Vec::new();
        encode_top_query(&mut buf, "c1", &["aux", "", "-q7,9"]);
        let Msg::TopQuery { id: "c1", ps_args: Some(args) } = decode(&buf).unwrap() else { panic!("a TopQuery with its ps arguments") };
        assert_eq!(args.iter().collect::<Vec<_>>(), ["aux", "", "-q7,9"]);
        round(Msg::TopQuery { id: "c1", ps_args: Some(args) });
        round(Msg::UsageQuery);
        let mut buf = Vec::new();
        encode_usage(&mut buf, &["l 0a1b 4096", "c c1 0", "v data 12288"]);
        let Msg::Usage(lines) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(lines.iter().collect::<Vec<_>>(), ["l 0a1b 4096", "c c1 0", "v data 12288"]);
        round(Msg::ListenQuery { id: "c1" });
        let mut buf = Vec::new();
        encode_listening(&mut buf, &["   0: 00000000:11D7 00000000:0000 0A"]);
        let Msg::Listening(lines) = decode(&buf).unwrap() else { panic!() };
        assert_eq!(lines.iter().collect::<Vec<_>>(), ["   0: 00000000:11D7 00000000:0000 0A"]);
        round(Msg::HostsAddress { id: "c1", name: "db", ip: [172, 17, 0, 9] });
        round(Msg::NetDetach { id: "c1", ifname: "eth1", bridge: "ctrs2", ip: [172, 18, 0, 2] });
        let mut buf = Vec::new();
        encode_names(&mut buf, "c1", "ctrs2", [172, 18, 0, 2], &["web-old", "0a1b"]);
        let Msg::Names { bridge: "ctrs2", ip: [172, 18, 0, 2], names, id: "c1" } = decode(&buf).unwrap() else { panic!("a Names frame") };
        assert_eq!(names.iter().collect::<Vec<_>>(), ["web-old", "0a1b"]);
        round(Msg::Names { bridge: "ctrs2", ip: [172, 18, 0, 2], names, id: "c1" });
        // A frame without the id, from a host before it.
        let mut old = buf.clone();
        old.truncate(old.len() - 6);
        let len = (old.len() - 4) as u32;
        old[..4].copy_from_slice(&len.to_le_bytes());
        let Msg::Names { names, id: "", .. } = decode(&old).unwrap() else { panic!("a Names frame") };
        assert_eq!(names.iter().count(), 2);
        let mut buf = Vec::new();
        encode_net_attach(&mut buf, "c1", "eth1", "ctrs2", [10, 5, 0, 9], 24, [10, 5, 0, 1], &["web"], &["mac=02:42:0a:05:00:09"]);
        let Msg::NetAttach { net, .. } = decode(&buf).unwrap() else { panic!() };
        assert_eq!(net.opts.iter().collect::<Vec<_>>(), ["mac=02:42:0a:05:00:09"]);
        let mut again = Vec::new();
        decode(&buf).unwrap().encode(&mut again);
        assert_eq!(buf, again);
        // A frame without the list, as an older sender writes it.
        let mut old = Vec::new();
        encode_net_attach::<&str>(&mut old, "c1", "eth1", "ctrs2", [10, 5, 0, 9], 24, [10, 5, 0, 1], &[], &[]);
        old.truncate(old.len() - 4);
        let len = (old.len() - 4) as u32;
        old[..4].copy_from_slice(&len.to_le_bytes());
        let Msg::NetAttach { net, .. } = decode(&old).unwrap() else { panic!() };
        assert!(net.opts.is_empty());
        let attach = format!("{}={}", net_opts::ATTACH, to_hex(&buf));
        let mut run = Vec::new();
        encode_net_attach::<&str>(&mut run, "c1", "eth0", "ctrs1", [10, 4, 0, 2], 24, [10, 4, 0, 1], &[], &[attach.as_str()]);
        let Msg::NetAttach { net: main, .. } = decode(&run).unwrap() else { panic!() };
        let carried = net_opts::values(main.opts, net_opts::ATTACH).map(|h| from_hex(h).unwrap()).collect::<Vec<_>>();
        assert_eq!(carried, [buf.clone()]);
        assert_eq!((from_hex("0aG0"), from_hex("abc"), from_hex("0A")), (None, None, None));
        round(Msg::Route { dst: [10, 43, 0, 0], prefix: 16, via: [172, 17, 0, 4], add: true });
        round(Msg::UplinkQuery);
        round(Msg::Uplink { ip: [192, 168, 64, 18], gateway: [192, 168, 64, 1] });
        round(Msg::Ack);
        let mut buf = Vec::new();
        encode_copy(&mut buf, copy_op::IN, "c1", "/etc", copy_flags::KEEP_OWNERS, &["sha256:a", "sha256:b"], "nobody:wheel", &["/v\t/data\tcreate"]);
        let Msg::Copy(c) = decode(&buf).unwrap() else { panic!() };
        assert_eq!((c.op, c.id, c.path, c.flags, c.owner), (copy_op::IN, "c1", "/etc", copy_flags::KEEP_OWNERS, "nobody:wheel"));
        assert_eq!(c.layers.iter().collect::<Vec<_>>(), ["sha256:a", "sha256:b"]);
        assert_eq!(c.mounts.iter().collect::<Vec<_>>(), ["/v\t/data\tcreate"]);
        let mut again = Vec::new();
        Msg::Copy(c).encode(&mut again);
        assert_eq!(buf, again);
    }

    #[test]
    fn cpusets_read_and_write_as_docker_and_the_kernel_list_them() {
        assert_eq!(CpuSet::parse("1,3").unwrap().list(), "1,3");
        assert_eq!(CpuSet::parse("0-2,4").unwrap().list(), "0-2,4");
        assert_eq!(CpuSet::parse("3,0,1,2").unwrap().list(), "0-3");
        assert_eq!(CpuSet::parse("5-5").unwrap().list(), "5");
        assert_eq!(CpuSet::parse("1023").unwrap().list(), "1023");
        assert!(CpuSet::parse("").unwrap().is_empty());
        assert_eq!(CpuSet::first(6).list(), "0-5");
        for bad in ["abc", "1,", ",1", "1-", "-1", "1 ,2", "+1", "1-2-3"] {
            assert_eq!(CpuSet::parse(bad), Err(CpuSetError::Format), "{bad}");
        }
        assert_eq!(CpuSet::parse("3-1"), Err(CpuSetError::Range));
        assert_eq!(CpuSet::parse("1024"), Err(CpuSetError::TooLarge));
        assert_eq!(CpuSet::parse("99999999999999999999"), Err(CpuSetError::TooLarge));
        let six = CpuSet::first(6);
        assert!(CpuSet::parse("1,3").unwrap().is_subset(&six));
        assert!(!CpuSet::parse("0-63").unwrap().is_subset(&six));
    }

    /// A host works with an agent from the previous protocol, whose missing
    /// requests it never sends, and refuses one older still or any newer.
    #[test]
    fn hosts_accept_the_previous_agent_and_no_newer() {
        assert!(agent_supported(PROTOCOL));
        assert!(agent_supported(12));
        assert!(!agent_supported(11));
        assert!(!agent_supported(PROTOCOL + 1));
    }

    #[test]
    fn throttling_is_an_additive_trailing_part_of_the_stats() {
        let stats = ContainerStats { read_ns: 1, io_write_bytes: 11, cpu_periods: 12, cpu_throttled_periods: 13, cpu_throttled_usec: 14, ..Default::default() };
        let mut buf = Vec::new();
        Msg::ContainerStats(stats).encode(&mut buf);
        let older = &buf[..buf.len() - 24];
        assert_eq!(decode(older).unwrap(), Msg::ContainerStats(ContainerStats { read_ns: 1, io_write_bytes: 11, ..Default::default() }));
    }

    /// The guest's stamp on an `Output` is a trailing field (CTRS-175): an older agent's
    /// frame, which has none, reads as unstamped, and a stamped frame is the older
    /// layout with eight bytes more, which an older host (reading the layout it knows, and
    /// no `Output` decoder checks for bytes after it) takes whole.
    #[test]
    fn output_time_is_an_additive_trailing_field() {
        let mut buf = Vec::new();
        Msg::Output { id: "c1", stream: Stream::Stdout, data: b"hi\n", time_ns: 1_792_800_000_123_456_789 }.encode(&mut buf);
        // What an agent without the stamp wrote: id, stream, data.
        let mut older = Vec::new();
        older.extend_from_slice(&2u32.to_le_bytes());
        older.extend_from_slice(b"c1");
        older.push(Stream::Stdout as u8);
        older.extend_from_slice(&3u32.to_le_bytes());
        older.extend_from_slice(b"hi\n");
        assert_eq!(&buf[HEADER..buf.len() - 8], &older[..], "the older layout is a prefix");
        assert_eq!(buf[buf.len() - 8..], 1_792_800_000_123_456_789u64.to_le_bytes());
        let unstamped = &buf[..buf.len() - 8];
        assert_eq!(decode(unstamped).unwrap(), Msg::Output { id: "c1", stream: Stream::Stdout, data: b"hi\n", time_ns: 0 }, "no stamp reads as 0");
        let mut newer = buf.clone();
        newer.extend_from_slice(&[7; 5]);
        assert_eq!(decode(&newer).unwrap(), Msg::Output { id: "c1", stream: Stream::Stdout, data: b"hi\n", time_ns: 1_792_800_000_123_456_789 }, "later fields are ignored");
    }

    #[test]
    fn rejects_oversized_unknown_and_truncated() {
        assert!(frame_len(&(MAX_FRAME as u32).to_le_bytes()).is_err());
        let mut buf = Vec::new();
        Msg::Shutdown.encode(&mut buf);
        buf[4] = 0xff;
        assert_eq!(decode(&buf), Err(DecodeError::UnknownKind(0x00ff)));
        buf.clear();
        Msg::LayerQuery("sha256:ab").encode(&mut buf);
        buf.truncate(buf.len() - 1);
        assert_eq!(decode(&buf), Err(DecodeError::Truncated));
    }
}
