//! The Engine API beyond create/start/stop: stats, top, pause, update,
//! rename, diff, export, commit, prune, system df, history, search, events
//! and network connect.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::api::{Next, Shaped, copy_error, error, filters, guest_frame, reply, reply_shaped, request};
use super::copyread::CopyReader;
use super::engine::{CopyOwner, Engine, Error, Status};
use super::http::{self, Request};
use super::time;

/// USER_HZ: /proc/stat counts in hundredths of a second.
const TICK_NS: u64 = 10_000_000;

/// Routes the requests this module serves; `None` if it serves none.
pub fn route(req: &Request, engine: &Arc<Engine>, w: &mut UnixStream) -> Option<io::Result<Next>> {
    let p = req.path.as_str();
    let m = req.method.as_str();
    Some(match (m, p) {
        ("GET", "/events") => events(req, engine, w),
        ("GET", "/system/df") => reply_shaped(w, system_df(req, engine), 200),
        ("POST", "/containers/prune") => reply(w, container_prune(req, engine), 200),
        ("POST", "/images/prune") => reply(w, image_prune(req, engine), 200),
        ("GET", "/images/search") => reply(w, search(req), 200),
        ("POST", "/commit") => {
            let made = commit(req, engine, w);
            reply(w, made, 201)
        },
        _ => {
            if let Some(rest) = p.strip_prefix("/containers/") {
                let (id, action) = rest.split_once('/')?;
                return Some(match (m, action) {
                    ("GET", "stats") => stats(req, engine, id, w),
                    ("GET", "top") => reply(w, top(req, engine, id), 200),
                    ("POST", "pause") => reply(w, engine.pause(id, true).map(|()| Value::Null), 204),
                    ("POST", "unpause") => reply(w, engine.pause(id, false).map(|()| Value::Null), 204),
                    ("POST", "rename") => reply(w, engine.rename(id, req.query("name").unwrap_or_default()).map(|()| Value::Null), 204),
                    ("POST", "update") => reply(w, update(req, engine, id), 200),
                    ("GET", "changes") => match changes(engine, id) {
                        Ok(list) => http::json(w, 200, &list.to_string()).map(|()| Next::KeepAlive),
                        Err(e) => reply(w, Err(e), 200),
                    },
                    ("GET", "export") => export(engine, id, w),
                    _ => return None,
                });
            }
            if let Some(rest) = p.strip_prefix("/images/") {
                if let (Some(name), "GET") = (rest.strip_suffix("/history"), m) {
                    return Some(reply(w, history(req, engine, name), 200));
                }
                return None;
            }
            if let Some(rest) = p.strip_prefix("/networks/") {
                let (id, action) = rest.rsplit_once('/')?;
                return Some(match (m, action) {
                    ("POST", "connect") => super::api::reply_empty(w, connect(req, engine, id)),
                    ("POST", "disconnect") => super::api::reply_empty(w, disconnect(req, engine, id)),
                    _ => return None,
                });
            }
            return None;
        }
    })
}

/// A sample of a running container, and when it was taken.
#[derive(Clone, Copy)]
struct Sample {
    at: std::time::SystemTime,
    stats: ctrs_proto::ContainerStats,
}

impl Sample {
    fn now(stats: ctrs_proto::ContainerStats) -> Sample {
        Sample { at: std::time::SystemTime::now(), stats }
    }
}

/// What a sample does not say of its container: the memory there is, its
/// `pids.max`, `max` being u64::MAX as moby reads it, and whether its
/// network is one of its own.
#[derive(Clone, Copy)]
struct StatsOf {
    ceiling: u64,
    pids_limit: u64,
    networked: bool,
}

/// One sample as Docker's stats JSON; `pre` is the previous one.
fn stats_json(id: &str, name: &str, sample: &Sample, pre: Option<&Sample>, of: StatsOf) -> Value {
    let s = &sample.stats;
    let cpu = |s: &ctrs_proto::ContainerStats| {
        json!({
            "cpu_usage": {"total_usage": s.cpu_usage_usec * 1000, "usage_in_kernelmode": s.cpu_system_usec * 1000, "usage_in_usermode": s.cpu_user_usec * 1000},
            "system_cpu_usage": s.system_ticks * TICK_NS,
            "online_cpus": s.online_cpus,
            "throttling_data": {"periods": s.cpu_periods, "throttled_periods": s.cpu_throttled_periods, "throttled_time": s.cpu_throttled_usec * 1000},
        })
    };
    let mut v = json!({
        "id": id,
        "name": format!("/{name}"),
        "os_type": "linux",
        "read": time::rfc3339(sample.at),
        "preread": pre.map_or_else(|| time::ZERO.to_owned(), |p| time::rfc3339(p.at)),
        "pids_stats": {"current": s.pids, "limit": of.pids_limit},
        "cpu_stats": cpu(s),
        "precpu_stats": pre.map_or_else(|| json!({"cpu_usage": {"total_usage": 0}, "throttling_data": {}}), |p| cpu(&p.stats)),
        "memory_stats": {
            "usage": s.mem_current,
            "limit": if s.mem_max == 0 { of.ceiling } else { s.mem_max.min(of.ceiling) },
            "stats": {"inactive_file": s.mem_inactive_file},
        },
        "networks": {"eth0": {"rx_bytes": s.rx_bytes, "rx_packets": s.rx_packets, "rx_errors": 0, "rx_dropped": 0, "tx_bytes": s.tx_bytes, "tx_packets": s.tx_packets, "tx_errors": 0, "tx_dropped": 0}},
        "blkio_stats": {"io_service_bytes_recursive": [
            {"major": 254, "minor": 0, "op": "read", "value": s.io_read_bytes},
            {"major": 254, "minor": 0, "op": "write", "value": s.io_write_bytes},
        ]},
        "num_procs": 0,
        "storage_stats": {},
    });
    // The host's network is no container's: Docker names none for it.
    if !of.networked {
        v.as_object_mut().expect("an object").remove("networks");
    }
    v
}

fn idle_stats_json(id: &str, name: &str) -> Value {
    let cpu = json!({"cpu_usage": {"total_usage": 0, "usage_in_kernelmode": 0, "usage_in_usermode": 0}, "throttling_data": {"periods": 0, "throttled_periods": 0, "throttled_time": 0}});
    let blkio = ["io_service_bytes_recursive", "io_serviced_recursive", "io_queue_recursive", "io_service_time_recursive", "io_wait_time_recursive", "io_merged_recursive", "io_time_recursive", "sectors_recursive"];
    json!({
        "id": id,
        "name": format!("/{name}"),
        "os_type": "linux",
        "read": time::ZERO,
        "preread": time::ZERO,
        "cpu_stats": cpu,
        "precpu_stats": cpu,
        "memory_stats": {},
        "pids_stats": {},
        "blkio_stats": blkio.iter().map(|k| (k.to_string(), Value::Null)).collect::<serde_json::Map<_, _>>(),
        "num_procs": 0,
        "storage_stats": {},
    })
}

/// `docker stats`: a sample a second while streaming, else one with a
/// short look back so the CPU figure means something. A container that is
/// not running gets Docker's empty sample, which names it.
fn stats(req: &Request, engine: &Engine, key: &str, w: &mut UnixStream) -> io::Result<Next> {
    let stream = req.query("stream").is_none_or(|v| v == "1" || v == "true");
    let one_shot = req.flag("one-shot");
    let (id, name, first) = match engine.stats(key) {
        Ok(v) => v,
        Err(e) => return reply(w, Err(e), 200),
    };
    let first = first.map(Sample::now);
    let networked = engine.own_network(&id);
    let of = || StatsOf {
        ceiling: engine.memory().0,
        pids_limit: engine.with(&id, |c| c.spec.limits.pids_max).ok().filter(|p| *p > 0).map_or(u64::MAX, u64::from),
        networked,
    };
    if !stream {
        let sample = match first {
            None => idle_stats_json(&id, &name),
            Some(a) if one_shot => stats_json(&id, &name, &a, None, of()),
            Some(a) => {
                std::thread::sleep(Duration::from_millis(500));
                let b = engine.stats(&id).ok().and_then(|(_, _, s)| s).map_or(a, Sample::now);
                stats_json(&id, &name, &b, Some(&a), of())
            }
        };
        return reply(w, Ok(sample), 200);
    }
    http::begin_stream(w, 200, "application/json")?;
    let mut prev = None;
    let mut now = first;
    loop {
        let sample = match &now {
            Some(s) => stats_json(&id, &name, s, prev.as_ref(), of()),
            None => idle_stats_json(&id, &name),
        };
        http::chunk(w, format!("{sample}\n").as_bytes())?;
        prev = now;
        std::thread::sleep(Duration::from_secs(1));
        // A removed container ends the stream; a gone client ends the write.
        let Ok((_, _, next)) = engine.stats(&id) else { break };
        now = next.map(Sample::now);
    }
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// `docker top`, as moby's `ContainerTop` answers it: `ps_args` (`-ef`
/// when there are none) checked, then split on each space and run by the
/// engine host's `ps`.
fn top(req: &Request, engine: &Engine, key: &str) -> Result<Value, Error> {
    let ps_args = req.query("ps_args").filter(|a| !a.is_empty()).unwrap_or("-ef");
    check_ps_args(ps_args)?;
    let lines = engine.top(key, &ps_args.split(' ').map(str::to_owned).collect::<Vec<_>>())?;
    let mut rows = lines.iter().map(|l| l.split('\t').collect::<Vec<_>>());
    let titles = rows.next().unwrap_or_default();
    let processes: Vec<Vec<&str>> = rows.collect();
    Ok(json!({"Processes": if processes.is_empty() { Value::Null } else { json!(processes) }, "Titles": titles}))
}

/// moby's `validatePSArgs`, the regular expression `\s+(\S*)=\s*(PID\S*)`:
/// no column but `pid` may be headed `PID`, which would hide which rows
/// are the container's.
fn check_ps_args(args: &str) -> Result<(), Error> {
    let space = |b: u8| matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ');
    let b = args.as_bytes();
    let next = |from: usize, want_space: bool| (from..b.len()).find(|&j| space(b[j]) == want_space).unwrap_or(b.len());
    let mut i = next(0, true);
    while i < b.len() {
        let token = next(i, false);
        let token_end = next(token, true);
        let found = (token..token_end).rev().filter(|&eq| b[eq] == b'=').find_map(|eq| {
            let value = next(eq + 1, false);
            b[value..].starts_with(b"PID").then(|| (eq, value, next(value, true)))
        });
        match found {
            Some((eq, value, end)) => {
                let key = &args[token..eq];
                if key != "pid" {
                    return Err(Error::Internal(format!("specifying \"{key}={}\" is not allowed", &args[value..end])));
                }
                i = next(end, true);
            }
            None => i = next(token_end, true),
        }
    }
    Ok(())
}

/// `docker update`: settings checked first, then what the container
/// already has, whose conflicts moby names the container in.
fn update(req: &Request, engine: &Engine, key: &str) -> Result<Value, Error> {
    let b = request::read(req, &request::CONTAINER_UPDATE)?;
    engine.with(key, |_| ())?;
    super::api::check_restart_policy(&b["RestartPolicy"])?;
    let restart = b["RestartPolicy"]["Name"].as_str().filter(|n| !n.is_empty()).map(|n| super::engine::RestartPolicy {
        name: n.to_owned(),
        max_retries: b["RestartPolicy"]["MaximumRetryCount"].as_u64().unwrap_or(0) as u32,
    });
    let mut warnings = Vec::new();
    engine.update(key, |c| {
        let cannot_update = |e: Error| match e {
            Error::Conflict(_) => e.wrapped(&format!("Cannot update container {}", c.id)),
            e => e,
        };
        let limits;
        (limits, warnings) = super::api::update_limits(&b, &c.spec.limits, engine.cpus()).map_err(cannot_update)?;
        if c.spec.auto_remove && restart.as_ref().is_some_and(|r| r.name != "no") {
            return Err(cannot_update(Error::Conflict("Restart policy cannot be updated because AutoRemove is enabled for the container".into())));
        }
        Ok((limits, restart))
    })?;
    Ok(json!({"Warnings": if warnings.is_empty() { Value::Null } else { json!(warnings) }}))
}

/// Starts a copy-service job and checks it accepted: `CopyDone` first.
fn layer_job(engine: &Engine, key: &str, op: u8) -> Result<CopyReader<ctrs_vmm::VsockStream>, Error> {
    let copy = engine.copy(key, op, "/", ctrs_proto::copy_flags::WINDOWED, CopyOwner::Archive)?;
    let mut f = std::fs::File::from(copy.stream.fd.try_clone()?);
    let frame = guest_frame(&mut f)?;
    let stream = copy.answered();
    match ctrs_proto::decode(&frame) {
        Ok(ctrs_proto::Msg::CopyDone) if op == ctrs_proto::copy_op::DIFF => Ok(CopyReader::new(f.into(), stream)?),
        Ok(ctrs_proto::Msg::CopyDone) => Ok(CopyReader::archive(f.into(), stream)?),
        Ok(ctrs_proto::Msg::Error(m)) => Err(copy_error(m)),
        other => Err(Error::Io(io::Error::other(format!("unexpected copy reply: {other:?}")))),
    }
}

/// `docker diff`: Kind 0 changed, 1 added, 2 deleted.
fn changes(engine: &Engine, key: &str) -> Result<Value, Error> {
    let mut text = String::new();
    layer_job(engine, key, ctrs_proto::copy_op::DIFF)?.read_to_string(&mut text)?;
    let list: Vec<Value> = changed_paths(&text).into_iter().map(|(kind, path)| json!({"Path": path, "Kind": kind})).collect();
    Ok(if list.is_empty() { Value::Null } else { Value::Array(list) })
}

/// The kinds and paths of the guest's answer, a line for each. The name of a
/// file can have line breaks of its own.
fn changed_paths(text: &str) -> Vec<(u8, String)> {
    let mut list: Vec<(u8, String)> = Vec::new();
    for line in text.strip_suffix('\n').unwrap_or(text).split('\n') {
        let entry = ["C ", "A ", "D "].iter().zip(0..).find_map(|(kind, n)| Some((n, line.strip_prefix(kind).filter(|p| p.starts_with('/'))?)));
        match (entry, list.last_mut()) {
            (Some((kind, path)), _) => list.push((kind, path.to_owned())),
            (None, Some((_, name))) => name.extend(["\n", line]),
            (None, None) => {}
        }
    }
    list
}

fn export(engine: &Engine, key: &str, w: &mut UnixStream) -> io::Result<Next> {
    let mut archive = match layer_job(engine, key, ctrs_proto::copy_op::EXPORT) {
        Ok(v) => v,
        Err(e) => return reply(w, Err(e), 200),
    };
    http::begin_stream(w, 200, "application/x-tar")?;
    http::chunk_all(w, &mut archive)?;
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// The diff id of a tar archive with no entries: a writable layer in which
/// nothing changed, which Docker leaves out of a commit.
const EMPTY_TAR_DIGEST: &str = "sha256:5f70bf18a086007016e948b04aed3b82103a36bea41755b6cddfaf10ace3c6ef";

/// `docker commit`: the container's writable layer on top of its image. It
/// ends with its client, as on Docker's containerd store, since the container
/// is paused for it.
fn commit(req: &Request, engine: &Engine, client: &UnixStream) -> Result<Value, Error> {
    let repo = req.query("repo").unwrap_or_default();
    let target = if repo.is_empty() { None } else { Some(super::api::repo_tag_reference(repo, req.query("tag").unwrap_or_default())?.short()) };
    let key = req.query("container").unwrap_or_default();
    let (id, spec, running) = engine.with(key, |c| (c.id.clone(), c.spec.clone(), c.status == Status::Running))?;
    let gone = || Error::NotFound(format!("the image of container {} is gone", &id[..12]));
    let base = engine.store.config_image(&spec.image_id)?.ok_or_else(gone)?;
    let lease = engine.store.lease();
    if !lease.has(&base.config_digest) || !base.layers.iter().all(|l| lease.has_blob(&l.digest, l.size)) {
        return Err(gone());
    }
    let mut cfg: Value = serde_json::from_slice(&engine.store.read_config(&base.config_digest)?).map_err(|e| Error::Io(io::Error::other(e)))?;
    ctrs_image::archive::check_config(&cfg)?;
    // What the container ran with becomes the image's config.
    cfg["config"]["Cmd"] = json!(spec.cmd);
    cfg["config"]["Entrypoint"] = if spec.entrypoint.is_empty() { Value::Null } else { json!(spec.entrypoint) };
    cfg["config"]["Env"] = json!(spec.env);
    cfg["config"]["WorkingDir"] = spec.cwd.clone().into();
    cfg["config"]["User"] = spec.user.clone().into();
    if let Some(h) = &spec.healthcheck {
        cfg["config"]["Healthcheck"] = h.to_json();
    }
    let declared = &spec.declared;
    add_to_set(&mut cfg["config"]["ExposedPorts"], &declared.exposed_ports);
    add_to_set(&mut cfg["config"]["Volumes"], &declared.volumes);
    if !declared.stop_signal.is_empty() {
        cfg["config"]["StopSignal"] = declared.stop_signal.clone().into();
    }
    if let Some(own) = spec.labels.as_object().filter(|l| !l.is_empty()) {
        if !cfg["config"]["Labels"].is_object() {
            cfg["config"]["Labels"] = json!({});
        }
        let labels = cfg["config"]["Labels"].as_object_mut().expect("object");
        labels.extend(own.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    if let Value::Object(overrides) = request::read(req, &request::COMMIT)? {
        for (k, v) in overrides {
            if !v.is_null() && request::COMMIT.has(&k) {
                cfg["config"][k] = v;
            }
        }
    }
    super::changes::apply(&mut cfg, req.queries("changes"))?;
    // Docker pauses a running container so the layer is consistent. One that
    // ends now, or that another commit paused, is committed as it is.
    let pause = running && req.query("pause").is_none_or(|v| v != "0" && v != "false") && !engine.is_paused(&id) && engine.pause(&id, true).is_ok();
    // Gzipped, as Docker's containerd store diffs a commit; the diff ID is
    // the tar's digest.
    let layer = (|| -> Result<(String, String, u64), Error> {
        let mut layer = WhileThere { from: layer_job(engine, &id, ctrs_proto::copy_op::COMMIT)?, client, asked: std::time::Instant::now() };
        let mut w = lease.ingest()?;
        let diff_id = ctrs_image::archive::gzip_layer(&mut layer, &mut w).map_err(|e| match e {
            ctrs_image::archive::IngestError::Io(e) => Error::Io(e),
            ctrs_image::archive::IngestError::NotATar { why, .. } => Error::Io(why),
        })?;
        let (digest, size) = w.finish()?;
        Ok((diff_id, digest, size))
    })();
    if pause
        && let Err(e) = engine.resume(&id)
    {
        crate::diag::warn!("container not resumed after its commit", id = &id[..12], error = format!("{e:?}"));
    }
    let (diff_id, digest, size) = layer?;
    let unchanged = diff_id == EMPTY_TAR_DIGEST;
    if !cfg["rootfs"]["diff_ids"].is_array() {
        cfg["rootfs"] = json!({"type": "layers", "diff_ids": []});
    }
    if !unchanged {
        cfg["rootfs"]["diff_ids"].as_array_mut().expect("array").push(diff_id.into());
    }
    let now = time::rfc3339(std::time::SystemTime::now());
    let comment = req.query("comment").unwrap_or_default();
    let mut hist = cfg["history"].as_array().cloned().unwrap_or_default();
    let mut step = json!({"created": now, "created_by": spec.cmd.join(" "), "comment": comment});
    if unchanged {
        step["empty_layer"] = true.into();
    }
    hist.push(step);
    cfg["history"] = hist.into();
    cfg["created"] = now.into();
    if let Some(a) = req.query("author").filter(|a| !a.is_empty()) {
        cfg["author"] = a.into();
    }
    let bytes = serde_json::to_vec(&cfg).map_err(|e| Error::Io(io::Error::other(e)))?;
    let mut w = lease.ingest()?;
    io::Write::write_all(&mut w, &bytes)?;
    let (config_digest, _) = w.finish()?;
    let mut layers = base.layers.clone();
    if !unchanged {
        layers.push(ctrs_image::Layer { digest, size, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() });
    }
    let name = target.unwrap_or_else(|| config_digest.clone());
    let mut image = ctrs_image::archive::from_config(name, &config_digest, &cfg, layers).map_err(Error::Io)?;
    ctrs_image::archive::put_made_manifest(&lease, &mut image, ctrs_image::archive::MadeManifest::Commit)?;
    let target = image.identity().to_owned();
    if left(client) {
        return Err(Error::Io(io::ErrorKind::BrokenPipe.into()));
    }
    engine.store.put_image(image)?;
    engine.emit_container("commit", &id, &[]);
    Ok(json!({"Id": target}))
}

/// Adds `keys` to a config set such as `ExposedPorts` (`{"80/tcp": {}}`).
fn add_to_set(set: &mut Value, keys: &std::collections::BTreeSet<String>) {
    if keys.is_empty() {
        return;
    }
    if !set.is_object() {
        *set = json!({});
    }
    let set = set.as_object_mut().expect("object");
    for k in keys {
        set.entry(k.clone()).or_insert_with(|| json!({}));
    }
}

fn container_prune(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let f = filters(req, &["until", "label", "label!"])?;
    let until = f.until(std::time::SystemTime::now()).map_err(Error::BadRequest)?;
    let doomed = engine.each(|c| {
        let labels = if c.spec.labels.is_object() { c.spec.labels.clone() } else { json!({}) };
        let old_enough = until.is_none_or(|u| time::Timestamp::of(c.created) <= u);
        (!c.status.running_for_docker() && f.labels(&labels) && old_enough).then(|| c.id.clone())
    });
    let sizes = if doomed.is_empty() { None } else { engine.container_sizes() };
    if sizes.is_none() && !doomed.is_empty() {
        crate::diag::info!("container prune could not measure the writable layers", containers = doomed.len());
    }
    let mut deleted = Vec::new();
    let mut reclaimed = 0;
    for id in doomed {
        if engine.remove(&id, false, false).is_ok() {
            reclaimed += sizes.as_ref().and_then(|s| s.get(&id)).map_or(0, |&(rw, _)| rw);
            deleted.push(id);
        }
    }
    engine.wait_deleted(&deleted);
    engine.emit_prune("container", reclaimed);
    Ok(json!({"ContainersDeleted": deleted, "SpaceReclaimed": reclaimed}))
}

pub(super) fn image_prune(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let f = filters(req, &["dangling", "until", "label", "label!"])?;
    let until = f.until(std::time::SystemTime::now()).map_err(Error::BadRequest)?;
    // Without `-a` only dangling images go.
    let dangling_only = f.bool("dangling").map_err(Error::BadRequest)?.unwrap_or(true);
    engine.can_prune("images")?;
    let mut deleted = Vec::new();
    let mut reclaimed = 0u64;
    for i in engine.store.images()? {
        let held = engine.store.blobs_of(&i);
        // Asked for each image, as a container may be created during a long prune.
        let in_use = || !engine.users_of(&held).is_empty();
        if (dangling_only && !i.is_dangling()) || in_use() {
            continue;
        }
        if !f.labels(&super::api::image_labels(engine, &i)) || until.is_some_and(|u| super::api::image_arrived(&i) > u) {
            continue;
        }
        let present: Vec<(&String, u64)> = held
            .iter()
            .filter_map(|d| {
                let len = std::fs::metadata(engine.store.blob_path(d).ok()?).ok()?.len();
                Some((d, len))
            })
            .collect();
        if engine.store.remove_same(&i, in_use)?.is_some() {
            reclaimed += present.iter().filter(|(d, _)| !engine.store.blob_path(d).is_ok_and(|p| p.is_file())).map(|(_, len)| len).sum::<u64>();
            deleted.push(json!({"Untagged": i.name}));
            engine.emit_image("untag", i.identity(), &i.name);
            if !engine.store.images()?.iter().any(|o| o.same_image(&i)) {
                deleted.push(json!({"Deleted": i.identity()}));
                engine.emit_image("delete", i.identity(), &i.name);
            }
        }
    }
    Ok(json!({"ImagesDeleted": if deleted.is_empty() { Value::Null } else { Value::Array(deleted) }, "SpaceReclaimed": reclaimed}))
}

/// What the guest's storage takes on disk, by entry (`Msg::Usage`).
#[derive(Default)]
struct DiskUsage {
    /// Unpacked layers by blob hex, half-done unpacks included.
    layers: HashMap<String, u64>,
    /// Writable layers by container id.
    containers: HashMap<String, u64>,
    volumes: HashMap<String, u64>,
}

impl DiskUsage {
    fn parse(lines: &[String]) -> DiskUsage {
        let mut du = DiskUsage::default();
        for l in lines {
            let mut f = l.split(' ');
            let (Some(kind), Some(name), Some(Ok(bytes)), None) = (f.next(), f.next(), f.next().map(str::parse::<u64>), f.next()) else { continue };
            let map = match kind {
                "l" => &mut du.layers,
                "c" => &mut du.containers,
                "v" => &mut du.volumes,
                _ => continue,
            };
            map.insert(name.to_owned(), bytes);
        }
        du
    }
}

/// `docker system df`: sizes as they are on the engine's disk, measured by
/// the guest. A layer not unpacked yet counts at its download size; if the
/// guest doesn't answer, so does every layer, and containers and volumes go
/// unmeasured, as before. At the request's API version as moby's handler
/// writes it: `type` picks the kinds from 1.42; 1.52 adds each kind's
/// usage, and with `verbose` gives only that, without the older fields.
/// Volume data no volume has comes apart from them, in a field of ctrs's
/// own (`LeftBehindVolumes`) that is there only when some was found.
fn system_df(req: &Request, engine: &Engine) -> Result<Shaped, Error> {
    const KINDS: [&str; 4] = ["container", "image", "volume", "build-cache"];
    let typed = req.api_at_least("1.42") && req.query("type").is_some();
    if let Some(bad) = req.queries("type").find(|t| typed && !KINDS.contains(t)) {
        return Err(Error::BadRequest(format!("unknown object type: {bad}")));
    }
    let want = |kind: &str| !typed || req.queries("type").any(|t| t == kind);
    let verbose = req.api_at_least("1.52") && req.flag("verbose");
    let legacy = !verbose;
    let usage = disk_usage(req, engine)?;
    let mut v = json!({});
    let images_total = i64::try_from(usage.layers_size).unwrap_or(i64::MAX);
    let image_reclaimable: i64 = usage.images.iter().filter(|i| i["Containers"] == 0).map(|i| i["Size"].as_i64().unwrap_or(0) - i["SharedSize"].as_i64().unwrap_or(0)).sum();
    let mut images = usage.images;
    if !req.api_at_least("1.44") {
        for i in &mut images {
            i["VirtualSize"] = i["Size"].clone();
        }
    }
    let active = |c: &Value| matches!(c["State"].as_str(), Some("running" | "paused" | "restarting"));
    let rw = |c: &Value| c["SizeRw"].as_i64().unwrap_or(0);
    let counted_volumes = || usage.volumes.iter().filter(|v| v["UsageData"]["Size"] != -1);
    let cache_size = |r: &Value| r["Size"].as_i64().unwrap_or(0);
    let kinds: [(&str, &str, &str, Value, Value); 4] = [
        ("image", "Images", "ImageUsage", Value::Array(images.clone()), json!({
            "ActiveCount": images.iter().filter(|i| i["Containers"].as_i64().unwrap_or(0) > 0).count(),
            "Items": images,
            "Reclaimable": image_reclaimable,
            "TotalCount": images.len(),
            "TotalSize": images_total,
        })),
        ("container", "Containers", "ContainerUsage", Value::Array(usage.containers.clone()), json!({
            "ActiveCount": usage.containers.iter().filter(|c| active(c)).count(),
            "Items": usage.containers,
            "Reclaimable": usage.containers.iter().filter(|c| !active(c)).map(rw).sum::<i64>(),
            "TotalCount": usage.containers.len(),
            "TotalSize": usage.containers.iter().map(rw).sum::<i64>(),
        })),
        ("volume", "Volumes", "VolumeUsage", Value::Array(usage.volumes.clone()), json!({
            "ActiveCount": usage.volumes.len() - counted_volumes().filter(|v| v["UsageData"]["RefCount"] == 0).count(),
            "Items": usage.volumes,
            "Reclaimable": counted_volumes().filter(|v| v["UsageData"]["RefCount"] == 0).map(|v| v["UsageData"]["Size"].as_i64().unwrap_or(0)).sum::<i64>(),
            "TotalCount": usage.volumes.len(),
            "TotalSize": counted_volumes().map(|v| v["UsageData"]["Size"].as_i64().unwrap_or(0)).sum::<i64>(),
        })),
        ("build-cache", "BuildCache", "BuildCacheUsage", usage.build_cache.clone(), json!({
            "ActiveCount": usage.build_cache.as_array().into_iter().flatten().filter(|r| r["InUse"] == true).count(),
            "Items": usage.build_cache,
            "Reclaimable": usage.build_cache.as_array().into_iter().flatten().filter(|r| r["InUse"] != true && r["Shared"] != true).map(cache_size).sum::<i64>(),
            "TotalCount": usage.build_cache.as_array().map_or(0, Vec::len),
            "TotalSize": usage.build_cache.as_array().into_iter().flatten().map(cache_size).sum::<i64>(),
        })),
    ];
    for (kind, field, usage_field, rows, summary) in kinds {
        if !want(kind) {
            continue;
        }
        if legacy {
            if kind == "image" && images_total != 0 {
                v["LayersSize"] = images_total.into();
            }
            v[field] = rows;
        }
        if req.api_at_least("1.52") {
            v[usage_field] = omit_zero(summary);
        }
    }
    let (left, _) = engine.left_behind();
    if want("volume") && !left.is_empty() {
        let row = |(name, bytes): &(String, Option<u64>)| json!({"Name": name, "Mountpoint": super::volumes::guest_path(name), "Size": bytes.map_or(-1, |b| b as i64)});
        v["LeftBehindVolumes"] = left.iter().map(row).collect();
    }
    Ok(Shaped { value: v, shape: &super::api::shape::DISK_USAGE })
}

/// A disk usage summary as moby's `omitempty` fields write it: no zero
/// counts or sizes, and no empty item list.
fn omit_zero(mut summary: Value) -> Value {
    if let Some(m) = summary.as_object_mut() {
        m.retain(|_, v| !(v == &json!(0) || v.as_array().is_some_and(Vec::is_empty) || v.is_null()));
    }
    summary
}

/// What `system df` counts, each kind as moby lists it.
struct DiskUsageRows {
    layers_size: u64,
    images: Vec<Value>,
    containers: Vec<Value>,
    volumes: Vec<Value>,
    build_cache: Value,
}

fn disk_usage(req: &Request, engine: &Engine) -> Result<DiskUsageRows, Error> {
    let images = engine.store.images()?;
    let used: Vec<String> = engine.each(|c| Some(c.spec.image_id.clone()));
    let measured = engine.vm().ok().and_then(|vm| vm.usage(std::time::Duration::from_secs(120)));
    let du = measured.as_deref().map(DiskUsage::parse);
    let layer_size = |l: &ctrs_image::Layer| du.as_ref().and_then(|d| d.layers.get(l.digest.trim_start_matches("sha256:")).copied()).unwrap_or(l.size);
    // How many images use each layer, for each image's shared size: an
    // image under several names counts once.
    let named = ctrs_image::store::by_identity(&images);
    let mut users: HashMap<&str, usize> = HashMap::new();
    for i in named.iter().map(|names| super::api::row_image(names)) {
        let mut mine: Vec<&str> = i.layers.iter().map(|l| l.digest.as_str()).collect();
        mine.dedup();
        for d in mine {
            *users.entry(d).or_default() += 1;
        }
    }
    // Every image layer once, as `layer_size` counts it; with the guest's
    // numbers, plus the rest of the layer store: layers only stopped
    // containers still use, and leftovers the next VM start clears.
    let mut seen = HashSet::new();
    let mut layers_size: u64 = images.iter().flat_map(|i| &i.layers).filter(|l| seen.insert(l.digest.trim_start_matches("sha256:"))).map(layer_size).sum();
    if let Some(d) = &du {
        layers_size += d.layers.iter().filter(|(hex, _)| !seen.contains(hex.as_str())).map(|(_, b)| b).sum::<u64>();
    }
    let image_size = |i: &ctrs_image::Image| -> u64 { i.layers.iter().map(layer_size).sum() };
    let image_rows: Vec<Value> = named
        .iter()
        .map(|names| {
            let i = super::api::row_image(names);
            let size = image_size(i);
            let shared: u64 = i.layers.iter().filter(|l| users.get(l.digest.as_str()).is_some_and(|n| *n > 1)).map(layer_size).sum();
            json!({
                "Id": i.identity(),
                "ParentId": "",
                "RepoTags": names.iter().filter(|n| !n.is_dangling()).map(|n| n.name.as_str()).collect::<Vec<_>>(),
                "RepoDigests": i.name_digest().into_iter().collect::<Vec<_>>(),
                "Created": time::parse_unix(&i.created),
                "Size": size,
                "SharedSize": shared,
                "Labels": null,
                "Containers": used.iter().filter(|u| **u == i.config_digest).count(),
            })
        })
        .collect();
    // As the list of containers has them, but for the image's descriptor.
    let sizes = engine.each(|c| {
        let rw = du.as_ref().and_then(|d| d.containers.get(&c.id).copied()).unwrap_or(0);
        let image = images.iter().find(|i| i.config_digest == c.spec.image_id).map_or(0, image_size);
        Some((c.id.clone(), (rw, rw + image)))
    });
    let mut containers = super::api::list_rows(&Request::internal("GET", "/containers/json", &[("all", "1")], Vec::new()).like(req), engine, || Some(sizes.into_iter().collect()))?;
    for c in containers.iter_mut().filter_map(Value::as_object_mut) {
        c.remove("ImageManifestDescriptor");
    }
    // One with driver options is not on this disk, so Docker leaves it out.
    // One that nothing used yet has no folder in the guest.
    let volumes: Vec<Value> = engine
        .volume_list()
        .iter()
        .filter(|v| v.options.as_ref().is_none_or(|o| o.is_empty()))
        .map(|v| {
            let size = du.as_ref().map_or(-1, |d| d.volumes.get(&v.name).map_or(0, |b| *b as i64));
            json!({
                "Name": v.name,
                "Driver": "local",
                "Mountpoint": super::volumes::guest_path(&v.name),
                "Labels": v.labels,
                "Scope": "local",
                "Options": {},
                "UsageData": {"Size": size, "RefCount": engine.volume_users(&v.name).len()},
            })
        })
        .collect();
    Ok(DiskUsageRows { layers_size, images: image_rows, containers, volumes, build_cache: super::builder::cache(engine) })
}

/// `docker history`: the config's history, newest first, with what each
/// layer-making step's layer takes unpacked; from API 1.48 that of the
/// `platform` given, whose content must be here.
fn history(req: &Request, engine: &Engine, name: &str) -> Result<Value, Error> {
    let platform = match req.query("platform").filter(|p| !p.is_empty() && req.api_at_least("1.48")) {
        Some(p) => Some(super::api::OciPlatform::decode(p)?),
        None => None,
    };
    let mut i = super::api::find_image(engine, name)?;
    if let Some(p) = platform {
        i = super::api::platform_image(engine, &i, &p)
            .ok_or_else(|| Error::NotFound(format!("image with reference {} was found but does not provide the specified platform ({})", super::api::familiar(name), p.format_all())))?;
    }
    let cfg: Value = serde_json::from_slice(&engine.store.read_config(&i.config_digest)?).unwrap_or(Value::Null);
    let sizes = engine.layer_sizes(&i)?;
    let mut layers = sizes.iter();
    let mut rows: Vec<Value> = cfg["history"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|h| {
            let empty = h["empty_layer"].as_bool().unwrap_or(false);
            let size = if empty { 0 } else { layers.next().copied().unwrap_or(0) };
            json!({
                "Id": "<missing>",
                "Created": time::parse_unix(h["created"].as_str().unwrap_or_default()),
                "CreatedBy": h["created_by"].as_str().unwrap_or_default(),
                "Tags": null,
                "Size": size,
                "Comment": h["comment"].as_str().unwrap_or_default(),
            })
        })
        .collect();
    rows.reverse();
    if let Some(top) = rows.first_mut() {
        top["Id"] = i.identity().into();
        top["Tags"] = json!([i.name]);
    }
    Ok(Value::Array(rows))
}

fn search(req: &Request) -> Result<Value, Error> {
    let term = req.query("term").unwrap_or_default();
    let limit = req.query("limit").and_then(|l| l.parse().ok()).unwrap_or(25);
    let results = ctrs_image::Client::new().search(term, limit).map_err(|e| Error::BadRequest(format!("search failed: {e}")))?;
    let f = filters(req, &["is-official", "is-automated", "stars"])?;
    let official = f.bool("is-official").map_err(Error::BadRequest)?;
    let rows: Vec<Value> = results
        .into_iter()
        .filter(|r| {
            official.is_none_or(|o| r["is_official"].as_bool().unwrap_or(false) == o)
                && f.any("stars", |s| r["star_count"].as_u64().unwrap_or(0) >= s.parse().unwrap_or(0))
        })
        .map(|r| {
            json!({
                "name": r["name"],
                "description": r["description"],
                "star_count": r["star_count"],
                "is_official": r["is_official"],
                "is_automated": r["is_automated"],
            })
        })
        .collect();
    Ok(Value::Array(rows))
}

/// `POST /networks/{id}/connect`. Before API 1.54 moby drops the
/// endpoint's `MacAddress`, which it took but never applied.
fn connect(req: &Request, engine: &Engine, network: &str) -> Result<(), Error> {
    let b = request::read(req, &request::NETWORK_CONNECT)?;
    let container = b["Container"].as_str().unwrap_or_default();
    let mut endpoint = super::api::endpoint(&b["EndpointConfig"], String::new())?;
    if !req.api_at_least("1.54") {
        endpoint.mac_address.clear();
    }
    // moby resets the field on create before 1.48, and the CLI at those
    // versions never sends it; keep every endpoint equal there.
    if !req.api_at_least("1.48") {
        endpoint.gw_priority = 0;
    }
    if let Some(e) = super::engine::endpoint_settings_error(endpoint.driver_opts.as_ref()) {
        return Err(Error::BadRequest(e));
    }
    engine.connect(&engine.network_name(network)?, container, endpoint)
}

fn disconnect(req: &Request, engine: &Engine, network: &str) -> Result<(), Error> {
    let b = request::read(req, &request::NETWORK_DISCONNECT)?;
    engine.disconnect(&engine.network_name(network)?, b["Container"].as_str().unwrap_or_default())
}

/// The bounds `since` and `until` give, as moby's `getEvents` reads them:
/// Unix seconds, refused when they are not, or when they leave no time.
fn event_bounds(since: Option<&str>, until: Option<&str>) -> Result<[Option<time::Timestamp>; 2], Error> {
    let read = |v: Option<&str>| v.filter(|s| !s.is_empty()).map(time::unix_timestamp).transpose().map_err(Error::BadRequest);
    let bounds = [read(since)?, read(until)?];
    if let [Some(s), Some(u)] = bounds
        && u < s
    {
        return Err(Error::BadRequest(format!("`since` time ({}) cannot be after `until` time ({})", since.unwrap_or_default(), until.unwrap_or_default())));
    }
    Ok(bounds)
}

/// moby's `matchImage`: `name` as it stands, or its repository alone.
fn is_image(name: &str, want: &str) -> bool {
    let short = super::api::familiar(name);
    let repository = short.split_once('@').map_or(short.as_str(), |(r, _)| r);
    let repository = repository.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')).map_or(repository, |(r, _)| r);
    name == want || short == want || repository == want
}

fn event_matches(f: &super::filters::Filters, ev: &Value) -> bool {
    let typ = ev["Type"].as_str().unwrap_or_default();
    let action = ev["Action"].as_str().unwrap_or_default();
    let actor = ev["Actor"]["ID"].as_str().unwrap_or_default();
    let attrs = &ev["Actor"]["Attributes"];
    let name = attrs["name"].as_str().unwrap_or_default();
    let image = attrs[if typ == "image" { "name" } else { "image" }].as_str();
    f.any("type", |v| v == typ)
        && f.any("event", |v| action == v || action.split(':').next() == Some(v))
        && f.any("container", |v| typ == "container" && (actor.starts_with(v) || name == v))
        && f.any("image", |v| actor == v || image.is_some_and(|i| is_image(i, v)))
        && f.any("network", |v| typ == "network" && (actor.starts_with(v) || name == v))
        && f.any("volume", |v| typ == "volume" && actor == v)
        && f.any("scope", |v| ev["scope"] == v)
        && f.any("daemon", |v| typ == "daemon" && (actor.starts_with(v) || name == v))
        && f.labels(attrs)
}

/// Reads `from` for as long as `client` is there.
struct WhileThere<'a, R> {
    from: R,
    client: &'a UnixStream,
    asked: std::time::Instant,
}

impl<R: io::Read> io::Read for WhileThere<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.asked.elapsed() >= Duration::from_millis(250) {
            if left(self.client) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            self.asked = std::time::Instant::now();
        }
        self.from.read(buf)
    }
}

/// The client is not there any more: its end of the socket is closed, not
/// only for sending, as a client may do that has nothing more to say and
/// waits for its answer. Asked with POLLOUT because macOS says POLLHUP to a
/// poll for input after the half-close too.
pub(super) fn left(w: &UnixStream) -> bool {
    let mut pfd = libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
    // SAFETY: one valid pollfd, no wait.
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    n > 0 && pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

/// The client hung up: a readable socket that reads nothing.
pub(super) fn gone(w: &UnixStream) -> bool {
    let mut pfd = libc::pollfd { fd: w.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd, no wait.
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    if n <= 0 {
        return false;
    }
    let mut b = [0u8; 1];
    // SAFETY: peeking one byte into a local buffer.
    let r = unsafe { libc::recv(w.as_raw_fd(), b.as_mut_ptr().cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    r == 0 || pfd.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

/// An event as moby's handler writes it: before API 1.52 a container's and
/// an image's carry the long-deprecated `id` and `status`, a container's
/// `from` (its `image` attribute) too, merged in through a map.
fn event_at_version(ev: &Value, legacy: bool) -> Value {
    let mut ev = ev.clone();
    if let Some(m) = ev.as_object_mut() {
        for k in ["id", "status", "from"] {
            m.remove(k);
        }
    }
    if legacy && matches!(ev["Type"].as_str(), Some("container" | "image")) {
        ev["id"] = ev["Actor"]["ID"].clone();
        ev["status"] = ev["Action"].clone();
        if ev["Type"] == "container" {
            ev["from"] = ev["Actor"]["Attributes"]["image"].as_str().unwrap_or_default().into();
        }
    }
    ev
}

/// `docker events`: kept events since `since`, then live ones until `until`.
fn events(req: &Request, engine: &Engine, w: &mut UnixStream) -> io::Result<Next> {
    let f = match filters(req, &["type", "event", "container", "image", "network", "volume", "label", "label!", "daemon", "scope"]) {
        Ok(f) => f,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let [since, until] = match event_bounds(req.query("since"), req.query("until")) {
        Ok(b) => b,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let (recent, subscription) = engine.subscribe();
    let content_type = http::accept_strict(req, &http::JSON_STREAMS).unwrap_or(if req.api_at_least("1.52") { "application/jsonl" } else { "application/json" });
    http::begin_stream(w, 200, content_type)?;
    let separator = if content_type == "application/json-seq" { "\u{1e}" } else { "" };
    let legacy = !req.api_at_least("1.52");
    let send = |w: &mut UnixStream, ev: &Value| -> io::Result<()> {
        let ev = event_at_version(ev, legacy);
        let text = if legacy { ev.to_string() } else { super::api::shape::to_string(&ev, &super::api::shape::EVENT) };
        http::chunk(w, format!("{separator}{text}\n").as_bytes())
    };
    let at = |ev: &Value| time::Timestamp::from_unix_nanos(ev["timeNano"].as_u64().unwrap_or(0));
    // moby replays its buffer for either bound, from its start without since.
    if since.is_some() || until.is_some() {
        for ev in recent.iter().filter(|ev| since.is_none_or(|s| at(ev) >= s) && until.is_none_or(|u| at(ev) <= u) && event_matches(&f, ev)) {
            send(w, ev)?;
        }
    }
    loop {
        // What is queued already came before `until`, or says that it did not.
        let left = until.map_or(Duration::MAX, |u| u.saturating_since(time::Timestamp::of(std::time::SystemTime::now())));
        match subscription.events.recv_timeout(left.min(Duration::from_millis(500))) {
            Ok(ev) => {
                if until.is_some_and(|u| at(&ev) > u) {
                    break;
                }
                if event_matches(&f, &ev) {
                    send(w, &ev)?;
                } else if gone(w) {
                    return Ok(Next::Close);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if left.is_zero() {
                    break;
                }
                if gone(w) {
                    return Ok(Next::Close);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    http::end(w)?;
    Ok(Next::KeepAlive)
}

#[cfg(test)]
mod event_tests {
    use super::{event_bounds, event_matches};
    use crate::daemon::filters::Filters;
    use crate::daemon::time::Timestamp;
    use serde_json::{Value, json};

    fn matches(filters: Value, ev: &Value) -> bool {
        event_matches(&Filters::parse(Some(&filters.to_string())).unwrap(), ev)
    }

    /// As moby's `Filter.Include`: an image by its repository alone too, and
    /// every event here is the engine's own.
    #[test]
    fn image_scope_and_daemon_filters_match_as_mobys_do() {
        let start = |image: &str| json!({"Type": "container", "Action": "start", "scope": "local", "Actor": {"ID": "c1", "Attributes": {"image": image, "name": "web"}}});
        let tag = |name: &str| json!({"Type": "image", "Action": "tag", "scope": "local", "Actor": {"ID": "sha256:ab", "Attributes": {"name": name}}});
        for ev in [start("nginx:1.27"), tag("nginx:1.27"), tag("docker.io/library/nginx:1.27")] {
            assert!(matches(json!({"image": ["nginx"]}), &ev), "{ev}");
            assert!(matches(json!({"image": ["nginx:1.27"]}), &ev), "{ev}");
            assert!(!matches(json!({"image": ["ngin"]}), &ev), "{ev}");
            assert!(!matches(json!({"image": ["nginx:1.28"]}), &ev), "{ev}");
            assert!(matches(json!({"scope": ["local"]}), &ev) && !matches(json!({"scope": ["swarm"]}), &ev), "{ev}");
            assert!(!matches(json!({"daemon": ["web"]}), &ev), "{ev}");
        }
        assert!(matches(json!({"image": ["localhost:5000/a"]}), &start("localhost:5000/a")));
        assert!(matches(json!({"image": ["localhost:5000/a"]}), &start("localhost:5000/a:2")));
        assert!(matches(json!({"image": ["sha256:ab"]}), &tag("nginx:1.27")));
        assert!(!matches(json!({"image": ["nginx"]}), &json!({"Type": "network", "Action": "create", "scope": "local", "Actor": {"ID": "n1", "Attributes": {"name": "nginx"}}})));
    }

    #[test]
    fn times_that_are_none_or_leave_no_time_are_refused() {
        for (since, until) in [("abc", ""), ("", "1h"), ("1.5x", ""), ("20", "10"), ("10.000000002", "10.000000001")] {
            assert!(event_bounds(Some(since), Some(until)).is_err(), "{since} to {until}");
        }
        assert_eq!(event_bounds(None, Some("")).unwrap(), [None, None]);
        assert_eq!(event_bounds(Some("10.5"), Some("10.5")).unwrap(), [Some(Timestamp { secs: 10, nanos: 500_000_000 }); 2]);
    }
}

#[cfg(test)]
mod stats_tests {
    use super::{Sample, StatsOf, stats_json};
    use ctrs_proto::ContainerStats;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn a_sample_has_its_own_times_and_what_the_cgroup_says() {
        let at = |secs: u64, stats: ContainerStats| Sample { at: UNIX_EPOCH + Duration::from_secs(secs), stats };
        let before = at(10, ContainerStats { cpu_periods: 4, ..Default::default() });
        let now = at(12, ContainerStats { mem_max: 1 << 40, cpu_periods: 9, cpu_throttled_periods: 3, cpu_throttled_usec: 5, rx_bytes: 7, ..Default::default() });
        let of = StatsOf { ceiling: 1 << 30, pids_limit: 5, networked: true };
        let v = stats_json("c1", "web", &now, Some(&before), of);
        assert_eq!((v["read"].as_str(), v["preread"].as_str()), (Some("1970-01-01T00:00:12.000000000Z"), Some("1970-01-01T00:00:10.000000000Z")));
        assert_eq!(v["cpu_stats"]["throttling_data"], serde_json::json!({"periods": 9, "throttled_periods": 3, "throttled_time": 5000}));
        assert_eq!(v["precpu_stats"]["throttling_data"]["periods"], 4);
        assert_eq!(v["memory_stats"]["limit"], 1 << 30, "no more than there is");
        assert_eq!(v["networks"]["eth0"]["rx_bytes"], 7);
        let v = stats_json("c1", "web", &now, None, StatsOf { networked: false, ..of });
        assert!(v.get("networks").is_none(), "the host's traffic is not the container's");
    }
}

#[cfg(test)]
mod client_tests {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    #[test]
    fn a_client_that_only_ended_its_request_has_not_left() {
        let (client, ours) = UnixStream::pair().unwrap();
        assert!(!super::left(&ours));
        client.shutdown(Shutdown::Write).unwrap();
        assert!(!super::left(&ours), "it reads on");
        drop(client);
        assert!(super::left(&ours));
    }
}

#[cfg(test)]
mod disk_usage_tests {
    use super::DiskUsage;

    #[test]
    fn reads_each_kind_and_skips_bad_lines() {
        let lines: Vec<String> = ["l ab12 4096", "c c1 8192", "v data 12288", "v bad", "x odd 1", "l cd34 notanumber", "c c2 1 extra"].map(str::to_owned).to_vec();
        let du = DiskUsage::parse(&lines);
        assert_eq!(du.layers.get("ab12"), Some(&4096));
        assert_eq!(du.containers.get("c1"), Some(&8192));
        assert_eq!(du.volumes.get("data"), Some(&12288));
        assert_eq!((du.layers.len(), du.containers.len(), du.volumes.len()), (1, 1, 1));
    }
}

#[cfg(test)]
mod top_tests {
    use super::check_ps_args;
    use crate::daemon::engine::Error;

    #[test]
    fn ps_args_may_head_only_pid_as_pid_as_moby_checks() {
        let refused = ["ae -o uid=PID", "ae -o \"uid= PID\"", "ae o uid=PID", "aeo uid=PID", "ae -O uid=PID", "ae -o pid=PID2 -o uid=PID"];
        let allowed = ["ae -o \"uid=\u{2003}PID\"", "ae -o pid=PID", "ae -o pid=PID -o comm", "ae -o pid= PID", "ae", "", "uid=PID"];
        for args in refused {
            assert!(check_ps_args(args).is_err(), "{args:?} let through");
        }
        for args in allowed {
            assert!(check_ps_args(args).is_ok(), "{args:?} refused");
        }
        let Err(Error::Internal(m)) = check_ps_args("-o ppid=PID") else { panic!("ppid=PID let through") };
        assert_eq!(m, "specifying \"ppid=PID\" is not allowed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_changed_file_keeps_the_line_breaks_in_its_name() {
        let own = |list: &[(u8, &str)]| list.iter().map(|(k, p)| (*k, (*p).to_owned())).collect::<Vec<_>>();
        assert_eq!(changed_paths("C /etc\nA /etc/new\nline\nA /Icon\r\nD /a\n\né\nC b\n"), own(&[(0, "/etc"), (1, "/etc/new\nline"), (1, "/Icon\r"), (2, "/a\n\né\nC b")]));
        assert_eq!(changed_paths(""), []);
    }
}
