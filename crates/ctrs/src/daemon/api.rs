//! The Docker Engine API: the subset `docker run`, `ps`, `logs`, `stop`,
//! `rm`, `images`, `pull`, `rmi`, `version` and `info` use. Anything else
//! answers 404 with a message saying Ctrs does not support it yet.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufReader};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use crate::archive_decode::{self, Caller, Compression, Failed, Undecoded};
use crate::docker_client::streams::{DEFAULT_DETACH_KEYS, EscapeProxy, Proxied};
use ctrs_image::{Client, Platform, Progress, Reference};
use ctrs_proto::Stream;

use super::engine::{Container, CopyOwner, Declared, Engine, Error, ExecConfig, HostPort, RestartPolicy, Spec, Status, VolumeClaims};
use super::filters::Filters;
use super::http::{self, Request};
use super::time;

pub(super) mod request;
pub(super) mod security;
pub(super) mod shape;

use shape::Shape;

/// Serves one client connection until it closes.
pub fn serve(mut stream: UnixStream, engine: Arc<Engine>) -> io::Result<()> {
    let result = serve_requests(&stream, engine);
    http::lingering_close(&mut stream);
    result
}

fn ping(method: &str, w: &mut UnixStream) -> io::Result<()> {
    // Builder-Version 2: BuildKit inside the engine — the
    // h2c /grpc + /session endpoints of buildgrpc.rs front the
    // managed builder's buildkitd for the docker driver.
    let headers = "Builder-Version: 2\r\nCache-Control: no-cache, no-store, must-revalidate\r\nPragma: no-cache\r\nSwarm: inactive\r\n";
    http::respond_with(w, 200, "text/plain; charset=utf-8", headers, if method == "HEAD" { b"" } else { b"OK" })
}

/// Answers a connection's first request that the engine serves `limit` of
/// them already, and closes it. A ping is answered: without the version in
/// it, docker says of what it asks next that the engine is too old.
pub fn refuse(mut stream: UnixStream, limit: u64) -> io::Result<()> {
    let mut w = stream.try_clone()?;
    let request = http::read_request(&mut BufReader::new(stream.try_clone()?), &mut w, |_| true);
    let refused = request.and_then(|req| {
        let Some(req) = req else { return Ok(()) };
        http::close_after_answer();
        if req.path == "/_ping" {
            return ping(&req.method, &mut w);
        }
        if req.method == "HEAD" {
            return http::head_only(&mut w, 503, "");
        }
        http::error(&mut w, 503, &format!("the engine serves {limit} connections at most, and all are in use: end some, such as followed logs or docker stats, and try again"))
    });
    http::lingering_close(&mut stream);
    refused
}

fn serve_requests(stream: &UnixStream, engine: Arc<Engine>) -> io::Result<()> {
    let mut w = stream.try_clone()?;
    let mut r = BufReader::new(stream.try_clone()?);
    while let Some(req) = match http::read_request(&mut r, &mut w, streams_body) {
        Ok(x) => x,
        Err(e) => {
            // A peer that went silent past the head deadline is dropped
            // without an answer; a peer whose framing broke is told so.
            if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
                crate::diag::info!("connection dropped: no head within the deadline");
                return Ok(());
            }
            crate::diag::warn!("malformed HTTP request", error = e);
            http::close_after_answer();
            let _ = if e.kind() == io::ErrorKind::FileTooLarge {
                http::error(&mut w, 413, &format!("the request is too large: the engine takes {} MiB of environment, labels and other settings", http::MAX_BODY >> 20))
            } else {
                http::error(&mut w, 400, "bad request framing")
            };
            return Ok(());
        }
    } {
        // The window's action this request is part of: the engine's lines
        // for it carry the same op.
        let _op = req.header("X-Ctrs-Op").filter(|o| crate::diag::valid_op(o)).map(|o| crate::diag::enter_op(o.to_owned()));
        http::serving(&req.method, &req.path, &req.query_string());
        // Ctrs's own window checks in every few seconds; that isn't use, and
        // counting it would keep the VM from ever sleeping while it's open.
        if req.header("X-Ctrs-Background").is_none() {
            engine.touch();
        }
        // A handler that panics (an expect on attacker-influenced JSON) must
        // not end the engine: answer 500 and close.
        let dispatched = crate::diag::contained(|| route(&req, &engine, &mut w, &mut r));
        let result = match dispatched {
            Ok(result) => result,
            Err(payload) => {
                crate::diag::error!("handler panicked", method = req.method, path = req.path, panic = panic_payload(&payload));
                http::close_after_answer();
                let _ = http::error(&mut w, 500, "internal server error");
                return Ok(());
            }
        };
        match result {
            Ok(Next::KeepAlive) => {}
            Ok(Next::Close) => return Ok(()),
            Err(e) => {
                // The response may be half written; closing is the only safe
                // answer. A client hanging up first (the docker CLI does, with
                // spare wait connections) is not worth a log line.
                if !matches!(e.kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) {
                    crate::diag::warn!("request failed midway", method = req.method, path = req.path, error = e);
                }
                return Ok(());
            }
        }
    }
    Ok(())
}

/// Requests whose bodies can be any size: archives, image tarballs and
/// `docker import` rootfs streams. A pull has no body, though dockerode
/// sends one, which is not to be taken for the next request.
fn streams_body(req: &Request) -> bool {
    match (req.method.as_str(), req.path.as_str()) {
        ("PUT", p) => p.starts_with("/containers/") && p.ends_with("/archive"),
        ("POST", "/images/create") => req.query("fromSrc").is_some(),
        ("POST", p) => p == "/images/load" || p == "/build",
        _ => false,
    }
}

pub(super) enum Next {
    KeepAlive,
    Close,
}

fn panic_payload(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_owned()
    }
}

pub(super) fn reply(w: &mut UnixStream, result: Result<Value, Error>, ok: u16) -> io::Result<Next> {
    match result {
        Ok(Value::Null) => http::no_content(w)?,
        Ok(v) => http::json(w, ok, &v.to_string())?,
        Err(e) => error(w, e)?,
    }
    Ok(Next::KeepAlive)
}

/// 200 with no body, moby's answer where a handler has nothing to say.
pub(super) fn reply_empty(w: &mut UnixStream, result: Result<(), Error>) -> io::Result<Next> {
    match result {
        Ok(()) => http::empty(w)?,
        Err(e) => error(w, e)?,
    }
    Ok(Next::KeepAlive)
}

/// A response body and the layout moby writes it in.
pub(super) struct Shaped {
    pub value: Value,
    pub shape: &'static Shape,
}

pub(super) fn reply_shaped(w: &mut UnixStream, result: Result<Shaped, Error>, ok: u16) -> io::Result<Next> {
    match result {
        Ok(body) => http::json(w, ok, &shape::to_string(&body.value, body.shape))?,
        Err(e) => error(w, e)?,
    }
    Ok(Next::KeepAlive)
}

pub(super) fn error(w: &mut UnixStream, e: Error) -> io::Result<()> {
    let (status, message) = status_of(e);
    http::error(w, status, &message)
}

fn status_of(e: Error) -> (u16, String) {
    match e {
        Error::NotFound(m) => (404, m),
        Error::Conflict(m) => (409, m),
        Error::BadRequest(m) => (400, m),
        Error::Unauthorized(m) => (401, m),
        Error::Forbidden(m) => (403, m),
        Error::Unavailable(m) => (503, m),
        Error::Internal(m) => (500, m),
        Error::Io(e) => (500, e.to_string()),
    }
}

pub(crate) fn route(req: &Request, engine: &Arc<Engine>, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    if let Some(done) = super::ops::route(req, engine, w) {
        return done;
    }
    let p = req.path.as_str();
    let m = req.method.as_str();
    // The docker driver's BuildKit endpoints: h2c upgrades to the
    // managed builder's buildkitd (buildgrpc.rs).
    if m == "POST" && matches!(p, "/grpc" | "/session") && req.header("Upgrade").is_some_and(|u| u.eq_ignore_ascii_case("h2c")) {
        return super::buildgrpc::serve(engine, req, p, w, r).map(|()| Next::Close);
    }
    match (m, p) {
        ("GET" | "HEAD", "/_ping") => {
            ping(m, w)?;
            return Ok(Next::KeepAlive);
        }
        ("GET", "/version") => return reply(w, Ok(version()), 200),
        ("POST", "/auth") => return reply(w, auth(req), 200),
        // Ctrs's own: the window's Start and Stop.
        // Start: no longer stopped, and the VM up.
        ("POST", "/ctrs/wake") => {
            engine.unstop();
            return reply(w, engine.vm().map(|_| Value::Null).map_err(Error::Io), 204);
        }
        // The local socket's answer to `ctrs engine stop`: same clean
        // teardown as SIGTERM, by asking the process instead of signalling
        // whatever pid a pidfile says. Answers first; the signal handler
        // owns the rest.
        ("POST", "/ctrs/shutdown") => {
            let r = reply(w, Ok(Value::Null), 204);
            std::thread::spawn(|| {
                // SAFETY: signals this process only; the masked sigwait
                // thread owns teardown (raise() would hit only the caller,
                // which has the signal blocked).
                unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            });
            return r;
        }
        // The window's Stop: off until Start, whatever asks for the VM meanwhile.
        ("POST", "/ctrs/stop") => return reply(w, engine.stop_all().map(|()| Value::Null), 204),
        ("POST", "/ctrs/sleep") => return reply(w, engine.sleep_now().map(|()| Value::Null), 204),
        ("GET", "/ctrs/proxy") => return reply(w, Ok(super::proxy::report()), 200),
        ("POST", "/ctrs/proxy") => return reply(w, set_proxy(req), 200),
        ("PUT", "/ctrs/proxy/system") => return reply(w, set_host_proxy(req), 200),
        ("GET", "/ctrs/resources") => return reply(w, Ok(resources(engine)), 200),
        ("GET", "/ctrs/relays") => return reply(w, Ok(super::ports::relay_counts()), 200),
        ("GET", "/ctrs/left-behind-volumes") => return reply(w, Ok(left_behind_volumes(engine)), 200),
        ("POST", "/ctrs/resources") => return reply(w, set_resources(req).map(|()| resources(engine)), 200),
        ("POST", p) if p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/ports")).is_some_and(|id| !id.is_empty()) => {
            let id = p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/ports")).unwrap_or_default();
            return reply(w, set_ports(req, engine, id), 204);
        }
        // Ctrs's own: the TCP ports a container listens on, for publishing
        // ones its image never declared. `local` are the ones only it can
        // reach (bound to loopback).
        ("GET", p) if p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/listening")).is_some_and(|id| !id.is_empty()) => {
            let id = p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/listening")).unwrap_or_default();
            return reply(w, engine.listening(id).map(|(tcp, local)| json!({"tcp": tcp, "local": local})), 200);
        }
        ("POST", p) if p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/env")).is_some_and(|id| !id.is_empty()) => {
            let id = p.strip_prefix("/ctrs/containers/").and_then(|r| r.strip_suffix("/env")).unwrap_or_default();
            return reply(w, set_env(req, engine, id), 204);
        }
        ("GET", "/info") => return reply(w, Ok(info(req, engine)), 200),
        ("POST", "/build") => return super::builder::build(req, engine, w, r),
        ("POST", "/build/cancel") => return reply(w, super::builder::cancel(req, engine), 200),
        ("POST", "/build/prune") => return reply(w, super::builder::prune(req, engine), 200),
        ("GET", "/ctrs/builder") => return reply(w, Ok(super::builder::settings_report(engine)), 200),
        ("POST", "/ctrs/builder") => return reply(w, super::builder::set_settings(req).map(|()| super::builder::settings_report(engine)), 200),
        ("GET", "/images/json") => return reply_shaped(w, images(req, engine), 200),
        ("POST", "/images/create") => {
            // `docker import` posts the rootfs tar here with `fromSrc`;
            // everything else is a registry pull.
            if req.query("fromSrc").is_some() {
                return import_image(req, engine, w, r);
            }
            return pull(req, engine, w);
        }
        ("POST", "/images/load") => {
            let platforms = match requested_platforms(req, "platform", "1.48", "1.52") {
                Ok(platforms) => platforms,
                Err(e) => {
                    http::close_after_answer();
                    error(w, e)?;
                    return Ok(Next::Close);
                }
            };
            return image_load(req, engine, &platforms, w, r);
        }
        ("GET", "/images/get") => {
            let platforms = match requested_platforms(req, "platform", "1.48", "1.52") {
                Ok(platforms) => platforms,
                Err(e) => return reply(w, Err(e), 200),
            };
            let names: Vec<String> = req.queries("names").map(str::to_owned).collect();
            return image_save(engine, &names, &platforms, w);
        }
        ("POST", "/containers/create") => {
            if let Some(made) = super::builder::create_for_buildx(engine, req.query("name")) {
                if let Err(e) = &made {
                    crate::diag::warn!("builder create rejected", name = req.query("name").unwrap_or(""), error = format!("{e:?}"));
                }
                return reply(w, made, 201);
            }
            return reply(w, create(req, engine), 201);
        }
        ("GET", "/containers/json") => return reply_shaped(w, list(req, engine), 200),
        ("GET", "/networks") => return reply_shaped(w, networks(req, engine), 200),
        ("POST", "/networks/create") => return reply(w, network_create(req, engine), 201),
        ("POST", "/networks/prune") => return reply(w, network_prune(req, engine), 200),
        ("GET", "/volumes") => return reply(w, volumes(req, engine), 200),
        ("POST", "/volumes/create") => return reply(w, volume_create(req, engine), 201),
        ("POST", "/volumes/prune") => return reply(w, volume_prune(req, engine), 200),
        _ => {}
    }
    if let ("GET", Some(name)) = (m, p.strip_prefix("/distribution/").and_then(|rest| rest.strip_suffix("/json"))) {
        return reply(w, distribution_inspect(req, engine, name), 200);
    }
    if let Some(rest) = p.strip_prefix("/images/") {
        if let Some(name) = rest.strip_suffix("/json") {
            if m == "GET" {
                return reply_shaped(w, image_inspect(req, engine, name), 200);
            }
        } else if let Some(name) = rest.strip_suffix("/get") {
            if m == "GET" {
                let platforms = match requested_platforms(req, "platform", "1.48", "1.52") {
                    Ok(platforms) => platforms,
                    Err(e) => return reply(w, Err(e), 200),
                };
                return image_save(engine, &[name.to_owned()], &platforms, w);
            }
        } else if let Some(name) = rest.strip_suffix("/push") {
            if m == "POST" {
                return push(req, engine, name, w);
            }
        } else if let Some(name) = rest.strip_suffix("/tag") {
            if m == "POST" {
                match image_tag(req, engine, name) {
                    Ok(tagged) => http::head_only(w, if tagged.is_some() { 201 } else { 200 }, "")?,
                    Err(e) => error(w, e)?,
                }
                return Ok(Next::KeepAlive);
            }
        } else if m == "DELETE" {
            return reply(w, image_remove(req, engine, rest), 200);
        }
    }
    if let Some(rest) = p.strip_prefix("/containers/") {
        let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
        match (m, action) {
            ("GET", "json") => return reply_shaped(w, container_inspect(req, engine, id), 200),
            ("POST", "start") => {
                use super::builder::BuilderBoot;
                // moby's validateState: a paused container is refused, and
                // a running or restarting one is already as asked (304).
                match engine.with(id, |c| (c.paused, c.status.running_for_docker())) {
                    Ok((true, _)) => return reply(w, Err(Error::Conflict("cannot start a paused container, try unpause instead".into())), 409),
                    Ok((false, true)) => {
                        http::not_modified(w)?;
                        return Ok(Next::KeepAlive);
                    }
                    Ok(_) => {}
                    Err(e) => return reply(w, Err(e), 204),
                }
                match super::builder::before_start(engine, id) {
                    BuilderBoot::Clean => return reply(w, engine.start(id).map(|()| Value::Null), 204),
                    BuilderBoot::Replaced => {
                        return reply(w, Err(Error::Conflict("ctrs's builder was replaced with the pinned image while starting; the request was not applied — retry the build".into())), 409);
                    }
                    BuilderBoot::Conflict(e) => return reply(w, Err(e), 409),
                }
            }
            ("POST", "stop") => {
                let t = match stop_timeout(req, engine, id) {
                    Ok(t) => t,
                    Err(e) => return reply(w, Err(e), 204),
                };
                // Already as asked, as moby's ContainerStop says it.
                match engine.with(id, |c| c.status.running_for_docker()) {
                    Ok(true) => {}
                    Ok(false) => {
                        http::not_modified(w)?;
                        return Ok(Next::KeepAlive);
                    }
                    Err(e) => return reply(w, Err(e), 204),
                }
                let stopped = stop_signal(req, engine, id)
                    .map_err(|e| Error::Internal(format!("cannot stop container: {id}: {e}")))
                    .and_then(|sig| engine.stop(id, t, sig));
                return reply(w, stopped.map(|()| Value::Null), 204);
            }
            ("POST", "restart") => {
                use super::builder::BuilderBoot;
                // The ownership/stale gate runs before any mutation: a
                // paused foreign or stale builder is refused untouched,
                // instead of being SIGTERMed first.
                match super::builder::before_start(engine, id) {
                    BuilderBoot::Clean => {
                        let t = match stop_timeout(req, engine, id) {
                            Ok(t) => t,
                            Err(e) => return reply(w, Err(e), 204),
                        };
                        let sig = match stop_signal(req, engine, id) {
                            Ok(sig) => sig,
                            Err(e) => return reply(w, Err(Error::Internal(format!("Cannot restart container {id}: {e}"))), 204),
                        };
                        return reply(w, engine.restart(id, t, sig).map(|()| Value::Null), 204);
                    }
                    BuilderBoot::Replaced => {
                        return reply(w, Err(Error::Conflict("ctrs's builder was replaced with the pinned image while restarting; the request was not applied — retry the build".into())), 409);
                    }
                    BuilderBoot::Conflict(e) => return reply(w, Err(e), 409),
                }
            }
            ("POST", "kill") => {
                let r = parse_signal(req.query("signal").filter(|s| !s.is_empty()).unwrap_or("KILL")).map_err(Error::BadRequest).and_then(|sig| engine.kill(id, sig)).map_err(|e| e.wrapped(&format!("cannot kill container: {id}")));
                return reply(w, r.map(|()| Value::Null), 204);
            }
            ("POST", "wait") => return wait(req, engine, id, w),
            ("POST", "attach") => return attach(req, engine, id, w, r),
            ("GET", "logs") => return logs(req, engine, id, w),
            ("POST", "resize") => return reply_empty(w, resize(req, engine, id)),
            ("POST", "exec") => return reply(w, exec_create(req, engine, id), 201),
            ("HEAD" | "GET", "archive") => return archive_get(req, engine, id, w),
            ("PUT", "archive") => return archive_put(req, engine, id, w, r),
            ("DELETE", "") => return reply(w, engine.remove(id, req.flag("force"), req.flag("v")).map(|gone| engine.wait_deleted(&gone)).map(|()| Value::Null), 204),
            _ => {}
        }
    }
    if let Some(name) = p.strip_prefix("/volumes/") {
        match m {
            "GET" => return reply(w, engine.volume_get(name).map(|v| volume_json(&v)).ok_or_else(|| Error::NotFound(format!("get {name}: no such volume"))), 200),
            "DELETE" => return reply(w, engine.volume_remove(name, req.flag("force")).map(|()| engine.wait_deleted(&[name.to_owned()])).map(|()| Value::Null), 204),
            _ => {}
        }
    }
    if let Some(rest) = p.strip_prefix("/networks/") {
        // The name may have a slash of its own.
        match m {
            "GET" => return reply_shaped(w, network_inspect(req, engine, rest), 200),
            "DELETE" => return reply(w, engine.network_remove(rest).map(|()| Value::Null).map_err(net_error), 204),
            _ => {}
        }
    }
    if let Some(rest) = p.strip_prefix("/exec/") {
        let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
        match (m, action) {
            ("POST", "start") => return exec_start(req, engine, id, w, r),
            ("POST", "resize") => return reply_empty(w, resize(req, engine, id)),
            ("GET", "json") => return reply_shaped(w, engine.with_exec(id, exec_inspect), 200),
            _ => {}
        }
    }
    crate::diag::warn!("unsupported request", method = m, path = p);
    http::error(w, 404, &format!("Ctrs does not support {m} {p} yet"))?;
    Ok(Next::KeepAlive)
}

/// The engine's architecture as Docker names it (arm64, amd64): the Mac's
/// VM is arm64, a Linux host or WSL2 is whatever it runs on.
fn go_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        a => a,
    }
}

/// The host platform as moby's `maximumSpec` names it in a create's
/// platform warning: arm64 with its baseline variant, amd64 with the
/// x86-64 level this CPU reaches, as go-archvariant reads it.
fn host_platform_spec() -> String {
    match go_arch() {
        "arm64" => "linux/arm64/v8".to_owned(),
        "amd64" => format!("linux/amd64/{}", amd64_level()),
        arch => format!("linux/{arch}"),
    }
}

#[cfg(target_arch = "x86_64")]
fn amd64_level() -> &'static str {
    macro_rules! all {
        ($($f:tt),*) => { true $(&& std::arch::is_x86_feature_detected!($f))* };
    }
    if !all!("sse3", "ssse3", "cmpxchg16b", "sse4.1", "sse4.2", "popcnt") {
        "v1"
    } else if !all!("avx", "avx2", "bmi1", "bmi2", "f16c", "fma", "lzcnt", "movbe", "xsave") {
        "v2"
    } else if !all!("avx512f", "avx512bw", "avx512cd", "avx512dq", "avx512vl") {
        "v3"
    } else {
        "v4"
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn amd64_level() -> &'static str {
    "v1"
}

/// The warning moby's create gives when it resolves an image named without
/// a platform to one the host's platform does not run: an arm64 host runs
/// arm64 and 32-bit arm images, an amd64 host amd64 and 386 ones.
fn platform_mismatch_warning(image_platform: &str) -> Option<String> {
    let mut parts = image_platform.split('/');
    let (os, arch) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let runs = match go_arch() {
        "arm64" => ["arm64", "arm"].contains(&arch),
        "amd64" => ["amd64", "386"].contains(&arch),
        host => arch == host,
    };
    (os != "linux" || !runs).then(|| format!("The requested image's platform ({image_platform}) does not match the detected host platform ({}) and no specific platform was requested", host_platform_spec()))
}

/// The kernel containers run on, as `uname -r` prints it. On Linux (native
/// and WSL 2) the engine runs straight on the host kernel, so that is read;
/// on macOS it is Ctrs's own guest kernel in the VM.
fn kernel_version() -> String {
    #[cfg(target_os = "linux")]
    if let Some(release) = linux_kernel_release() {
        return release;
    }
    GUEST_KERNEL.to_owned()
}

const GUEST_KERNEL: &str = "7.3-ctrs";

#[cfg(target_os = "linux")]
fn linux_kernel_release() -> Option<String> {
    parse_release(&std::fs::read_to_string("/proc/sys/kernel/osrelease").ok()?)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_release(raw: &str) -> Option<String> {
    let release = raw.trim();
    (!release.is_empty()).then(|| release.to_owned())
}

fn version() -> Value {
    let v = env!("CARGO_PKG_VERSION");
    json!({
        "Platform": {"Name": "Ctrs"},
        "Components": [{"Name": "Engine", "Version": v, "Details": {"ApiVersion": http::API_VERSION, "MinAPIVersion": http::MIN_API_VERSION, "Arch": go_arch(), "Os": "linux"}}],
        "Version": v,
        "ApiVersion": http::API_VERSION,
        "MinAPIVersion": http::MIN_API_VERSION,
        "Os": "linux",
        "Arch": go_arch(),
        "KernelVersion": kernel_version(),
        "GitCommit": "",
        "GoVersion": "n/a (Rust)",
        "EnginePid": std::process::id(),
    })
}

/// `GET /info`, at the request's API version as moby's handler writes it:
/// the firewall backend from 1.49, the always-false bridge netfilter
/// fields only before 1.50. The guest's firewall is nftables, and
/// published ports are its NAT, not a userland proxy.
fn info(req: &Request, engine: &Engine) -> Value {
    let mut v = info_fields(engine);
    // What a container gets that names no driver.
    v["LoggingDriver"] = "json-file".into();
    // The guest's kernel has the cgroup v2 controllers these stand for. Out
    // of memory killing stays without a switch, as v2 has none.
    for limit in ["MemoryLimit", "SwapLimit", "CpuCfsPeriod", "CpuCfsQuota", "CPUShares", "CPUSet", "PidsLimit", "IPv4Forwarding"] {
        v[limit] = true.into();
    }
    for off in ["OomKillDisable", "Debug", "ExperimentalBuild", "LiveRestoreEnabled"] {
        v[off] = false.into();
    }
    v["Labels"] = json!([]);
    v["IndexServerAddress"] = "https://index.docker.io/v1/".into();
    let (mirrors, insecure) = (engine.registry_mirrors.as_slice(), &engine.insecure_registries);
    let mut networks = insecure.networks();
    networks.extend(["::1/128", "127.0.0.0/8"].map(str::to_owned));
    let mut config = json!({
        "InsecureRegistryCIDRs": networks,
        "IndexConfigs": {"docker.io": {"Name": "docker.io", "Mirrors": mirrors, "Secure": true, "Official": true}},
        "Mirrors": mirrors,
    });
    for name in insecure.named() {
        config["IndexConfigs"][name] = json!({"Name": name, "Mirrors": [], "Secure": false, "Official": false});
    }
    v["RegistryConfig"] = config;
    let proxies = super::proxy::effective();
    let shown = |url: Option<String>| url.map(super::proxy::masked).unwrap_or_default();
    v["HttpProxy"] = shown(proxies.http).into();
    v["HttpsProxy"] = shown(proxies.https).into();
    v["NoProxy"] = proxies.no_proxy.join(",").into();
    if req.api_at_least("1.49") {
        v["FirewallBackend"] = json!({"Driver": "nftables"});
    }
    if !req.api_at_least("1.50") {
        v["BridgeNfIptables"] = false.into();
        v["BridgeNfIp6tables"] = false.into();
    }
    v
}

fn info_fields(engine: &Engine) -> Value {
    let states = engine.each(|c| Some((c.status, c.paused)));
    let count = |paused: bool| states.iter().filter(|s| **s == (Status::Running, paused)).count();
    let (running, paused) = (count(false), count(true));
    let images = engine.store.images().map(|v| ctrs_image::store::by_identity(&v).len()).unwrap_or(0);
    let guest = engine.guest_stats();
    let mem_total = guest.as_ref().map_or_else(|| engine.memory().0, |s| s.mem_total_kib * 1024);
    let data_disk = crate::data_disk::Health::inspect(engine.store.root());
    let warnings: Vec<String> = data_disk.as_ref().map(|h| h.warnings().iter().map(ToString::to_string).collect()).unwrap_or_default();
    json!({
        "ID": "ctrs",
        "Name": "ctrs",
        "Containers": states.len(),
        "ContainersRunning": running,
        "ContainersPaused": paused,
        "ContainersStopped": states.len() - running - paused,
        "Images": images,
        "Driver": "overlayfs",
        "ServerVersion": env!("CARGO_PKG_VERSION"),
        "OperatingSystem": "Ctrs",
        "OSType": "linux",
        "Architecture": std::env::consts::ARCH,
        "KernelVersion": kernel_version(),
        "NCPU": engine.cpus(),
        "MemTotal": mem_total,
        // Compose asks for the events from this moment on, and `compose up`
        // that stays attached fails without it.
        "SystemTime": super::time::rfc3339(std::time::SystemTime::now()),
        "DockerRootDir": "/var/lib/ctrs",
        "CgroupDriver": "cgroupfs",
        "CgroupVersion": "2",
        "DefaultRuntime": "ctrs",
        "Runtimes": {"ctrs": {"path": "ctrs-init"}},
        "SecurityOptions": ["name=seccomp,profile=builtin", "name=cgroupns"],
        "Plugins": {
            "Volume": ["local"],
            "Network": network_drivers(engine),
            "Authorization": null,
            "Log": super::logfile::drivers().collect::<Vec<_>>(),
        },
        "Swarm": {"NodeID": "", "NodeAddr": "", "LocalNodeState": "inactive", "ControlAvailable": false, "Error": "", "RemoteManagers": null},
        // Not in Docker's /info (the ping's Builder-Version header is), but
        // tools print it: the classic builder API, served by builder.rs.
        "BuilderVersion": "1",
        "CtrsAgentMemory": guest.as_ref().map_or(0, |s| s.agent_rss_kib * 1024),
        "CtrsVmAwake": engine.is_awake(),
        "CtrsStopped": engine.is_stopped(),
        "CtrsMemoryCeiling": engine.memory().0,
        "CtrsMemoryTarget": engine.memory().1,
        "CtrsMemoryUsed": engine.memory_used(),
        "CtrsMemoryStall": engine.memory_trouble().0,
        "CtrsOomKills": engine.memory_trouble().1,
        "CtrsCpuPercent": engine.cpu_percent(),
        "CtrsDataDisk": data_disk.as_ref().map(crate::data_disk::Health::json).ok(),
        "Warnings": warnings,
    })
}

/// The network drivers `/info` lists: those of the engine's networks,
/// bridge, host and null, as Docker lists each driver once, sorted.
fn network_drivers(engine: &Engine) -> Vec<String> {
    let drivers: std::collections::BTreeSet<String> = engine.lock_net().all().iter().map(|n| n.driver.clone()).collect();
    drivers.into_iter().collect()
}

pub(super) fn filters(req: &Request, known: &[&str]) -> Result<Filters, Error> {
    let f = Filters::parse(req.query("filters")).map_err(Error::BadRequest)?;
    f.only(known).map_err(Error::BadRequest)?;
    Ok(f)
}

/// Docker's `reference` filter on an image list, as its containerd store
/// applies it to each name: every pattern is matched with Go's `path.Match`
/// against the name's familiar form, its familiar repository, its full
/// form and its full repository, so a registry's port is never a tag. A
/// pattern Go cannot read fails the name, and a dangling image matches
/// nothing.
fn reference_filter(patterns: &[String], image: &ctrs_image::Image) -> bool {
    if image.is_dangling() {
        return false;
    }
    let Ok(r) = Reference::parse(&image.name) else { return false };
    let familiar = r.short();
    let separator = if r.is_digest() { '@' } else { ':' };
    let familiar_name = familiar.strip_suffix(&format!("{separator}{}", r.reference)).unwrap_or(&familiar).to_owned();
    let targets = [familiar.clone(), familiar_name, r.full(), format!("{}/{}", r.registry, r.repository)];
    for pattern in patterns {
        for target in &targets {
            match super::filters::path_match(pattern, target) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(super::filters::BadPattern) => return false,
            }
        }
    }
    false
}

/// When an image came to be here, which is what `until` goes by, as in
/// Docker's containerd store: a prune of images older than a day leaves
/// one that was pulled just now, however long ago it was built.
pub(super) fn image_arrived(i: &ctrs_image::Image) -> time::Timestamp {
    let pulled = i64::try_from(i.pulled_at).unwrap_or(i64::MAX);
    time::Timestamp { secs: if pulled > 0 { pulled } else { time::parse_unix(&i.created) }, nanos: 0 }
}

/// `GET /images/json`, as Docker's containerd store lists: each name is
/// filtered on its own, then the names that pass make one row per image.
/// At the request's API version as moby's handler writes it: `Manifests`
/// when asked for from 1.47, the `Descriptor` from 1.48, `Containers`
/// counted from 1.51 (-1 before), each manifest's `Identity` when asked
/// for from 1.54, and before 1.44 the `VirtualSize` merged in.
fn images(req: &Request, engine: &Engine) -> Result<Shaped, Error> {
    let f = filters(req, &["reference", "dangling", "label", "label!", "before", "since", "until"])?;
    let dangling = f.bool("dangling").map_err(Error::BadRequest)?;
    let until = f.until(std::time::SystemTime::now()).map_err(Error::BadRequest)?;
    // The times of the images that `before` and `since` name.
    let times = |key: &str| f.values(key).unwrap_or_default().iter().map(|name| find_image(engine, name).map(|i| time::parse_unix(&i.created))).collect::<Result<Vec<_>, _>>();
    let (before, since) = (times("before")?, times("since")?);
    let made_between = |i: &ctrs_image::Image| {
        let created = time::parse_unix(&i.created);
        before.iter().all(|t| created < *t) && since.iter().all(|t| created > *t)
    };
    let manifests = req.api_at_least("1.47") && req.flag("manifests");
    let identity = req.api_at_least("1.54") && req.flag("identity");
    if identity && !manifests {
        return Err(Error::BadRequest("conflicting options: identity requires manifests=1".into()));
    }
    let list = engine.store.images()?;
    let passed = list.iter().filter(|i| f.values("reference").is_none_or(|p| reference_filter(p, i)) && f.labels(&image_labels(engine, i)) && dangling.is_none_or(|d| d == i.is_dangling()) && made_between(i) && until.is_none_or(|u| image_arrived(i) < u));
    let named = ctrs_image::store::by_identity(passed);
    let unpacked = if named.is_empty() { HashMap::new() } else { engine.unpacked_sizes() };
    let users = engine.each(|c| Some((c.spec.image_id.clone(), c.id.clone())));
    let mut rows: Vec<(i64, Value)> = named
        .iter()
        .map(|names| {
            let i = row_image(names);
            let created = time::parse_unix(&i.created);
            let mut m = manifest_rows(&engine.store.manifest_summaries(i), &unpacked, &users);
            let mut row = json!({
                "Id": i.identity(),
                "ParentId": "",
                "RepoTags": repo_tags(names),
                "RepoDigests": i.name_digest().into_iter().collect::<Vec<_>>(),
                "Created": created,
                "Size": m.size,
                "SharedSize": -1,
                "Labels": image_labels(engine, i),
                "Containers": if req.api_at_least("1.51") { i64::try_from(m.containers).unwrap_or(i64::MAX) } else { -1 },
                // Not Docker's: when this image arrived here, for the window.
                "Pulled": i.pulled_at,
            });
            if req.api_at_least("1.48")
                && let Some(d) = engine.store.root_descriptor(i)
            {
                row["Descriptor"] = d;
            }
            if !req.api_at_least("1.44") {
                row["VirtualSize"] = m.size.into();
            }
            if manifests {
                if identity && let Some(id) = image_identity(engine, i) {
                    for r in m.rows.iter_mut().filter(|r| r["Kind"] == "image" && r["Available"] == true) {
                        r["ImageData"]["Identity"] = id.clone();
                    }
                }
                row["Manifests"] = Value::Array(m.rows);
            }
            (created, row)
        })
        .collect();
    rows.sort_by_key(|(created, _)| std::cmp::Reverse(*created));
    let shape = if req.api_at_least("1.44") { &shape::IMAGE_LIST } else { &shape::SORTED };
    Ok(Shaped { value: Value::Array(rows.into_iter().map(|(_, row)| row).collect()), shape })
}

/// moby's `Identity` of an image: the repositories its root was pulled
/// from or pushed to, by containerd's `distribution.source` labels, each
/// named as `ParseNormalizedNamed` names it, and the builds that made it,
/// by build ref in order (`daemon/containerd/image_identity.go`). ctrs
/// verifies no signatures, so `Signature` is never there.
fn image_identity(engine: &Engine, image: &ctrs_image::Image) -> Option<Value> {
    let root = image.root.as_deref()?;
    let labels = engine.store.source_labels(root).unwrap_or_default();
    let mut pulled: Vec<String> = Vec::new();
    for (key, repos) in &labels {
        let Some(host) = key.strip_prefix("containerd.io/distribution.source.") else { continue };
        for repo in repos.split(',') {
            let Ok(r) = Reference::parse(&format!("{host}/{repo}")) else { continue };
            let name = format!("{}/{}", r.registry, r.repository);
            if !pulled.contains(&name) {
                pulled.push(name);
            }
        }
    }
    let builds = engine.store.builds(root).unwrap_or_default();
    if pulled.is_empty() && builds.is_empty() {
        return None;
    }
    let mut identity = serde_json::Map::new();
    if !pulled.is_empty() {
        identity.insert("Pull".into(), json!(pulled.iter().map(|r| json!({"Repository": r})).collect::<Vec<_>>()));
    }
    if !builds.is_empty() {
        identity.insert("Build".into(), json!(builds.iter().map(|(build_ref, created)| json!({"Ref": build_ref, "CreatedAt": created})).collect::<Vec<_>>()));
    }
    Some(Value::Object(identity))
}

/// An image's `Manifests` rows, its size and how many containers its
/// manifests' configs were made from.
struct ManifestRows {
    rows: Vec<Value>,
    size: u64,
    containers: usize,
}

/// An image's `Manifests` in the list, and its size: each manifest's
/// content that is here, plus, for an image manifest whose layers the
/// guest has all unpacked, their unpacked size. `users` are the
/// containers, by the config of the image each was made from.
fn manifest_rows(summaries: &[ctrs_image::store::ManifestSummary], unpacked: &HashMap<String, u64>, users: &[(String, String)]) -> ManifestRows {
    use ctrs_image::store::ManifestKind;
    let mut size = 0;
    let mut used = std::collections::BTreeSet::new();
    let rows = summaries
        .iter()
        .map(|m| {
            let mut total = m.content;
            let mut row = json!({"ID": m.digest, "Descriptor": m.descriptor, "Available": m.available, "Size": {"Content": m.content}, "Kind": "unknown"});
            match &m.kind {
                ManifestKind::Image { platform, config, layers } => {
                    let layers_size: Option<u64> = layers.iter().map(|l| unpacked.get(l).copied()).sum();
                    let unpacked_size = if m.available { layers_size.unwrap_or(0) } else { 0 };
                    let containers: Vec<&str> = if m.available { users.iter().filter(|(image, _)| image == config).map(|(_, id)| id.as_str()).collect() } else { Vec::new() };
                    total += unpacked_size;
                    used.extend(containers.iter().copied());
                    row["Kind"] = json!("image");
                    row["ImageData"] = json!({"Platform": platform, "Size": {"Unpacked": unpacked_size}, "Containers": if containers.is_empty() { Value::Null } else { json!(containers) }});
                }
                ManifestKind::Attestation { of } => {
                    row["Kind"] = json!("attestation");
                    row["AttestationData"] = json!({"For": of});
                }
                ManifestKind::Unknown => {}
            }
            row["Size"]["Total"] = json!(total);
            size += total;
            row
        })
        .collect();
    let containers = used.len();
    ManifestRows { rows, size, containers }
}

/// Docker's error for an image that is not here, naming it as [`familiar`] does.
pub(super) fn no_such_image(name: &str) -> Error {
    Error::NotFound(format!("No such image: {}", familiar(name)))
}

/// The image `name` names, looked up as moby's image service looks it up:
/// a name that is no reference is a 400 in distribution/reference's words,
/// and one that names nothing here is [`no_such_image`].
pub(super) fn find_image(engine: &Engine, name: &str) -> Result<ctrs_image::Image, Error> {
    Reference::check_any(name).map_err(|e| Error::BadRequest(e.to_string()))?;
    match engine.image(name)? {
        Some(i) => Ok(i),
        None if engine.is_ambiguous(name)? => Err(Error::NotFound("ambiguous reference".into())),
        None => Err(no_such_image(name)),
    }
}

/// What a pull of `from` with `tag` fetches, as moby's image create
/// handler names it: `tag` is a digest if it parses as one, else a tag,
/// and replaces whatever `from` names.
fn pull_reference(from: &str, tag: &str) -> Result<Reference, Error> {
    let named = parse_reference(from)?;
    if tag.is_empty() {
        return Ok(named);
    }
    if !ctrs_image::reference::parses_as_digest(tag) && !ctrs_image::reference::is_tag(tag) {
        return Err(Error::BadRequest("invalid tag format".into()));
    }
    Ok(Reference { reference: tag.to_owned(), ..named })
}

/// `repo` parsed as a client gave it, the 400 a name that does not parse is.
fn parse_reference(repo: &str) -> Result<Reference, Error> {
    Reference::parse(repo).map_err(|e| Error::BadRequest(e.to_string()))
}

/// The name `repo` and `tag` give, as moby's `RepoTagReference` makes it
/// for a named `repo`: `tag` replaces a tag `repo` has, a digest is
/// refused, and the tag defaults to `latest`.
pub(super) fn repo_tag_reference(repo: &str, tag: &str) -> Result<Reference, Error> {
    let named = parse_reference(repo)?;
    if named.is_digest() {
        return Err(Error::BadRequest("cannot import digest reference".into()));
    }
    if !tag.is_empty() && !ctrs_image::reference::is_tag(tag) {
        return Err(Error::BadRequest("invalid tag format".into()));
    }
    let reference = if tag.is_empty() { named.reference } else { tag.to_owned() };
    Ok(Reference { reference, ..named })
}

/// A reference as Docker's errors name it: without `docker.io/library/`,
/// with the default tag (`alpine:latest`), a tag beside a digest kept, and
/// a bare 64-hex ID as a digest. A name that does not parse stays as it is.
pub(super) fn familiar(name: &str) -> String {
    if name.len() == 64 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return format!("sha256:{name}");
    }
    let Ok(r) = Reference::parse(name) else { return name.to_owned() };
    let short = r.short();
    let Some((named, digest)) = name.split_once('@') else { return short };
    let repo = short.split_once('@').map_or(short.as_str(), |(repo, _)| repo);
    match named.rsplit_once(':').filter(|(_, tag)| !tag.contains('/')) {
        Some((_, tag)) => format!("{repo}:{tag}@{digest}"),
        None => format!("{repo}@{digest}"),
    }
}

/// `RepoTags`: every name of one image's records, none for a dangling one,
/// which the CLI shows as `<none>`.
fn repo_tags(names: &[&ctrs_image::Image]) -> Vec<String> {
    names.iter().filter(|i| !i.is_dangling()).map(|i| i.name.clone()).collect()
}

/// The record a list row of one image's names shows: the last name, as
/// moby builds the row from the last image object it saw; a dangling
/// image's own record.
pub(super) fn row_image<'a>(names: &[&'a ctrs_image::Image]) -> &'a ctrs_image::Image {
    names.iter().rev().find(|i| !i.is_dangling()).or(names.first()).expect("an image has a record")
}

/// An image's labels, from its config: an object, or null with none.
pub(super) fn image_labels(engine: &Engine, image: &ctrs_image::Image) -> Value {
    let cfg: Value = engine.store.read_config(&image.config_digest).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    match &cfg["config"]["Labels"] {
        Value::Object(m) if !m.is_empty() => Value::Object(m.clone()),
        _ => Value::Null,
    }
}

/// `GET /images/{name}/json`, at the request's API version as moby's
/// handler writes it: the `manifests` option and the `Descriptor` from
/// 1.48, a `platform` from 1.49 and `Identity` from 1.53. A platform
/// inspects that platform's manifest, even one whose content is not here.
/// Before 1.52 the fields its type now leaves out when empty are merged in
/// through a map, the older the API the more of them, keys sorted.
fn image_inspect(req: &Request, engine: &Engine, name: &str) -> Result<Shaped, Error> {
    use ctrs_image::store::ManifestKind;
    let manifests = req.api_at_least("1.48") && req.query("manifests").is_some_and(|m| !m.is_empty()) && req.flag("manifests");
    let platform = match req.query("platform").filter(|p| !p.is_empty() && req.api_at_least("1.49")) {
        Some(p) => Some(OciPlatform::decode(p)?),
        None => None,
    };
    if manifests && platform.is_some() {
        return Err(Error::BadRequest("conflicting options: manifests and platform options cannot both be set".into()));
    }
    let i = find_image(engine, name)?;
    let summaries = engine.store.manifest_summaries(&i);
    let root = engine.store.root_descriptor(&i);
    let (id, config, descriptor, size) = match &platform {
        None => (i.identity().to_owned(), i.config_digest.clone(), root.clone(), engine.store.inspect_size(&i)),
        Some(p) => {
            let found = summaries.iter().find_map(|m| match &m.kind {
                ManifestKind::Image { platform, config, .. } if p.matches(platform) => Some((m, config.clone())),
                _ => None,
            });
            let Some((m, config)) = found else {
                return Err(Error::NotFound(format!("image with reference {name} was found but does not provide the specified platform ({})", p.format_all())));
            };
            let size = if config == i.config_digest {
                engine.store.inspect_size(&i)
            } else {
                let index = root.as_ref().filter(|d| d["mediaType"] != m.descriptor["mediaType"]).and_then(|d| d["size"].as_u64()).unwrap_or(0);
                index + m.content
            };
            (m.digest.clone(), config, Some(m.descriptor.clone()), size)
        }
    };
    let cfg: Value = match engine.store.read_config(&config) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?,
        Err(_) if config != i.config_digest => Value::Null,
        Err(e) => return Err(e.into()),
    };
    let rootfs = if config == i.config_digest {
        image_rootfs(&cfg, i.layers.len())?
    } else {
        let mut r = serde_json::Map::new();
        if let Some(t) = cfg["rootfs"]["type"].as_str().filter(|t| !t.is_empty()) {
            r.insert("Type".into(), t.into());
        }
        if let Some(ids) = cfg["rootfs"]["diff_ids"].as_array().filter(|ids| !ids.is_empty()) {
            r.insert("Layers".into(), Value::Array(ids.clone()));
        }
        Value::Object(r)
    };
    let all = engine.store.images()?;
    let names = ctrs_image::store::names_of(&all, &i);
    let mut digests: Vec<String> = Vec::new();
    for d in names.iter().filter_map(|n| n.name_digest()) {
        if !digests.contains(&d) {
            digests.push(d);
        }
    }
    let text = |k: &str| cfg[k].as_str().unwrap_or_default().to_owned();
    let mut v = json!({
        "Id": id,
        "RepoTags": repo_tags(&names),
        "RepoDigests": digests,
        "Config": image_config(&cfg["config"], req),
        "Architecture": text("architecture"),
        "Os": text("os"),
        "Size": size,
        "RootFS": rootfs,
    });
    // Docker's containerd store shows the last history entry's comment.
    let comment = cfg["history"].as_array().and_then(|h| h.last()).and_then(|h| h["comment"].as_str()).unwrap_or_default();
    for (key, value) in [("Comment", comment.to_owned()), ("Created", text("created")), ("Author", text("author")), ("Variant", text("variant")), ("OsVersion", text("os.version"))] {
        if !value.is_empty() {
            v[key] = value.into();
        }
    }
    v["Metadata"] = json!({"LastTagTime": last_tag_time(i.pulled_at)});
    if !req.api_at_least("1.52") {
        for key in ["Parent", "Comment", "DockerVersion", "Author"] {
            if v.get(key).is_none() {
                v[key] = "".into();
            }
        }
        v["GraphDriver"] = json!({"Data": null, "Name": "overlayfs"});
    }
    if req.api_at_least("1.48")
        && let Some(d) = descriptor
    {
        v["Descriptor"] = d;
    }
    if manifests {
        let users = engine.each(|c| Some((c.spec.image_id.clone(), c.id.clone())));
        v["Manifests"] = Value::Array(manifest_rows(&summaries, &engine.unpacked_sizes(), &users).rows);
    }
    if req.api_at_least("1.53")
        && let Some(identity) = image_identity(engine, &i)
    {
        v["Identity"] = identity;
    }
    let shape = if req.api_at_least("1.52") { &shape::IMAGE } else { &shape::SORTED };
    Ok(Shaped { value: v, shape })
}

/// `Metadata.LastTagTime`. moby writes when the image's name was last made (a pull,
/// a load, `docker tag`). The store keeps only when the image arrived, which a
/// `docker tag` of it leaves as it was, and none for an image built here:
/// the zero time Go writes for an unset one.
fn last_tag_time(pulled_at: u64) -> String {
    if pulled_at == 0 {
        return time::ZERO.to_owned();
    }
    time::rfc3339(std::time::UNIX_EPOCH + Duration::from_secs(pulled_at))
}

/// An image config's `config` as image inspect shows it: the fields of
/// `DockerOCIImageConfig` that are set. Before API 1.52 moby adds back
/// the ones its older type always wrote, those of a container's config
/// too before 1.50.
fn image_config(c: &Value, req: &Request) -> Value {
    const FIELDS: [&str; 13] = ["User", "ExposedPorts", "Env", "Entrypoint", "Cmd", "Volumes", "WorkingDir", "Labels", "StopSignal", "ArgsEscaped", "Healthcheck", "OnBuild", "Shell"];
    let set = |v: &Value| match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    };
    let mut out: serde_json::Map<String, Value> = FIELDS.iter().filter(|k| set(&c[**k]) || (**k == "Healthcheck" && c[**k].is_object())).map(|k| ((*k).to_owned(), c[*k].clone())).collect();
    if !req.api_at_least("1.52") {
        let mut legacy = vec![("Cmd", Value::Null), ("Entrypoint", Value::Null), ("Env", Value::Null), ("Labels", Value::Null), ("OnBuild", Value::Null), ("User", json!("")), ("Volumes", Value::Null), ("WorkingDir", json!(""))];
        if !req.api_at_least("1.50") {
            legacy.extend([("AttachStderr", json!(false)), ("AttachStdin", json!(false)), ("AttachStdout", json!(false)), ("Domainname", json!("")), ("Hostname", json!("")), ("Image", json!("")), ("OpenStdin", json!(false)), ("StdinOnce", json!(false)), ("Tty", json!(false))]);
        }
        for (k, v) in legacy {
            if out.get(k).is_none_or(Value::is_null) {
                out.insert(k.to_owned(), v);
            }
        }
    }
    Value::Object(out)
}

/// An OCI platform a request names as JSON (`platform=`), checked as
/// moby's `httputils.DecodePlatform` checks it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct OciPlatform {
    os: String,
    architecture: String,
    variant: String,
}

impl OciPlatform {
    pub(super) fn decode(text: &str) -> Result<OciPlatform, Error> {
        let v: Value = serde_json::from_str(text).map_err(|e| Error::BadRequest(format!("failed to parse platform: {}", go_json_error(text, &e))))?;
        if !v.is_object() && !v.is_null() {
            return Err(Error::BadRequest(format!("failed to parse platform: json: cannot unmarshal {} into Go value of type v1.Platform", go_json_kind(&v))));
        }
        let field = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
        let p = OciPlatform { os: field("os"), architecture: field("architecture"), variant: field("variant") };
        let optional = !p.variant.is_empty() || !field("os.version").is_empty() || v["os.features"].as_array().is_some_and(|f| !f.is_empty());
        if p.os.is_empty() && p.architecture.is_empty() && optional {
            return Err(Error::BadRequest("optional platform fields provided, but OS and Architecture are missing".into()));
        }
        if p.os.is_empty() || p.architecture.is_empty() {
            return Err(Error::BadRequest("both OS and Architecture must be provided".into()));
        }
        Ok(p)
    }

    /// containerd's `platforms.OnlyStrict(self).Match`: the same OS,
    /// architecture and variant once both are normalized.
    pub(super) fn matches(&self, platform: &Value) -> bool {
        let field = |k: &str| platform[k].as_str().unwrap_or_default();
        normalized(&self.os, &self.architecture, &self.variant) == normalized(field("os"), field("architecture"), field("variant"))
    }

    /// containerd's `platforms.FormatAll`, as moby's not-found error names it.
    pub(super) fn format_all(&self) -> String {
        [self.os.as_str(), self.architecture.as_str(), self.variant.as_str()].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("/")
    }
}

/// The platforms a request names as JSON in `key`, read as moby's handler
/// reads them from API `since`, several of them from API `several_since`.
fn requested_platforms(req: &Request, key: &str, since: &str, several_since: &str) -> Result<Vec<OciPlatform>, Error> {
    if !req.api_at_least(since) {
        return Ok(Vec::new());
    }
    let given: Vec<&str> = req.queries(key).collect();
    if given.len() > 1 && !req.api_at_least(several_since) {
        return Err(Error::BadRequest("multiple platform parameters are not supported in this API version; use API version 1.52 or later".into()));
    }
    given.into_iter().map(OciPlatform::decode).collect()
}

/// The record of `image`'s manifest for `p` whose content is here, as
/// moby's `getBestPresentImageManifest` finds it.
pub(super) fn platform_image(engine: &Engine, image: &ctrs_image::Image, p: &OciPlatform) -> Option<ctrs_image::Image> {
    use ctrs_image::store::ManifestKind;
    engine.store.manifest_summaries(image).into_iter().find_map(|m| match &m.kind {
        ManifestKind::Image { platform, config, .. } if m.available && p.matches(platform) => {
            if *config == image.config_digest {
                Some(image.clone())
            } else {
                engine.store.manifest_image(image.name.clone(), image.root.as_deref()?, &m.digest).ok().flatten()
            }
        }
        _ => None,
    })
}

/// The platforms a request names, as moby's errors list them: Go's `%v` of
/// a `[]string` of `platforms.FormatAll`.
fn platform_names(platforms: &[OciPlatform]) -> String {
    format!("[{}]", platforms.iter().map(OciPlatform::format_all).collect::<Vec<_>>().join(" "))
}

/// containerd's `platforms.Normalize` for the architectures it renames.
fn normalized(os: &str, arch: &str, variant: &str) -> (String, String, String) {
    let os = os.to_lowercase();
    let (arch, variant) = match (arch.to_lowercase().as_str(), variant.to_lowercase().as_str()) {
        ("i386", _) => ("386".to_owned(), String::new()),
        ("x86_64" | "x86-64" | "amd64", "v1") | ("x86_64" | "x86-64" | "amd64", "") => ("amd64".to_owned(), String::new()),
        ("x86_64" | "x86-64" | "amd64", v) => ("amd64".to_owned(), v.to_owned()),
        ("aarch64" | "arm64", "8" | "v8" | "") => ("arm64".to_owned(), "v8".to_owned()),
        ("aarch64" | "arm64", v) => ("arm64".to_owned(), v.to_owned()),
        ("armhf", _) => ("arm".to_owned(), "v7".to_owned()),
        ("armel", _) => ("arm".to_owned(), "v6".to_owned()),
        ("arm", "" | "7") => ("arm".to_owned(), "v7".to_owned()),
        ("arm", "5" | "6" | "8") => ("arm".to_owned(), format!("v{}", variant)),
        (a, v) => (a.to_owned(), v.to_owned()),
    };
    (os, arch, variant)
}

/// The kind word Go's `encoding/json` names a value by in a type error.
fn go_json_kind(v: &Value) -> &'static str {
    match v {
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) | Value::Null => "object",
    }
}

/// A JSON syntax error in Go's `encoding/json` words where its scanner
/// names the character, else serde's.
fn go_json_error(text: &str, e: &serde_json::Error) -> String {
    if e.is_eof() {
        return "unexpected end of JSON input".to_owned();
    }
    let Some(first) = text.trim_start_matches([' ', '\t', '\n', '\r']).chars().next() else { return "unexpected end of JSON input".to_owned() };
    if !matches!(first, '{' | '[' | '"' | '-' | '0'..='9' | 't' | 'f' | 'n') {
        return format!("invalid character {} looking for beginning of value", go_quoted_char(first));
    }
    e.to_string()
}

/// A character as Go's scanner quotes it in errors (`'g'`, `'\''`).
fn go_quoted_char(c: char) -> String {
    match c {
        '\'' => "'\\''".to_owned(),
        '"' => "'\"'".to_owned(),
        c if c.is_control() => format!("{:?}", c),
        c => format!("'{c}'"),
    }
}

fn image_rootfs(cfg: &Value, layer_count: usize) -> io::Result<Value> {
    let diff_ids = cfg["rootfs"]["diff_ids"].as_array().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "image config has no rootfs.diff_ids"))?;
    if cfg["rootfs"]["type"] != "layers" || diff_ids.len() != layer_count {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "image config rootfs differs from recorded layers"));
    }
    for id in diff_ids {
        let digest = id.as_str().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "image diff ID is not a string"))?;
        ctrs_image::store::digest_hex(digest)?;
    }
    Ok(json!({"Type": "layers", "Layers": diff_ids}))
}

/// The blobs by which a container holds its images: the config of the one it
/// runs, and the layers of those it mounts (`--mount type=image`). Docker
/// refuses to remove either.
pub(super) fn image_blobs(spec: &Spec) -> impl Iterator<Item = &str> {
    std::iter::once(spec.image_id.as_str()).chain(spec.mounts.iter().filter_map(|m| image_mount_layers(m)).flatten())
}

/// `docker rmi`, in the words of Docker's containerd store. A name whose
/// image a container uses goes only with `force`, and the image stays
/// dangling. An image ID names every name of its image: with several it
/// goes only with `force`, all of them, and an image named by its ID goes
/// only when no container uses it, `force` or not, where Docker deletes it
/// under a stopped container: ctrs commits a container from its image.
fn image_remove(req: &Request, engine: &Engine, name: &str) -> Result<Value, Error> {
    let force = req.flag("force");
    let platforms = requested_platforms(req, "platforms", "1.50", "1.50")?;
    if !platforms.is_empty() {
        return remove_platforms(engine, name, &platforms, force);
    }
    let i = find_image(engine, name)?;
    let all = engine.store.images()?;
    let names: Vec<ctrs_image::Image> = ctrs_image::store::names_of(&all, &i).into_iter().cloned().collect();
    let by_name = !i.is_dangling() && (i.name == name || Reference::parse(name).is_ok_and(|r| i.name == r.short() || i.matches(&r)));
    let other_names = names.iter().any(|o| o.name != i.name);
    let held = engine.store.blobs_of(&i);
    let users = || engine.users_of(&held);
    let in_use = if by_name && other_names { Vec::new() } else { users() };
    let id: String = i.identity().trim_start_matches("sha256:").chars().take(12).collect();
    if let Some((c, running)) = in_use.first() {
        return match (by_name, *running, force) {
            (true, _, false) => Err(Error::Conflict(format!("conflict: unable to delete {} (must be forced) - container {c} is using its referenced image {id}", i.name))),
            (true, _, true) => {
                if engine.store.untag_same(&i)?.is_none() {
                    return image_remove(req, engine, name);
                }
                engine.emit_image("untag", i.identity(), &i.name);
                Ok(json!([{"Untagged": i.name}]))
            }
            (false, true, _) => Err(Error::Conflict(format!("conflict: unable to delete {id} (cannot be forced) - image is being used by running container {c}"))),
            (false, false, false) => Err(Error::Conflict(format!("conflict: unable to delete {id} (must be forced) - image is being used by stopped container {c}"))),
            (false, false, true) => Err(Error::Conflict(format!(
                "conflict: unable to delete {id} (cannot be forced) - image is being used by stopped container {c}: ctrs keeps an image a container uses; remove the container first"
            ))),
        };
    }
    if by_name || !other_names {
        if engine.store.remove_same(&i, || !users().is_empty())?.is_none() {
            // Its name went or is another image's, or a container uses it now.
            return image_remove(req, engine, name);
        }
        let mut out = Vec::new();
        if !i.is_dangling() {
            engine.emit_image("untag", i.identity(), &i.name);
            out.push(json!({"Untagged": i.name}));
        }
        if !other_names {
            engine.emit_image("delete", i.identity(), &i.name);
            out.push(json!({"Deleted": i.identity()}));
        }
        return Ok(Value::Array(out));
    }
    if !force {
        return Err(Error::Conflict(format!("conflict: unable to delete {id} (must be forced) - image is referenced in multiple repositories")));
    }
    let mut out = Vec::new();
    for n in &names {
        if engine.store.remove_same(n, || !users().is_empty())?.is_some() {
            engine.emit_image("untag", n.identity(), &n.name);
            out.push(json!({"Untagged": n.name}));
        }
    }
    if !engine.store.has(&i)? {
        engine.emit_image("delete", i.identity(), &i.name);
        out.push(json!({"Deleted": i.identity()}));
    }
    Ok(Value::Array(out))
}

/// `docker rmi --platform`, as Docker's containerd store deletes one: the
/// content of the platforms named goes — each manifest with its config and
/// layers — and the image, its other platforms and its names stay, which
/// `ImageDelete` needs `force` for. A platform it does not provide is a
/// 404 naming it.
fn remove_platforms(engine: &Engine, name: &str, platforms: &[OciPlatform], force: bool) -> Result<Value, Error> {
    if !force {
        return Err(Error::BadRequest("Content will be removed from all images referencing this variant. Use —-force to force delete.".into()));
    }
    use ctrs_image::store::ManifestKind;
    let image = find_image(engine, name)?;
    let target = image.root.clone().unwrap_or_else(|| image.digest.clone());
    let mut out = Vec::new();
    let mut own_gone = false;
    for p in platforms {
        let curated = platform_image(engine, &image, p).ok_or_else(|| {
            Error::NotFound(format!(
                "failed to delete platform {} for image {target}: image with reference {} was found but does not provide the specified platform ({})",
                p.format_all(),
                familiar(&image.name),
                p.format_all()
            ))
        })?;
        engine.store.free_platform(&image, &curated.digest)?;
        own_gone |= curated.config_digest == image.config_digest;
        out.push(json!({"Deleted": curated.digest}));
    }
    // The record's own platform may be the one that went: point it at a
    // platform whose content is still here, as a pull of that platform would,
    // so the image keeps running and saving.
    if own_gone
        && let Some(root) = image.root.as_deref()
    {
        let gone = |m: &ctrs_image::store::ManifestSummary| platforms.iter().any(|p| matches!(&m.kind, ManifestKind::Image { platform, .. } if p.matches(platform)));
        let remaining: Vec<ctrs_image::store::ManifestSummary> = engine.store.manifest_summaries(&image).into_iter().filter(|m| m.available && !gone(m)).collect();
        let host = Platform::host_linux();
        let found = remaining
            .iter()
            .find(|m| matches!(&m.kind, ManifestKind::Image { platform, .. } if platform["os"].as_str() == Some(host.os.as_str()) && platform["architecture"].as_str() == Some(host.architecture.as_str())))
            .or_else(|| remaining.first());
        if let Some(m) = found
            && let Some(kept) = engine.store.manifest_image(image.name.clone(), root, &m.digest)?
        {
            engine.store.put_image(kept)?;
        }
    }
    Ok(Value::Array(out))
}

/// `docker tag SOURCE TARGET`: another name for the same image, which it
/// returns. As moby does, the target is checked before the source, a
/// source that does not resolve is a 404 whatever the reason, and a
/// request without a target tags nothing.
fn image_tag(req: &Request, engine: &Engine, source: &str) -> Result<Option<String>, Error> {
    let repo = req.query("repo").unwrap_or_default();
    if repo.is_empty() {
        return Ok(None);
    }
    let target = repo_tag_reference(repo, req.query("tag").unwrap_or_default())?;
    if target.registry == "docker.io" && target.repository == "library/sha256" {
        return Err(Error::BadRequest("refusing to create an ambiguous tag using digest algorithm as name".into()));
    }
    // Held until the new name's record is there: a removal of the last name
    // in between left the new one without content.
    let lease = engine.store.lease();
    let i = lease.hold_image(|| find_image(engine, source)).map_err(|e| match e {
        Error::BadRequest(m) => Error::NotFound(m),
        e => e,
    })?;
    let name = target.short();
    engine.store.put_image(i.tagged(name.clone()))?;
    engine.emit_image("tag", i.identity(), &name);
    Ok(Some(name))
}

/// `docker load`: an image archive, streamed into the store, holding the
/// platforms the request names (Docker's from API 1.48), else every platform
/// the archive names. The archive may be compressed.
fn image_load(req: &Request, engine: &Engine, platforms: &[OciPlatform], w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    http::close_after_answer();
    let load = |archive: &mut dyn io::Read| {
        let want = |p: &Value| platforms.iter().any(|asked| asked.matches(p));
        ctrs_image::archive::load_selected(&engine.store, archive, (!platforms.is_empty()).then_some(&want))
    };
    // Compressed or not, as Docker takes one: `docker save | gzip`.
    let loaded = match decompressed(Box::new(http::Body::new(req, r)), load) {
        Ok(Ok(images)) => Ok(images),
        Ok(Err(Undecoded::Read(e))) | Err(Error::Io(e)) => Err(e),
        Ok(Err(Undecoded::Decoder(why))) => Err(io::Error::other(why)),
        Err(e) => Err(io::Error::other(super::engine::error_text(&e))),
    };
    // As moby's LoadImage, an archive that provides none of the platforms
    // asked for is an error once the import is done, in the stream.
    let loaded = match (loaded, platforms.is_empty()) {
        (Ok(images), false) if images.is_empty() => Err(io::Error::new(io::ErrorKind::NotFound, format!("no images providing the requested platform(s) found: {}", platform_names(platforms)))),
        (loaded, _) => loaded,
    };
    match loaded {
        Ok(images) => {
            http::begin_stream(w, 200, "application/json")?;
            for i in &images {
                engine.emit_image("load", i.identity(), &i.name);
                let line = if i.is_dangling() { format!("Loaded image ID: {}\n", i.name) } else { format!("Loaded image: {}\n", i.name) };
                http::chunk(w, format!("{}\n", json!({"stream": line})).as_bytes())?;
            }
            http::end(w)?;
        }
        Err(e) => {
            http::begin_stream(w, 200, "application/json")?;
            let message = e.to_string();
            http::chunk(w, format!("{}\n", json!({"error": message, "errorDetail": {"message": message}})).as_bytes())?;
            http::end(w)?;
        }
    }
    // A failed load may leave part of the body unread.
    Ok(Next::Close)
}

/// `docker import`: a rootfs tar, from the request body or a URL, becomes
/// the one layer of a new image, unpacked in the guest. The archive
/// streams into the store as its layer, read as a tar on the way.
fn import_image(req: &Request, engine: &Engine, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    http::close_after_answer();
    let src = req.query("fromSrc").filter(|s| !s.is_empty()).unwrap_or("-").to_owned();
    let url = (src != "-").then(|| if src.contains("://") { src.clone() } else { format!("http://{src}") });
    let result = (|| -> Result<String, Error> {
        let (arch, variant) = import_platform(req.query("platform").unwrap_or_default())?;
        let body: Box<dyn io::Read + '_> = match &url {
            None => Box::new(http::Body::new(req, r)),
            Some(u) => Box::new(Client::new().fetch_url(u).map_err(fetch_url_error)?),
        };
        let repo = req.query("repo").unwrap_or_default();
        let named = if repo.is_empty() { None } else { Some(repo_tag_reference(repo, req.query("tag").unwrap_or_default())?) };
        let now = time::rfc3339(std::time::SystemTime::now());
        let message = req.query("message").filter(|m| !m.is_empty()).map_or_else(|| format!("Imported from {src}"), str::to_owned);
        let config = |digest: &str| -> Result<(Value, Vec<u8>), Error> {
            let mut cfg = json!({
                "architecture": arch,
                "os": "linux",
                "created": now,
                "config": {},
                "rootfs": {"type": "layers", "diff_ids": [digest]},
                "history": [{"created": now, "comment": message}],
            });
            if let Some(v) = &variant {
                cfg["variant"] = v.as_str().into();
            }
            super::changes::apply(&mut cfg, req.queries("changes"))?;
            let bytes = serde_json::to_vec(&cfg).map_err(|e| Error::Io(io::Error::other(e)))?;
            Ok((cfg, bytes))
        };
        let lease = engine.store.lease();
        // As moby's saveArchive: a gzip or zstd archive is the layer as it
        // came, and the tar of any other is gzipped; the diff ID is the
        // tar's digest either way. The detection reads go-archive's magic
        // numbers only, as `DetectCompression` does.
        use std::io::Read;
        let mut body = body;
        let head = archive_decode::head(&mut *body, archive_decode::HEAD).map_err(Error::Io)?;
        let compression = Compression::of(&head);
        let body = io::Cursor::new(head).chain(body);
        let mut blob = lease.ingest().map_err(Error::Io)?;
        let (read, media_type) = match compression {
            Compression::Gzip | Compression::Zstd => {
                let kept = Kept { src: body, out: &mut blob };
                let media_type = if compression == Compression::Gzip { LAYER_GZIP } else { LAYER_ZSTD };
                (decompressed(Box::new(kept), |tar| ctrs_image::archive::read_tar(tar, io::sink()))?, media_type)
            }
            Compression::Tar | Compression::Bzip2 | Compression::Xz => {
                (decompressed(Box::new(body), |tar| ctrs_image::archive::gzip_layer(tar, &mut blob))?, LAYER_GZIP)
            }
        };
        let digest = match read {
            Ok(diff_id) => diff_id,
            Err(Undecoded::Decoder(why)) => return Err(Error::Io(io::Error::other(why))),
            Err(Undecoded::Read(ctrs_image::archive::IngestError::Io(e))) => return Err(Error::Io(io::Error::new(e.kind(), format!("failed to unpack image: {e}")))),
            // As Docker's containerd store says it, without the path of
            // the mount it unpacks in; an image with no name is named by
            // its config, as Docker names one that would be dangling.
            Err(Undecoded::Read(ctrs_image::archive::IngestError::NotATar { digest, why })) => {
                let image = match &named {
                    Some(r) => r.full(),
                    None => format!("moby-dangling@{}", ctrs_image::store::sha256_digest(&config(&digest)?.1)),
                };
                return Err(Error::Io(io::Error::new(why.kind(), format!("failed to unpack image: apply layer error for {image:?}: failed to extract layer {digest}: {why}"))));
            }
        };
        let (layer, size) = blob.finish().map_err(Error::Io)?;
        let (cfg, bytes) = config(&digest)?;
        let mut cw = lease.ingest()?;
        io::Write::write_all(&mut cw, &bytes).map_err(Error::Io)?;
        let (config_digest, _) = cw.finish().map_err(Error::Io)?;
        let layers = vec![ctrs_image::Layer { digest: layer, size, media_type: media_type.into() }];
        let name = named.map_or_else(|| config_digest.clone(), |r| r.short());
        let mut image = ctrs_image::archive::from_config(name.clone(), &config_digest, &cfg, layers).map_err(Error::Io)?;
        ctrs_image::archive::put_made_manifest(&lease, &mut image, ctrs_image::archive::MadeManifest::Import).map_err(Error::Io)?;
        engine.store.put_image(image.clone()).map_err(Error::Io)?;
        // As moby's import unpacks what it made, and fails with the image
        // recorded when that fails.
        engine.unpack(&image).map_err(|e| Error::Io(io::Error::new(e.kind(), format!("failed to unpack image: {e}"))))?;
        engine.emit_image("import", image.identity(), &name);
        Ok(image.identity().to_owned())
    })();
    match result {
        Ok(id) => {
            http::begin_stream(w, 200, "application/json")?;
            if let Some(u) = &url {
                http::chunk(w, format!("{}\n", json!({"status": format!("Downloading from {u}")})).as_bytes())?;
            }
            http::chunk(w, format!("{}\n", json!({"status": id})).as_bytes())?;
            http::end(w)?;
        }
        Err(e) => {
            // A failed import may leave part of the body unread.
            let _ = error(w, e);
            return Ok(Next::Close);
        }
    }
    Ok(Next::Close)
}

const LAYER_GZIP: &str = "application/vnd.oci.image.layer.v1.tar+gzip";
const LAYER_ZSTD: &str = "application/vnd.oci.image.layer.v1.tar+zstd";

/// A reader that writes each byte it reads to `out` too.
struct Kept<R, W> {
    src: R,
    out: W,
}

impl<R: io::Read, W: io::Write> io::Read for Kept<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.src.read(buf)?;
        self.out.write_all(&buf[..n])?;
        Ok(n)
    }
}

fn decompressed<'a, T: Send, E: Send>(mut body: Box<dyn io::Read + 'a>, read: impl FnOnce(&mut dyn io::Read) -> Result<T, E> + Send) -> Result<Result<T, Undecoded<E>>, Error> {
    let head = archive_decode::head(&mut *body, archive_decode::HEAD).map_err(Error::Io)?;
    archive_decode::decode(head, body, Caller::Engine, |stream| Ok(Box::new(flate2::read::MultiGzDecoder::new(stream))), read).map_err(|failed| match failed {
        Failed::Io(e) => Error::Io(e),
    })
}

/// An import URL that did not answer with its content, in Docker's words.
fn fetch_url_error(e: ctrs_image::registry::Error) -> Error {
    match e {
        ctrs_image::registry::Error::Status { url, status, body } => {
            let m = format!("failed to GET {url} with status {status}: {body}");
            match status {
                404 => Error::NotFound(m),
                401 => Error::Unauthorized(m),
                400..=499 => Error::BadRequest(m),
                _ => Error::Io(io::Error::other(m)),
            }
        }
        other => Error::Io(io::Error::other(other.to_string())),
    }
}

/// An import's `--platform`, as containerd normalizes it: `linux/arm64`,
/// `arm64`, `linux/arm/v7`. The architecture and variant; Linux only.
fn import_platform(p: &str) -> Result<(String, Option<String>), Error> {
    if p.is_empty() {
        return Ok((go_arch().to_owned(), None));
    }
    let lower = p.to_ascii_lowercase();
    let parts: Vec<&str> = lower.split('/').collect();
    let (os, arch, variant) = match parts.as_slice() {
        ["linux"] => ("linux", go_arch(), None),
        [arch] => ("linux", *arch, None),
        [os, arch] => (*os, *arch, None),
        [os, arch, variant] => (*os, *arch, Some(*variant)),
        _ => return Err(Error::BadRequest(format!("invalid platform: {p}"))),
    };
    if os != "linux" {
        return Err(Error::BadRequest(format!("invalid platform: {p}: ctrs imports Linux images only")));
    }
    if arch.is_empty() || !arch.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') || variant.is_some_and(|v| v.is_empty() || !v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')) {
        return Err(Error::BadRequest(format!("invalid platform: {p}")));
    }
    let (arch, variant) = match (arch, variant) {
        ("amd64" | "x86_64", None | Some("v1")) => ("amd64", None),
        ("amd64" | "x86_64", Some(v)) => ("amd64", Some(v.to_owned())),
        ("arm64" | "aarch64", None | Some("v8" | "8" | "v8.0")) => ("arm64", None),
        ("arm64" | "aarch64", Some(v)) => ("arm64", Some(v.to_owned())),
        ("armhf", None) => ("arm", Some("v7".to_owned())),
        ("armel", None) => ("arm", Some("v6".to_owned())),
        ("arm", None | Some("7" | "v7")) => ("arm", Some("v7".to_owned())),
        ("arm", Some(v @ ("5" | "6" | "8"))) => ("arm", Some(format!("v{v}"))),
        ("i386" | "i686", None) => ("386", None),
        (a, v) => (a, v.map(str::to_owned)),
    };
    Ok((arch.to_owned(), variant))
}

/// `docker save`: the named images as one archive, holding the platforms the
/// request names (Docker's from API 1.48), else every platform the store has.
fn image_save(engine: &Engine, names: &[String], platforms: &[OciPlatform], w: &mut UnixStream) -> io::Result<Next> {
    let want = |p: &Value| platforms.iter().any(|asked| asked.matches(p));
    // Held until the archive is written: an image that is removed, or whose
    // name another gets, meanwhile would leave it cut short.
    let lease = engine.store.lease();
    let mut images = Vec::new();
    for n in names {
        let image = match lease.hold_image(|| find_image(engine, n)) {
            Ok(image) => image,
            Err(e) => return reply(w, Err(e), 200),
        };
        // moby's ExportImage answers a platform the image does not provide
        // with "no suitable export target found", before the archive starts.
        if let Some(missing) = platforms.iter().find(|asked| platform_image(engine, &image, asked).is_none()) {
            return reply(
                w,
                Err(Error::NotFound(format!(
                    "no suitable export target found: image with reference {} was found but does not provide the specified platform ({})",
                    familiar(&image.name),
                    missing.format_all()
                ))),
                200,
            );
        }
        images.push(image);
    }
    http::begin_stream(w, 200, "application/x-tar")?;
    struct Chunked<'a>(&'a mut UnixStream);
    impl io::Write for Chunked<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            http::chunk(self.0, buf)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            io::Write::flush(self.0)
        }
    }
    let out = io::BufWriter::with_capacity(256 * 1024, Chunked(w));
    let chosen = match platforms.len() {
        0 => ctrs_image::archive::SavePlatforms::All,
        1 => ctrs_image::archive::SavePlatforms::Only { want: &want, single: true },
        _ => ctrs_image::archive::SavePlatforms::Only { want: &want, single: false },
    };
    ctrs_image::archive::save_selected(&engine.store, &images, chosen, out)?;
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// `docker pull`, streamed as JSON progress lines like dockerd sends.
/// `{"ports": [{"container_port": 80, "host_port": 8080, "proto": "tcp", "host_ip": ""}]}`;
/// host_port 0 picks a free one.
/// The VM's resources: what it has now, what it boots with next, and
/// the limits of this Mac.
fn resources(engine: &Engine) -> Value {
    use super::engine as e;
    json!({
        "cpus": e::vm_cpus(),
        "memory_mib": e::memory_ceiling() >> 20,
        "running_cpus": engine.cpus(),
        "running_memory_mib": engine.memory().0 >> 20,
        "awake": engine.is_awake(),
        "max_cpus": e::max_cpus(),
        "max_memory_mib": e::physical_memory_bytes() >> 20,
        "overridden": std::env::var_os("CTRS_CPUS").is_some() || std::env::var_os("CTRS_MEMORY_MIB").is_some(),
    })
}

/// Volume data without a volume, for `ctrs engine status`, which must
/// neither wake the VM nor wait for a measurement: what the engine knows
/// already. `measured`: the guest has said what is there since the engine
/// started, so nothing is missing.
fn left_behind_volumes(engine: &Engine) -> Value {
    let (volumes, measured) = engine.left_behind();
    json!({"measured": measured, "volumes": volumes.iter().map(|(name, bytes)| json!({"name": name, "size": bytes})).collect::<Vec<_>>()})
}

/// The host's system proxy, from ctrs-win on Windows: `{http, https,
/// no_proxy: [..], pac}`, used while the mode is "system".
fn set_host_proxy(req: &Request) -> Result<Value, Error> {
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let url = |k: &str| body[k].as_str().map(str::trim).filter(|v| !v.is_empty()).map(|v| if v.contains("://") { v.to_owned() } else { format!("http://{v}") });
    let no_proxy = body["no_proxy"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_owned).collect();
    super::proxy::set_host(super::proxy::Effective { http: url("http"), https: url("https"), no_proxy, pac: body["pac"].as_bool().unwrap_or(false) });
    Ok(super::proxy::report())
}

fn set_proxy(req: &Request) -> Result<Value, Error> {
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let mode = body["mode"].as_str().filter(|m| ["system", "custom", "none"].contains(m)).ok_or_else(|| Error::BadRequest("mode must be system, custom or none".into()))?;
    let field = |k: &str| body[k].as_str().unwrap_or("").trim().to_owned();
    for k in ["http", "https"] {
        let v = field(k);
        if mode == "custom" && !v.is_empty() && !valid_proxy_url(&v) {
            return Err(Error::BadRequest(format!("{k} proxy: not a proxy address: {v}")));
        }
    }
    super::proxy::save(&json!({"mode": mode, "http": field("http"), "https": field("https"), "no_proxy": field("no_proxy"), "containers": body["containers"].as_bool().unwrap_or(false)}))
        .map_err(Error::Io)?;
    Ok(super::proxy::report())
}

/// A proxy address the pull path could honor: http(s) with a host
/// (optionally :port), or a bare host:port.
fn valid_proxy_url(v: &str) -> bool {
    let authority = |a: &str| {
        let (host, port) = match a.rsplit_once(':') {
            Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
            _ => (a, None),
        };
        if host.is_empty() || host.contains(['/', '?', '#', '@', ' ']) {
            return false;
        }
        port.is_none_or(|p| p.parse::<u16>().is_ok_and(|p| p >= 1))
    };
    match v.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return false;
            }
            let a = rest.split(['/', '?', '#']).next().unwrap_or("");
            !a.is_empty() && authority(a.rsplit('@').next().unwrap_or(""))
        }
        None => authority(v),
    }
}

fn set_resources(req: &Request) -> Result<(), Error> {
    use super::engine as e;
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let max_mem = e::physical_memory_bytes() >> 20;
    let cpus = body["cpus"].as_u64().filter(|c| (1..=e::max_cpus() as u64).contains(c)).ok_or_else(|| Error::BadRequest(format!("cpus must be 1 to {}", e::max_cpus())))?;
    let mem = body["memory_mib"].as_u64().filter(|m| (1024..=max_mem).contains(m)).ok_or_else(|| Error::BadRequest(format!("memory_mib must be 1024 to {max_mem}")))?;
    crate::config::Resources { cpus: Some(cpus), memory_mib: Some(mem), ..crate::config::Resources::load() }.save().map_err(Error::Io)
}

fn set_ports(req: &Request, engine: &Engine, id: &str) -> Result<Value, Error> {
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let mut ports = Vec::new();
    for p in body["ports"].as_array().into_iter().flatten() {
        let container_port = p["container_port"].as_u64().filter(|v| (1..=65535).contains(v)).ok_or_else(|| Error::BadRequest("container_port must be 1 to 65535".into()))? as u16;
        let host_port = p["host_port"].as_u64().filter(|v| *v <= 65535).ok_or_else(|| Error::BadRequest("host_port must be 0 to 65535".into()))? as u16;
        let proto = p["proto"].as_str().unwrap_or("tcp");
        if proto != "tcp" && proto != "udp" {
            return Err(Error::BadRequest(format!("proto must be tcp or udp, not {proto}")));
        }
        ports.push(super::ports::Binding { container_port, proto: proto.into(), host_ip: p["host_ip"].as_str().unwrap_or("").into(), host_port, host_port_end: 0 });
    }
    engine.set_ports(id, ports)?;
    Ok(Value::Null)
}

fn set_env(req: &Request, engine: &Engine, id: &str) -> Result<Value, Error> {
    let body: Value = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let env = strings(&body["env"]).ok_or_else(|| Error::BadRequest("env must be a list of NAME=value".into()))?;
    if let Some(bad) = env.iter().find(|e| !e.split_once('=').is_some_and(|(k, _)| !k.is_empty() && !k.contains(char::is_whitespace))) {
        return Err(Error::BadRequest(format!("{bad:?} is not NAME=value")));
    }
    if engine.set_env(id, env)? {
        engine.stop(id, engine.stop_timeout(id), None)?;
        engine.wait(id, "not-running")?;
        engine.start(id)?;
    }
    Ok(Value::Null)
}

/// A registry client with the credentials the CLI sent, if any.
fn client_for(req: &Request) -> Client {
    Client::new().with_credentials(req.header("x-registry-auth").and_then(ctrs_image::Credentials::from_header))
}

/// What a registry has under `name`, which is how a library asks whether
/// there is a newer image than the one here (docker-py's
/// `get_registry_data`, dockerode's `distribution`).
fn distribution_inspect(req: &Request, engine: &Engine, name: &str) -> Result<Value, Error> {
    let r = match Reference::parse(name) {
        Err(_) if Reference::check_any(name).is_ok() => return Err(Error::Internal("no manifest found for full image ID".into())),
        r => r.map_err(|e| Error::BadRequest(e.to_string()))?,
    };
    client_for(req).with_mirrors(engine.registry_mirrors.clone()).describe(&r).map_err(|e| match e {
        ctrs_image::registry::Error::NotFound(why) => Error::NotFound(why),
        e => Error::Internal(e.to_string()),
    })
}

/// `docker login`: the CLI asks the daemon to check the password, then
/// stores it itself.
fn auth(req: &Request) -> Result<Value, Error> {
    let creds: ctrs_image::Credentials = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    let server = if creds.server_address.is_empty() { "https://index.docker.io/v1/".to_owned() } else { creds.server_address.clone() };
    match Client::new().with_credentials(Some(creds)).login(&server) {
        Ok(()) => Ok(json!({"Status": "Login Succeeded"})),
        Err(e @ ctrs_image::registry::Error::LoginRefused { .. }) => Err(Error::Internal(e.to_string())),
        Err(ctrs_image::registry::Error::Status { status: 401 | 403, body, .. }) => {
            Err(Error::Unauthorized(if body.is_empty() { "unauthorized: incorrect username or password".into() } else { body }))
        }
        Err(e) => Err(Error::BadRequest(format!("login to {server} failed: {e}"))),
    }
}

/// `docker push`: progress as a JSON stream, as Docker's containerd store
/// sends it. The repository is named first, so every failure after that,
/// a missing tag too, ends the stream. A name without a tag pushes every
/// tag of the repository here, in name order (`docker push -a`).
fn push(req: &Request, engine: &Engine, name: &str, w: &mut UnixStream) -> io::Result<Next> {
    let tag = req.query("tag").unwrap_or_default();
    let named = if tag.is_empty() { parse_reference(name) } else { repo_tag_reference(name, tag) };
    let repository = match named {
        Ok(r) => r,
        Err(e) => return reply(w, Err(e), 200),
    };
    let full = repository.short();
    let images = match engine.store.images() {
        Ok(i) => i,
        Err(e) => return reply(w, Err(Error::Io(e)), 200),
    };
    http::begin_stream(w, 200, "application/json")?;
    let out = Mutex::new(w.try_clone()?);
    let line = |v: Value| {
        let mut s = v.to_string();
        s.push('\n');
        let _ = http::chunk(&mut *out.lock().unwrap_or_else(|e| e.into_inner()), s.as_bytes());
    };
    let failed = |message: String| line(json!({"errorDetail": {"message": message}, "error": message}));
    let repo_name = if repository.registry == "docker.io" { format!("docker.io/{}", repository.repository) } else { format!("{}/{}", repository.registry, repository.repository) };
    line(json!({"status": format!("The push refers to repository [{repo_name}]")}));
    // Held to the end of the push: a removal, or a build or a pull that gives
    // the name to another image, would take the layers not yet sent.
    let lease = engine.store.lease();
    let held = |name: &str| {
        lease.hold_image(|| match engine.image(name) {
            Ok(Some(i)) => Ok(i),
            Ok(None) => Err(None),
            Err(e) => Err(Some(e.to_string())),
        })
    };
    let targets: Vec<(ctrs_image::Image, Reference)> = if tag.is_empty() {
        let mut all: Vec<(ctrs_image::Image, Reference)> = images
            .into_iter()
            .filter(|i| !i.is_dangling())
            .filter_map(|i| Reference::parse(&i.name).ok().map(|r| (i, r)))
            .filter(|(_, r)| !r.is_digest() && r.registry == repository.registry && r.repository == repository.repository)
            .filter_map(|(i, r)| Some((held(&i.name).ok()?, r)))
            .collect();
        all.sort_by_key(|(_, r)| r.full());
        if all.is_empty() {
            let familiar = repository.short().rsplit_once(':').map_or_else(|| repository.short(), |(n, _)| n.to_owned());
            failed(format!("An image does not exist locally with the tag: {familiar}"));
        }
        all
    } else {
        match held(&full) {
            Ok(i) => vec![(i, repository.clone())],
            Err(Some(e)) => {
                failed(e);
                Vec::new()
            }
            Err(None) => {
                failed(format!("tag does not exist: {}", repository.short()));
                Vec::new()
            }
        }
    };
    // It ends with its client, as Docker's does.
    let cancel = ctrs_image::cancel::Cancel::new();
    std::thread::scope(|s| {
        let (pushing, ended) = mpsc::channel::<()>();
        let (client, cancel) = (&*w, &cancel);
        s.spawn(move || {
            while ended.recv_timeout(std::time::Duration::from_millis(500)) == Err(mpsc::RecvTimeoutError::Timeout) {
                if super::ops::left(client) {
                    return cancel.cancel();
                }
            }
        });
        for (image, target) in targets {
            if let Err(message) = push_one(req, engine, &image, &target, &line, cancel) {
                failed(message);
                break;
            }
        }
        drop(pushing);
    });
    if cancel.is_cancelled() {
        crate::diag::info!("push ended, its client left", image = full);
        return Ok(Next::Close);
    }
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// Pushes one tag, its lines going to `line`; Err is the failure, in
/// Docker's words, after an `Unavailable` line for each layer it did not get to.
fn push_one(req: &Request, engine: &Engine, image: &ctrs_image::Image, target: &Reference, line: &dyn Fn(Value), cancel: &ctrs_image::cancel::Cancel) -> Result<(), String> {
    let short = |d: &str| d.strip_prefix("sha256:").unwrap_or(d).chars().take(12).collect::<String>();
    let done = Mutex::new(Vec::new());
    let result = client_for(req).push(&engine.store, image, target, &|p| match p {
        ctrs_image::PushProgress::Exists { digest } => {
            line(json!({"status": "Layer already exists", "progressDetail": {}, "id": short(&digest)}));
            done.lock().unwrap_or_else(|e| e.into_inner()).push(digest);
        }
        ctrs_image::PushProgress::Uploading { digest, size } => line(json!({"status": "Pushing", "progressDetail": {"total": size}, "id": short(&digest)})),
        ctrs_image::PushProgress::Pushed { digest } => {
            line(json!({"status": "Pushed", "progressDetail": {}, "id": short(&digest)}));
            done.lock().unwrap_or_else(|e| e.into_inner()).push(digest);
        }
        ctrs_image::PushProgress::OnePlatform { index, manifest } => {
            line(json!({"progressDetail": {}, "aux": {"manifestPushedInsteadOfIndex": true, "originalIndex": index, "selectedManifest": manifest}}));
        }
    }, cancel);
    match result {
        Ok((digest, size)) => {
            if let Err(e) = engine.store.set_pushed(&image.name, &image.config_digest, &digest) {
                crate::diag::warn!("pushed digest not recorded", image = image.name, error = e);
            }
            if let Err(e) = engine.store.add_source(&digest, target) {
                crate::diag::warn!("pushed repository not recorded", image = image.name, error = e);
            }
            line(json!({"status": format!("{}: digest: {digest} size: {size}", target.reference)}));
            Ok(())
        }
        Err(e) => {
            let done = done.into_inner().unwrap_or_else(|e| e.into_inner());
            for l in image.layers.iter().filter(|l| !done.contains(&l.digest)) {
                line(json!({"status": "Unavailable", "progressDetail": {}, "id": short(&l.digest)}));
            }
            Err(match e {
                ctrs_image::registry::Error::NoBasicCredentials => format!("push access denied, repository does not exist or may require authorization: {e}"),
                e => e.to_string(),
            })
        }
    }
}

/// `docker pull`, streamed as JSON progress lines like dockerd sends. A
/// pull of the same image already under way is followed rather than
/// started again, and one whose every client hangs up stops
/// (super::pulls). A repository named with neither a tag nor a digest
/// pulls every tag the registry lists, as `docker pull --all-tags` asks.
fn pull(req: &Request, engine: &Engine, w: &mut UnixStream) -> io::Result<Next> {
    let from = req.query("fromImage").unwrap_or_default();
    let from = from.strip_suffix(':').unwrap_or(from);
    let tag = req.query("tag").unwrap_or_default();
    let all_tags = tag.is_empty() && ctrs_image::reference::is_repository(from);
    let reference = match pull_reference(from, tag) {
        Ok(r) => r,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    if let Some(p) = req.query("platform").filter(|p| !p.is_empty())
        && Platform::parse(p).is_none()
    {
        http::error(w, 400, &format!("invalid platform {p:?}: want os/arch (e.g. linux/arm64, linux/amd64)"))?;
        return Ok(Next::KeepAlive);
    }
    // A pull unpacks into the VM, which waits for the Mac's space (CTRS-255).
    if let Err(e) = engine.check_mac_space() {
        error(w, Error::Io(e))?;
        return Ok(Next::KeepAlive);
    }
    // Every tag is listed first, so a repository the registry lacks fails
    // the request itself, as dockerd's does.
    let tags = if all_tags {
        match client_for(req).with_mirrors(engine.registry_mirrors.clone()).all_tags(&reference) {
            Ok(tags) => tags,
            Err(e) => {
                let status = if matches!(e, ctrs_image::registry::Error::NotFound(_)) { 404 } else { 500 };
                http::error(w, status, &e.to_string())?;
                return Ok(Next::KeepAlive);
            }
        }
    } else {
        vec![reference.reference.clone()]
    };
    let shown = if all_tags { from.to_owned() } else { reference.short() };
    let key = super::pulls::key(&shown, req.query("platform").unwrap_or_default(), req.header("x-registry-auth").unwrap_or_default());
    let (follower, lead) = super::pulls::join(&key);
    if !lead {
        crate::diag::info!("image pull joined one under way", image = shown);
        return Ok(if follower.stream(w)? { Next::KeepAlive } else { Next::Close });
    }
    let job = follower.job.clone();
    // This client follows on a thread of its own, as any other would, so
    // the pull carries on for the rest when it hangs up.
    std::thread::scope(|s| {
        let following = s.spawn(move || {
            http::serving(&req.method, &req.path, &req.query_string());
            follower.stream(w)
        });
        for tag in tags {
            let each = Reference { reference: tag, ..reference.clone() };
            if let Err((status, message)) = run_pull(req, engine, &each, &job) {
                job.fail(status, if all_tags { format!("error pulling {}/{}:{}: {message}", each.registry, each.repository, each.reference) } else { message });
                break;
            }
            if job.cancel.is_cancelled() {
                break;
            }
        }
        job.finish();
        match following.join() {
            Ok(Ok(true)) => Ok(Next::KeepAlive),
            Ok(Ok(false)) => Ok(Next::Close),
            Ok(Err(e)) => Err(e),
            Err(_) => Ok(Next::Close),
        }
    })
}

/// The pull itself, its lines going to `job`'s followers; stops early when
/// they have all gone. Err is the failure: the status a request that
/// failed before any line answers with, and the words to send.
fn run_pull(req: &Request, engine: &Engine, reference: &Reference, job: &super::pulls::Job) -> Result<(), (u16, String)> {
    let line = |v: Value| job.send(v);
    let short = |d: &str| d.strip_prefix("sha256:").unwrap_or(d).chars().take(12).collect::<String>();
    let wanted = req.query("platform").filter(|p| !p.is_empty()).and_then(Platform::parse).unwrap_or_else(Platform::host_linux);
    let client = client_for(req).with_mirrors(engine.registry_mirrors.clone());
    let shown = Mutex::new(PullLayers::default());
    let shown = || shown.lock().unwrap_or_else(|e| e.into_inner());
    let began = std::time::Instant::now();
    let target = |i: &ctrs_image::Image| i.root.clone().unwrap_or_else(|| i.digest.clone());
    let before = engine.image(&reference.short()).ok().flatten().map(|i| target(&i));
    crate::diag::info!("image pull started", image = reference.short(), platform = wanted);
    // Each layer unpacks in the guest once it is down, while the rest
    // download, as containerd's unpacker applies them.
    let (result, unpacked) = std::thread::scope(|s| {
        let (downloads, downloaded) = std::sync::mpsc::sync_channel::<super::engine::Downloaded>(UNPACK_QUEUE);
        let unpacker = s.spawn(move || {
            engine.unpack_downloads(&downloaded, &|digest, state| {
                let mut layers = shown();
                if layers.hidden.contains(digest) {
                    return;
                }
                match state {
                    super::engine::LayerUnpack::Started => layers.extracting.push((digest.to_owned(), None)),
                    super::engine::LayerUnpack::Done => {
                        layers.extracting.retain(|(d, _)| d != digest);
                        line(json!({"status": "Pull complete", "progressDetail": {"hidecounts": true}, "id": short(digest)}));
                    }
                }
            })
        });
        // Docker's progress ticks every 100 ms and counts a layer's
        // unpack in whole seconds from the tick that first saw it. A pull
        // keeps the VM awake: its sleep would cut short the unpacks under way.
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let ticker = s.spawn(move || {
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(EXTRACTING_TICK) {
                engine.touch();
                for (digest, seen) in &mut shown().extracting {
                    let seen = seen.get_or_insert_with(std::time::Instant::now);
                    line(json!({"status": "Extracting", "progressDetail": {"current": 1 + seen.elapsed().as_secs(), "units": "s"}, "id": short(digest)}));
                }
            }
        });
        let tee = GuestTee { engine, committed: Arc::default() };
        let on_progress = |p: Progress| match p {
            // Docker says it once the registry has named the image.
            Progress::Found => line(json!({"status": format!("Pulling from {}", reference.repository), "id": reference.reference})),
            Progress::Resolved { complete, .. } => {
                *shown() = PullLayers { complete, leading: true, ..PullLayers::default() };
                // Sent only while the unpacker lives, which outlives this pull.
                let _ = downloads.send(super::engine::Downloaded::Wake);
            }
            Progress::Layer { digest, media_type, size, cached } => {
                let mut layers = shown();
                layers.leading &= cached;
                layers.media.insert(digest.clone(), media_type);
                // Docker shows no layer of a manifest whose content is all
                // here, nor the leading ones it already has unpacked.
                if layers.complete || layers.leading {
                    layers.hidden.insert(digest);
                    return;
                }
                // Docker's own lines, so `docker pull` draws its bars; `size`
                // is extra, for the window's overall bar, and the CLI ignores it.
                line(json!({"status": "Pulling fs layer", "progressDetail": {}, "id": short(&digest), "size": size}));
            }
            Progress::Downloading { digest, got, size } => {
                line(json!({"status": "Downloading", "progressDetail": {"current": got, "total": size}, "id": short(&digest)}));
            }
            // Docker shows every blob but indexes, manifests and configs.
            Progress::Statement { digest, cached } => {
                if !shown().complete {
                    let status = if cached { "Already exists" } else { "Download complete" };
                    line(json!({"status": status, "progressDetail": {"hidecounts": true}, "id": short(&digest)}));
                }
            }
            Progress::LayerDone { digest, cached, .. } => {
                let media_type = {
                    let layers = shown();
                    if !layers.hidden.contains(&digest) {
                        let status = if cached { "Already exists" } else { "Download complete" };
                        line(json!({"status": status, "progressDetail": {"hidecounts": true}, "id": short(&digest)}));
                    }
                    layers.media.get(&digest).cloned().unwrap_or_default()
                };
                let streamed = tee.committed.lock().unwrap_or_else(|e| e.into_inner()).remove(&digest);
                // Sent only while the unpacker lives, which outlives this pull.
                let _ = downloads.send(super::engine::Downloaded::Layer { digest, media_type, streamed });
            }
        };
        let mut result = client.pull_with(&engine.store, reference, &wanted, &on_progress, &tee, &job.cancel);
        // An image built only for amd64 runs through Rosetta, as on Docker Desktop.
        if let Err(ctrs_image::registry::Error::NoPlatform { available, .. }) = &result {
            let amd64 = Platform { os: "linux".into(), architecture: "amd64".into() };
            if req.query("platform").is_none_or(str::is_empty) && wanted != amd64 && available.iter().any(|a| a == "linux/amd64") && ctrs_vmm::rosetta_enabled() {
                line(json!({"status": format!("{} has no {wanted} image; using linux/amd64 through Rosetta", reference.short())}));
                result = client.pull_with(&engine.store, reference, &amd64, &on_progress, &tee, &job.cancel);
            }
        }
        drop(downloads);
        let unpacked = unpacker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        drop(stop);
        ticker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (result, unpacked)
    });
    // The pull's lease is over, and its blobs went with it; a layer sent
    // to the guest just before may have been installed after them.
    if result.is_err() {
        engine.collect_layers_soon();
    }
    match result {
        Ok(image) => {
            if let Err(e) = unpacked {
                crate::diag::warn!("image pull could not unpack", image = reference.short(), error = e);
                return Err((500, format!("failed to unpack image: {e}")));
            }
            // Docker reports the digest it was asked for: the index's, if any.
            line(json!({"status": format!("Digest: {}", image.index_digest.as_ref().unwrap_or(&image.digest))}));
            let status = if before.as_ref() == Some(&target(&image)) { "Image is up to date" } else { "Downloaded newer image" };
            line(json!({"status": format!("Status: {status} for {}", image.name)}));
            engine.emit_image("pull", image.identity(), &image.name);
            crate::diag::info!("image pulled", image = reference.short(), ms = began.elapsed().as_millis());
            Ok(())
        }
        // Nobody is left to tell.
        Err(ctrs_image::registry::Error::Cancelled) => {
            crate::diag::info!("image pull stopped", image = reference.short(), ms = began.elapsed().as_millis());
            Ok(())
        }
        Err(e @ (ctrs_image::registry::Error::NotFound(_) | ctrs_image::registry::Error::Unresolved(_))) => {
            crate::diag::warn!("image pull failed", image = reference.short(), error = e);
            Err((if matches!(e, ctrs_image::registry::Error::NotFound(_)) { 404 } else { 500 }, e.to_string()))
        }
        Err(e) => {
            crate::diag::warn!("image pull failed", image = reference.short(), error = e);
            let mut message = e.to_string();
            if let Some(why) = pull_hint(&e, &reference.registry, super::proxy::shown(&reference.registry).as_deref()) {
                message = format!("{why} ({message})");
            }
            Err((500, message))
        }
    }
}

/// Where a pull's layers go as they download: to the guest, which unpacks
/// each while the rest of it arrives (CTRS-191). `committed` holds each
/// stream whose blob passed its digest check, until its download's end hands
/// it to the unpacker.
struct GuestTee<'a> {
    engine: &'a Engine,
    committed: Arc<Mutex<HashMap<String, super::vmlink::CopyPortStream>>>,
}

impl ctrs_image::registry::LayerTee for GuestTee<'_> {
    fn open(&self, layer: &ctrs_image::Layer) -> Option<Box<dyn ctrs_image::registry::LayerSink>> {
        let stream = self.engine.stream_layer(&layer.digest, &layer.media_type, layer.size)?;
        Some(Box::new(GuestSink { stream, digest: layer.digest.clone(), left: layer.size, committed: self.committed.clone() }))
    }
}

/// One layer's bytes on their way to the guest; `left` is what the
/// manifest's size still allows.
struct GuestSink {
    stream: super::vmlink::CopyPortStream,
    digest: String,
    left: u64,
    committed: Arc<Mutex<HashMap<String, super::vmlink::CopyPortStream>>>,
}

impl ctrs_image::registry::LayerSink for GuestSink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.left = self.left.checked_sub(bytes.len() as u64).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the layer is larger than its manifest says"))?;
        io::Write::write_all(&mut self.stream.file, bytes)
    }

    fn verified(mut self: Box<Self>) {
        if self.left != 0 || io::Write::write_all(&mut self.stream.file, &[ctrs_proto::LAYER_COMMIT]).is_err() {
            return;
        }
        let GuestSink { stream, digest, committed, .. } = *self;
        committed.lock().unwrap_or_else(|e| e.into_inner()).insert(digest, stream);
    }
}

/// Layers a pull's downloads may have finished before its unpack takes
/// them; a download that finds it full waits.
const UNPACK_QUEUE: usize = 128;
/// How often Docker's pull progress looks at what is unpacking.
const EXTRACTING_TICK: Duration = Duration::from_millis(100);

/// What a pull shows of its layers, as Docker 29's containerd store shows
/// them: none when the manifest's content is all here, and none of the
/// leading layers it has, whose snapshots containerd's unpacker finds.
#[derive(Default)]
struct PullLayers {
    complete: bool,
    /// Whether every layer so far was here before the pull.
    leading: bool,
    media: HashMap<String, String>,
    hidden: std::collections::HashSet<String>,
    /// Layers the guest is unpacking, with when a tick first saw each.
    extracting: Vec<(String, Option<std::time::Instant>)>,
}

/// What a failed pull most likely means, in words that say what to fix: the
/// network, the proxy, a login or the registry's rate limit. None when the
/// error says it well enough itself.
fn pull_hint(e: &ctrs_image::registry::Error, registry: &str, proxy: Option<&str>) -> Option<String> {
    use ctrs_image::registry::Error;
    let name = if registry == "docker.io" || registry.ends_with(".docker.io") { "Docker Hub".to_owned() } else { registry.to_owned() };
    match e {
        Error::Http(m) | Error::Unreachable(m) | Error::TurnedAway(m) => {
            let m = m.to_ascii_lowercase();
            let refused = m.contains("refused") || m.contains("reset") || m.contains("unexpected eof") || m.contains("broken pipe");
            let timeout = m.contains("timeout") || m.contains("timed out");
            let lookup = ["lookup", "resolve", "dns", "not known", "host not found", "no address"].iter().any(|w| m.contains(w));
            Some(match proxy {
                Some(p) if m.contains("proxy authentication required") => format!("the proxy {p} asked for a login: put it in the proxy address, http://user:password@host:port"),
                Some(p) if refused => format!("the proxy {p} refused the connection or closed it: is it running?"),
                Some(p) if timeout => format!("no answer from the proxy {p}"),
                Some(p) if lookup => format!("couldn't look up the proxy {p}"),
                Some(p) => format!("couldn't reach {name} through the proxy {p}"),
                None if lookup => format!("couldn't look up {name}: check the network or DNS, or set a proxy in Settings → Network"),
                None if refused || timeout || m.contains("unreachable") => format!("couldn't reach {name}: check the network, or set a proxy in Settings → Network"),
                None => return None,
            })
        }
        Error::Status { status: 429, .. } => Some(format!("{name} limits how many pulls it serves: docker login raises the limit, or try again later")),
        Error::Status { status: 401 | 403, .. } => Some(format!("{name} asked for a login: docker login{}", if name == "Docker Hub" { String::new() } else { format!(" {registry}") })),
        Error::Status { status: 407, .. } => Some(match proxy {
            Some(p) => format!("the proxy {p} asked for a login: put it in the proxy address, http://user:password@host:port"),
            None => "a proxy asked for a login".to_owned(),
        }),
        _ => None,
    }
}

/// A binding's `HostPort`: none (any free port), one, or the range `a-b` that
/// `docker run -p a-b:80` sends, of which the container gets a free one.
fn host_ports(p: &str) -> Result<(u16, u16), Error> {
    let port = |n: &str| n.parse::<u16>().ok();
    match p.split_once('-') {
        None if p.is_empty() => Some((0, 0)),
        None => port(p).map(|n| (n, 0)),
        Some((first, last)) => port(first).zip(port(last)).filter(|(first, last)| 0 < *first && first <= last).map(|(first, last)| (first, if first == last { 0 } else { last })),
    }
    .ok_or_else(|| Error::BadRequest(format!("invalid host port {p}")))
}

/// `-p` (`HostConfig.PortBindings`) and `-P` (`PublishAllPorts`: every port
/// the image or `--expose` declares, on a free host port).
fn port_bindings(body: &Value, engine: &Engine, image: &ctrs_image::Image) -> Result<Vec<super::ports::Binding>, Error> {
    let parse = |key: &str| -> Result<(u16, String), Error> {
        let (port, proto) = key.split_once('/').unwrap_or((key, "tcp"));
        let port = port.parse().map_err(|_| Error::BadRequest(format!("invalid port {key}")))?;
        if proto != "tcp" && proto != "udp" {
            return Err(Error::BadRequest(format!("Ctrs forwards TCP and UDP ports, not {key}")));
        }
        Ok((port, proto.to_owned()))
    };
    let mut out = Vec::new();
    if let Some(map) = body["HostConfig"]["PortBindings"].as_object() {
        for (key, list) in map {
            let (container_port, proto) = parse(key)?;
            for b in list.as_array().into_iter().flatten() {
                let (host_port, host_port_end) = host_ports(b["HostPort"].as_str().unwrap_or(""))?;
                out.push(super::ports::Binding {
                    container_port,
                    proto: proto.clone(),
                    host_ip: b["HostIp"].as_str().unwrap_or("").to_owned(),
                    host_port,
                    host_port_end,
                });
            }
        }
    }
    if body["HostConfig"]["PublishAllPorts"].as_bool() == Some(true) {
        let mut exposed: Vec<String> = body["ExposedPorts"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        // The image's own EXPOSE lines live in its config blob.
        if let Ok(bytes) = engine.store.read_config(&image.config_digest)
            && let Ok(cfg) = serde_json::from_slice::<Value>(&bytes)
                && let Some(m) = cfg["config"]["ExposedPorts"].as_object() {
                    exposed.extend(m.keys().cloned());
                }
        for key in exposed {
            let Ok((container_port, proto)) = parse(&key) else { continue };
            if !out.iter().any(|b| b.container_port == container_port && b.proto == proto) {
                out.push(super::ports::Binding { container_port, proto, host_ip: String::new(), host_port: 0, host_port_end: 0 });
            }
        }
    }
    Ok(out)
}

/// The VM path containers mount to reach the Mac's SSH agent (Docker
/// Desktop's and OrbStack's name for it).
const SSH_AGENT_SOCK: &str = "/run/host-services/ssh-auth.sock";

/// A container's mounts, worked out at create time.
struct Mounts<'a> {
    /// For the guest: `source\ttarget\tflags`, and the kind's own fields
    /// after those (see `image_mount_line` and `volumes::guest_mount_fields`).
    guest: Vec<String>,
    /// Docker's `Mounts` for inspect.
    info: Vec<Value>,
    volumes: Vec<String>,
    anon: Vec<String>,
    /// Holds the layers of the images mounted until the container's record
    /// names them.
    layers: ctrs_image::Lease,
    /// Keeps the volumes until then too.
    claims: VolumeClaims<'a>,
}

/// Where the Mac's filesystem appears in the VM (virtiofs). On a Linux host
/// the agent sees the host's own paths.
#[cfg(target_os = "macos")]
const MAC_ROOT: &str = "/mnt/mac";
#[cfg(not(target_os = "macos"))]
const MAC_ROOT: &str = "";

/// Bind sources under these come from the Mac (Docker Desktop's default file
/// shares; /tmp and /var/folders are the Mac's links into /private). Any
/// other path is the VM's own, as on Docker Desktop and OrbStack: kind's
/// `-v /lib/modules:/lib/modules:ro` must not try to make /lib/modules on
/// the Mac's read-only root.
const MAC_SHARES: &[&str] = &["/Users", "/Volumes", "/private", "/tmp", "/var/folders"];

fn mac_shared(src: &str) -> bool {
    MAC_SHARES.iter().any(|s| src.strip_prefix(s).is_some_and(|rest| rest.is_empty() || rest.starts_with('/')))
}

/// A bind source that is the Mac's, as the path the Mac really keeps it at;
/// None for one that is the VM's own.
///
/// Links are followed here, on the Mac, as Docker follows a bind source's:
/// the guest sees the Mac under /mnt/mac, where a link to an absolute path
/// (/private/etc/localtime, a project folder linked from elsewhere) leads
/// nowhere. A path whose links leave the shares is left as given.
///
/// /etc is the Mac's link to /private/etc, and Compose files written for a
/// Linux host mount paths in it:
/// - /etc/passwd, /etc/os-release and the others in `hostetc::FILES` are
///   expected to be Linux's, so they are the ones Ctrs keeps; and /etc
///   itself is the folder of them.
/// - anything else the Mac has there (/etc/hosts, /etc/localtime) is the
///   Mac's.
/// - what the Mac lacks stays the VM's.
fn mac_source(src: &str) -> Option<String> {
    let real = std::fs::canonicalize(src).ok().and_then(|p| p.into_os_string().into_string().ok()).filter(|p| mac_shared(p));
    if mac_shared(src) {
        return Some(real.unwrap_or_else(|| src.to_owned()));
    }
    let kept = match src.strip_prefix("/etc/") {
        Some(name) if super::hostetc::FILES.contains(&name) => Some(super::hostetc::file(name)),
        None if src == "/etc" => Some(super::hostetc::all()),
        _ => None,
    };
    if let Some(kept) = kept {
        // Ctrs's data folder is in the person's home, which is shared. If
        // it cannot be written, the path is the VM's, as it was.
        return kept.ok().and_then(|p| p.into_os_string().into_string().ok()).filter(|p| mac_shared(p));
    }
    if src.strip_prefix("/etc").is_some_and(|rest| rest.is_empty() || rest.starts_with('/')) { real } else { None }
}

pub(super) fn shared_source(guest: &str) -> Option<&str> {
    guest.strip_prefix(MAC_ROOT).filter(|rest| !MAC_ROOT.is_empty() && rest.starts_with('/'))
}

/// Makes a bind's missing source at `path`, which the client gave as `given`.
/// A link to nowhere or a file on the way there fails, in moby's words.
pub(super) fn make_bind_source(path: &std::path::Path, given: &str) -> Result<(), Error> {
    std::fs::create_dir_all(path)
        .map_err(|e| Error::Io(io::Error::new(e.kind(), format!("error while creating mount source path '{given}': mkdir {given}: {}", crate::docker_client::errno_text(&e)))))?;
    // The place of a drive that is not mounted yet looks like this too.
    crate::diag::info!("made the missing folder of a mount", path = given);
    Ok(())
}

/// Where the engine host keeps a bind's source, for the daemon to look at:
/// the Mac's path under the shares, and on a Linux host the path itself.
pub(super) fn host_source(guest: &str) -> Option<&str> {
    if cfg!(target_os = "macos") { shared_source(guest) } else { Some(guest) }
}

/// Where the guest finds a host path given for a bind: the Mac's own under
/// the shares, else the VM's (on Linux, the host's).
fn guest_bind_source(src: &str) -> String {
    if !cfg!(target_os = "macos") {
        return src.to_owned();
    }
    mac_source(src).map_or_else(|| src.to_owned(), |real| format!("{MAC_ROOT}{real}"))
}

/// An NFS or CIFS server name as an address the guest kernel can use.
/// `host.docker.internal` is the Mac, as it is for containers.
fn resolve_server(host: &str) -> Option<String> {
    use std::net::ToSocketAddrs;
    if cfg!(target_os = "macos") && matches!(host, "host.docker.internal" | "host.ctrs.internal") {
        return Some(super::ports::HOST_ADDR.to_owned());
    }
    let addrs: Vec<std::net::SocketAddr> = (host, 0).to_socket_addrs().ok()?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).map(|a| a.ip().to_string())
}

fn merged_env(given: Vec<String>, proxy: Vec<String>, image: &[String]) -> Vec<String> {
    let key = |e: &str| e.split('=').next().unwrap_or_default().to_owned();
    let proxy = proxy.into_iter().filter(|p| !image.iter().any(|i| key(i) == key(p)));
    let mut env = given;
    for e in proxy.chain(image.iter().cloned()) {
        if !env.iter().any(|x| key(x) == key(&e)) {
            env.push(e);
        }
    }
    env
}

/// Bind propagation modes, as `-v` and `--mount` name them.
const PROPAGATIONS: [&str; 6] = ["rprivate", "private", "rshared", "shared", "rslave", "slave"];

/// A tab parts the fields of a mount as the guest is told of it. With one in
/// a path the container got another folder, at another place, and not
/// read-only when that was asked for.
fn no_tab(word: &str) -> Result<(), Error> {
    if word.contains('\t') {
        return Err(Error::BadRequest(format!("invalid mount {word:?}: ctrs can't mount a path that has a tab in it")));
    }
    Ok(())
}

/// `-v`, `--mount`, `--tmpfs`, `-v /path` and the image's VOLUME lines.
fn mounts<'a>(body: &Value, engine: &'a Engine, image: &ctrs_image::Image) -> Result<Mounts<'a>, Error> {
    let host = &body["HostConfig"];
    let mut out = Mounts { guest: Vec::new(), info: Vec::new(), volumes: Vec::new(), anon: Vec::new(), layers: engine.store.lease(), claims: engine.claim_volumes() };
    let check_target = |t: &str| -> Result<(), Error> {
        if !t.starts_with('/') {
            return Err(Error::BadRequest(format!("invalid mount target {t}: must be an absolute path")));
        }
        Ok(())
    };
    // One entry: kind is "bind" | "volume" | "tmpfs"; for binds `create_missing`
    // says whether a missing source directory is made (-v) or an error (--mount),
    // and `extra` holds the guest's bind flags (propagation, recursion, kind
    // of read-only); for a volume, `nocopy`, and `subpath` mounts only that
    // directory of it.
    let add = |kind: &str, src: &str, dst: &str, ro: bool, extra: &str, create_missing: bool, subpath: Option<&str>, out: &mut Mounts<'_>| -> Result<(), Error> {
        check_target(dst)?;
        [src, dst, extra].iter().try_for_each(|w| no_tab(w))?;
        let flag = |more: &str| {
            let mut f: Vec<&str> = more.split(',').filter(|x| !x.is_empty()).collect();
            if ro {
                f.push("ro");
            }
            f.join(",")
        };
        // The engine's own socket (Testcontainers' Ryuk, CI runners): the VM's
        // relay to this daemon on a Mac, or Ctrs's socket on a Linux host.
        let engine_sock = if kind == "bind" { super::binds::engine_socket(src) } else { None };
        let propagation = extra.split(',').find(|f| PROPAGATIONS.contains(f)).unwrap_or("rprivate");
        let bind_flags = |create: bool| [if create { "create" } else { "" }, extra].iter().filter(|f| !f.is_empty()).copied().collect::<Vec<_>>().join(",");
        match kind {
            "bind" if engine_sock.is_some() => {
                out.guest.push(format!("{}\t{dst}\t{}", engine_sock.as_deref().unwrap_or_default(), flag(&bind_flags(false))));
                out.info.push(json!({"Type": "bind", "Source": src, "Destination": dst, "Mode": "", "RW": !ro, "Propagation": propagation}));
            }
            "bind" if src == SSH_AGENT_SOCK => {
                out.guest.push(format!("{src}\t{dst}\t{}", flag(&bind_flags(false))));
                out.info.push(json!({"Type": "bind", "Source": src, "Destination": dst, "Mode": "", "RW": !ro, "Propagation": propagation}));
            }
            "bind" => {
                if !src.starts_with('/') {
                    return Err(Error::BadRequest(format!("invalid mount source {src}: must be an absolute path")));
                }
                // Where the source is on this machine: itself, or on a Mac
                // the path it leads to (a file Ctrs keeps for /etc/passwd).
                let here = if cfg!(target_os = "macos") { mac_source(src) } else { Some(src.to_owned()) };
                let Some(here) = here else {
                    // The guest makes a missing source itself, as Docker does on Linux.
                    out.guest.push(format!("{src}\t{dst}\t{}", flag(&bind_flags(create_missing))));
                    out.info.push(json!({"Type": "bind", "Source": src, "Destination": dst, "Mode": "", "RW": !ro, "Propagation": propagation}));
                    return Ok(());
                };
                let p = std::path::Path::new(&here);
                if !p.exists() {
                    if !create_missing {
                        return Err(Error::BadRequest(format!("invalid mount config for type \"bind\": bind source path does not exist: {src}")));
                    }
                    make_bind_source(p, src)?;
                }
                // After a missing source was made, so its links are followed too.
                // Each start makes it again.
                out.guest.push(format!("{}\t{dst}\t{}", guest_bind_source(src), flag(&bind_flags(create_missing))));
                out.info.push(json!({"Type": "bind", "Source": src, "Destination": dst, "Mode": "", "RW": !ro, "Propagation": propagation}));
            }
            "volume" => {
                let (name, anonymous) = if src.is_empty() { (super::engine::random_hex(32), true) } else { (src.to_owned(), false) };
                let labels = if anonymous { json!({super::volumes::ANONYMOUS_LABEL: ""}) } else { Value::Null };
                out.claims.claim(&name);
                let v = engine.volume_ensure(&name, labels, anonymous)?;
                if anonymous {
                    out.claims.made(&name);
                }
                let path = super::volumes::guest_path(&name);
                let copy = if extra.split(',').any(|f| f == "nocopy") || subpath.is_some() { "create" } else { "create,copyup" };
                // A volume with driver options (`type=nfs`, `o=bind` …) is
                // mounted at its path by the guest at start, then bound in.
                let mut vol = super::volumes::guest_mount_fields(v.options.as_ref(), guest_bind_source, resolve_server);
                if let Some(sub) = subpath {
                    if vol.is_empty() {
                        vol.push_str("\t\t\t\t");
                    }
                    vol.push('\t');
                    vol.push_str(sub);
                }
                out.guest.push(format!("{path}\t{dst}\t{}{vol}", flag(copy)));
                out.info.push(json!({"Type": "volume", "Name": name, "Source": path, "Destination": dst, "Driver": "local", "Mode": "z", "RW": !ro, "Propagation": ""}));
                if anonymous {
                    out.anon.push(name);
                } else {
                    out.volumes.push(name);
                }
            }
            "tmpfs" => {
                // Docker's tmpfs defaults; the options given come after, so
                // `exec` or `suid` there wins.
                out.guest.push(format!("tmpfs\t{dst}\t{}", flag(&format!("tmpfs,noexec,nosuid,nodev,{extra}"))));
                out.info.push(json!({"Type": "tmpfs", "Source": "", "Destination": dst, "Mode": "", "RW": !ro, "Propagation": ""}));
            }
            other => return Err(Error::BadRequest(format!("Ctrs does not support {other} mounts"))),
        }
        Ok(())
    };
    // Where a mount asked for goes, once: never at the root, and nothing
    // may be there already. `add` refuses one that is no absolute path.
    const AT_ROOT: &str = "invalid specification: destination can't be '/'";
    let tmpfs: Vec<String> = host["Tmpfs"].as_object().map(|m| m.keys().map(|t| super::changes::clean_path(t)).collect()).unwrap_or_default();
    if tmpfs.iter().any(|t| t == "/") {
        return Err(Error::BadRequest(AT_ROOT.into()));
    }
    let mut taken: Vec<String> = Vec::new();
    let mut place = |dst: &str, root: &dyn Fn(&str) -> String, beside: &[String]| -> Result<String, Error> {
        if !dst.starts_with('/') {
            return Ok(dst.to_owned());
        }
        let dst = super::changes::clean_path(dst);
        if dst == "/" {
            return Err(Error::BadRequest(root(AT_ROOT)));
        }
        if taken.contains(&dst) || beside.contains(&dst) {
            return Err(Error::BadRequest(format!("Duplicate mount point: {dst}")));
        }
        taken.push(dst.clone());
        Ok(dst)
    };
    let volume_driver = host["VolumeDriver"].as_str().unwrap_or("");
    for b in strings(&host["Binds"]).unwrap_or_default() {
        let (src, dst, opts) = super::binds::split(&b)?;
        let kind = if src.starts_with('/') { "bind" } else { "volume" };
        let dst = place(&dst, &|why| format!("invalid volume specification: '{b}': invalid mount config for type {kind:?}: {why}"), &tmpfs)?;
        let (src, dst, opts) = (src.as_str(), dst.as_str(), opts.as_str());
        let modes: Vec<&str> = opts.split(',').filter(|o| !o.is_empty()).collect();
        let valid = modes.iter().all(|o| matches!(*o, "rw" | "ro" | "z" | "Z" | "nocopy" | "consistent" | "cached" | "delegated") || PROPAGATIONS.contains(o))
            && modes.iter().filter(|o| matches!(**o, "rw" | "ro")).count() <= 1
            && modes.iter().filter(|o| PROPAGATIONS.contains(o)).count() <= 1;
        if !valid {
            return Err(Error::BadRequest(format!("invalid mode: {opts}")));
        }
        let ro = modes.contains(&"ro");
        if kind == "volume" && !matches!(volume_driver, "" | "local") && engine.volume_get(src).is_none() {
            return Err(Error::NotFound(format!("create {src}: error looking up volume plugin {volume_driver}: plugin \"{volume_driver}\" not found")));
        }
        let extra = match kind {
            "volume" if modes.contains(&"nocopy") => "nocopy",
            "bind" => modes.iter().find(|o| PROPAGATIONS.contains(o)).copied().unwrap_or(""),
            _ => "",
        };
        add(kind, src, dst, ro, extra, true, None, &mut out)?;
        if !opts.is_empty() {
            show_mode(&mut out, opts);
        }
    }
    for m in host["Mounts"].as_array().into_iter().flatten() {
        let kind = m["Type"].as_str().unwrap_or("bind");
        let src = m["Source"].as_str().unwrap_or("");
        let src = src.to_owned();
        let src = src.as_str();
        let dst = place(m["Target"].as_str().unwrap_or(""), &|why| format!("invalid mount config for type {kind:?}: {why}"), &[])?;
        let dst = dst.as_str();
        let ro = m["ReadOnly"].as_bool().unwrap_or(false);
        for (options, owner) in [("BindOptions", "bind"), ("VolumeOptions", "volume"), ("ImageOptions", "image"), ("TmpfsOptions", "tmpfs")] {
            if !m[options].is_null() && kind != owner && matches!(kind, "bind" | "volume" | "image" | "tmpfs") {
                return Err(Error::BadRequest(format!("{options} must not be specified on mount type {kind:?}")));
            }
        }
        // Another image's filesystem, read-only; it has no driver mount of
        // its own to make at the source, and no volume to create.
        if kind == "image" {
            image_mount(engine, m, &mut out)?;
            continue;
        }
        let invalid = |why: String| Error::BadRequest(format!("invalid mount config for type {kind:?}: {why}"));
        let extra = match kind {
            "bind" => {
                let b = &m["BindOptions"];
                let mut f = Vec::new();
                match b["Propagation"].as_str().unwrap_or("") {
                    "" => {}
                    p if PROPAGATIONS.contains(&p) => f.push(p),
                    p => return Err(invalid(format!("invalid propagation mode: {p}"))),
                }
                let set = |k: &str| b[k].as_bool() == Some(true);
                if set("NonRecursive") {
                    f.push("nonrec");
                }
                if ro && set("ReadOnlyNonRecursive") {
                    f.push("ro-nonrec");
                } else if ro && set("ReadOnlyForceRecursive") {
                    f.push("ro-rec");
                }
                if set("CreateMountpoint") {
                    f.push("create");
                }
                f.join(",")
            }
            "volume" => {
                let v = &m["VolumeOptions"];
                let mut f = Vec::new();
                if v["NoCopy"].as_bool() == Some(true) {
                    f.push("nocopy".to_owned());
                }
                if let Some(sub) = v["Subpath"].as_str().filter(|s| !s.is_empty())
                    && (sub.starts_with('/') || sub.split('/').any(|c| c == "..") || sub.contains(['\t', '\n']))
                {
                    return Err(invalid("subpath must be a relative path within the volume".into()));
                }
                f.join(",")
            }
            "tmpfs" if !src.is_empty() => return Err(invalid("field Source must not be specified".into())),
            "tmpfs" => {
                let mut o = Vec::new();
                if let Some(size) = m["TmpfsOptions"]["SizeBytes"].as_u64() {
                    o.push(format!("size={size}"));
                }
                if let Some(mode) = m["TmpfsOptions"]["Mode"].as_u64() {
                    o.push(format!("mode={mode:o}"));
                }
                // API 1.46+: `[["exec"]]`; Docker takes no other option here.
                for kv in m["TmpfsOptions"]["Options"].as_array().into_iter().flatten() {
                    let kv: Vec<&str> = kv.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                    match kv.as_slice() {
                        [] => {}
                        [flag @ ("exec" | "noexec")] => o.push((*flag).to_owned()),
                        [name, ..] => return Err(invalid(format!("invalid option: {name}"))),
                    }
                }
                o.join(",")
            }
            _ => String::new(),
        };
        // `--mount type=volume,volume-label=…,volume-opt=…` creates the
        // volume with those labels and options when it does not exist yet,
        // as Docker does.
        let volume_options = &m["VolumeOptions"];
        if kind == "volume" && !src.is_empty() && engine.volume_get(src).is_none() && volume_options.is_object() {
            let driver_opts = &volume_options["DriverConfig"];
            match driver_opts["Name"].as_str().unwrap_or("") {
                "" | "local" => {}
                d => return Err(no_volume_plugin(src, d)),
            }
            let options = super::volumes::local_options(&driver_opts["Options"]).map_err(Error::BadRequest)?;
            out.claims.claim(src);
            engine.volume_ensure_with(src, volume_options["Labels"].clone(), options)?;
        }
        let create = extra.split(',').any(|f| f == "create");
        let extra = extra.split(',').filter(|f| *f != "create").collect::<Vec<_>>().join(",");
        let subpath = m["VolumeOptions"]["Subpath"].as_str().filter(|s| kind == "volume" && !s.is_empty());
        add(kind, src, dst, ro, &extra, create, subpath, &mut out)?;
    }
    if let Some(map) = host["Tmpfs"].as_object() {
        for (dst, opts) in map {
            // `--tmpfs /x:noexec,size=64m`: flags and options alike.
            let opts = opts.as_str().unwrap_or("").split(',').filter(|o| !o.is_empty() && *o != "tmpfs").collect::<Vec<_>>().join(",");
            let dst = if dst.starts_with('/') { super::changes::clean_path(dst) } else { dst.clone() };
            add("tmpfs", "", &dst, false, &opts, false, None, &mut out)?;
        }
    }
    // `--volumes-from`: the other container's binds and volumes where this
    // one mounts nothing itself, read-only with `:ro` (`:rw` keeps theirs).
    for from in strings(&host["VolumesFrom"]).unwrap_or_default() {
        let (name, mode) = from.split_once(':').unwrap_or((&from, ""));
        let modes: Vec<&str> = mode.split(',').filter(|m| !m.is_empty()).collect();
        let several = |of: &[&str]| modes.iter().filter(|m| of.contains(m)).count() > 1;
        if !modes.iter().all(|m| matches!(*m, "rw" | "ro" | "z" | "Z" | "consistent" | "cached" | "delegated")) || several(&["rw", "ro"]) || several(&["z", "Z"]) {
            return Err(Error::BadRequest(format!("invalid mode: {mode}")));
        }
        let ro = modes.contains(&"ro");
        let id = engine.resolve(name).map_err(invalid_reference)?;
        let (guest, info, named, anonymous) = engine.with(&id, |c| (c.spec.mounts.clone(), c.spec.mount_info.clone(), c.spec.volumes.clone(), c.spec.anon_volumes.clone()))?;
        for v in named.iter().chain(&anonymous) {
            out.claims.claim(v);
        }
        // Its removal, which takes its volumes, has its record go first.
        engine.with(&id, |_| ())?;
        for (line, mut i) in guest.into_iter().zip(info) {
            let dst = i["Destination"].as_str().unwrap_or("").trim_end_matches('/').to_owned();
            let taken = out.info.iter().any(|o| o["Destination"].as_str().map(|d| d.trim_end_matches('/')) == Some(dst.as_str()));
            if i["Type"] == "tmpfs" || taken {
                continue;
            }
            // As in moby's copy of it.
            i["Mode"] = "".into();
            let mut fields: Vec<String> = line.split('\t').map(str::to_owned).collect();
            if ro && fields.len() > 2 && !fields[2].split(',').any(|f| f == "ro") {
                fields[2] = if fields[2].is_empty() { "ro".to_owned() } else { format!("{},ro", fields[2]) };
                i["RW"] = false.into();
            }
            out.guest.push(fields.join("\t"));
            out.info.push(i);
        }
        // In use while this container exists. An anonymous one goes with the
        // last of its containers that `rm -v` or `--rm` removes.
        let mounted = |v: &String| out.info.iter().any(|i| i["Type"] == "volume" && i["Name"] == v.as_str());
        out.volumes.extend(named.into_iter().filter(mounted));
        out.anon.extend(anonymous.into_iter().filter(mounted));
    }
    // `-v /path` (no source) arrives in `Volumes`; the image's VOLUME lines
    // are in its config. Each becomes an anonymous volume, unless something
    // else is already mounted there.
    let mut anonymous: Vec<String> = body["Volumes"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    if let Ok(bytes) = engine.store.read_config(&image.config_digest)
        && let Ok(cfg) = serde_json::from_slice::<Value>(&bytes)
            && let Some(m) = cfg["config"]["Volumes"].as_object() {
                anonymous.extend(m.keys().cloned());
            }
    for dst in anonymous {
        let taken = out.info.iter().any(|i| i["Destination"].as_str().map(|d| d.trim_end_matches('/')) == Some(dst.trim_end_matches('/')));
        if !taken {
            add("volume", "", &dst, false, "", false, None, &mut out)?;
            show_mode(&mut out, "");
        }
    }
    Ok(out)
}

/// The mode inspect shows of the mount added last.
fn show_mode(out: &mut Mounts<'_>, mode: &str) {
    if let Some(added) = out.info.last_mut() {
        added["Mode"] = mode.into();
    }
}

/// Where the guest stacks a read-only overlay of an image's unpacked
/// layers for `--mount type=image`: one per image, shared by every
/// container that mounts it, in the agent's tmpfs.
fn image_mount_path(config_digest: &str) -> String {
    let hex: String = config_digest.rsplit(':').next().unwrap_or_default().chars().filter(char::is_ascii_alphanumeric).collect();
    format!("/run/ctrs/image-mounts/{hex}")
}

/// The guest's line for an image mount: where the agent stacks the image's
/// layers read-only, the target, the `image` flag with `ro`, the image's
/// layer digests as the image lists them (`,` between) and, in the field after, the
/// subpath of the image to mount instead of all of it.
fn image_mount_line(path: &str, target: &str, layers: &[ctrs_image::Layer], subpath: Option<&str>) -> String {
    let digests: Vec<&str> = layers.iter().map(|l| l.digest.as_str()).collect();
    let mut line = format!("{path}\t{target}\tro,image\t{}", digests.join(","));
    if let Some(sub) = subpath {
        line.push('\t');
        line.push_str(sub);
    }
    line
}

/// The layer digests of one of the guest's image mount lines;
/// None for any other mount.
pub(super) fn image_mount_layers(line: &str) -> Option<impl Iterator<Item = &str>> {
    let mut fields = line.split('\t');
    let image = fields.nth(2).is_some_and(|flags| flags.split(',').any(|f| f == "image"));
    image.then(|| fields.next().unwrap_or_default().split(',').filter(|d| !d.is_empty()))
}

/// `--mount type=image` (API 1.48): another image's filesystem at the
/// target, read-only (moby `daemon/volumes.go`, `api/types/mount`). Docker
/// gets the image from its store alone (no pull) and makes a read-only
/// layer from it at create, so the guest has its layers before the start.
fn image_mount(engine: &Engine, m: &Value, out: &mut Mounts<'_>) -> Result<(), Error> {
    let invalid = |why: &str| Error::BadRequest(format!("invalid mount config for type \"image\": {why}"));
    let (source, target) = (m["Source"].as_str().unwrap_or(""), m["Target"].as_str().unwrap_or(""));
    if target.is_empty() {
        return Err(invalid("field Target must not be empty"));
    }
    if target == "/" {
        return Err(invalid("invalid specification: destination can't be '/'"));
    }
    if !target.starts_with('/') {
        return Err(invalid(&format!("invalid mount path: '{target}' mount path must be absolute")));
    }
    no_tab(target)?;
    if source.is_empty() {
        return Err(invalid("field Source must not be empty"));
    }
    // Docker's check is filepath.IsLocal: no absolute path, no `..`.
    let subpath = m["ImageOptions"]["Subpath"].as_str().filter(|s| !s.is_empty());
    if let Some(sub) = subpath && (sub.starts_with('/') || sub.split('/').any(|c| c == "..") || sub.contains(['\t', '\n'])) {
        return Err(invalid("subpath must be a relative path within the volume"));
    }
    let image = find_image(engine, source)?;
    super::engine::few_enough_layers(&image)?;
    for l in &image.layers {
        out.layers.hold(&l.digest);
    }
    engine.unpack(&image).map_err(Error::Io)?;
    let path = image_mount_path(&image.config_digest);
    out.guest.push(image_mount_line(&path, target, &image.layers, subpath));
    out.info.push(json!({
        "Type": "image", "Name": source, "Source": path, "Destination": target,
        "Driver": "", "Mode": "", "RW": false, "Propagation": "rprivate",
    }));
    Ok(())
}

fn volume_json(v: &super::volumes::Volume) -> Value {
    json!({
        "Name": v.name,
        "Driver": "local",
        "Mountpoint": super::volumes::guest_path(&v.name),
        "CreatedAt": time::rfc3339(std::time::UNIX_EPOCH + Duration::from_nanos(v.created_ns)),
        "Labels": if v.labels.is_object() { v.labels.clone() } else { Value::Null },
        "Scope": "local",
        "Options": v.options,
    })
}

/// Cluster volumes (`ClusterVolumeSpec`, API 1.42) are Swarm's, and this
/// engine is never a swarm manager.
/// moby's answer for a volume driver that is not `local`: Docker looks it
/// up as a plugin, and ctrs has none.
fn no_volume_plugin(name: &str, driver: &str) -> Error {
    Error::NotFound(format!("create {name}: error looking up volume plugin {driver}: plugin \"{driver}\" not found"))
}

const NOT_A_SWARM_MANAGER: &str = "This node is not a swarm manager. Use \"docker swarm init\" or \"docker swarm join\" to connect this node to swarm and try again.";

pub(super) fn volume_create(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let body: Value = request::read(req, &request::VOLUME_CREATE)?;
    if !body["ClusterVolumeSpec"].is_null() && req.api_at_least("1.42") {
        return Err(Error::Unavailable(NOT_A_SWARM_MANAGER.into()));
    }
    let mut labels = body["Labels"].clone();
    let name = match body["Name"].as_str().unwrap_or("") {
        "" => {
            // An anonymous one, which a prune takes.
            if !labels.is_object() {
                labels = json!({});
            }
            labels[super::volumes::ANONYMOUS_LABEL] = "".into();
            super::engine::random_hex(32)
        }
        n => n.to_owned(),
    };
    match body["Driver"].as_str().unwrap_or("local") {
        "" | "local" => {}
        d => return Err(no_volume_plugin(&name, d)),
    }
    let options = super::volumes::local_options(&body["DriverOpts"]).map_err(|e| Error::BadRequest(format!("create {name}: {e}")))?;
    let v = engine.volume_ensure_with(&name, labels, options)?;
    Ok(volume_json(&v))
}

/// Docker's default prune: anonymous volumes no container uses.
/// `all=true` takes named ones too. One with driver options stays in either
/// case: its data is elsewhere, and only this says where.
pub(super) fn volume_prune(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let f = filters(req, &["label", "label!", "all"])?;
    // Go's ParseBool, for this filter alone.
    let all = match f.values("all") {
        None => false,
        Some([v]) if matches!(v.as_str(), "1" | "t" | "T" | "true" | "TRUE" | "True") => true,
        Some([v]) if matches!(v.as_str(), "0" | "f" | "F" | "false" | "FALSE" | "False") => false,
        Some([v]) => return Err(Error::BadRequest(format!("invalid filter 'all': strconv.ParseBool: parsing \"{v}\": invalid syntax"))),
        Some(v) => return Err(Error::BadRequest(format!("invalid filter 'all=[{}]': only one value is expected", v.join(" ")))),
    };
    engine.can_prune("volumes")?;
    let unused: Vec<String> = engine
        .volume_list()
        .into_iter()
        .filter(|v| all || v.anonymous || !v.labels[super::volumes::ANONYMOUS_LABEL].is_null())
        .filter(|v| v.options.as_ref().is_none_or(|o| o.is_empty()))
        .filter(|v| f.labels(&v.labels) && engine.volume_users(&v.name).is_empty())
        .map(|v| v.name)
        .collect();
    let sizes = if unused.is_empty() { None } else { engine.volume_sizes() };
    // A container may have come to one meanwhile: it stays, and is not named.
    let deleted = engine.volumes_delete(&unused);
    engine.wait_deleted(&deleted);
    let reclaimed: u64 = deleted.iter().filter_map(|name| sizes.as_ref()?.get(name)).sum();
    engine.emit_prune("volume", reclaimed);
    Ok(json!({"VolumesDeleted": deleted, "SpaceReclaimed": reclaimed}))
}

fn volumes(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let f = filters(req, &["name", "label", "label!", "dangling", "driver"])?;
    let dangling = f.bool("dangling").map_err(Error::BadRequest)?;
    let list: Vec<Value> = engine
        .volume_list()
        .iter()
        .filter(|v| {
            f.name(&v.name)
                && f.labels(&v.labels)
                && f.any("driver", |d| d == "local")
                && dangling.is_none_or(|d| d == engine.volume_users(&v.name).is_empty())
        })
        .map(volume_json)
        .collect();
    Ok(json!({"Volumes": list, "Warnings": []}))
}

/// What inspect shows of a create request and its image's config as
/// given, merged as Docker merges them at create (moby `daemon/commit.go`
/// `merge`), with the image's manifest descriptor as it is now.
fn declared(body: &Value, image_cfg: &Value, image_manifest: Option<Value>) -> Declared {
    let host = &body["HostConfig"];
    let keys = |v: &Value| v.as_object().into_iter().flat_map(|m| m.keys().cloned()).collect::<Vec<_>>();
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    let port_bindings = host["PortBindings"].as_object().into_iter().flatten().map(|(port, list)| {
        let bindings = list.as_array().into_iter().flatten().map(|b| HostPort { host_ip: text(&b["HostIp"]), host_port: text(&b["HostPort"]) }).collect();
        (port.clone(), bindings)
    });
    Declared {
        port_bindings: port_bindings.collect(),
        publish_all_ports: host["PublishAllPorts"].as_bool().unwrap_or(false),
        exposed_ports: keys(&body["ExposedPorts"]).into_iter().chain(keys(&image_cfg["config"]["ExposedPorts"])).collect(),
        volumes: keys(&body["Volumes"]).into_iter().chain(keys(&image_cfg["config"]["Volumes"])).collect(),
        tmpfs: host["Tmpfs"].as_object().into_iter().flatten().map(|(dst, opts)| (dst.clone(), text(opts))).collect(),
        stop_signal: [&body["StopSignal"], &image_cfg["config"]["StopSignal"]].into_iter().filter_map(Value::as_str).find(|s| !s.is_empty()).unwrap_or_default().to_owned(),
        binds: host["Binds"].is_array().then(|| strings(&host["Binds"]).unwrap_or_default()),
        volumes_from: host["VolumesFrom"].is_array().then(|| strings(&host["VolumesFrom"]).unwrap_or_default()),
        mounts: host["Mounts"].as_array().into_iter().flatten().map(said).collect(),
        annotations: host["Annotations"].as_object().into_iter().flatten().map(|(k, v)| (k.clone(), text(v))).collect(),
        container_id_file: text(&host["ContainerIDFile"]),
        image_target: None,
        image_manifest,
    }
}

/// A mount as given, without the fields that say nothing, which moby leaves
/// out; an empty group of options stays.
fn said(mount: &Value) -> Value {
    let Some(fields) = mount.as_object() else { return mount.clone() };
    let says = |v: &Value| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() != Some(0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
    };
    fields.iter().map(|(k, v)| (k.clone(), if matches!(k.as_str(), "Labels" | "Options") { v.clone() } else { said(v) })).filter(|(_, v)| says(v)).collect()
}

/// What is published right now, and the ports that are only exposed:
/// Docker's `Ports` list for `ps`.
fn ports_list(c: &Container) -> Value {
    let published = c.forwards.iter().flat_map(|fw| &fw.bound).map(|(b, ip, port)| json!({"IP": ip, "PrivatePort": b.container_port, "PublicPort": port, "Type": b.proto}));
    let exposed = only_exposed(c).into_iter().map(|(port, proto)| json!({"PrivatePort": port, "Type": proto}));
    Value::Array(published.chain(exposed).collect())
}

/// The ports that a running container on a bridge network exposes and
/// doesn't publish. A proxy such as Traefik finds a service's port here.
fn only_exposed(c: &Container) -> std::collections::BTreeSet<(u16, String)> {
    if c.status != Status::Running || c.endpoints.values().all(|e| e.mac.is_empty()) {
        return Default::default();
    }
    let declared = &c.spec.declared;
    let ports = declared.exposed_ports.iter().chain(declared.port_bindings.keys()).filter_map(|given| {
        let (port, proto) = given.split_once('/').unwrap_or((given, "tcp"));
        Some((port.parse().ok()?, proto.to_ascii_lowercase()))
    });
    let bound = c.forwards.iter().flat_map(|fw| &fw.bound).map(|(b, _, _)| (b.container_port, b.proto.as_str())).collect::<Vec<_>>();
    ports.filter(|(port, proto)| !bound.contains(&(*port, proto.as_str()))).collect()
}

/// Docker's `NetworkSettings.Ports` map for inspect and `docker port`.
fn ports_map(c: &Container) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(fw) = &c.forwards {
        for (b, ip, port) in &fw.bound {
            let key = format!("{}/{}", b.container_port, b.proto);
            let entry = m.entry(key).or_insert_with(|| json!([]));
            if let Some(a) = entry.as_array_mut() {
                a.push(json!({"HostIp": ip, "HostPort": port.to_string()}));
            }
        }
    }
    m.extend(only_exposed(c).into_iter().map(|(port, proto)| (format!("{port}/{proto}"), Value::Null)));
    Value::Object(m)
}

/// `[rows, cols]`, as Docker sends `ConsoleSize`; zeros mean unknown.
fn console_size(v: &Value) -> Option<(u16, u16)> {
    let a = v.as_array()?;
    let (h, w) = (a.first()?.as_u64()? as u16, a.get(1)?.as_u64()? as u16);
    (h > 0 && w > 0).then_some((h, w))
}

fn strings(v: &Value) -> Option<Vec<String>> {
    match v {
        Value::Array(a) => Some(a.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect()),
        Value::String(s) => Some(vec![s.clone()]),
        _ => None,
    }
}

/// Docker's create-time merge of the request's Entrypoint and Cmd with the
/// image's (moby `daemon/commit.go: merge`): a missing or empty Entrypoint
/// takes the image's; a missing or empty Cmd takes the image's too, unless
/// an Entrypoint was given — an explicit Entrypoint drops the image's Cmd
/// (an explicit empty Entrypoint resets the image's Entrypoint instead).
/// `--entrypoint ''` is `[""]`, which is none in the end.
fn merge_entry_cmd(entry: Option<Vec<String>>, cmd: Option<Vec<String>>, image_entry: &[String], image_cmd: &[String]) -> (Vec<String>, Vec<String>) {
    let cmd = if cmd.as_ref().is_none_or(Vec::is_empty) && entry.as_ref().is_none_or(Vec::is_empty) {
        Some(image_cmd.to_vec())
    } else {
        cmd
    };
    let entry = entry.unwrap_or_else(|| image_entry.to_vec());
    (if entry == [""] { Vec::new() } else { entry }, cmd.unwrap_or_default())
}

/// Capability names as Docker writes them (`NET_ADMIN`, `CAP_NET_ADMIN`, `ALL`).
const CAPS: [&str; 41] = [
    "CHOWN", "DAC_OVERRIDE", "DAC_READ_SEARCH", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID", "SETPCAP", "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE", "NET_BROADCAST", "NET_ADMIN", "NET_RAW", "IPC_LOCK", "IPC_OWNER", "SYS_MODULE", "SYS_RAWIO", "SYS_CHROOT",
    "SYS_PTRACE", "SYS_PACCT", "SYS_ADMIN", "SYS_BOOT", "SYS_NICE", "SYS_RESOURCE", "SYS_TIME", "SYS_TTY_CONFIG", "MKNOD", "LEASE",
    "AUDIT_WRITE", "AUDIT_CONTROL", "SETFCAP", "MAC_OVERRIDE", "MAC_ADMIN", "SYSLOG", "WAKE_ALARM", "BLOCK_SUSPEND", "AUDIT_READ",
    "PERFMON", "BPF", "CHECKPOINT_RESTORE",
];

/// Docker's default set: what a container keeps without `--cap-add`.
const DEFAULT_CAPS: [&str; 14] =
    ["CHOWN", "DAC_OVERRIDE", "FOWNER", "FSETID", "KILL", "SETGID", "SETUID", "SETPCAP", "NET_BIND_SERVICE", "NET_RAW", "SYS_CHROOT", "MKNOD", "AUDIT_WRITE", "SETFCAP"];

/// The capabilities a `caps` mask keeps, as Docker names them (`CAP_CHOWN`).
pub(super) fn cap_names(mask: u64) -> Vec<String> {
    let kept = |i: usize| match mask {
        0 => DEFAULT_CAPS.contains(&CAPS[i]),
        m => m & (1 << i) != 0,
    };
    (0..CAPS.len()).filter(|i| kept(*i)).map(|i| format!("CAP_{}", CAPS[i])).collect()
}

/// `--cap-add`/`--cap-drop` as a mask; 0 when they change nothing.
fn caps_from(host: &Value) -> Result<u64, Error> {
    let add = strings(&host["CapAdd"]).unwrap_or_default();
    let drop = strings(&host["CapDrop"]).unwrap_or_default();
    if add.is_empty() && drop.is_empty() {
        return Ok(0);
    }
    let bit = |name: &str| -> Result<u64, Error> {
        let n = name.trim().to_ascii_uppercase();
        let n = n.strip_prefix("CAP_").unwrap_or(&n);
        if n == "ALL" {
            return Ok((1u64 << CAPS.len()) - 1);
        }
        CAPS.iter().position(|c| *c == n).map(|i| 1u64 << i).ok_or_else(|| Error::BadRequest(format!("unknown capability: {name:?}")))
    };
    let all = bit("ALL")?;
    let mut mask = DEFAULT_CAPS.iter().map(|c| bit(c)).sum::<Result<u64, Error>>()?;
    let mut dropped = 0;
    for d in &drop {
        let d = bit(d)?;
        mask &= !d;
        // `ALL` in both adds all, as in moby's TweakCapabilities.
        dropped |= if d == all { 0 } else { d };
    }
    for a in &add {
        // `ALL` is all but those named in the drop.
        mask |= match bit(a)? {
            a if a == all => all & !dropped,
            a => a,
        };
    }
    // Dropping everything still has to be told apart from "default".
    Ok(if mask == 0 { 1u64 << 63 } else { mask })
}

/// Docker's smallest memory limit and reservation.
const MIN_MEMORY: i64 = 6 << 20;

fn int(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap_or(0)
}

/// runc's conversion from cgroup v1 CPU shares (2–262144, default 1024) to
/// the v2 weight (1–10000, default 100): a quadratic in log2 that keeps
/// both ends and the default where they were.
fn cpu_weight(shares: u64) -> u32 {
    match shares {
        0 => 0,
        1..=2 => 1,
        262_144.. => 10_000,
        s => {
            let l = (s as f64).log2();
            let exponent = (l * l + 125.0 * l) / 612.0 - 7.0 / 34.0;
            10f64.powf(exponent).ceil() as u32
        }
    }
}

/// Docker's checks on the resource fields of a create body or an update
/// (`update`), in its order and words, and the warnings it gives for
/// settings this kernel cannot apply.
fn check_resources(h: &Value, update: bool, cpus: usize, warnings: &mut Vec<String>) -> Result<(), Error> {
    let bad = |m: String| Err(Error::BadRequest(m));
    let (memory, swap, reservation) = (int(h, "Memory"), int(h, "MemorySwap"), int(h, "MemoryReservation"));
    if memory != 0 && memory < MIN_MEMORY {
        return bad("Minimum memory limit allowed is 6MB".into());
    }
    if memory > 0 && swap > 0 && swap < memory {
        return bad("Minimum memoryswap limit should be larger than memory limit, see usage".into());
    }
    if memory == 0 && swap > 0 && !update {
        return bad("You should always set the Memory limit when using Memoryswap limit, see usage".into());
    }
    if h["MemorySwappiness"].as_i64().is_some_and(|s| s != -1) {
        warnings.push("Your kernel does not support memory swappiness capabilities or the cgroup is not mounted. Memory swappiness discarded.".into());
    }
    if reservation > 0 && reservation < MIN_MEMORY {
        return bad("Minimum memory reservation allowed is 6MB".into());
    }
    if memory > 0 && reservation > 0 && memory < reservation {
        return bad("Minimum memory limit can not be less than memory reservation limit, see usage".into());
    }
    if h["OomKillDisable"].as_bool() == Some(true) {
        warnings.push("Your kernel does not support OomKillDisable. OomKillDisable discarded.".into());
    }
    let (nano, period, quota) = (int(h, "NanoCpus"), int(h, "CpuPeriod"), int(h, "CpuQuota"));
    if nano > 0 && period > 0 {
        return bad("Conflicting options: Nano CPUs and CPU Period cannot both be set".into());
    }
    if nano > 0 && quota > 0 {
        return bad("Conflicting options: Nano CPUs and CPU Quota cannot both be set".into());
    }
    if nano < 0 || nano > cpus as i64 * 1_000_000_000 {
        return bad(format!("range of CPUs is from 0.01 to {cpus}.00, as there are only {cpus} CPUs available"));
    }
    if period != 0 && !(1000..=1_000_000).contains(&period) {
        return bad("CPU cfs period can not be less than 1ms (i.e. 1000) or larger than 1s (i.e. 1000000)".into());
    }
    if quota > 0 && quota < 1000 {
        return bad("CPU cfs quota can not be less than 1ms (i.e. 1000)".into());
    }
    if int(h, "CpuPercent") > 0 {
        warnings.push("linux does not support CPU percent. Percent discarded.".into());
    }
    if int(h, "CpuRealtimePeriod") != 0 || int(h, "CpuRealtimeRuntime") != 0 {
        return bad("kernel does not support CPU real-time scheduler".into());
    }
    let available = ctrs_proto::CpuSet::first(cpus as u32);
    for (key, what) in [("CpusetCpus", "cpus"), ("CpusetMems", "mems")] {
        let list = h[key].as_str().unwrap_or("");
        match ctrs_proto::CpuSet::parse(list) {
            Err(ctrs_proto::CpuSetError::Format) => return bad(format!("Invalid value {list} for cpuset {what}: invalid format: {list}")),
            Err(ctrs_proto::CpuSetError::Range) => return bad(format!("Invalid value {list} for cpuset {what}: invalid range format: {list}")),
            Err(ctrs_proto::CpuSetError::TooLarge) if what == "mems" => return bad(format!("Invalid value {list} for cpuset mems: value out of range: {list}")),
            Ok(set) if what == "cpus" && !set.is_subset(&available) => {
                return bad(format!("Requested CPUs are not available - requested {list}, available: {}", available.list()));
            }
            Err(ctrs_proto::CpuSetError::TooLarge) => {
                return bad(format!("Requested CPUs are not available - requested {list}, available: {}", available.list()));
            }
            Ok(_) => {}
        }
    }
    let weight = int(h, "BlkioWeight");
    if weight > 0 && !(10..=1000).contains(&weight) {
        return bad("Range of blkio weight is from 10 to 1000".into());
    }
    if int(h, "IOMaximumBandwidth") != 0 {
        return bad("invalid option: QoS maximum bandwidth configuration is not supported on linux".into());
    }
    if int(h, "IOMaximumIOps") != 0 {
        return bad("invalid option: QoS maximum IOPs configuration is not supported on linux".into());
    }
    Ok(())
}

/// The limits a create body asks for, checked already by [`check_resources`].
fn limits_from(h: &Value) -> super::engine::Limits {
    let memory = int(h, "Memory").max(0) as u64;
    let mut l = super::engine::Limits {
        memory_max: memory,
        shm_size: h["ShmSize"].as_u64().unwrap_or(0),
        cpuset_cpus: h["CpusetCpus"].as_str().unwrap_or("").to_owned(),
        cpuset_mems: h["CpusetMems"].as_str().unwrap_or("").to_owned(),
        memory_reservation: int(h, "MemoryReservation").max(0) as u64,
        // Docker's default: as much swap as memory.
        memory_swap: match int(h, "MemorySwap") {
            0 if memory > 0 => 2 * memory as i64,
            s => s,
        },
        blkio_weight: int(h, "BlkioWeight") as u16,
        ..Default::default()
    };
    set_cpu(&mut l, int(h, "NanoCpus"), int(h, "CpuQuota"), int(h, "CpuPeriod"));
    if let Some(shares) = h["CpuShares"].as_u64().filter(|s| *s > 0) {
        l.cpu_shares = shares;
        l.cpu_weight = cpu_weight(shares);
    }
    if let Some(p) = h["PidsLimit"].as_i64().filter(|p| *p > 0) {
        l.pids_max = p as u32;
    }
    l
}

/// `--cpus` or `--cpu-quota`/`--cpu-period`, as given; nothing given
/// leaves them, and a negative quota is none, which is how an update takes
/// one away. Docker refuses both kinds together.
fn set_cpu(l: &mut super::engine::Limits, nano: i64, quota: i64, period: i64) {
    if nano > 0 {
        l.nano_cpus = nano as u64;
    }
    if quota != 0 {
        l.cpu_quota = quota.max(0) as u64;
    }
    if period > 0 {
        l.cpu_period = period as u32;
    }
}

/// moby's `validateRestartPolicy`, at create and update: a known policy,
/// a retry count only for `on-failure`, and never a negative one. An empty
/// name takes any count, as releases before 25.0 sent it.
pub(super) fn check_restart_policy(policy: &Value) -> Result<(), Error> {
    let retries = policy["MaximumRetryCount"].as_i64().unwrap_or(0);
    let refuse = |why: String| Err(Error::BadRequest(format!("invalid restart policy: {why}")));
    match policy["Name"].as_str().unwrap_or_default() {
        "no" | "always" | "unless-stopped" if retries < 0 => refuse("maximum retry count can only be used with 'on-failure' and cannot be negative".into()),
        "no" | "always" | "unless-stopped" if retries != 0 => refuse("maximum retry count can only be used with 'on-failure'".into()),
        "on-failure" if retries < 0 => refuse("maximum retry count cannot be negative".into()),
        "" | "no" | "always" | "unless-stopped" | "on-failure" => Ok(()),
        name => refuse(format!("unknown policy '{name}'; use one of 'no', 'always', 'on-failure', or 'unless-stopped'")),
    }
}

/// `docker update`: the body's resources over the container's, as Docker
/// merges them (0 and "" leave a setting as it is).
pub(super) fn update_limits(b: &Value, base: &super::engine::Limits, cpus: usize) -> Result<(super::engine::Limits, Vec<String>), Error> {
    let mut warnings = Vec::new();
    check_resources(b, true, cpus, &mut warnings)?;
    let conflict = |m: &str| Err(Error::Conflict(m.to_owned()));
    let (nano, quota, period) = (int(b, "NanoCpus"), int(b, "CpuQuota"), int(b, "CpuPeriod"));
    let base_quota = base.cpu_quota > 0;
    let base_period = base.cpu_period > 0;
    if nano > 0 && base_period {
        return conflict("Conflicting options: Nano CPUs cannot be updated as CPU Period has already been set");
    }
    if nano > 0 && base_quota {
        return conflict("Conflicting options: Nano CPUs cannot be updated as CPU Quota has already been set");
    }
    if period > 0 && base.nano_cpus > 0 {
        return conflict("Conflicting options: CPU Period cannot be updated as NanoCPUs has already been set");
    }
    if quota > 0 && base.nano_cpus > 0 {
        return conflict("Conflicting options: CPU Quota cannot be updated as NanoCPUs has already been set");
    }
    let mut l = base.clone();
    let weight = int(b, "BlkioWeight");
    if weight != 0 {
        l.blkio_weight = weight as u16;
    }
    if let Some(shares) = b["CpuShares"].as_u64().filter(|s| *s > 0) {
        l.cpu_shares = shares;
        l.cpu_weight = cpu_weight(shares);
    }
    set_cpu(&mut l, nano, quota, period);
    for (key, field) in [("CpusetCpus", &mut l.cpuset_cpus), ("CpusetMems", &mut l.cpuset_mems)] {
        if let Some(v) = b[key].as_str().filter(|v| !v.is_empty()) {
            *field = v.to_owned();
        }
    }
    let (memory, swap, reservation) = (int(b, "Memory"), int(b, "MemorySwap"), int(b, "MemoryReservation"));
    if memory != 0 {
        if memory > l.memory_swap && swap == 0 {
            return conflict("Memory limit should be smaller than already set memoryswap limit, update the memoryswap at the same time");
        }
        l.memory_max = memory as u64;
    }
    if swap != 0 {
        l.memory_swap = swap;
    }
    if reservation != 0 {
        l.memory_reservation = reservation as u64;
    }
    if let Some(p) = b["PidsLimit"].as_i64() {
        l.pids_max = p.max(0) as u32;
    }
    Ok((l, warnings))
}

/// `HostConfig.BlkioWeightDevice` and the four throttle lists, checked.
fn device_io_from(h: &Value) -> Result<Vec<super::engine::DeviceIo>, Error> {
    let mut out = Vec::new();
    for (field, value_key) in [
        ("BlkioWeightDevice", "Weight"),
        ("BlkioDeviceReadBps", "Rate"),
        ("BlkioDeviceWriteBps", "Rate"),
        ("BlkioDeviceReadIOps", "Rate"),
        ("BlkioDeviceWriteIOps", "Rate"),
    ] {
        for d in h[field].as_array().into_iter().flatten() {
            let path = d["Path"].as_str().unwrap_or("");
            if !path.starts_with('/') || path.contains(['\t', '\n']) {
                return Err(Error::BadRequest(format!("invalid device path for {field}: {path:?}")));
            }
            let value = d[value_key].as_u64().ok_or_else(|| Error::BadRequest(format!("invalid {value_key} for {field} {path}")))?;
            if field == "BlkioWeightDevice" && !(10..=1000).contains(&value) {
                return Err(Error::BadRequest(format!("invalid weight for device: {path}:{value}")));
            }
            out.push(super::engine::DeviceIo { field: field.to_owned(), path: path.to_owned(), value });
        }
    }
    Ok(out)
}

/// `HostConfig` fields that ask for something ctrs is not: another runtime,
/// Windows isolation, a storage quota. Docker's words where it refuses too.
fn check_platform_fields(h: &Value) -> Result<(), Error> {
    match h["Runtime"].as_str().unwrap_or("") {
        "" | "runc" | "io.containerd.runc.v2" | "ctrs" => {}
        r => return Err(Error::BadRequest(format!("unknown or invalid runtime name: {r}"))),
    }
    match h["Isolation"].as_str().unwrap_or("") {
        "" | "default" => {}
        i => return Err(Error::BadRequest(format!("invalid isolation ({i}): linux only supports 'default'"))),
    }
    if h["StorageOpt"].as_object().is_some_and(|o| !o.is_empty()) {
        return Err(Error::BadRequest("--storage-opt is not supported: ctrs keeps no per-container storage quota".into()));
    }
    let adj = int(h, "OomScoreAdj");
    if !(-1000..=1000).contains(&adj) {
        return Err(Error::BadRequest(format!("Invalid value {adj}, range for oom score adj is [-1000, 1000]")));
    }
    let parent = h["CgroupParent"].as_str().unwrap_or("");
    if parent.contains(['\t', '\n']) || parent.split('/').any(|c| c == "..") {
        return Err(Error::BadRequest(format!("invalid cgroup parent {parent:?}")));
    }
    Ok(())
}

pub(super) fn create(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let mut body: Value = request::read(req, &request::CONTAINER_CREATE)?;
    if !req.api_at_least("1.48") && body["HostConfig"]["Mounts"].as_array().into_iter().flatten().any(|m| m["Type"] == "image") {
        return Err(Error::BadRequest(r#"Mount type "Image" needs API v1.48 or newer"#.into()));
    }
    let volume_driver_warning = volume_driver_warning(req, &body);
    let migrated = migrate_interface_sysctls(&mut body, req)?;
    let unbound_ports_warning = backfill_port_bindings(&mut body, req);
    let body = body;
    let image_name = body["Image"].as_str().unwrap_or_default();
    if image_name.is_empty() {
        return Err(Error::BadRequest("no image specified".into()));
    }
    let host = &body["HostConfig"];
    check_restart_policy(&host["RestartPolicy"])?;
    let network_mode = match host["NetworkMode"].as_str().unwrap_or("default") {
        _ if body["NetworkDisabled"].as_bool() == Some(true) => "none".to_owned(),
        "" | "default" => "bridge".to_owned(),
        m => m.to_owned(),
    };
    let namespaces = namespace_modes(&body, engine)?;
    // A network that is not there fails the start, not the create, as
    // with Docker: a create's 404 is the CLI's cue to pull the image.
    let network_mode = match network_mode.strip_prefix("container:") {
        Some(target) => container_network_mode(&body, engine, target)?,
        None => engine.lock_net().find(&network_mode).map_or(network_mode.clone(), |n| n.name.clone()),
    };
    // One endpoint per network (API 1.44+ allows several at create, which
    // Compose uses); the one named by NetworkMode is the primary.
    let mut aliases = Vec::new();
    let mut extra_networks = Vec::new();
    // `--ip`, `--mac-address` (Config.MacAddress before API 1.44).
    let mut ipv4_address = String::new();
    let mut ipv6_address = String::new();
    let mut mac_address = String::new();
    let mut gw_priority = 0i64;
    let mut endpoint_driver_opts = None;
    let (mut endpoint_links, mut link_local_ips) = (None, Vec::new());
    if let Some(eps) = body["NetworkingConfig"]["EndpointsConfig"].as_object() {
        for (net, ep) in eps {
            if net.starts_with("container:") {
                continue;
            }
            if network_mode.starts_with("container:") {
                return Err(Error::BadRequest("container sharing network namespace with another container or host cannot be connected to any other network".into()));
            }
            let found = engine.lock_net().find(net).cloned();
            let canonical = found.as_ref().map_or_else(|| net.clone(), |n| n.name.clone());
            // Before API 1.48 all endpoints have the same priority, as moby
            // resets the field; the endpoint's is kept only after it.
            let mut requested = endpoint(ep, canonical.clone())?;
            if !req.api_at_least("1.48") {
                requested.gw_priority = 0;
            }
            if let Some(e) = super::engine::endpoint_settings_error(requested.driver_opts.as_ref()) {
                return Err(Error::BadRequest(format!("invalid config for network {net}: {e}")));
            }
            let (names, ip, ip6, mac) = (requested.aliases.clone(), requested.ipv4_address.clone(), requested.ipv6_address.clone(), requested.mac_address.clone());
            if let (Some(found), Some(a)) = (&found, super::network::parse_ip(&ip)) {
                found.check_static(a).map_err(Error::BadRequest)?;
            }
            if let (Some(found), Some(a)) = (&found, super::network::parse_ip6(&ip6)) {
                found.check_static6(a).map_err(Error::BadRequest)?;
            }
            if canonical == network_mode {
                aliases.extend(names);
                ipv4_address = ip;
                ipv6_address = ip6;
                gw_priority = requested.gw_priority;
                endpoint_driver_opts = requested.driver_opts;
                (endpoint_links, link_local_ips) = (requested.links, requested.link_local_ips);
                if !mac.is_empty() {
                    mac_address = mac;
                }
            } else if !extra_networks.iter().any(|x: &super::engine::ExtraNetwork| x.name == canonical) {
                extra_networks.push(requested);
            }
        }
    }
    let (mac_address, mac_warning) = container_wide_mac(req, &body, &network_mode, mac_address, &mut extra_networks)?;
    if !mac_address.is_empty() && super::network::parse_mac(&mac_address).is_none() {
        return Err(Error::BadRequest(format!("invalid MAC address: {mac_address}")));
    }
    if !mac_address.is_empty() && network_mode == "host" {
        return Err(Error::BadRequest("conflicting options: mac-address and the network mode".into()));
    }
    let links = strings(&host["Links"]).unwrap_or_default();
    if !links.is_empty() && network_mode == "host" {
        return Err(Error::BadRequest("conflicting options: host type networking can't be used with links. This would result in undefined behavior".into()));
    }
    // On a user-defined network they are the endpoint's, names that its DNS
    // looks up as they are asked for: nobody has to have them yet.
    let user_network = !matches!(network_mode.as_str(), "bridge" | "none") && !network_mode.starts_with("container:");
    let links = if user_network {
        check_links(&links)?;
        endpoint_links = endpoint_links.filter(|l: &Vec<String>| !l.is_empty()).or((!links.is_empty()).then_some(links));
        Vec::new()
    } else {
        links_from(&links, engine)?
    };
    // `--add-host name:ip` arrives as "name:ip"; /etc/hosts wants "ip name".
    let mut extra_hosts = Vec::new();
    for h in strings(&host["ExtraHosts"]).unwrap_or_default() {
        let Some((name, ip)) = h.split_once(':') else { continue };
        let ip = if ip == "host-gateway" { super::ports::HOST_ADDR } else { ip };
        extra_hosts.push(format!("{ip}\t{name}"));
    }
    let mut warnings: Vec<String> = Vec::new();
    check_platform_fields(host)?;
    let security_opt = strings(&host["SecurityOpt"]).unwrap_or_default();
    let privileged = host["Privileged"].as_bool().unwrap_or(false);
    let caps = caps_from(host)?;
    let security = security::parse(&security_opt).map_err(Error::BadRequest)?;
    // A privileged container runs without a filter, as on Docker, which
    // then never reads the profile.
    if let (security::Seccomp::Profile(json), false) = (&security.seccomp, privileged) {
        security::profile_lines(json, &cap_names(caps)).map_err(Error::BadRequest)?;
    }
    let system_path = |key: &str| -> Result<Option<Vec<String>>, Error> {
        let defaults: &[&str] = if key == "MaskedPaths" { &ctrs_proto::DEFAULT_MASKED_PATHS } else { &ctrs_proto::DEFAULT_READONLY_PATHS };
        match (&host[key], privileged) {
            (_, true) => Ok(None),
            (Value::Null, false) => Ok(Some(defaults.iter().map(|p| (*p).to_owned()).collect())),
            (v, false) => {
                let list = strings(v).unwrap_or_default();
                if let Some(bad) = list.iter().find(|p| !p.starts_with('/') || p.contains(['\t', '\n']) || p.split('/').any(|c| c == "..")) {
                    return Err(Error::BadRequest(format!("invalid {key} entry {bad:?}: must be an absolute path")));
                }
                Ok(Some(list))
            }
        }
    };
    let (masked_paths, readonly_paths) = (system_path("MaskedPaths")?, system_path("ReadonlyPaths")?);
    check_resources(host, false, engine.cpus(), &mut warnings)?;
    let device_io = device_io_from(host)?;
    // --ulimit, --sysctl, --device, --device-cgroup-rule, --group-add:
    // refused now with Docker's error rather than at start.
    if let Some(dir) = body["WorkingDir"].as_str().filter(|d| !d.is_empty() && !d.starts_with('/')) {
        return Err(Error::BadRequest(format!("the working directory '{dir}' is invalid, it needs to be an absolute path")));
    }
    if let Some(e) = strings(&body["Env"]).unwrap_or_default().iter().find(|e| e.is_empty() || e.starts_with('=')) {
        return Err(Error::BadRequest(format!("invalid environment variable: {e}")));
    }
    let host_opts = super::hostopts::from_host(host);
    super::hostopts::guest_lines(&host_opts).map_err(Error::BadRequest)?;
    super::hostopts::check_device_requests(host).map_err(Error::BadRequest)?;
    if let Some(s) = body["StopSignal"].as_str().filter(|s| !s.is_empty()) {
        parse_signal(s).map_err(Error::BadRequest)?;
    }

    let mut image = find_image(engine, image_name)?;
    // The CLI pulls the image for its platform when told there is none here.
    match req.query("platform").filter(|p| !p.is_empty()) {
        Some(raw) => {
            let p = Platform::parse(raw).ok_or_else(|| Error::BadRequest(format!("invalid platform {raw:?}: want os/arch (e.g. linux/arm64, linux/amd64)")))?;
            if image.platform != p.to_string() {
                image = engine
                    .store
                    .platform_image(&image, &p)?
                    .ok_or_else(|| Error::NotFound(format!("image with reference {} was found but does not provide the specified platform ({p})", familiar(image_name))))?;
            }
        }
        None => warnings.extend(platform_mismatch_warning(&image.platform)),
    }
    // The image's own config, for what Ctrs's image model does not keep.
    let image_cfg: Value = engine.store.read_config(&image.config_digest).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    // Checked before mounts, which may create volumes.
    let healthcheck = healthcheck_from(&body, &image_cfg)?;
    let mounts = mounts(&body, engine, &image)?;
    let mut ports = port_bindings(&body, engine, &image)?;
    if !super::engine::publishes(&network_mode) {
        ports.clear();
        if network_mode == "host" && body["HostConfig"]["PortBindings"].as_object().is_some_and(|b| !b.is_empty()) {
            warnings.push("Published ports are discarded when using host network mode".to_owned());
        }
    }
    let (entrypoint, cmd) = merge_entry_cmd(strings(&body["Entrypoint"]), strings(&body["Cmd"]), &image.config.entrypoint, &image.config.cmd);
    let env = merged_env(strings(&body["Env"]).unwrap_or_default(), super::proxy::container_env(), &image.config.env);
    let pick = |field: &str, fallback: &str| match body[field].as_str() {
        Some(s) if !s.is_empty() => s.to_owned(),
        _ => fallback.to_owned(),
    };
    let mut declared = declared(&body, &image_cfg, manifest_descriptor(engine, std::slice::from_ref(&image), &image.config_digest));
    declared.image_target = Some(image.identity().to_owned());
    let spec = Spec {
        image: image_name.to_owned(),
        image_id: image.config_digest.clone(),
        entrypoint,
        cmd,
        env,
        cwd: match body["WorkingDir"].as_str() {
            Some(dir) if !dir.is_empty() => super::changes::clean_path(dir),
            _ => image.config.working_dir.clone(),
        },
        user: pick("User", &image.config.user),
        auto_remove: host["AutoRemove"].as_bool().unwrap_or(false),
        privileged,
        limits: limits_from(host),
        oom_score_adj: int(host, "OomScoreAdj") as i32,
        device_io,
        cgroup_parent: host["CgroupParent"].as_str().unwrap_or("").trim_matches('/').to_owned(),
        pid_mode: namespaces.pid,
        ipc_mode: namespaces.ipc,
        uts_mode: namespaces.uts,
        cgroupns_mode: namespaces.cgroupns,
        userns_mode: host["UsernsMode"].as_str().unwrap_or("").to_owned(),
        caps,
        cap_add: strings(&host["CapAdd"]).unwrap_or_default(),
        cap_drop: strings(&host["CapDrop"]).unwrap_or_default(),
        security_opt,
        readonly_rootfs: host["ReadonlyRootfs"].as_bool().unwrap_or(false),
        masked_paths,
        readonly_paths,
        hostname: match body["Hostname"].as_str().unwrap_or_default() {
            // On a Linux host's network the machine's own name, as Docker's:
            // the one that its /etc/hosts and its DNS know.
            "" if cfg!(target_os = "linux") && network_mode == "host" => super::engine::host_name(),
            name => name.to_owned(),
        },
        stop_signal: Some(declared.stop_signal.as_str()).filter(|s| !s.is_empty()).map(signal),
        stop_timeout: body["StopTimeout"].as_i64(),
        healthcheck,
        shell: strings(&body["Shell"]).filter(|s| !s.is_empty()).or_else(|| strings(&image_cfg["config"]["Shell"])).unwrap_or_default(),
        init: host["Init"].as_bool(),
        extra_networks,
        log_config: super::logfile::LogConfig::from_host(&host["LogConfig"]).map_err(Error::BadRequest)?,
        network_mode,
        asked_mode: None,
        ipv4_address,
        ipv6_address,
        mac_address,
        gw_priority,
        endpoint_driver_opts,
        dns: strings(&host["Dns"]).unwrap_or_default(),
        dns_search: strings(&host["DnsSearch"]).unwrap_or_default(),
        dns_options: strings(&host["DnsOptions"]).unwrap_or_default(),
        domainname: body["Domainname"].as_str().unwrap_or_default().to_owned(),
        links,
        endpoint_links,
        link_local_ips,
        labels: body["Labels"].clone(),
        tty: body["Tty"].as_bool().unwrap_or(false),
        open_stdin: body["OpenStdin"].as_bool().unwrap_or(false),
        console_size: console_size(&host["ConsoleSize"]),
        attach: super::engine::Attach {
            stdin: body["AttachStdin"].as_bool().unwrap_or(false),
            stdout: body["AttachStdout"].as_bool().unwrap_or(false),
            stderr: body["AttachStderr"].as_bool().unwrap_or(false),
            stdin_once: body["StdinOnce"].as_bool().unwrap_or(false),
        },
        aliases,
        extra_hosts,
        ports,
        host_opts,
        mounts: mounts.guest,
        mount_info: mounts.info,
        volumes: mounts.volumes,
        anon_volumes: mounts.anon,
        restart: RestartPolicy {
            name: match host["RestartPolicy"]["Name"].as_str() {
                Some("") | None => "no".to_owned(),
                Some(n) => n.to_owned(),
            },
            max_retries: host["RestartPolicy"]["MaximumRetryCount"].as_u64().unwrap_or(0) as u32,
        },
        declared,
    };
    if spec.auto_remove && spec.restart.name != "no" {
        return Err(Error::BadRequest("can't create 'AutoRemove' container with restart policy".into()));
    }
    let cwd = spec.cwd.clone();
    let id = engine.create(req.query("name").map(str::to_owned), spec, &image, &|id| check_workdir(engine, id, &cwd))?;
    warnings.extend([volume_driver_warning, mac_warning, migrated, unbound_ports_warning].into_iter().flatten());
    Ok(json!({"Id": id, "Warnings": warnings}))
}

/// moby's `handleSysctlBC`: a top-level `--sysctl net.X.Y.eth0.Z=V` names
/// the container's first interface, which exists only once its network is
/// connected, so it moves to that endpoint's sysctls as
/// `net.X.Y.IFNAME.Z=V`, ahead of the endpoint's own, with Docker's warning.
/// Another interface's is refused, and from API 1.48 every one is.
fn migrate_interface_sysctls(body: &mut Value, req: &Request) -> Result<Option<String>, Error> {
    let several_endpoints = req.api_at_least("1.44");
    let mode = match body["HostConfig"]["NetworkMode"].as_str().unwrap_or("") {
        "" => "default".to_owned(),
        m => m.to_owned(),
    };
    if mode == "host" || mode.starts_with("container:") {
        return Ok(None);
    }
    let Some(sysctls) = body["HostConfig"]["Sysctls"].as_object() else { return Ok(None) };
    let mut endpoint: Option<String> = None;
    let (mut moved, mut lines) = (Vec::new(), Vec::new());
    for (k, v) in sysctls {
        let parts: Vec<&str> = k.splitn(5, '.').collect();
        let Some(v) = v.as_str().filter(|_| parts.len() == 5 && parts[0] == "net" && parts[3].starts_with("eth")) else { continue };
        if endpoint.is_none() {
            if req.api_at_least("1.48") {
                return Err(Error::Internal(format!("interface specific sysctl setting {} must be supplied using driver option '{}'", Value::from(k.as_str()), super::engine::ENDPOINT_SYSCTLS)));
            }
            let eps = body["NetworkingConfig"]["EndpointsConfig"].as_object().filter(|e| !e.is_empty());
            endpoint = Some(match eps {
                None => mode.clone(),
                Some(eps) if !several_endpoints => eps.keys().next().cloned().unwrap_or_default(),
                Some(eps) if eps.contains_key(&mode) => mode.clone(),
                Some(_) => return Err(Error::BadRequest(format!("unable to find a network for sysctl {k}: HostConfig.NetworkMode must match the identity of a network in NetworkSettings.Networks"))),
            });
        }
        if parts[3] != "eth0" {
            return Err(Error::Internal(format!("unable to determine network endpoint for sysctl {k}, use driver option '{}' to set per-interface sysctls", super::engine::ENDPOINT_SYSCTLS)));
        }
        moved.push(k.clone());
        lines.push(format!("net.{}.{}.IFNAME.{}={v}", parts[1], parts[2], parts[4]));
    }
    let Some(endpoint) = endpoint else { return Ok(None) };
    let migrated = lines.join(",");
    let warning = format!(
        "Migrated sysctl {} to DriverOpts{{{}:{}}}.",
        Value::from(moved.join(",")),
        Value::from(super::engine::ENDPOINT_SYSCTLS),
        Value::from(migrated.as_str())
    );
    let opts = &mut body["NetworkingConfig"]["EndpointsConfig"][endpoint.as_str()]["DriverOpts"];
    let joined = match opts[super::engine::ENDPOINT_SYSCTLS].as_str() {
        Some(own) => format!("{migrated},{own}"),
        None => migrated,
    };
    opts[super::engine::ENDPOINT_SYSCTLS] = joined.into();
    if let Some(sysctls) = body["HostConfig"]["Sysctls"].as_object_mut() {
        for k in &moved {
            sysctls.remove(k);
        }
        if sysctls.is_empty() {
            body["HostConfig"]["Sysctls"] = Value::Null;
        }
    }
    Ok(Some(warning))
}

/// moby's `handleVolumeDriverBC`: from API 1.48 a create warns that a
/// container-wide `VolumeDriver` leaves a `--mount` volume that names no
/// driver of its own on the default one.
fn volume_driver_warning(req: &Request, body: &Value) -> Option<String> {
    let host = &body["HostConfig"];
    if host["VolumeDriver"].as_str().unwrap_or_default().is_empty() || !req.api_at_least("1.48") {
        return None;
    }
    let unnamed = |m: &&Value| m["Type"] == "volume" && m["VolumeOptions"]["DriverConfig"]["Name"].as_str().unwrap_or_default().is_empty();
    host["Mounts"].as_array().into_iter().flatten().find(unnamed).map(|_| "WARNING: the container-wide volume-driver configuration is ignored for volumes specified via 'mount'. Use '--mount type=volume,volume-driver=...' instead".to_owned())
}

/// moby's `handlePortBindingsBC`: a published port with no bindings gets
/// one on any address and port, and from API 1.52 a warning naming them.
fn backfill_port_bindings(body: &mut Value, req: &Request) -> Option<String> {
    let map = body["HostConfig"]["PortBindings"].as_object_mut()?;
    let mut unbound = Vec::new();
    for (port, bindings) in map.iter_mut() {
        if bindings.as_array().is_some_and(|b| !b.is_empty()) {
            continue;
        }
        unbound.push(port.clone());
        *bindings = json!([{"HostIp": "", "HostPort": ""}]);
    }
    (req.api_at_least("1.52") && !unbound.is_empty()).then(|| format!("Following container port(s) have an empty list of port-bindings: {}. Such bindings will be discarded in a future version.", unbound.join(", ")))
}

/// moby's `handleMACAddressBC`: a create's container-wide `MacAddress`,
/// which API 1.44 deprecated for the main endpoint's and 1.52 ignores.
/// Before 1.44 it is the main endpoint's, and without it no endpoint keeps
/// one; then it fills in the main endpoint's, must match it, and warns.
/// `endpoint_mac` is the main endpoint's; the result is the address it gets.
fn container_wide_mac(req: &Request, body: &Value, network_mode: &str, endpoint_mac: String, extra: &mut [super::engine::ExtraNetwork]) -> Result<(String, Option<String>), Error> {
    if req.api_at_least("1.52") {
        return Ok((endpoint_mac, None));
    }
    let wide = body["MacAddress"].as_str().unwrap_or_default();
    let routed = !matches!(network_mode, "host" | "none") && !network_mode.starts_with("container:");
    if !req.api_at_least("1.44") {
        if wide.is_empty() {
            for x in extra {
                x.mac_address.clear();
            }
            return Ok((String::new(), None));
        }
        if !routed {
            return Err(Error::BadRequest("conflicting options: mac-address and the network mode".into()));
        }
        return Ok((wide.to_owned(), None));
    }
    if wide.is_empty() {
        return Ok((endpoint_mac, None));
    }
    let mac = match endpoint_mac {
        _ if !routed => String::new(),
        m if m.is_empty() => wide.to_owned(),
        m if super::network::parse_mac(&m).is_some_and(|a| Some(a) == super::network::parse_mac(wide)) => m,
        _ => return Err(Error::BadRequest("the container-wide MAC address must match the endpoint-specific MAC address for the main network, or be left empty".into())),
    };
    Ok((mac, Some("The container-wide MacAddress field is now deprecated. It should be specified in EndpointsConfig instead.".into())))
}

/// A container a create body names that is not there: a bad request, as
/// Docker answers, not a 404, which the CLI takes for a missing image and pulls.
fn invalid_reference(e: Error) -> Error {
    match e {
        Error::NotFound(m) => Error::BadRequest(m),
        e => e,
    }
}

/// `--pid`, `--ipc`, `--uts` and `--cgroupns`, as a container keeps them.
struct Namespaces {
    pid: String,
    ipc: String,
    uts: String,
    cgroupns: String,
}

/// The namespace modes of a create body, checked as Docker checks them:
/// a `container:` target must exist now (and run at start), and only a
/// `shareable` one lends its IPC namespace.
fn namespace_modes(body: &Value, engine: &Engine) -> Result<Namespaces, Error> {
    let host = &body["HostConfig"];
    let mode = |key: &str| host[key].as_str().unwrap_or("");
    let target = |m: &str| -> Result<Option<String>, Error> {
        match m.strip_prefix("container:") {
            Some(t) if !t.is_empty() => engine.resolve(t).map(Some).map_err(invalid_reference),
            _ => Ok(None),
        }
    };
    let pid = match mode("PidMode") {
        m @ ("" | "host") => m.to_owned(),
        m => match target(m)? {
            Some(id) => format!("container:{id}"),
            None => return Err(Error::BadRequest(format!("invalid PID mode: {m}"))),
        },
    };
    let ipc = match mode("IpcMode") {
        "" => "private".to_owned(),
        m @ ("private" | "shareable" | "none" | "host") => m.to_owned(),
        m => match target(m)? {
            Some(id) => {
                let shareable = engine.with(&id, |c| c.spec.ipc_mode == "shareable")?;
                if !shareable {
                    return Err(Error::BadRequest(format!("failed to join IPC namespace: container {id}: non-shareable IPC (hint: use IpcMode:shareable for the donor container)")));
                }
                format!("container:{id}")
            }
            None => return Err(Error::BadRequest(format!("invalid IPC mode: {m}"))),
        },
    };
    let uts = match mode("UTSMode") {
        m @ ("" | "host") => m.to_owned(),
        m => return Err(Error::BadRequest(format!("invalid UTS mode: {m}"))),
    };
    if uts == "host" && body["Hostname"].as_str().is_some_and(|h| !h.is_empty()) {
        return Err(Error::BadRequest("conflicting options: hostname and the UTS mode".into()));
    }
    let cgroupns = match mode("CgroupnsMode") {
        "" => "private".to_owned(),
        m @ ("private" | "host") => m.to_owned(),
        m => return Err(Error::BadRequest(format!("invalid cgroup namespace mode: {m}"))),
    };
    Ok(Namespaces { pid, ipc, uts, cgroupns })
}

/// `--network container:<target>`: Docker's checks, then the mode as it is
/// kept, `container:<full id>`. The target must exist now and run at start.
fn container_network_mode(body: &Value, engine: &Engine, target: &str) -> Result<String, Error> {
    container_mode_allowed(body, target)?;
    let id = engine.resolve(target).map_err(invalid_reference)?;
    Ok(format!("container:{id}"))
}

/// What Docker refuses beside `--network container:`, in its order and words.
fn container_mode_allowed(body: &Value, target: &str) -> Result<(), Error> {
    let host = &body["HostConfig"];
    let given = |v: &Value| match v {
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => false,
    };
    let conflict = |what: &str| Err(Error::BadRequest(format!("conflicting options: {what}")));
    if target.is_empty() {
        return Err(Error::BadRequest("Invalid network mode: invalid container format container:<name|id>".into()));
    }
    if given(&body["Hostname"]) {
        return conflict("hostname and the network mode");
    }
    if given(&host["Links"]) {
        return conflict("container type network can't be used with links. This would result in undefined behavior");
    }
    if given(&host["Dns"]) {
        return conflict("dns and the network mode");
    }
    if given(&host["ExtraHosts"]) {
        return conflict("custom host-to-IP mapping and the network mode");
    }
    if given(&body["MacAddress"]) {
        return conflict("mac-address and the network mode");
    }
    if given(&host["PortBindings"]) || host["PublishAllPorts"].as_bool() == Some(true) {
        return conflict("port publishing and the container type network mode");
    }
    if given(&body["ExposedPorts"]) {
        return conflict("port exposing and the container type network mode");
    }
    Ok(())
}

/// An endpoint's `IPAMConfig.IPv4Address`, `IPv6Address` and `MacAddress`,
/// checked for form.
/// The endpoint an `EndpointSettings` asks for on network `name`: its
/// aliases, fixed addresses and MAC, and its `Aliases` and `DriverOpts`
/// as given, which Docker shows again as they came.
pub(super) fn endpoint(ep: &Value, name: String) -> Result<super::engine::ExtraNetwork, Error> {
    let (ipv4_address, ipv6_address, mac_address) = endpoint_address(ep)?;
    let links = strings(&ep["Links"]);
    check_links(links.as_deref().unwrap_or_default())?;
    let link_local_ips = strings(&ep["IPAMConfig"]["LinkLocalIPs"]).unwrap_or_default();
    for ip in &link_local_ips {
        let local = match ip.parse() {
            Ok(std::net::IpAddr::V4(a)) => a.is_link_local(),
            Ok(std::net::IpAddr::V6(a)) => a.is_unicast_link_local(),
            Err(_) => return Err(Error::BadRequest(format!("invalid link-local IP address: {ip}"))),
        };
        if !local {
            return Err(Error::BadRequest(format!("invalid link local IP address: {ip}")));
        }
    }
    let driver_opts = match &ep["DriverOpts"] {
        Value::Null => None,
        Value::Object(m) => Some(
            m.iter()
                .map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())).ok_or_else(|| Error::BadRequest(format!("invalid DriverOpts: the value of {k} must be a string"))))
                .collect::<Result<_, _>>()?,
        ),
        _ => return Err(Error::BadRequest("invalid DriverOpts: must be an object of strings".into())),
    };
    Ok(super::engine::ExtraNetwork {
        name,
        aliases: strings(&ep["Aliases"]).unwrap_or_default(),
        ipv4_address,
        ipv6_address,
        mac_address,
        aliases_listed: ep["Aliases"].is_array(),
        driver_opts,
        links,
        link_local_ips,
        gw_priority: ep["GwPriority"].as_i64().unwrap_or(0),
    })
}

pub(super) fn endpoint_address(ep: &Value) -> Result<(String, String, String), Error> {
    let ip = ep["IPAMConfig"]["IPv4Address"].as_str().unwrap_or_default().to_owned();
    if !ip.is_empty() && super::network::parse_ip(&ip).is_none() {
        return Err(Error::BadRequest(format!("invalid IPv4 address: {ip}")));
    }
    let ip6 = ep["IPAMConfig"]["IPv6Address"].as_str().unwrap_or_default().to_owned();
    if !ip6.is_empty() && super::network::parse_ip6(&ip6).is_none() {
        return Err(Error::BadRequest(format!("invalid IPv6 address: {ip6}")));
    }
    let mac = ep["MacAddress"].as_str().unwrap_or_default().to_owned();
    if !mac.is_empty() && super::network::parse_mac(&mac).is_none() {
        return Err(Error::BadRequest(format!("invalid MAC address: {mac}")));
    }
    Ok((ip, ip6, mac))
}

/// `HostConfig.Links`: `name:alias`, `name` or Docker's own `/name:/me/alias`.
pub(super) fn parse_link(l: &str) -> Option<(&str, &str)> {
    let (name, alias) = l.split_once(':').unwrap_or((l, l));
    let name = name.trim_start_matches('/');
    let alias = alias.rsplit('/').next().unwrap_or(alias);
    (!name.is_empty() && !alias.is_empty()).then_some((name, alias))
}

fn check_links(list: &[String]) -> Result<(), Error> {
    list.iter().find(|l| parse_link(l).is_none()).map_or(Ok(()), |l| Err(Error::BadRequest(format!("invalid link: {l}"))))
}

fn links_from(list: &[String], engine: &Engine) -> Result<Vec<super::engine::Link>, Error> {
    let mut out = Vec::new();
    for l in list {
        let (name, alias) = parse_link(l).ok_or_else(|| Error::BadRequest(format!("invalid link: {l}")))?;
        let id = engine.resolve(name).map_err(|e| invalid_reference(e.wrapped(&format!("could not get container for {name}"))))?;
        let name = engine.with(&id, |c| c.name.clone())?;
        out.push(super::engine::Link { id, name, alias: alias.to_owned() });
    }
    Ok(out)
}

fn status_text(c: &Container) -> String {
    let ago = |t: Option<std::time::SystemTime>| crate::docker_client::format::human_duration(t.and_then(|t| t.elapsed().ok()).unwrap_or_default().as_secs_f64());
    match c.status {
        Status::Created => "Created".into(),
        Status::Running if c.paused => format!("Up {} (Paused)", ago(c.started)),
        Status::Running => format!("Up {}", ago(c.started)),
        Status::Exited => format!("Exited ({}) {} ago", c.exit_code, ago(c.finished)),
        Status::Restarting => format!("Restarting ({}) {} ago", c.exit_code, ago(c.finished)),
    }
}

/// `signal` on stop and restart, sent in place of the container's stop
/// signal. Docker parses it only for a running container, so only then
/// does one it cannot parse fail.
fn stop_signal(req: &Request, engine: &Engine, key: &str) -> Result<Option<u32>, String> {
    let Some(raw) = req.query("signal").filter(|s| !s.is_empty()) else { return Ok(None) };
    match parse_signal(raw) {
        Ok(sig) => Ok(Some(sig)),
        Err(e) if engine.with(key, |c| c.status == Status::Running).unwrap_or(false) => Err(e),
        Err(_) => Ok(None),
    }
}

/// `t` on stop and restart; without it, the container's `--stop-timeout`, else 10 s.
fn stop_timeout(req: &Request, engine: &Engine, id: &str) -> Result<Duration, Error> {
    match req.query("t").filter(|t| !t.is_empty()) {
        Some(t) => super::logfile::go_atoi(t).map(super::engine::stop_wait).map_err(Error::Internal),
        None => Ok(engine.stop_timeout(id)),
    }
}

/// `Config.Healthcheck` merged over the image's HEALTHCHECK, as Docker does at create.
fn healthcheck_from(body: &Value, image_cfg: &Value) -> Result<Option<super::health::Healthcheck>, Error> {
    use super::health::Healthcheck;
    let mine = Healthcheck::from_json(&body["Healthcheck"]);
    if let Some(h) = &mine {
        h.validate().map_err(Error::BadRequest)?;
    }
    Ok(super::health::merge(mine, Healthcheck::from_json(&image_cfg["config"]["Healthcheck"])))
}

/// `docker ps`'s Command: the words with a space between, one that has a
/// space of its own in quotes, the program's name aside.
fn command_line(argv: &[String]) -> String {
    let word = |(i, w): (usize, &String)| if i > 0 && w.contains(' ') { format!("'{w}'") } else { w.clone() };
    argv.iter().enumerate().map(word).collect::<Vec<_>>().join(" ")
}

/// `docker ps`'s Status: "Up 2 minutes (healthy)" while running unpaused
/// with a healthcheck.
fn ps_status(c: &Container, health: Option<&super::health::Health>) -> String {
    let s = status_text(c);
    match health {
        Some(h) if c.status == Status::Running && !c.paused => format!("{s} ({})", h.ps_word()),
        _ => s,
    }
}

/// An endpoint's `DNSNames`: on a user-defined network, once the container
/// has started; null otherwise.
fn dns_names(c: &Container, network: &str, aliases: &[String]) -> Value {
    if matches!(network, "bridge" | "host" | "none") || c.started.is_none() {
        return Value::Null;
    }
    json!(c.dns_names(aliases))
}

/// Docker's `NetworkSettings.Networks`, the same in inspect and in list
/// rows: Compose compares each `NetworkID` with the network's id (and list
/// `Mounts` by volume name) to decide whether a container is up to date.
/// Addresses are only there while it runs, as in Docker.
fn endpoints(c: &Container, networks: &[super::network::Network]) -> Value {
    // Another container's namespace: no endpoints of its own, as Docker
    // shows it (`{}`), not an entry named `container:<id>`.
    if c.spec.network_mode.starts_with("container:") {
        return json!({});
    }
    let running = c.status == Status::Running;
    let mut out = serde_json::Map::new();
    let mut add = |name: &str, ip: Option<[u8; 4]>, ip6: Option<[u8; 16]>, aliases: &[String], want4: &str, want6: &str, aliases_listed: bool, driver_opts: Option<&BTreeMap<String, String>>, gw_priority: i64, links: Option<&Vec<String>>, link_local: &[String]| {
        let net = networks.iter().find(|n| n.name == name || n.id == name);
        let endpoint = c.endpoints.get(name).filter(|_| running);
        let ip = ip.filter(|_| running && !net.is_some_and(|n| n.no_ipv4));
        let ip6 = ip6.filter(|_| running);
        let gateway = match (ip, net) {
            (Some(_), Some(n)) if n.gateway != [0; 4] => super::network::ip_str(n.gateway),
            _ => String::new(),
        };
        let v6 = net.and_then(|n| n.v6.as_ref()).filter(|_| ip6.is_some());
        out.insert(
            name.to_owned(),
            json!({
                "IPAMConfig": ipam_config(want4, want6, link_local),
                "Links": links,
                "Aliases": if aliases.is_empty() && !aliases_listed { Value::Null } else { json!(aliases) },
                "GwPriority": gw_priority,
                "MacAddress": endpoint.map_or("", |e| e.mac.as_str()),
                "DriverOpts": driver_opts.map_or(Value::Null, |o| json!(o)),
                "NetworkID": c.endpoint_networks.get(name).cloned().unwrap_or_default(),
                "EndpointID": endpoint.map_or("", |e| e.id.as_str()),
                "Gateway": gateway,
                "IPAddress": ip.map(super::network::ip_str).unwrap_or_default(),
                "IPPrefixLen": if ip.is_some() { net.map_or(16, |n| n.prefix) } else { 0 },
                "IPv6Gateway": v6.filter(|v| v.gateway != [0; 16]).map(|v| super::network::ip6_str(v.gateway)).unwrap_or_default(),
                "GlobalIPv6Address": ip6.map(super::network::ip6_str).unwrap_or_default(),
                "GlobalIPv6PrefixLen": v6.map_or(0, |v| v.prefix),
                "DNSNames": dns_names(c, name, aliases),
            }),
        );
    };
    if !c.spec.off_networks() {
        add(&c.spec.network_mode, c.ip, c.ip6, &c.spec.aliases, &c.spec.ipv4_address, &c.spec.ipv6_address, false, c.spec.endpoint_driver_opts.as_ref(), c.spec.gw_priority, c.spec.endpoint_links.as_ref(), &c.spec.link_local_ips);
    }
    for x in &c.spec.extra_networks {
        let ip6 = c.extra_ip6s.iter().find(|(n, _)| *n == x.name).map(|(_, ip)| *ip);
        add(&x.name, c.extra_ips.iter().find(|(n, _)| *n == x.name).map(|(_, ip)| *ip), ip6, &x.aliases, &x.ipv4_address, &x.ipv6_address, x.aliases_listed, x.driver_opts.as_ref(), x.gw_priority, x.links.as_ref(), &x.link_local_ips);
    }
    Value::Object(out)
}

/// An endpoint's `IPAMConfig`: the fixed addresses it asked for, as Docker
/// shows them (null when none).
fn ipam_config(want4: &str, want6: &str, link_local: &[String]) -> Value {
    let mut m = serde_json::Map::new();
    if !want4.is_empty() {
        m.insert("IPv4Address".into(), want4.into());
    }
    if !want6.is_empty() {
        m.insert("IPv6Address".into(), want6.into());
    }
    if !link_local.is_empty() {
        m.insert("LinkLocalIPs".into(), json!(link_local));
    }
    if m.is_empty() { Value::Null } else { Value::Object(m) }
}

/// `GET /containers/{id}/json`: [`inspect`] plus what needs the engine's
/// networks and healthcheck state, and with `size` the guest's measure of
/// its writable layer and root filesystem, at the request's API version as
/// moby's handler writes it. Before 1.52 a container on the default bridge
/// shows that endpoint again as top-level `NetworkSettings` fields and one
/// given a MAC address shows it as `Config.MacAddress`, both merged in
/// through a map, so its keys come out sorted; 1.52 drops both and names
/// the snapshotter as `Storage` instead of `GraphDriver`.
fn container_inspect(req: &Request, engine: &Engine, key: &str) -> Result<Shaped, Error> {
    let id = engine.resolve(key)?;
    engine.outlast_restart(&id);
    let networks: Vec<super::network::Network> = engine.lock_net().all().to_vec();
    let health = engine.health(&id);
    let exec_ids = engine.exec_ids(&id);
    let size = if req.flag("size") { engine.container_sizes().and_then(|s| s.get(&id).copied()) } else { None };
    let manifest = if req.api_at_least("1.48") {
        // The one recorded at create, which outlives the image; records from before it was kept look it up.
        engine.with(&id, |c| (c.spec.declared.image_manifest.clone(), c.spec.image_id.clone())).ok().and_then(|(recorded, config)| recorded.or_else(|| manifest_descriptor(engine, &engine.store.images().ok()?, &config)))
    } else {
        None
    };
    engine.with(&id, |c| {
        let mut v = inspect(c);
        v["ExecIDs"] = if exec_ids.is_empty() { Value::Null } else { json!(exec_ids) };
        if let Some((rw, root)) = size {
            v["SizeRw"] = rw.into();
            v["SizeRootFs"] = root.into();
        }
        v["NetworkSettings"]["Networks"] = endpoints(c, &networks);
        if let Some(h) = &health {
            v["State"]["Health"] = json!(h);
        }
        if let Some(hc) = &c.spec.healthcheck {
            v["Config"]["Healthcheck"] = hc.to_json();
        }
        if let Some(t) = c.spec.stop_timeout {
            v["Config"]["StopTimeout"] = t.into();
        }
        if !c.spec.shell.is_empty() {
            v["Config"]["Shell"] = json!(c.spec.shell);
        }
        if let Some(init) = c.spec.init {
            v["HostConfig"]["Init"] = init.into();
        }
        if let Some(d) = manifest {
            v["ImageManifestDescriptor"] = d;
        }
        let mut merged = false;
        if req.api_at_least("1.52") {
            v["Storage"] = json!({"RootFS": {"Snapshot": {"Name": "overlayfs"}}});
        } else {
            v["GraphDriver"] = json!({"Data": null, "Name": "overlayfs"});
            let bridge = v["NetworkSettings"]["Networks"]["bridge"].clone();
            if bridge.is_object() {
                for k in ["EndpointID", "Gateway", "GlobalIPv6Address", "GlobalIPv6PrefixLen", "IPAddress", "IPPrefixLen", "IPv6Gateway", "MacAddress"] {
                    v["NetworkSettings"][k] = bridge[k].clone();
                }
                merged = true;
            }
            if !c.spec.mac_address.is_empty() && !c.spec.network_mode.starts_with("container:") && !matches!(c.spec.network_mode.as_str(), "host" | "none") {
                v["Config"]["MacAddress"] = c.spec.mac_address.clone().into();
                merged = true;
            }
        }
        Shaped { value: v, shape: if merged { &shape::SORTED } else { &shape::CONTAINER } }
    })
}

/// moby's `ImageManifestDescriptor`: the descriptor of the platform
/// manifest whose config is `config`, as its image's index lists it.
fn manifest_descriptor(engine: &Engine, images: &[ctrs_image::Image], config: &str) -> Option<Value> {
    use ctrs_image::store::ManifestKind;
    images.iter().filter(|i| i.config_digest == config).find_map(|i| {
        engine.store.manifest_summaries(i).into_iter().find_map(|m| match m.kind {
            ManifestKind::Image { config: c, .. } if c == config => Some(m.descriptor),
            _ => None,
        })
    })
}

/// What the `status` filter takes, in moby's order.
const CONTAINER_STATES: [&str; 7] = ["created", "running", "paused", "restarting", "removing", "exited", "dead"];

/// Whether one of the container's ports is in a `publish` or an `expose`
/// filter: either is enough, as in Docker.
fn has_port(c: &Container, published: &[(String, u16, u16)], exposed: &[(String, u16, u16)]) -> bool {
    let among = |list: &[(String, u16, u16)], port: &Value, proto: &Value| list.iter().any(|(p, first, last)| proto == p && port.as_u64().is_some_and(|n| (u64::from(*first)..=u64::from(*last)).contains(&n)));
    ports_list(c).as_array().is_some_and(|ports| ports.iter().any(|p| among(published, &p["PublicPort"], &p["Type"]) || among(exposed, &p["PrivatePort"], &p["Type"])))
}

/// `GET /containers/json`, at the request's API version as moby's handler
/// writes it: `ImageManifestDescriptor` from 1.48 and `Health` from 1.52.
pub(super) fn list(req: &Request, engine: &Engine) -> Result<Shaped, Error> {
    let rows = list_rows(req, engine, || if req.flag("size") { engine.container_sizes() } else { None })?;
    Ok(Shaped { value: Value::Array(rows), shape: &shape::CONTAINER_LIST })
}

/// The rows of that list, with each container's SizeRw and SizeRootFs as
/// `sizes` has them, by id.
pub(super) fn list_rows(req: &Request, engine: &Engine, sizes: impl FnOnce() -> Option<HashMap<String, (u64, u64)>>) -> Result<Vec<Value>, Error> {
    let f = filters(req, &["id", "name", "label", "label!", "status", "ancestor", "network", "exited", "volume", "health", "before", "since", "publish", "expose", "is-task", "isolation"])?;
    if let Some(bad) = f.values("status").and_then(|v| v.iter().find(|v| !CONTAINER_STATES.contains(&v.as_str()))) {
        return Err(Error::BadRequest(format!("invalid filter 'status={bad}': invalid value for state ({bad}): must be one of {}", CONTAINER_STATES.join(", "))));
    }
    let exited = f.numbers("exited").map_err(Error::BadRequest)?;
    // Ctrs has no Swarm, so no container is a task's.
    let tasks_only = f.bool("is-task").map_err(Error::BadRequest)? == Some(true);
    let (published, exposed) = (f.ports("publish").map_err(Error::BadRequest)?, f.ports("expose").map_err(Error::BadRequest)?);
    // The times of the containers that `before` and `since` name.
    let times = |key: &str| f.values(key).unwrap_or_default().iter().map(|name| engine.created(name)).collect::<Result<Vec<_>, _>>();
    let (before, since) = (times("before")?, times("since")?);
    if let Some(bad) = f.values("health").and_then(|v| v.iter().find(|v| !super::health::valid_filter(v))) {
        return Err(Error::BadRequest(format!("Unrecognised filter value for health: {bad}")));
    }
    let health = engine.health_statuses();
    // `-n`/`-l`: the newest that pass the filters, stopped ones too.
    let limit = req.query("limit").and_then(|l| l.parse::<i64>().ok()).filter(|l| *l > 0);
    // A status filter lists stopped containers without --all, as Docker does.
    let all = req.flag("all") || limit.is_some() || f.values("status").is_some() || f.values("exited").is_some();
    let networks: Vec<super::network::Network> = engine.lock_net().all().to_vec();
    let sizes = sizes();
    // moby's ancestor filter: each value an image, looked up as `GetImage`
    // looks one up (one that names none is passed over), and the
    // containers made from one of them.
    let ancestors: Option<Vec<_>> = f.values("ancestor").map(|v| v.iter().filter_map(|a| find_image(engine, a).ok()).collect());
    let mut rows = engine.each(|c| {
        if !all && !c.status.running_for_docker() {
            return None;
        }
        let labels = if c.spec.labels.is_object() { c.spec.labels.clone() } else { json!({}) };
        let on_network = |v: &str| {
            c.spec.network_names().any(|name| {
                let net = networks.iter().find(|n| n.name == *name || n.id == *name || (name == "default" && n.name == "bridge"));
                net.is_some_and(|n| n.name == v || n.id.starts_with(v))
            })
        };
        let keep = f.any("id", |v| c.id.starts_with(v))
            && f.container_name(&c.name)
            && !tasks_only
            && before.iter().all(|t| c.created < *t)
            && since.iter().all(|t| c.created > *t)
            && (published.is_empty() && exposed.is_empty() || has_port(c, &published, &exposed))
            && f.labels(&labels)
            && f.any("status", |v| v == state_word(c))
            && exited.as_ref().is_none_or(|codes| c.status == Status::Exited && codes.contains(&i64::from(c.exit_code)))
            && ancestors.as_ref().is_none_or(|images| images.iter().any(|i| {
                c.spec.declared.image_target.as_deref().map_or(i.config_digest == c.spec.image_id, |target| target == i.identity())
            }))
            && f.any("network", on_network)
            && f.any("volume", |v| c.spec.volumes.iter().chain(&c.spec.anon_volumes).any(|n| n == v) || c.spec.mount_info.iter().any(|m| m["Destination"] == v || m["Source"] == v))
            && f.any("health", |v| v == health.get(&c.id).map_or("none", |h| h.status.as_str()));
        if !keep {
            return None;
        }
        let mut row = json!({
            "Id": c.id,
            "Names": [format!("/{}", c.name)],
            "Image": c.spec.image,
            "ImageID": c.spec.display_image_id(),
            "Command": command_line(&c.argv()),
            "Created": time::unix(c.created),
            "State": state_word(c),
            "Status": ps_status(c, health.get(&c.id)),
            // Ctrs's own: the window counts "Up 3 s" from these every second.
            // Docker clients ignore fields they don't know.
            "CtrsStartedAt": c.started.map(time::unix),
            "CtrsFinishedAt": c.finished.map(time::unix),
            "CtrsExitCode": c.exit_code,
            "CtrsOOMKilled": c.oom_killed,
            "CtrsVmStopped": c.vm_stopped,
            "Ports": ports_list(c),
            "Labels": if c.spec.labels.is_object() { c.spec.labels.clone() } else { json!({}) },
            "HostConfig": {"NetworkMode": c.spec.asked_mode.as_ref().unwrap_or(&c.spec.network_mode)},
            "NetworkSettings": {"Networks": endpoints(c, &networks)},
            "Mounts": c.spec.mount_info,
        });
        if req.api_at_least("1.48")
            && let Some(d) = &c.spec.declared.image_manifest
        {
            row["ImageManifestDescriptor"] = d.clone();
        }
        if req.api_at_least("1.52") {
            let h = health.get(&c.id);
            row["Health"] = json!({"Status": h.map_or("none", |h| h.status.as_str()), "FailingStreak": h.map_or(0, |h| h.failing_streak)});
        }
        Some((c.created, row, c.spec.image_id.clone()))
    });
    if req.api_at_least("1.48") && rows.iter().any(|(_, row, _)| row.get("ImageManifestDescriptor").is_none()) {
        let images = engine.store.images().unwrap_or_default();
        let mut descriptors: HashMap<String, Option<Value>> = HashMap::new();
        for (_, row, config) in rows.iter_mut().filter(|(_, row, _)| row.get("ImageManifestDescriptor").is_none()) {
            if let Some(d) = descriptors.entry(config.clone()).or_insert_with(|| manifest_descriptor(engine, &images, config)) {
                row["ImageManifestDescriptor"] = d.clone();
            }
        }
    }
    // Docker leaves out a size of 0.
    if let Some(sizes) = &sizes {
        for (_, row, _) in &mut rows {
            if let Some(&(rw, root)) = row["Id"].as_str().and_then(|id| sizes.get(id)) {
                for (key, bytes) in [("SizeRw", rw), ("SizeRootFs", root)] {
                    if bytes > 0 {
                        row[key] = bytes.into();
                    }
                }
            }
        }
    }
    // Newest first by the full creation time, as Docker sorts.
    rows.sort_by_key(|r| std::cmp::Reverse(r.0));
    if let Some(n) = limit {
        rows.truncate(usize::try_from(n).unwrap_or(usize::MAX));
    }
    Ok(rows.into_iter().map(|(_, v, _)| v).collect())
}

fn inspect(c: &Container) -> Value {
    let when = |t: Option<std::time::SystemTime>| t.map_or_else(|| time::ZERO.to_owned(), time::rfc3339);
    let argv = c.argv();
    let mut v = json!({
        "Id": c.id,
        "Created": time::rfc3339(c.created),
        "Path": argv.first().cloned().unwrap_or_default(),
        "Args": argv.iter().skip(1).collect::<Vec<_>>(),
        "State": {
            "Status": state_word(c),
            "Running": c.status.running_for_docker(),
            "Paused": c.paused,
            "Restarting": c.status == Status::Restarting,
            "OOMKilled": c.oom_killed,
            "Dead": false,
            "Pid": c.pid,
            "ExitCode": c.exit_code,
            "Error": c.error,
            "StartedAt": when(c.started),
            "FinishedAt": when(c.finished),
        },
        "Image": c.spec.display_image_id(),
        // Host files and a network namespace ctrs does not keep on the host:
        // empty, as Docker shows a field it has no value for.
        "ResolvConfPath": "",
        "HostnamePath": "",
        "HostsPath": "",
        "Name": format!("/{}", c.name),
        "RestartCount": c.restart_count,
        "LogPath": Engine::log_path(c),
        "Driver": "overlayfs",
        "Platform": "linux",
        "AppArmorProfile": "",
        "MountLabel": "",
        "ProcessLabel": "",
        "Config": {
            "Hostname": if c.spec.hostname.is_empty() { c.short_id() } else { c.spec.hostname.as_str() },
            "Domainname": c.spec.domainname,
            "Image": c.spec.image,
            "Entrypoint": if c.spec.entrypoint.is_empty() { Value::Null } else { json!(c.spec.entrypoint) },
            "Cmd": c.spec.cmd,
            "Env": c.spec.env,
            "WorkingDir": c.spec.cwd,
            "User": c.spec.user,
            "Tty": c.spec.tty,
            "OpenStdin": c.spec.open_stdin,
            "AttachStdin": c.spec.attach.stdin,
            "AttachStdout": c.spec.attach.stdout,
            "AttachStderr": c.spec.attach.stderr,
            "StdinOnce": c.spec.attach.stdin_once,
            "Labels": if c.spec.labels.is_object() { c.spec.labels.clone() } else { json!({}) },
        },
        "HostConfig": host_config(c),
        "NetworkSettings": network_settings(c),
        "Mounts": c.spec.mount_info,
    });
    let declared = &c.spec.declared;
    let set = |keys: &std::collections::BTreeSet<String>| Value::Object(keys.iter().map(|k| (k.clone(), json!({}))).collect());
    if !declared.exposed_ports.is_empty() {
        v["Config"]["ExposedPorts"] = set(&declared.exposed_ports);
    }
    v["Config"]["Volumes"] = if declared.volumes.is_empty() { Value::Null } else { set(&declared.volumes) };
    if !declared.stop_signal.is_empty() {
        v["Config"]["StopSignal"] = declared.stop_signal.clone().into();
    }
    v
}

/// Inspect's `HostConfig`.
fn host_config(c: &Container) -> Value {
    let mut v = json!({
        "AutoRemove": c.spec.auto_remove,
        "Privileged": c.spec.privileged,
        "CapAdd": if c.spec.cap_add.is_empty() { Value::Null } else { json!(c.spec.cap_add) },
        "CapDrop": if c.spec.cap_drop.is_empty() { Value::Null } else { json!(c.spec.cap_drop) },
        "SecurityOpt": if c.spec.security_opt.is_empty() { Value::Null } else { json!(c.spec.security_opt) },
        "MaskedPaths": c.spec.masked_paths,
        "ReadonlyPaths": c.spec.readonly_paths,
        "ReadonlyRootfs": c.spec.readonly_rootfs,
        "NetworkMode": c.spec.asked_mode.as_ref().unwrap_or(&c.spec.network_mode),
        "PidMode": c.spec.pid_mode,
        "IpcMode": if c.spec.ipc_mode.is_empty() { "private" } else { c.spec.ipc_mode.as_str() },
        "UTSMode": c.spec.uts_mode,
        "CgroupnsMode": if c.spec.cgroupns_mode.is_empty() { "private" } else { c.spec.cgroupns_mode.as_str() },
        "UsernsMode": c.spec.userns_mode,
        "Dns": if c.spec.dns.is_empty() { Value::Null } else { json!(c.spec.dns) },
        "DnsSearch": c.spec.dns_search,
        "DnsOptions": c.spec.dns_options,
        "Links": if c.spec.links.is_empty() { Value::Null } else { json!(c.spec.links.iter().map(|l| format!("/{}:/{}/{}", l.name, c.name, l.alias)).collect::<Vec<_>>()) },
        "RestartPolicy": {"Name": c.spec.restart.name, "MaximumRetryCount": c.spec.restart.max_retries},
        "LogConfig": {"Type": c.spec.log_config.kind, "Config": c.spec.log_config.config},
        "Ulimits": super::hostopts::inspect(&c.spec.host_opts, "Ulimits"),
        "Sysctls": super::hostopts::inspect(&c.spec.host_opts, "Sysctls"),
        "Devices": super::hostopts::inspect(&c.spec.host_opts, "Devices"),
        "DeviceCgroupRules": super::hostopts::inspect(&c.spec.host_opts, "DeviceCgroupRules"),
        "GroupAdd": super::hostopts::inspect(&c.spec.host_opts, "GroupAdd"),
        "Binds": c.spec.declared.binds,
        "VolumesFrom": c.spec.declared.volumes_from,
        "PortBindings": c.spec.declared.port_bindings.iter().map(|(port, list)| {
            let list: Vec<Value> = list.iter().map(|b| json!({"HostIp": b.host_ip, "HostPort": b.host_port})).collect();
            (port.clone(), Value::from(list))
        }).collect::<serde_json::Map<_, _>>(),
        "PublishAllPorts": c.spec.declared.publish_all_ports,
    });
    if let (Some(all), Value::Object(rest)) = (v.as_object_mut(), host_config_rest(c)) {
        all.extend(rest);
    }
    if v["Sysctls"].is_null()
        && let Some(all) = v.as_object_mut()
    {
        all.remove("Sysctls");
    }
    if !c.spec.declared.tmpfs.is_empty() {
        v["Tmpfs"] = json!(c.spec.declared.tmpfs);
    }
    if !c.spec.declared.mounts.is_empty() {
        v["Mounts"] = json!(c.spec.declared.mounts);
    }
    if !c.spec.declared.annotations.is_empty() {
        v["Annotations"] = json!(c.spec.declared.annotations);
    }
    if let (Some(all), Value::Object(resources)) = (v.as_object_mut(), resources_json(c)) {
        all.extend(resources);
    }
    v
}

/// Inspect's `HostConfig` fields ctrs keeps no setting of its own for, as
/// Docker shows them unset, with the console size and the extra hosts.
fn host_config_rest(c: &Container) -> Value {
    let extra_hosts: Vec<String> = c.spec.extra_hosts.iter().map(|h| h.split_once(char::is_whitespace).map_or_else(|| h.clone(), |(ip, name)| format!("{name}:{}", ip.trim()))).collect();
    json!({
        "ConsoleSize": c.spec.console_size.map_or([0, 0], |(rows, cols)| [rows, cols]),
        "ExtraHosts": if extra_hosts.is_empty() { Value::Null } else { json!(extra_hosts) },
        "Runtime": "runc",
        "Isolation": "",
        "Cgroup": "",
        "ContainerIDFile": c.spec.declared.container_id_file,
        "VolumeDriver": "",
        "CpuCount": 0,
        "CpuPercent": 0,
        "CpuRealtimePeriod": 0,
        "CpuRealtimeRuntime": 0,
        "IOMaximumBandwidth": 0,
        "IOMaximumIOps": 0,
        "DeviceRequests": null,
        "MemorySwappiness": null,
        "OomKillDisable": null,
    })
}

/// Inspect's `HostConfig` resource fields.
fn resources_json(c: &Container) -> Value {
    json!({
        "ShmSize": if c.spec.limits.shm_size > 0 { c.spec.limits.shm_size } else { 64 << 20 },
        "Memory": c.spec.limits.memory_max,
        "MemoryReservation": c.spec.limits.memory_reservation,
        "MemorySwap": c.spec.limits.memory_swap,
        "NanoCpus": c.spec.limits.nano_cpus,
        "CpuQuota": c.spec.limits.cpu_quota,
        "CpuPeriod": c.spec.limits.cpu_period,
        "CpuShares": match (c.spec.limits.cpu_shares, c.spec.limits.cpu_weight) {
            (0, w) if w > 0 => 2 + (u64::from(w) - 1) * 262_142 / 9999,
            (shares, _) => shares,
        },
        "CpusetCpus": c.spec.limits.cpuset_cpus,
        "CpusetMems": c.spec.limits.cpuset_mems,
        "BlkioWeight": c.spec.limits.blkio_weight,
        "BlkioWeightDevice": device_io_json(&c.spec.device_io, "BlkioWeightDevice", "Weight"),
        "BlkioDeviceReadBps": device_io_json(&c.spec.device_io, "BlkioDeviceReadBps", "Rate"),
        "BlkioDeviceWriteBps": device_io_json(&c.spec.device_io, "BlkioDeviceWriteBps", "Rate"),
        "BlkioDeviceReadIOps": device_io_json(&c.spec.device_io, "BlkioDeviceReadIOps", "Rate"),
        "BlkioDeviceWriteIOps": device_io_json(&c.spec.device_io, "BlkioDeviceWriteIOps", "Rate"),
        "OomScoreAdj": c.spec.oom_score_adj,
        "CgroupParent": c.spec.cgroup_parent,
        "PidsLimit": if c.spec.limits.pids_max > 0 { Value::from(c.spec.limits.pids_max) } else { Value::Null },
    })
}

/// One of inspect's per-device block IO lists.
fn device_io_json(io: &[super::engine::DeviceIo], field: &str, value_key: &str) -> Value {
    Value::Array(io.iter().filter(|d| d.field == field).map(|d| json!({"Path": d.path, value_key: d.value})).collect())
}

pub(super) fn network_settings(c: &Container) -> Value {
    // Another container's namespace: nothing of its own, as Docker shows it.
    if c.spec.network_mode.starts_with("container:") {
        return json!({"SandboxID": "", "SandboxKey": "", "Ports": {}, "Networks": {}});
    }
    json!({"SandboxID": "", "SandboxKey": "", "Ports": ports_map(c), "Networks": {}})
}

/// Docker's state word: `paused` is a running container that is frozen.
fn state_word(c: &Container) -> &'static str {
    if c.paused { "paused" } else { c.status.as_str() }
}

fn net_error(m: String) -> Error {
    if m.contains("not found") {
        Error::NotFound(m)
    } else if m.contains("has active endpoints") || m.contains("a pre-defined network") || m.starts_with("operation is not permitted") {
        Error::Forbidden(m)
    } else if m.contains("already exists") || m.contains("Pool overlaps") {
        Error::Conflict(m)
    } else if m.starts_with("saving the network failed") {
        Error::Internal(m)
    } else {
        Error::BadRequest(m)
    }
}

fn network_json(engine: &Engine, n: &super::network::Network, with_members: bool) -> Value {
    let mut containers = serde_json::Map::new();
    if with_members {
        for (id, name, ip, ip6, endpoint) in engine.network_members(&n.name) {
            containers.insert(
                id.clone(),
                json!({
                    "Name": name,
                    "EndpointID": endpoint.as_ref().map_or(id.as_str(), |e| e.id.as_str()),
                    "MacAddress": endpoint.as_ref().map_or("", |e| e.mac.as_str()),
                    "IPv4Address": ip.filter(|_| !n.no_ipv4).map(|a| format!("{}/{}", super::network::ip_str(a), n.prefix)).unwrap_or_default(),
                    "IPv6Address": match (ip6, &n.v6) {
                        (Some(a), Some(v)) => format!("{}/{}", super::network::ip6_str(a), v.prefix),
                        _ => String::new(),
                    },
                }),
            );
        }
    }
    let ipam = if n.bridge.is_empty() {
        Value::Null
    } else {
        let mut c = json!({"Subnet": n.subnet_str()});
        if n.gateway != [0; 4] {
            c["Gateway"] = super::network::ip_str(n.gateway).into();
        }
        if let Some(r) = n.ip_range_str() {
            c["IPRange"] = r.into();
        }
        if !n.aux.is_empty() {
            c["AuxiliaryAddresses"] = n.aux.iter().map(|(k, ip)| (k.clone(), Value::from(super::network::ip_str(*ip)))).collect::<serde_json::Map<_, _>>().into();
        }
        // An IPv6-only network's IPv4 subnet is Ctrs's own, not shown.
        let mut configs = if n.no_ipv4 { Vec::new() } else { vec![c] };
        if let Some(v) = &n.v6 {
            let mut c = json!({"Subnet": v.subnet_str()});
            if v.gateway != [0; 16] {
                c["Gateway"] = super::network::ip6_str(v.gateway).into();
            }
            if let Some(r) = v.ip_range_str() {
                c["IPRange"] = r.into();
            }
            if !v.aux.is_empty() {
                c["AuxiliaryAddresses"] = v.aux.iter().map(|(k, ip)| (k.clone(), Value::from(super::network::ip6_str(*ip)))).collect::<serde_json::Map<_, _>>().into();
            }
            configs.push(c);
        }
        Value::Array(configs)
    };
    let mut v = json!({
        "Name": n.name,
        "Id": n.id,
        "Created": time::rfc3339(std::time::UNIX_EPOCH + Duration::from_nanos(n.created_ns)),
        "Scope": "local",
        "Driver": n.driver,
        "EnableIPv4": !n.no_ipv4,
        "EnableIPv6": n.v6.is_some(),
        "IPAM": {"Driver": "default", "Options": if n.ipam_options.is_object() { n.ipam_options.clone() } else { Value::Null }, "Config": ipam},
        "Internal": n.internal,
        "Attachable": n.attachable,
        "Ingress": false,
        "ConfigFrom": {"Network": ""},
        "ConfigOnly": false,
        "Options": if n.options.is_object() { n.options.clone() } else { json!({}) },
        "Labels": if n.labels.is_object() { n.labels.clone() } else { json!({}) },
    });
    if with_members {
        v["Containers"] = Value::Object(containers);
    }
    v
}

/// moby's IPAM `Status` of a network (API 1.52): for each subnet, the
/// addresses its pool holds and how many of its range are still free. A
/// pool holds its first address (an IPv4 /31's or /32's excepted), an
/// IPv4 subnet's broadcast address likewise, then the gateway, the
/// auxiliary addresses and each connected endpoint's address.
fn ipam_status(n: &super::network::Network, members: &[super::engine::Member]) -> Value {
    fn subnet(bits: u32, base: u128, prefix: u8, range: Option<(u128, u8)>, mut held: std::collections::BTreeSet<u128>) -> Value {
        let size = |prefix: u8| 1u128.checked_shl(bits - u32::from(prefix.min(bits as u8))).unwrap_or(u128::MAX);
        let host = size(prefix);
        if bits == 128 || host > 2 {
            held.insert(base);
        }
        if bits == 32 && host > 2 {
            held.insert(base + host - 1);
        }
        let (range_base, range_prefix) = range.unwrap_or((base, prefix));
        let span = size(range_prefix);
        let in_range = held.iter().filter(|a| **a >= range_base && **a - range_base < span).count() as u128;
        json!({"IPsInUse": held.len() as u64, "DynamicIPsAvailable": u64::try_from(span.saturating_sub(in_range)).unwrap_or(u64::MAX)})
    }
    let mut subnets = serde_json::Map::new();
    if !n.bridge.is_empty() && !n.no_ipv4 {
        let v4 = |a: [u8; 4]| u128::from(u32::from_be_bytes(a));
        let mut held: std::collections::BTreeSet<u128> = members.iter().filter(|m| m.4.is_some()).filter_map(|m| m.2).map(v4).collect();
        held.extend(n.aux.values().copied().map(v4));
        if n.gateway != [0; 4] {
            held.insert(v4(n.gateway));
        }
        subnets.insert(n.subnet_str(), subnet(32, v4(n.subnet), n.prefix, n.ip_range.map(|(a, p)| (v4(a), p)), held));
    }
    if let Some(v6) = n.v6.as_ref().filter(|_| !n.bridge.is_empty()) {
        let mut held: std::collections::BTreeSet<u128> = members.iter().filter(|m| m.4.is_some()).filter_map(|m| m.3).map(u128::from_be_bytes).collect();
        held.extend(v6.aux.values().copied().map(u128::from_be_bytes));
        if v6.gateway != [0; 16] {
            held.insert(u128::from_be_bytes(v6.gateway));
        }
        subnets.insert(v6.subnet_str(), subnet(128, u128::from_be_bytes(v6.subnet), v6.prefix, v6.ip_range.map(|(a, p)| (u128::from_be_bytes(a), p)), held));
    }
    if subnets.is_empty() { json!({"IPAM": {}}) } else { json!({"IPAM": {"Subnets": subnets}}) }
}

fn network_matches(f: &Filters, dangling: Option<bool>, engine: &Engine, n: &super::network::Network) -> bool {
    let labels = if n.labels.is_object() { n.labels.clone() } else { json!({}) };
    f.name(&n.name)
        && f.any("id", |v| n.id.starts_with(v))
        && f.any("driver", |v| v == n.driver)
        && f.labels(&labels)
        && f.any("scope", |v| v == "local")
        && f.any("type", |v| (v == "custom") != n.builtin())
        && dangling.is_none_or(|d| d == (!n.builtin() && engine.network_members(&n.name).is_empty()))
}

const NETWORK_FILTERS: &[&str] = &["name", "id", "driver", "label", "label!", "scope", "type", "dangling"];

fn networks(req: &Request, engine: &Engine) -> Result<Shaped, Error> {
    let f = filters(req, NETWORK_FILTERS)?;
    let dangling = f.bool("dangling").map_err(Error::BadRequest)?;
    if let Some(bad) = f.values("type").and_then(|v| v.iter().find(|v| !matches!(v.as_str(), "builtin" | "custom"))) {
        return Err(Error::BadRequest(format!("invalid filter: 'type'='{bad}'")));
    }
    let list: Vec<super::network::Network> = engine.lock_net().all().to_vec();
    Ok(Shaped { value: Value::Array(list.iter().filter(|n| network_matches(&f, dangling, engine, n)).map(|n| network_json(engine, n, false)).collect()), shape: &shape::NETWORK_LIST })
}

/// `GET /networks/{id}`, with the IPAM `Status` from API 1.52.
fn network_inspect(req: &Request, engine: &Engine, key: &str) -> Result<Shaped, Error> {
    let n = engine.lock_net().asked(key).cloned().map_err(net_error)?;
    let mut v = network_json(engine, &n, true);
    if req.api_at_least("1.52") {
        v["Status"] = ipam_status(&n, &engine.network_members(&n.name));
    }
    Ok(Shaped { value: v, shape: &shape::NETWORK })
}

fn network_create(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let body: Value = request::read(req, &request::NETWORK_CREATE)?;
    let name = body["Name"].as_str().unwrap_or_default();
    match body["Driver"].as_str().unwrap_or("bridge") {
        "" | "bridge" => {}
        d @ ("host" | "null" | "overlay" | "macvlan" | "ipvlan") => return Err(Error::BadRequest(format!("Ctrs supports only bridge networks, not {d}"))),
        d => return Err(Error::NotFound(format!("plugin \"{d}\" not found"))),
    }
    let from = body["ConfigFrom"]["Network"].as_str().is_some_and(|n| !n.is_empty());
    if from || body["ConfigOnly"].as_bool() == Some(true) {
        return Err(Error::BadRequest("Ctrs has no networks that only hold a configuration (--config-only, --config-from)".into()));
    }
    if body["Ingress"].as_bool() == Some(true) || matches!(body["Scope"].as_str(), Some("swarm" | "global")) {
        return Err(Error::BadRequest("Ctrs has no swarm networks (--ingress, --scope)".into()));
    }
    let ipv6 = body["EnableIPv6"].as_bool() == Some(true);
    let (ipam, ipam6) = super::network::parse_ipam_both(&body["IPAM"], ipv6).map_err(Error::BadRequest)?;
    let settings = super::network::Settings {
        labels: body["Labels"].clone(),
        internal: body["Internal"].as_bool().unwrap_or(false),
        attachable: body["Attachable"].as_bool().unwrap_or(false),
        options: body["Options"].clone(),
        ipam_options: body["IPAM"]["Options"].clone(),
        ipam,
        ipv6,
        no_ipv4: req.api_at_least("1.48") && body["EnableIPv4"].as_bool() == Some(false),
        ipam6,
    };
    let n = engine.network_create(name, settings).map_err(net_error)?;
    Ok(json!({"Id": n.id, "Warning": ""}))
}

pub(super) fn network_prune(req: &Request, engine: &Engine) -> Result<Value, Error> {
    let f = filters(req, &["until", "label", "label!"])?;
    let until = f.until(std::time::SystemTime::now()).map_err(Error::BadRequest)?;
    let nets = engine.lock_net();
    let unused: Vec<String> = nets
        .all()
        .iter()
        .filter(|n| !n.builtin() && !nets.in_use(&n.name) && f.labels(if n.labels.is_object() { &n.labels } else { &Value::Null }))
        .filter(|n| until.is_none_or(|u| time::Timestamp::from_unix_nanos(n.created_ns) <= u))
        .map(|n| n.name.clone())
        .collect();
    drop(nets);
    // A container may have come to one meanwhile: it stays, and is not named.
    let deleted = engine.networks_remove_unused(&unused);
    engine.emit_prune("network", 0);
    Ok(json!({"NetworksDeleted": deleted}))
}

fn wait(req: &Request, engine: &Engine, id: &str, w: &mut UnixStream) -> io::Result<Next> {
    let condition = req.query("condition").filter(|c| !c.is_empty()).unwrap_or("not-running");
    if !matches!(condition, "not-running" | "next-exit" | "removed") {
        error(w, Error::BadRequest(format!("invalid condition: {condition:?}")))?;
        return Ok(Next::KeepAlive);
    }
    let awaited = match engine.await_exit(id, condition) {
        Ok(awaited) => awaited,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    // Headers go out first: clients take them as "the wait is registered"
    // and only then start the container.
    http::begin_stream(w, 200, "application/json")?;
    let body = match engine.wait_while(&awaited, &|| !super::ops::left(w)) {
        Ok(None) => return Ok(Next::Close),
        Ok(Some(code)) => json!({"StatusCode": code, "Error": null}),
        // Never 0, which reads as success; -1 is Docker's for a wait that failed.
        Err(e) => json!({"StatusCode": -1, "Error": {"Message": super::engine::error_text(&e)}}),
    };
    http::chunk(w, format!("{body}\n").as_bytes())?;
    http::end(w)?;
    Ok(Next::KeepAlive)
}

fn attach(req: &Request, engine: &Arc<Engine>, key: &str, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    let keys = match attach_detach_keys(req) {
        Ok(keys) => keys,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let (want_out, want_err, want_in) = (req.flag("stdout"), req.flag("stderr"), req.flag("stdin"));
    let with_log = req.flag("logs");
    let joined = if with_log { engine.attach_after_log(key) } else { engine.attach(key).map(|joined| (joined, None)) };
    let ((id, tty, rx, run), log) = match joined {
        Ok(v) => v,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    http::hijack(w, req.header("Upgrade").is_some(), !tty && req.api_at_least("1.42"))?;
    // As moby's `containerAttach`: the log first, if asked for, and then the
    // output from there on, if that is asked for.
    let mut stream = req.flag("stream");
    if with_log {
        one_piece_buffer(w);
        match log {
            Some(logs) => attached_log(logs, want_out, want_err, &rx, w)?,
            None => {
                let line = "Error attaching: configured logging driver does not support reading\n";
                if tty { io::Write::write_all(w, line.as_bytes())? } else { http::mux_frame(w, Stream::Stdout as u8, line.as_bytes())? }
                stream = false;
            }
        }
    }
    if !stream {
        let _ = w.shutdown(std::net::Shutdown::Write);
        return Ok(Next::Close);
    }
    if want_in {
        // `StdinOnce`: else the input stays open for the next client, and
        // the program goes on. `docker run -i` sets it, `docker run -di` not.
        let once = engine.with(&id, |c| c.spec.attach.stdin_once).unwrap_or(true);
        let detach = tty.then(|| Detach { keys, container: id.clone(), exec: None });
        forward_stdin(engine.clone(), id, Some(run), once, detach, r)?;
    }
    pump(rx, tty, want_out, want_err, w)?;
    let _ = w.shutdown(std::net::Shutdown::Write);
    Ok(Next::Close)
}

/// Sends an attached client what the container said before, framed as its
/// output is. Each write counts as progress on that output, which waits.
fn attached_log(logs: super::engine::Logs, want_out: bool, want_err: bool, rx: &super::output::Output, w: &mut UnixStream) -> io::Result<()> {
    let mut out = Vec::with_capacity(PUMP_PIECE);
    for (stream, data) in logs.past.tail(None).map(|r| (r.stream, r.data)).chain(logs.unfinished) {
        let wanted = match stream {
            Stream::Stdout => want_out,
            Stream::Stderr => want_err,
        };
        if !wanted {
            continue;
        }
        if logs.tty { out.extend_from_slice(&data) } else { http::mux_frame(&mut out, stream as u8, &data)? }
        if out.len() >= PUMP_PIECE / 2 {
            io::Write::write_all(w, &out)?;
            rx.progress();
            out.clear();
        }
    }
    io::Write::write_all(w, &out)?;
    rx.progress();
    Ok(())
}

/// moby's `daemon.ContainerAttach` reads `detachKeys` through
/// `term.ToBytes` before it looks the container up, and refuses keys it
/// cannot read as an invalid parameter (`daemon/attach.go`).
fn attach_detach_keys(req: &Request) -> Result<Vec<u8>, Error> {
    let keys = req.query("detachKeys").unwrap_or_default();
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    detach_key_bytes(keys).ok_or_else(|| Error::BadRequest(format!("Invalid detach keys ({keys}) provided")))
}

/// Copies the client's side of a hijacked connection into the process's
/// stdin (a container's for its run `run`), on its own thread, ending with
/// CloseStdin at EOF if the client's end is to be the process's (`ends`).
/// The keys of `detach` end the client's connection, and nothing else.
fn forward_stdin(engine: Arc<Engine>, id: String, run: Option<u64>, ends: bool, detach: Option<Detach>, r: &mut dyn http::DynBufRead) -> io::Result<()> {
    // Anything the client sent right behind the request is already buffered.
    let concrete = r.as_any_mut().downcast_mut::<BufReader<UnixStream>>().ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "attach stdin needs the socket"))?;
    let mut early = io::Cursor::new(concrete.buffer().to_vec());
    let stream = concrete.get_ref().try_clone()?;
    std::thread::Builder::new().name("ctrs-stdin".into()).spawn(move || {
        let keys = match &detach {
            Some(d) if d.keys.is_empty() => DEFAULT_DETACH_KEYS.to_vec(),
            Some(d) => d.keys.clone(),
            None => Vec::new(),
        };
        let ended = std::cell::Cell::new(false);
        let mut input = EscapeProxy::new(
            |buf: &mut [u8]| {
                let mut n = io::Read::read(&mut early, buf)?;
                if n == 0 {
                    wait_readable(&stream);
                    n = io::Read::read(&mut &stream, buf)?;
                    ended.set(n == 0);
                }
                Ok(n)
            },
            keys,
        );
        // Read at the protocol's chunk size: smaller reads become one
        // `Input` frame each, and per-frame cost capped bulk stdin near
        // half the link's rate.
        let mut buf = vec![0u8; ctrs_proto::MAX_OUTPUT_CHUNK];
        loop {
            let (n, detached) = match input.read(&mut buf) {
                Err(_) => break,
                Ok(Proxied::Data(0)) if ended.get() => break,
                // The start of the keys: held until what comes next.
                Ok(Proxied::Data(0)) => continue,
                Ok(Proxied::Data(n)) => (n, false),
                Ok(Proxied::Escape(n)) => (n, true),
            };
            if n > 0 && engine.input(&id, run, &buf[..n]).is_err() {
                return;
            }
            if let Some(d) = detach.as_ref().filter(|_| detached) {
                match &d.exec {
                    Some(exec) => engine.emit_container("exec_detach", &d.container, &[("execID", exec.clone())]),
                    None => engine.emit_container("detach", &d.container, &[]),
                }
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
        if ends {
            let _ = engine.close_stdin(&id, run);
        }
    })?;
    Ok(())
}

/// What ends a terminal client's connection from its side: the keys, `^P^Q`
/// where none are given, as moby looks for them in what a client sends. The
/// `docker` command takes them out itself, and libraries leave it to the
/// engine.
struct Detach {
    keys: Vec<u8>,
    container: String,
    exec: Option<String>,
}

/// Waits until a read of `stream` will not block. macOS can leave a thread
/// blocked in recv on a unix socket asleep through the peer's half-close when
/// it closely follows data, though the next read would see the end. For
/// `docker run -i` that was a process waiting forever for the end of its input,
/// in 1 to 5 runs in 100. poll is woken for it.
pub(super) fn wait_readable(stream: &UnixStream) {
    let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: one valid pollfd. Any other failure leaves the read to block or to
    // report it, as without this.
    while unsafe { libc::poll(&mut fd, 1, -1) } == -1 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {}
}

/// Sends output to an attached client: raw for a terminal, Docker's
/// multiplexed frames otherwise. Ends when the process exits. A stream cut
/// short ends with a system-error frame (type 3), which the Docker CLI
/// reports as an error, exiting non-zero; a terminal's raw stream has no
/// way to say so. Each chunk goes out in pieces of at most `PUMP_PIECE`,
/// and each piece written counts as progress, so a client that reads
/// slowly is not taken for one that stopped. While there is no output, it
/// asks every second whether the client is still there: a process may say
/// nothing for days, and each client that went would leave its thread and
/// its sockets behind.
fn pump(rx: super::output::Output, tty: bool, want_out: bool, want_err: bool, w: &mut UnixStream) -> io::Result<()> {
    one_piece_buffer(w);
    loop {
        let (stream, data) = match rx.recv_timeout(std::time::Duration::from_secs(1)) {
            Ok(chunk) => chunk,
            Err(mpsc::RecvTimeoutError::Timeout) if super::ops::left(w) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let wanted = match stream {
            Stream::Stdout => want_out,
            Stream::Stderr => want_err,
        };
        if !wanted {
            // Nothing is written that would tell.
            if super::ops::left(w) {
                return Ok(());
            }
            continue;
        }
        for piece in data.chunks(PUMP_PIECE) {
            if tty {
                io::Write::write_all(w, piece)?;
            } else {
                http::mux_frame(w, stream as u8, piece)?;
            }
            rx.progress();
        }
    }
    if rx.cut() && !tty {
        http::mux_frame(w, 3, OUTPUT_CUT.as_bytes())?;
    }
    Ok(())
}

/// Makes the socket's buffer one piece, so that a client that reads slowly
/// shows progress.
fn one_piece_buffer(w: &UnixStream) {
    // Linux keeps a writer blocked on a full Unix socket until all but a
    // quarter of its buffer has been read, 156 KiB of the default 208 KiB,
    // so a client reading 64 KiB a second would show no progress for over
    // `output::GRACE`. Linux doubles the size it is given: this makes the
    // buffer one piece.
    #[cfg(target_os = "linux")]
    {
        let size = (PUMP_PIECE / 2) as libc::c_int;
        // SAFETY: setsockopt with an int of the stated size on a socket we own.
        unsafe { libc::setsockopt(w.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF, (&size as *const libc::c_int).cast(), size_of::<libc::c_int>() as libc::socklen_t) };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = w;
}

/// The most of a chunk `pump` writes before it counts progress.
const PUMP_PIECE: usize = 64 << 10;

/// What a stream cut short ends with.
const OUTPUT_CUT: &str = "the output stream was cut short: this client fell behind reading it";

fn resize(req: &Request, engine: &Engine, key: &str) -> Result<(), Error> {
    // moby's Uint32Value: digits alone, with `-` a number out of range.
    let n = |k: &str, what: &str| {
        let v = req.query(k).unwrap_or_default();
        let digits = v.strip_prefix('-').unwrap_or(v);
        let why = match digits.parse::<u32>() {
            _ if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) => "invalid syntax",
            Ok(n) if digits.len() == v.len() => return Ok(u16::try_from(n).unwrap_or(0)),
            _ => "value out of range",
        };
        Err(Error::BadRequest(format!("invalid resize {what} {v:?}: {why}")))
    };
    let (rows, cols) = (n("h", "height")?, n("w", "width")?);
    if rows == 0 || cols == 0 {
        return Ok(());
    }
    engine.resize(key, rows, cols)
}

fn exec_create(req: &Request, engine: &Engine, key: &str) -> Result<Value, Error> {
    let body: Value = request::read(req, &request::EXEC_CREATE)?;
    // The managed builder refuses new sessions while it is stale or foreign;
    // draining sessions are untouched.
    if let Some(e) = super::builder::exec_session_gate(engine, key) {
        return Err(e);
    }
    let detach = body["DetachKeys"].as_str().unwrap_or_default();
    let detach_keys = if detach.is_empty() { Vec::new() } else { detach_key_bytes(detach).ok_or_else(|| Error::Internal(format!("Invalid escape keys ({detach}) provided")))? };
    let user = body["User"].as_str().unwrap_or_default();
    if !user.is_empty() {
        let id = engine.resolve(key)?;
        check_exec_user(engine, &id, user)?;
    }
    let config = ExecConfig {
        console_size: console_size(&body["ConsoleSize"]),
        argv: strings(&body["Cmd"]).unwrap_or_default(),
        env: strings(&body["Env"]).unwrap_or_default(),
        cwd: body["WorkingDir"].as_str().unwrap_or_default().to_owned(),
        user: body["User"].as_str().unwrap_or_default().to_owned(),
        tty: body["Tty"].as_bool().unwrap_or(false),
        stdin: body["AttachStdin"].as_bool().unwrap_or(false),
        privileged: body["Privileged"].as_bool().unwrap_or(false),
        internal: false,
        detach_keys,
    };
    // An exec with no working directory or user inherits the container's.
    let config = engine.with(key, |c| ExecConfig {
        cwd: if config.cwd.is_empty() { c.spec.cwd.clone() } else { config.cwd.clone() },
        user: if config.user.is_empty() { c.spec.user.clone() } else { config.user.clone() },
        privileged: config.privileged || c.spec.privileged,
        ..config.clone()
    })?;
    let id = engine.exec_create(key, config)?;
    Ok(json!({"Id": id}))
}

fn exec_start(req: &Request, engine: &Arc<Engine>, id: &str, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    let body = match request::read(req, &request::EXEC_START) {
        Ok(body) => body,
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let detach = body["Detach"].as_bool().unwrap_or(false);
    // As with moby, the client's own `Tty` says whether it takes the output
    // as it comes or framed, whatever the exec was made with.
    let raw = body["Tty"].as_bool().unwrap_or(false);
    if let Some(size) = console_size(&body["ConsoleSize"]).filter(|_| raw) {
        engine.exec_console(id, size);
    }
    let (stdin, keys, container) = engine.with_exec(id, |e| (e.config.stdin, e.config.detach_keys.clone(), e.container_id.clone())).unwrap_or_default();
    let (tty, rx) = match engine.exec_start(id, super::output::Reader::Client) {
        Ok(v) => v,
        Err(e @ (Error::NotFound(_) | Error::Conflict(_))) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
        Err(e) if detach => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
        // Docker answers an attached exec before it starts the program,
        // so why it could not start is the stream's last line.
        Err(e) => {
            http::hijack(w, req.header("Upgrade").is_some(), !raw && req.api_at_least("1.42"))?;
            let line = format!("{}\r\n", super::engine::error_text(&e));
            if raw { io::Write::write_all(w, line.as_bytes())? } else { http::mux_frame(w, Stream::Stdout as u8, line.as_bytes())? }
            let _ = w.shutdown(std::net::Shutdown::Write);
            return Ok(Next::Close);
        }
    };
    if detach {
        // Nobody will read the output; let it drain on its own thread.
        std::thread::spawn(move || for _ in rx {});
        http::empty(w)?;
        return Ok(Next::KeepAlive);
    }
    http::hijack(w, req.header("Upgrade").is_some(), !raw && req.api_at_least("1.42"))?;
    if stdin {
        let detach = tty.then(|| Detach { keys, container, exec: Some(id.to_owned()) });
        forward_stdin(engine.clone(), id.to_owned(), None, true, detach, r)?;
    }
    pump(rx, raw, true, true, w)?;
    let _ = w.shutdown(std::net::Shutdown::Write);
    Ok(Next::Close)
}

fn exec_inspect(e: &super::engine::Exec) -> Shaped {
    let mut process = json!({
        "entrypoint": e.config.argv.first(),
        "arguments": e.config.argv.iter().skip(1).collect::<Vec<_>>(),
        "tty": e.config.tty,
        "privileged": false,
    });
    if !e.config.user.is_empty() {
        process["user"] = e.config.user.clone().into();
    }
    let value = json!({
        "ID": e.id,
        "ContainerID": e.container_id,
        "Running": e.running,
        "ExitCode": e.exit_code,
        "Pid": e.pid,
        "OpenStdin": e.config.stdin,
        "OpenStdout": true,
        "OpenStderr": true,
        "CanRemove": false,
        "DetachKeys": ctrs_image::b64::encode(&e.config.detach_keys),
        "ProcessConfig": process,
    });
    Shaped { value, shape: &shape::EXEC }
}

/// moby's `term.ToBytes`: comma-separated keys, each one character,
/// `ctrl-@` to `ctrl-_`, or `DEL`; None for any other.
fn detach_key_bytes(keys: &str) -> Option<Vec<u8>> {
    const CTRL: &str = "@abcdefghijklmnopqrstuvwxyz[\\]^_";
    keys.split(',')
        .map(|key| match key.as_bytes() {
            [one] => Some(*one),
            _ if key == "DEL" => Some(127),
            _ => key.strip_prefix("ctrl-").filter(|c| c.len() == 1).and_then(|c| CTRL.find(c)).map(|i| i as u8),
        })
        .collect()
}

/// moby's exec create looks its `User` up in the container's own
/// /etc/passwd and /etc/group (a missing file names no one), before any
/// client attaches: a name either lacks is refused in moby/sys/user's
/// words. Numeric ids need no entry.
fn check_exec_user(engine: &Engine, id: &str, user: &str) -> Result<(), Error> {
    let (name, group) = user.split_once(':').map_or((user, None), |(u, g)| (u, Some(g)));
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    for (kind, value, file) in [("user", Some(name), "/etc/passwd"), ("group", group, "/etc/group")] {
        let Some(value) = value.filter(|v| !v.is_empty() && !numeric(v)) else { continue };
        let Some(text) = container_file(engine, id, file) else { continue };
        if !text.lines().any(|l| l.split(':').next() == Some(value)) {
            return Err(Error::BadRequest(format!("unable to find {kind} {value}: no matching entries in {} file", file.trim_start_matches("/etc/"))));
        }
    }
    Ok(())
}

/// A file of container `id`'s, read through the guest's `docker cp`;
/// empty if it is not there, None if it cannot be read as a file or the
/// guest cannot be asked, which leaves the lookup to the exec's start.
fn container_file(engine: &Engine, id: &str, path: &str) -> Option<String> {
    use std::io::Read;
    let copy = engine.copy(id, ctrs_proto::copy_op::OUT, path, 0, CopyOwner::Archive).ok()?;
    let mut f = std::fs::File::from(copy.stream.fd.try_clone().ok()?);
    let frame = guest_frame(&mut f).ok()?;
    let _stream = copy.answered();
    match ctrs_proto::decode(&frame).ok()? {
        ctrs_proto::Msg::CopyStat { .. } => {}
        ctrs_proto::Msg::Error(m) if m.starts_with("notfound: ") => return Some(String::new()),
        _ => return None,
    }
    let mut tar = Vec::new();
    f.take(8 << 20).read_to_end(&mut tar).ok()?;
    tar_first_file(&tar).map(|b| String::from_utf8_lossy(b).into_owned())
}

/// The content of a tar's first regular file, past any PAX or GNU
/// long-name headers before it.
fn tar_first_file(tar: &[u8]) -> Option<&[u8]> {
    let mut at = 0;
    while let Some(h) = tar.get(at..at + 512) {
        let field = std::str::from_utf8(&h[124..136]).ok()?.trim_matches(|c: char| c == '\0' || c == ' ');
        let size = usize::from_str_radix(field, 8).ok()?;
        let body = tar.get(at + 512..at + 512 + size)?;
        match h[156] {
            b'0' | 0 => return Some(body),
            b'x' | b'g' | b'L' | b'K' => at += 512 + size.div_ceil(512) * 512,
            _ => return None,
        }
    }
    None
}

/// moby's create makes the container's working directory in its root
/// filesystem: a path there that is a file, or under one, fails the
/// create in its words. A missing one is made at start, and a link is
/// followed then.
fn check_workdir(engine: &Engine, id: &str, cwd: &str) -> Result<(), Error> {
    if cwd.is_empty() || cwd == "/" {
        return Ok(());
    }
    let not_dir = |mode: u32| !matches!(mode & 0o170000, 0o040000 | 0o120000);
    match path_mode(engine, id, cwd) {
        Some(PathMode::Mode(m)) if not_dir(m) => Err(Error::Internal(format!("Cannot mkdir: {cwd} is not a directory"))),
        Some(PathMode::Missing) => {
            let parts: Vec<&str> = cwd.split('/').filter(|p| !p.is_empty()).collect();
            for n in 1..parts.len() {
                match path_mode(engine, id, &format!("/{}", parts[..n].join("/"))) {
                    Some(PathMode::Mode(m)) if not_dir(m) => return Err(Error::Internal(format!("lstat /{}: not a directory", parts[..=n].join("/")))),
                    Some(PathMode::Mode(_)) => {}
                    _ => break,
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// What a path in a container is, by the guest's `docker cp` stat.
enum PathMode {
    /// Its `st_mode` in the guest's Linux bits.
    Mode(u32),
    /// Not there, or under a file: `docker cp` tells the two apart no more
    /// than its error does.
    Missing,
}

/// What the guest finds at `path` in container `id`; None when the guest
/// cannot be asked, which leaves the check to the start.
fn path_mode(engine: &Engine, id: &str, path: &str) -> Option<PathMode> {
    let copy = engine.copy(id, ctrs_proto::copy_op::STAT, path, 0, CopyOwner::Archive).ok()?;
    let mut f = std::fs::File::from(copy.stream.fd.try_clone().ok()?);
    match ctrs_proto::decode(&guest_frame(&mut f).ok()?).ok()? {
        ctrs_proto::Msg::CopyStat { entry, .. } => Some(PathMode::Mode(entry.mode)),
        ctrs_proto::Msg::Error(m) if m.starts_with("notfound: ") => Some(PathMode::Missing),
        _ => None,
    }
}

fn logs(req: &Request, engine: &Engine, id: &str, w: &mut UnixStream) -> io::Result<Next> {
    use super::logfile::{Record, parse_tail, parse_time};
    let (want_out, want_err, stamps, details) = (req.flag("stdout"), req.flag("stderr"), req.flag("timestamps"), req.flag("details"));
    if !want_out && !want_err {
        error(w, Error::BadRequest("Bad parameters: you must choose at least one stream".into()))?;
        return Ok(Next::KeepAlive);
    }
    let tail = parse_tail(req.query("tail"));
    let bound = |key: &str| parse_time(req.query(key).unwrap_or_default()).map_err(|e| Error::BadRequest(format!("invalid value for {key:?}: {e}")));
    let (since, until) = match (bound("since"), bound("until")) {
        (Ok(since), Ok(until)) => (since, until),
        (Err(e), _) | (_, Err(e)) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let json_lines = match req.query("format").unwrap_or_default() {
        _ if !req.api_at_least("1.54") => false,
        "" => http::accept_strict(req, &http::JSON_STREAMS).is_some(),
        "json" => true,
        _ => {
            error(w, Error::BadRequest("unsupported log format".into()))?;
            return Ok(Next::KeepAlive);
        }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    // An `until` already past ends the answer with what is stored.
    let follow = req.flag("follow") && until.is_none_or(|u| u > now);
    let logs = match engine.logs(id, follow) {
        Ok(Some(l)) => l,
        Ok(None) => {
            http::error(w, 501, "configured logging driver does not support reading")?;
            return Ok(Next::KeepAlive);
        }
        Err(e) => {
            error(w, e)?;
            return Ok(Next::KeepAlive);
        }
    };
    let tty = logs.tty;
    let attrs = if details && !logs.details.is_empty() { format!("{} ", logs.details) } else { String::new() };
    let content_type = match () {
        _ if json_lines => http::negotiate(req, &http::JSON_STREAMS, "application/x-ndjson"),
        _ if tty => "application/vnd.docker.raw-stream",
        _ => "application/vnd.docker.multiplexed-stream",
    };
    http::begin_stream(w, 200, content_type)?;
    let separator = if content_type == "application/json-seq" { "\u{1e}" } else { "" };
    let pairs: Vec<Value> = logs.details.split(',').filter_map(|kv| kv.split_once('=')).map(|(k, v)| json!({"Key": k, "Value": v})).collect();
    // Frames are gathered into chunks of up to 32 KiB: one write per line
    // would make a long log slow to read.
    let mut out = Vec::with_capacity(40 << 10);
    let mut line = Vec::new();
    let mut put = |r: &Record, out: &mut Vec<u8>| -> io::Result<()> {
        let wanted = match r.stream {
            Stream::Stdout => want_out,
            Stream::Stderr => want_err,
        };
        if !wanted || since.is_some_and(|s| r.time < s) {
            return Ok(());
        }
        if json_lines {
            let mut m = json!({
                "Line": String::from_utf8_lossy(&r.data),
                "Source": match r.stream {
                    Stream::Stdout => "stdout",
                    Stream::Stderr => "stderr",
                },
                "Timestamp": time::rfc3339(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(r.time)),
            });
            if details && !pairs.is_empty() {
                m["Attrs"] = Value::Array(pairs.clone());
            }
            out.extend_from_slice(format!("{separator}{}\n", shape::to_string(&m, &shape::LOG_MESSAGE)).as_bytes());
            return Ok(());
        }
        let data = if stamps || !attrs.is_empty() {
            line.clear();
            if stamps {
                line.extend_from_slice(time::rfc3339(std::time::UNIX_EPOCH + std::time::Duration::from_nanos(r.time)).as_bytes());
                line.push(b' ');
            }
            line.extend_from_slice(attrs.as_bytes());
            line.extend_from_slice(&r.data);
            &line[..]
        } else {
            &r.data[..]
        };
        if tty { out.extend_from_slice(data) } else { http::mux_frame(out, r.stream as u8, data)? }
        Ok(())
    };
    let past_until = |r: &Record| until.is_some_and(|u| r.time > u);
    let mut ended = false;
    for r in logs.past.tail(tail) {
        if past_until(&r) {
            ended = true;
            break;
        }
        put(&r, &mut out)?;
        if out.len() >= 32 << 10 {
            http::chunk(w, &out)?;
            out.clear();
        }
    }
    http::chunk(w, &out)?;
    out.clear();
    if let (Some(mut live), false) = (logs.live, ended) {
        'live: while let Some(r) = live.recv_while(|| !super::ops::left(w)) {
            let mut next = Some(r);
            // Whatever else is already waiting goes in the same chunk.
            while let Some(r) = next {
                if past_until(&r) {
                    http::chunk(w, &out)?;
                    break 'live;
                }
                put(&r, &mut out)?;
                next = if out.len() < 32 << 10 { live.try_recv() } else { None };
            }
            // With nothing in it for the client, no write would tell.
            if out.is_empty() && super::ops::left(w) {
                return Ok(Next::Close);
            }
            http::chunk(w, &out)?;
            out.clear();
        }
    }
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// `KILL`, `SIGTERM`, `9` … as a Linux signal number: it is delivered in
/// the guest, and macOS numbers several signals differently.
/// One frame from a guest copy connection.
pub(super) fn guest_frame(f: &mut std::fs::File) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = vec![0u8; 4];
    f.read_exact(&mut buf)?;
    let len = ctrs_proto::frame_len(buf[..4].try_into().expect("4 bytes")).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}")))?;
    buf.resize(len, 0);
    f.read_exact(&mut buf[4..])?;
    Ok(buf)
}

/// Sends a copy-in archive as `copy_flags::CHUNKED` chunks, then the empty
/// one that ends it. An error is the archive's own source failing; if the
/// guest stops reading (it refused, and says why) sending just stops.
pub(super) fn send_chunks(archive: &mut dyn io::Read, to_guest: &mut impl io::Write) -> io::Result<()> {
    let mut buf = vec![0u8; 4 + (256 << 10)];
    loop {
        let n = match archive.read(&mut buf[4..]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        buf[..4].copy_from_slice(&(n as u32).to_le_bytes());
        if to_guest.write_all(&buf[..4 + n]).is_err() || n == 0 {
            return Ok(());
        }
    }
}

/// The guest says why a copy failed; Docker's status codes follow from it.
/// A `docker cp` failure as moby words it: a path that is not there names
/// the container as the client did.
fn archive_error(m: &str, path: &str, key: &str) -> Error {
    if m.starts_with("notfound: ") {
        return Error::NotFound(format!("Could not find the file {path} in container {key}"));
    }
    copy_error(m)
}

pub(super) fn copy_error(m: &str) -> Error {
    if let Some(m) = m.strip_prefix("notfound: ") {
        Error::NotFound(m.to_owned())
    } else if let Some(m) = m.strip_prefix("notdir: ") {
        Error::BadRequest(m.to_owned())
    } else if m.contains("no such container") {
        Error::NotFound(m.to_owned())
    } else if m.contains("No space left on device") {
        Error::Internal(m.to_owned())
    } else {
        Error::BadRequest(m.to_owned())
    }
}

/// Go's `os.FileMode` bits, which the CLI reads from the stat header.
fn go_file_mode(mode: u32) -> u32 {
    let mut m = mode & 0o777;
    m |= match mode & 0o170000 {
        0o040000 => 1 << 31,
        0o120000 => 1 << 27,
        0o060000 => 1 << 26,
        0o020000 => (1 << 26) | (1 << 21),
        0o010000 => 1 << 25,
        0o140000 => 1 << 24,
        _ => 0,
    };
    if mode & 0o4000 != 0 {
        m |= 1 << 23;
    }
    if mode & 0o2000 != 0 {
        m |= 1 << 22;
    }
    if mode & 0o1000 != 0 {
        m |= 1 << 20;
    }
    m
}

fn path_stat_header(e: &ctrs_proto::FsEntry<'_>, link: &str) -> String {
    let mtime = std::time::UNIX_EPOCH + Duration::new(e.mtime.max(0) as u64, e.mtime_nsec);
    let stat = json!({"name": e.name, "size": e.size, "mode": go_file_mode(e.mode), "mtime": time::rfc3339(mtime), "linkTarget": link});
    format!("X-Docker-Container-Path-Stat: {}\r\n", ctrs_image::b64::encode(stat.to_string().as_bytes()))
}

/// `docker cp` out of a container (GET), or the stat it starts with (HEAD).
fn archive_get(req: &Request, engine: &Engine, id: &str, w: &mut UnixStream) -> io::Result<Next> {
    let path = req.query("path").unwrap_or("/");
    let op = if req.method == "HEAD" { ctrs_proto::copy_op::STAT } else { ctrs_proto::copy_op::OUT };
    let copy = match engine.copy_mounted(id, op, path, ctrs_proto::copy_flags::WINDOWED, CopyOwner::Archive) {
        Ok(s) => s,
        // An answer to HEAD has no body, whatever it says.
        Err(e) if req.method == "HEAD" => {
            http::head_only(w, status_of(e).0, "")?;
            return Ok(Next::KeepAlive);
        }
        Err(e) => return reply(w, Err(e), 200),
    };
    let mut f = std::fs::File::from(copy.stream.fd.try_clone()?);
    let frame = guest_frame(&mut f)?;
    let stream = copy.answered();
    let header = match ctrs_proto::decode(&frame) {
        Ok(ctrs_proto::Msg::CopyStat { entry, link }) => path_stat_header(&entry, link),
        Ok(ctrs_proto::Msg::Error(m)) => {
            // HEAD answers carry no body, so the reason goes nowhere; the CLI
            // reports "no such file" from the status alone.
            if req.method == "HEAD" {
                let status = match archive_error(m, path, id) { Error::NotFound(_) => 404, _ => 400 };
                http::head_only(w, status, "")?;
                return Ok(Next::KeepAlive);
            }
            return reply(w, Err(archive_error(m, path, id)), 200);
        }
        other => return reply(w, Err(Error::Io(io::Error::other(format!("unexpected copy reply: {other:?}")))), 200),
    };
    if req.method == "HEAD" {
        http::head_only(w, 200, &header)?;
        return Ok(Next::KeepAlive);
    }
    http::begin_stream_with(w, 200, "application/x-tar", &header)?;
    http::chunk_all(w, &mut super::copyread::CopyReader::archive(f.into(), stream)?)?;
    http::end(w)?;
    Ok(Next::KeepAlive)
}

/// A read of the upload failed. A damaged gzip archive is the client's
/// input, as a damaged tar is (the guest refuses that one with 400).
fn upload_error(gzip: bool, e: io::Error) -> Error {
    if gzip { Error::BadRequest(format!("the gzip archive is damaged or cut short: {e}")) } else { Error::Io(e) }
}

/// Why an upload did not reach the guest whole: the copy did not open, or
/// sending the archive to it failed.
enum Unsent {
    Open(Error),
    Send(io::Error),
}

/// Opens the guest's copy into `id` and sends it the tar `archive` is.
fn upload<'a>(engine: &'a Engine, id: &str, path: &str, flags: u32, owner: CopyOwner, archive: &mut dyn io::Read) -> Result<super::engine::CopyStream<'a>, Unsent> {
    let copy = engine.copy_mounted(id, ctrs_proto::copy_op::IN, path, flags, owner).map_err(Unsent::Open)?;
    let mut to_guest = std::fs::File::from(copy.stream.fd.try_clone().map_err(Unsent::Send)?);
    send_chunks(archive, &mut to_guest).map_err(Unsent::Send)?;
    Ok(copy)
}

fn archive_put(req: &Request, engine: &Engine, id: &str, w: &mut UnixStream, r: &mut dyn http::DynBufRead) -> io::Result<Next> {
    http::close_after_answer();
    use ctrs_proto::copy_flags;
    let path = req.query("path").unwrap_or("/");
    // Docker unpacks each member as its header owns it; copyUIDGID gives
    // them all to the container's user instead, when it has one.
    let mut flags = copy_flags::CHUNKED | copy_flags::KEEP_OWNERS;
    let owner = if req.flag("copyUIDGID") { CopyOwner::ContainerUser } else { CopyOwner::Archive };
    if req.flag("noOverwriteDirNonDir") {
        flags |= copy_flags::NO_OVERWRITE_DIR_NON_DIR;
    }
    // Docker takes the archive plain or compressed, as import does; the
    // guest unpacks tar.
    use std::io::Read;
    let mut body = http::Body::new(req, r);
    let head = archive_decode::head(&mut body, archive_decode::HEAD)?;
    let gzip = Compression::of(&head) == Compression::Gzip;
    let sent = decompressed(Box::new(io::Cursor::new(head).chain(body)), |archive| upload(engine, id, path, flags, owner, archive));
    // The body broke off, its decoder failed or it isn't valid gzip:
    // the stream is dropped by now, which ends the guest's copy.
    let copy = match sent {
        Ok(Ok(copy)) => copy,
        Ok(Err(Undecoded::Read(Unsent::Open(e)))) => {
            reply(w, Err(e), 200)?;
            return Ok(Next::Close);
        }
        Ok(Err(Undecoded::Read(Unsent::Send(e)))) => {
            error(w, upload_error(gzip, e))?;
            return Ok(Next::Close);
        }
        Ok(Err(Undecoded::Decoder(why))) => {
            error(w, Error::Io(io::Error::other(why)))?;
            return Ok(Next::Close);
        }
        Err(e) => {
            error(w, e)?;
            return Ok(Next::Close);
        }
    };
    let mut from_guest = std::fs::File::from(copy.stream.fd.try_clone()?);
    let result = match guest_frame(&mut from_guest) {
        Ok(frame) => match ctrs_proto::decode(&frame) {
            Ok(ctrs_proto::Msg::CopyDone) => Ok(()),
            Ok(ctrs_proto::Msg::Error(m)) => Err(archive_error(m, path, id)),
            Ok(other) => Err(Error::Io(io::Error::other(format!("unexpected copy reply: {other:?}")))),
            Err(e) => Err(Error::Io(io::Error::other(format!("bad copy reply: {e:?}")))),
        },
        Err(e) => Err(Error::Io(e)),
    };
    // Docker answers 200 with no body.
    match result {
        Ok(()) => http::respond(w, 200, "text/plain", b"")?,
        Err(e) => error(w, e)?,
    }
    // The body may be partly unread after a refusal: this connection is done.
    Ok(Next::Close)
}

/// A signal by name or number for a stop signal Docker has already
/// accepted; one it could not parse is SIGTERM, Docker's default.
pub(super) fn signal(name: &str) -> u32 {
    parse_signal(name).unwrap_or(15)
}

/// Linux's signals by name, as Docker's `signal.SignalMap` has them.
const SIGNALS: [(&str, u32); 34] = [
    ("HUP", 1), ("INT", 2), ("QUIT", 3), ("ILL", 4), ("TRAP", 5), ("ABRT", 6), ("IOT", 6), ("BUS", 7),
    ("FPE", 8), ("KILL", 9), ("USR1", 10), ("SEGV", 11), ("USR2", 12), ("PIPE", 13), ("ALRM", 14), ("TERM", 15),
    ("STKFLT", 16), ("CHLD", 17), ("CLD", 17), ("CONT", 18), ("STOP", 19), ("TSTP", 20), ("TTIN", 21), ("TTOU", 22),
    ("URG", 23), ("XCPU", 24), ("XFSZ", 25), ("VTALRM", 26), ("PROF", 27), ("WINCH", 28), ("IO", 29), ("POLL", 29),
    ("PWR", 30), ("SYS", 31),
];

/// Docker's `signal.ParseSignal` plus its platform check: a number, or a
/// name with or without `SIG` in any case (`term`, `SIGPWR`, `RTMIN+3`,
/// `RTMAX-2`). Anything else is Docker's refusal, never a guess.
pub(super) fn parse_signal(raw: &str) -> Result<u32, String> {
    let invalid = || format!("invalid signal: {raw}");
    if let Ok(n) = raw.parse::<i64>() {
        return match n {
            0 => Err(invalid()),
            1..=31 | 34..=64 => Ok(n as u32),
            _ => Err(format!("the linux daemon does not support signal {n}")),
        };
    }
    let upper = raw.to_ascii_uppercase();
    let name = upper.strip_prefix("SIG").unwrap_or(&upper);
    if let Some(&(_, n)) = SIGNALS.iter().find(|(s, _)| *s == name) {
        return Ok(n);
    }
    // Real-time signals: RTMIN is 34, RTMAX 64; Docker names RTMIN+1…+15
    // and RTMAX-14…-1.
    let offset = |rest: &str, sign: char| -> Option<u32> {
        if rest.is_empty() {
            return Some(0);
        }
        let n: u32 = rest.strip_prefix(sign)?.parse().ok()?;
        (1..=15).contains(&n).then_some(n)
    };
    if let Some(n) = name.strip_prefix("RTMIN").and_then(|r| offset(r, '+')) {
        return Ok(34 + n);
    }
    if let Some(n) = name.strip_prefix("RTMAX").and_then(|r| offset(r, '-')).filter(|n| *n <= 14) {
        return Ok(64 - n);
    }
    Err(invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_port_is_none_one_or_a_range() {
        let ports = |p: &str| super::host_ports(p).map_err(|e| super::super::engine::error_text(&e));
        for (given, want) in [("", (0, 0)), ("0", (0, 0)), ("8080", (8080, 0)), ("9100-9110", (9100, 9110)), ("9100-9100", (9100, 0))] {
            assert_eq!(ports(given), Ok(want), "{given:?}");
        }
        for bad in ["x", "-", "9110-9100", "0-10", "9100-", "65535-65536", "1-2-3", "-1"] {
            assert_eq!(ports(bad), Err(format!("invalid host port {bad}")));
        }
    }

    /// A client that left a process which says nothing kept its thread and
    /// sockets for as long as the process ran. One that only ended its own
    /// input still gets what comes.
    #[test]
    fn output_to_a_client_that_left_ends_though_there_is_none() {
        use super::super::output::{Attached, Reader};
        use super::super::vmlink::Carrier;
        let mut attached = Attached::default();
        let rx = attached.subscribe(Reader::Client);
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || done.send(pump(rx, true, true, true, &mut ours).is_ok()));
        theirs.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(ended.recv_timeout(Duration::from_millis(1500)).is_err(), "it reads on");
        attached.offer(Stream::Stdout, b"late", Carrier::Shared);
        let mut got = [0; 4];
        io::Read::read_exact(&mut theirs, &mut got).unwrap();
        assert_eq!(&got, b"late");
        drop(theirs);
        assert_eq!(ended.recv_timeout(Duration::from_secs(5)), Ok(true));
    }

    /// The same with output that the client didn't ask for: nothing of it
    /// is written, so no write fails.
    #[test]
    fn output_to_a_client_that_left_ends_though_there_is_none_for_it() {
        use super::super::output::{Attached, Reader};
        use super::super::vmlink::Carrier;
        let mut attached = Attached::default();
        let rx = attached.subscribe(Reader::Client);
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        let (done, ended) = mpsc::channel();
        std::thread::spawn(move || done.send(pump(rx, false, true, false, &mut ours).is_ok()));
        drop(theirs);
        let left = (0..50).any(|_| {
            attached.offer(Stream::Stderr, b"unasked", Carrier::Shared);
            ended.recv_timeout(Duration::from_millis(100)).is_ok()
        });
        assert!(left, "the client's thread stays");
    }

    /// #135: a client's stream cut short ends with a system-error frame,
    /// which the Docker CLI reports; a terminal's raw stream cannot say so.
    #[test]
    fn a_stream_cut_short_ends_with_a_system_error_frame() {
        use super::super::output::{Attached, QUEUE_BYTES, Reader};
        use super::super::vmlink::Carrier;
        for tty in [false, true] {
            let mut attached = Attached::default();
            let rx = attached.subscribe(Reader::Client);
            for _ in 0..2 {
                attached.offer(Stream::Stdout, &vec![b'x'; QUEUE_BYTES], Carrier::Shared);
            }
            let (mut ours, mut theirs) = UnixStream::pair().unwrap();
            let reader = std::thread::spawn(move || {
                let mut got = Vec::new();
                io::Read::read_to_end(&mut theirs, &mut got).unwrap();
                got
            });
            pump(rx, tty, true, true, &mut ours).unwrap();
            drop(ours);
            let got = reader.join().unwrap();
            if tty {
                assert_eq!(got.len(), QUEUE_BYTES, "the raw output alone");
            } else {
                let frames = frames(&got);
                let (last, output) = frames.split_last().unwrap();
                assert!(output.iter().all(|(kind, data)| *kind == 1 && data.len() <= PUMP_PIECE), "stdout, in pieces");
                assert_eq!(output.iter().map(|(_, data)| data.len()).sum::<usize>(), QUEUE_BYTES);
                assert_eq!(*last, (3, OUTPUT_CUT.as_bytes().to_vec()), "then a system-error frame");
            }
        }
    }

    /// Docker's multiplexed frames: (stream type, data).
    fn frames(mut wire: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        while !wire.is_empty() {
            let len = u32::from_be_bytes(wire[4..8].try_into().unwrap()) as usize;
            out.push((wire[0], wire[8..8 + len].to_vec()));
            wire = &wire[8 + len..];
        }
        out
    }

    /// #135: `pump` counts each piece it writes as progress, so a client
    /// that takes longer than `output::GRACE` to read one chunk is not
    /// taken for one that stopped, and is not cut after the reaping.
    #[test]
    fn a_client_slow_to_read_one_chunk_is_not_cut_after_the_reaping() {
        use super::super::output::{Attached, GRACE, QUEUE_BYTES, Reader};
        use super::super::vmlink::Carrier;
        use std::time::Instant;
        let mut attached = Attached::default();
        let rx = attached.subscribe(Reader::Client);
        let big = 2 << 20;
        assert!(attached.offer(Stream::Stdout, &vec![1; big], Carrier::Own).0.is_empty());
        assert!(attached.offer(Stream::Stdout, &vec![2; QUEUE_BYTES - big], Carrier::Own).0.is_empty());
        attached.reaped(Instant::now());
        let (mut ours, mut theirs) = UnixStream::pair().unwrap();
        let reader = std::thread::spawn(move || {
            let mut got = Vec::new();
            let mut buf = vec![0u8; 8 << 10];
            let started = Instant::now();
            while started.elapsed() < GRACE + Duration::from_millis(1500) {
                let n = theirs.read(&mut buf).unwrap();
                got.extend_from_slice(&buf[..n]);
                std::thread::sleep(Duration::from_millis(50));
            }
            theirs.read_to_end(&mut got).unwrap();
            got
        });
        let pump = std::thread::spawn(move || {
            pump(rx, false, true, true, &mut ours).unwrap();
        });
        std::thread::sleep(Duration::from_millis(200));
        let (full, cut) = attached.offer(Stream::Stdout, &vec![3; big], Carrier::Own);
        assert!(!cut);
        for f in full {
            assert!(!f.wait());
        }
        let (full, cut) = attached.offer(Stream::Stdout, &[4], Carrier::Own);
        assert!(!cut);
        let started = Instant::now();
        for f in full {
            assert!(!f.wait(), "not cut while the client is still reading");
        }
        assert!(started.elapsed() > GRACE, "it waited past the grace, {:?}", started.elapsed());
        attached.clear();
        pump.join().unwrap();
        let frames = frames(&reader.join().unwrap());
        assert!(frames.iter().all(|(kind, _)| *kind == 1), "no system-error frame");
        assert_eq!(frames.iter().map(|(_, data)| data.len()).sum::<usize>(), QUEUE_BYTES + big + 1);
    }
    use std::io::{Read, Write};

    #[test]
    fn an_image_mount_is_a_read_only_overlay_of_the_images_layers() {
        let layer = |digest: &str| ctrs_image::store::Layer { digest: digest.into(), size: 0, media_type: "application/vnd.oci.image.layer.v1.tar+gzip".into() };
        let layers = [layer("sha256:11"), layer("sha256:22")];
        // The bottom one first, as the image lists them, and read-only however it was asked for.
        assert_eq!(image_mount_line("/run/ctrs/image-mounts/abc", "/img", &layers, None), "/run/ctrs/image-mounts/abc\t/img\tro,image\tsha256:11,sha256:22");
        assert_eq!(
            image_mount_line("/run/ctrs/image-mounts/abc", "/img", &layers, Some("etc")),
            "/run/ctrs/image-mounts/abc\t/img\tro,image\tsha256:11,sha256:22\tetc"
        );
        // One mount per image, in the agent's tmpfs, named by the image's config.
        assert_eq!(image_mount_path("sha256:abc123"), "/run/ctrs/image-mounts/abc123");
        // A start reads them back out to make sure the guest still has them.
        let line = image_mount_line("/run/ctrs/image-mounts/abc", "/img", &layers, Some("etc"));
        assert_eq!(image_mount_layers(&line).unwrap().collect::<Vec<_>>(), ["sha256:11", "sha256:22"]);
        assert!(image_mount_layers("/mnt/mac/x\t/etc\tcreate").is_none());
        assert!(image_mount_layers("tmpfs\t/t\ttmpfs,noexec").is_none());
    }

    #[test]
    fn info_reports_memory_before_the_agent_is_awake() {
        let root = std::env::temp_dir().join(format!("ctrs-info-memory-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let info = info_fields(&engine);
        assert_eq!(info["CtrsVmAwake"], json!(false));
        let expected = if cfg!(target_os = "macos") {
            super::super::engine::memory_ceiling()
        } else {
            let meminfo = std::fs::read_to_string("/proc/meminfo").unwrap();
            let kib: u64 = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:")).unwrap().trim().trim_end_matches("kB").trim().parse().unwrap();
            kib << 10
        };
        assert!(expected > 0);
        assert_eq!(info["MemTotal"], json!(expected));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `docker info --format '{{.LoggingDriver}}'` printed nothing, and tools
    /// that look before they set a limit were told that there are none.
    #[test]
    fn info_tells_the_logging_driver_and_the_limits() {
        let root = std::env::temp_dir().join(format!("ctrs-info-limits-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
let req = Request::internal("GET", "/info", &[], Vec::new());
        let info = info(&req, &engine);
        assert_eq!(info["LoggingDriver"], json!("json-file"));
        for limit in ["MemoryLimit", "SwapLimit", "CpuCfsPeriod", "CpuCfsQuota", "CPUShares", "CPUSet", "PidsLimit", "IPv4Forwarding"] {
            assert_eq!(info[limit], json!(true), "{limit}");
        }
        assert_eq!(info["OomKillDisable"], json!(false));
        assert_eq!(info["IndexServerAddress"], json!("https://index.docker.io/v1/"));
        assert_eq!(info["RegistryConfig"], json!({
            "InsecureRegistryCIDRs": ["::1/128", "127.0.0.0/8"],
            "IndexConfigs": {"docker.io": {"Name": "docker.io", "Mirrors": [], "Secure": true, "Official": true}},
            "Mirrors": [],
        }));
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_mounts_are_validated_as_docker_does() {
        let root = std::env::temp_dir().join(format!("ctrs-image-mount-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let reject = |m: Value, why: &str| -> String {
            let mut out = Mounts { guest: Vec::new(), info: Vec::new(), volumes: Vec::new(), anon: Vec::new(), layers: engine.store.lease(), claims: engine.claim_volumes() };
            let e = image_mount(&engine, &m, &mut out).err().unwrap_or_else(|| panic!("{why} was accepted"));
            assert!(out.guest.is_empty() && out.info.is_empty(), "{why} mounts nothing");
            match e {
                Error::BadRequest(m) | Error::NotFound(m) => m,
                other => panic!("{why}: {other:?}"),
            }
        };
        assert_eq!(reject(json!({}), "no target"), "invalid mount config for type \"image\": field Target must not be empty");
        assert_eq!(reject(json!({"Target": "/"}), "the root"), "invalid mount config for type \"image\": invalid specification: destination can't be '/'");
        assert_eq!(reject(json!({"Target": "img"}), "a relative target"), "invalid mount config for type \"image\": invalid mount path: 'img' mount path must be absolute");
        assert_eq!(reject(json!({"Target": "/img"}), "no source"), "invalid mount config for type \"image\": field Source must not be empty");
        for sub in ["/etc", "../etc", "a/../../etc"] {
            let m = json!({"Target": "/img", "Source": "alpine", "ImageOptions": {"Subpath": sub}});
            assert_eq!(reject(m, sub), "invalid mount config for type \"image\": subpath must be a relative path within the volume");
        }
        // Docker looks the image up in its store alone: no pull, and the CLI's
        // cue to pull is the create's 404.
        let missing = json!({"Type": "image", "Source": "ctrs-none", "Target": "/img"});
        let e = image_mount(&engine, &missing, &mut Mounts { guest: Vec::new(), info: Vec::new(), volumes: Vec::new(), anon: Vec::new(), layers: engine.store.lease(), claims: engine.claim_volumes() }).err().unwrap();
        assert!(matches!(e, Error::NotFound(ref m) if m == "No such image: ctrs-none:latest"), "{e:?}");
        let image = ctrs_image::Image {
            name: "busybox:latest".into(),
            digest: String::new(),
            index_digest: None,
            config_digest: format!("sha256:{}", "c".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: None,
        };
        // Another kind's options on an image mount, and image options on another kind.
        let extra = |kind: &str, options: &str| {
            let mut m = json!({"Type": kind, "Source": "/x", "Target": "/y"});
            m[options] = json!({});
            mounts(&json!({"HostConfig": {"Mounts": [m]}}), &engine, &image).err()
        };
        assert!(matches!(extra("image", "BindOptions"), Some(Error::BadRequest(ref m)) if m == "BindOptions must not be specified on mount type \"image\""));
        assert!(matches!(extra("bind", "ImageOptions"), Some(Error::BadRequest(ref m)) if m == "ImageOptions must not be specified on mount type \"bind\""));
        assert!(matches!(extra("volume", "ImageOptions"), Some(Error::BadRequest(ref m)) if m == "ImageOptions must not be specified on mount type \"volume\""));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Until the container has its record, only the claims say its volumes
    /// are in use: `docker volume prune` in that moment forgot them, and
    /// their data was then nobody's.
    #[test]
    fn a_container_being_created_keeps_its_volumes() {
        let root = std::env::temp_dir().join(format!("ctrs-claimed-volumes-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let image = ctrs_image::Image {
            name: "busybox:latest".into(),
            digest: String::new(),
            index_digest: None,
            config_digest: format!("sha256:{}", "c".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: None,
        };
        let body = json!({"Volumes": {"/anonymous": {}}, "HostConfig": {"Binds": ["named:/named"], "Mounts": [{"Type": "volume", "Source": "labelled", "Target": "/l", "VolumeOptions": {"Labels": {"a": "b"}}}]}});
        let being_made = mounts(&body, &engine, &image).unwrap();
        let made: Vec<String> = engine.volume_list().into_iter().map(|v| v.name).collect();
        assert_eq!(made.len(), 3);
        for v in &made {
            assert!(matches!(engine.volume_remove(v, false), Err(Error::Conflict(_))), "{v} was removed from under a container being created");
        }
        assert_eq!(engine.volume_list().len(), 3);
        drop(being_made);
        drop(engine);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn env_is_the_containers_own_then_the_images_it_does_not_set() {
        let given = vec!["B=2".to_owned(), "PATH=/x".into(), "B=3".into()];
        let proxy = vec!["HTTP_PROXY=http://p".to_owned(), "LANG=proxy".into(), "B=proxy".into()];
        let image = ["PATH=/img".to_owned(), "LANG=C.UTF-8".into(), "TZ=UTC".into()];
        assert_eq!(merged_env(given, proxy, &image), ["B=2", "PATH=/x", "B=3", "HTTP_PROXY=http://p", "LANG=C.UTF-8", "TZ=UTC"]);
        assert_eq!(merged_env(Vec::new(), Vec::new(), &image), image);
    }

    #[test]
    fn early_build_error_survives_an_unfinished_upload() {
        let root = std::env::temp_dir().join(format!("ctrs-early-close-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        client.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        client.write_all(b"POST /build?version=2 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 131072\r\n\r\n").unwrap();
        let serving = std::thread::spawn(move || serve(server, engine));
        let mut upload = client.try_clone().unwrap();
        let writing = std::thread::spawn(move || {
            let result = upload.write_all(&vec![b'x'; 131072]);
            let _ = upload.shutdown(std::net::Shutdown::Write);
            result
        });
        let mut response = String::new();
        let received = client.read_to_string(&mut response);
        let uploaded = writing.join().unwrap();
        serving.join().unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(received.is_ok(), "early response was truncated: {received:?}; {response}");
        assert!(response.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{response}");
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        let length: usize = head.lines().find_map(|line| line.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
        assert_eq!(body.len(), length);
        assert!(body.contains("classic builder API"), "{body}");
        assert!(uploaded.is_ok(), "upload lost the early response connection: {uploaded:?}");
    }

    #[test]
    fn a_request_that_is_too_large_is_told_why() {
        let root = std::env::temp_dir().join(format!("ctrs-too-large-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let too_large = http::MAX_BODY + 1;
        for head in [format!("Content-Length: {too_large}\r\n\r\n"), format!("Transfer-Encoding: chunked\r\n\r\n{too_large:x}\r\n")] {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.write_all(format!("POST /containers/create HTTP/1.1\r\nHost: d\r\n{head}").as_bytes()).unwrap();
            client.shutdown(std::net::Shutdown::Write).unwrap();
            let engine = engine.clone();
            std::thread::spawn(move || serve(server, engine)).join().unwrap().unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 413 ") && response.contains("the engine takes 8 MiB"), "{response}");
        }
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_answer_that_ends_the_connection_says_so() {
        let root = std::env::temp_dir().join(format!("ctrs-closing-answer-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let empty_tar = format!("400\r\n{}\r\n0\r\n\r\n", "\0".repeat(1024));
        let requests = [
            format!("PUT /v1.51/containers/nope/archive?path=%2Fetc HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Type: application/x-tar\r\nTransfer-Encoding: chunked\r\n\r\n{empty_tar}"),
            "POST /v1.51/build?version=2 HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Length: 0\r\n\r\n".to_owned(),
            "POST /v1.51/images/load HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Length: 4\r\n\r\nnope".to_owned(),
            "POST /v1.51/images/create?fromSrc=-&platform=bogus HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Length: 4\r\n\r\nnope".to_owned(),
            "POST /v1.51/containers/create HTTP/1.1\r\nHost: api.moby.localhost\r\nTransfer-Encoding: gzip\r\n\r\n".to_owned(),
        ];
        let mut unannounced = Vec::new();
        for request in requests {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let next = "POST /v1.51/containers/nope/start HTTP/1.1\r\nHost: api.moby.localhost\r\nContent-Length: 0\r\n\r\n";
            client.write_all(request.as_bytes()).unwrap();
            let engine = engine.clone();
            let serving = std::thread::spawn(move || serve(server, engine));
            let mut answer = Vec::new();
            let mut buf = [0u8; 4096];
            while !answer.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = client.read(&mut buf).unwrap();
                assert!(n > 0, "no answer to {request:?}");
                answer.extend_from_slice(&buf[..n]);
            }
            let _ = client.write_all(next.as_bytes());
            let _ = client.read_to_end(&mut answer);
            serving.join().unwrap().unwrap();
            let answer = String::from_utf8_lossy(&answer).into_owned();
            let line = request.lines().next().unwrap_or_default();
            let (head, _) = answer.split_once("\r\n\r\n").unwrap();
            if !head.contains("\r\nConnection: close") {
                unannounced.push(format!("{line} -> {}", head.lines().next().unwrap_or_default()));
            }
            assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{line}: {answer}");
        }
        std::fs::remove_dir_all(root).unwrap();
        assert!(unannounced.is_empty(), "answers that leave the client to reuse a connection the daemon then closes: {unannounced:#?}");
    }

    #[test]
    fn the_reference_filter_matches_as_dockers_containerd_store() {
        let named = |name: &str| ctrs_image::Image {
            name: name.to_owned(),
            digest: String::new(),
            index_digest: None,
            config_digest: format!("sha256:{}", "c".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: None,
        };
        let matches = |pattern: &str, name: &str| reference_filter(&[pattern.to_owned()], &named(name));
        for (pattern, name) in [
            ("localhost:5056/filt/x", "localhost:5056/filt/x:latest"),
            ("localhost:5056/filt/x", "localhost:5056/filt/x:v2"),
            ("localhost:5056/filt/*", "localhost:5056/filt/x:v2"),
            ("localhost:5056/filt/x:v2", "localhost:5056/filt/x:v2"),
            ("alpine", "alpine:3.23"),
            ("alpine:3.23", "alpine:3.23"),
            ("*:3.23", "alpine:3.23"),
            ("alpin[e]", "alpine:3.23"),
            ("docker.io/library/alpine", "alpine:3.23"),
            ("docker.io/library/alpine:3.23", "alpine:3.23"),
            ("docker.io/library/*", "alpine:3.23"),
            ("owner/app", "owner/app:1"),
            (&format!("kindest/node@sha256:{}", "a".repeat(64)), &format!("kindest/node@sha256:{}", "a".repeat(64))),
        ] {
            assert!(matches(pattern, name), "{pattern} matches {name}");
        }
        for (pattern, name) in [
            ("alpine:3", "alpine:3.23"),
            ("library/*", "alpine:3.23"),
            ("*/*", "alpine:3.23"),
            ("*/*", "localhost:5056/filt/x:latest"),
            ("filt/x", "localhost:5056/filt/x:latest"),
            ("alp[", "alpine:3.23"),
            ("*", &format!("sha256:{}", "a".repeat(64))),
        ] {
            assert!(!matches(pattern, name), "{pattern} does not match {name}");
        }
        assert!(!reference_filter(&["alp[".to_owned(), "alpine".to_owned()], &named("alpine:3.23")), "a pattern Go cannot read fails the name");
        assert!(reference_filter(&["busybox".to_owned(), "alpine".to_owned()], &named("alpine:3.23")));
    }

    #[test]
    fn a_missing_image_is_named_as_docker_normalizes_it() {
        let hex = "0123456789abcdef".repeat(4);
        for (name, shown) in [
            ("c1-missing", "c1-missing:latest".to_owned()),
            ("c1-missing:2", "c1-missing:2".to_owned()),
            ("docker.io/library/c1-missing", "c1-missing:latest".to_owned()),
            ("ghcr.io/o/r", "ghcr.io/o/r:latest".to_owned()),
            ("localhost:5000/x", "localhost:5000/x:latest".to_owned()),
            ("0123456789ab", "0123456789ab:latest".to_owned()),
            (&hex, format!("sha256:{hex}")),
            (&format!("sha256:{hex}"), format!("sha256:{hex}")),
            (&format!("c1-missing@sha256:{hex}"), format!("c1-missing@sha256:{hex}")),
            (&format!("docker.io/library/c1-missing:latest@sha256:{hex}"), format!("c1-missing:latest@sha256:{hex}")),
            ("Missing", "Missing".to_owned()),
        ] {
            assert_eq!(familiar(name), shown, "{name}");
        }
    }

    #[test]
    fn an_images_size_adds_unpacked_layers_only_when_all_are_unpacked() {
        use ctrs_image::store::{ManifestKind, ManifestSummary};
        let summary = |digest: &str, available: bool, content: u64, kind: ManifestKind| ManifestSummary { digest: digest.into(), descriptor: json!({"digest": digest}), available, content, kind };
        let image = |layers: &[&str]| ManifestKind::Image { platform: json!({"os": "linux", "architecture": "arm64"}), config: "sha256:cfg".into(), layers: layers.iter().map(|l| l.to_string()).collect() };
        let summaries = [
            summary("sha256:arm64", true, 100, image(&["sha256:l1", "sha256:l2"])),
            summary("sha256:half", true, 50, image(&["sha256:l1", "sha256:l3"])),
            summary("sha256:amd64", false, 0, image(&[])),
            summary("sha256:att", true, 7, ManifestKind::Attestation { of: "sha256:arm64".into() }),
        ];
        let unpacked = HashMap::from([("sha256:l1".to_owned(), 1000), ("sha256:l2".to_owned(), 2000)]);
        let users = [("sha256:cfg".to_owned(), "c1".to_owned()), ("sha256:other".to_owned(), "c2".to_owned())];
        let ManifestRows { rows, size, containers } = manifest_rows(&summaries, &unpacked, &users);
        assert_eq!(size, 100 + 3000 + 50 + 7, "a manifest whose layers are not all unpacked counts its content only");
        assert_eq!(containers, 1, "c1 uses the arm64 manifest's config; c2 another image");
        assert_eq!(rows[0]["Size"], json!({"Content": 100, "Total": 3100}));
        assert_eq!(rows[0]["ImageData"], json!({"Platform": {"os": "linux", "architecture": "arm64"}, "Size": {"Unpacked": 3000}, "Containers": ["c1"]}));
        assert_eq!(rows[1]["ImageData"]["Size"]["Unpacked"], 0);
        assert_eq!((&rows[2]["Available"], &rows[2]["ImageData"]["Containers"]), (&json!(false), &Value::Null), "an absent manifest is used by nobody");
        assert_eq!((&rows[3]["Kind"], &rows[3]["AttestationData"], rows[3].get("ImageData")), (&json!("attestation"), &json!({"For": "sha256:arm64"}), None));
    }

    #[test]
    fn image_rootfs_reports_uncompressed_diff_ids_and_rejects_missing_identity() {
        let ids = vec![format!("sha256:{}", "a".repeat(64)), format!("sha256:{}", "b".repeat(64))];
        let config = json!({"rootfs": {"type": "layers", "diff_ids": ids}});
        assert_eq!(image_rootfs(&config, 2).unwrap(), json!({"Type": "layers", "Layers": ids}));
        assert!(image_rootfs(&config, 1).is_err());
        for config in [json!({}), json!({"rootfs": {"type": "layers", "diff_ids": [null]}}), json!({"rootfs": {"type": "layers", "diff_ids": ["sha256:short"]}})] {
            assert!(image_rootfs(&config, 1).is_err());
        }
        assert_eq!(image_rootfs(&json!({"rootfs":{"type":"layers","diff_ids":[]}}), 0).unwrap(), json!({"Type": "layers", "Layers": []}));
    }


    #[test]
    fn a_dropped_capability_stays_dropped_beside_all() {
        let kept = |add: &[&str], drop: &[&str]| cap_names(caps_from(&json!({"CapAdd": add, "CapDrop": drop})).unwrap());
        let without = kept(&["ALL"], &["SYS_ADMIN", "cap_net_admin"]);
        assert_eq!(without.len(), CAPS.len() - 2);
        assert!(!without.iter().any(|c| c == "CAP_SYS_ADMIN" || c == "CAP_NET_ADMIN"), "{without:?}");
        assert_eq!(kept(&["ALL"], &["ALL"]).len(), CAPS.len());
        assert_eq!(kept(&["CHOWN"], &["ALL"]), ["CAP_CHOWN"]);
        assert_eq!(kept(&["SYS_ADMIN"], &["CHOWN"]).len(), DEFAULT_CAPS.len());
        assert!(kept(&["NET_RAW"], &["NET_RAW"]).contains(&"CAP_NET_RAW".to_owned()));
    }

    #[test]
    fn entry_cmd_merge_matches_docker() {
        let image_entry: Vec<String> = vec!["/bin/echo".into()];
        let image_cmd: Vec<String> = vec!["hello-from-image".into()];
        type Case<'a> = (Option<&'a [&'a str]>, Option<&'a [&'a str]>, &'a [&'a str], &'a [&'a str]);
        let cases: &[Case<'_>] = &[
            (None, None, &["/bin/echo"], &["hello-from-image"]),
            (None, Some(&[]), &["/bin/echo"], &["hello-from-image"]),
            (None, Some(&["x"]), &["/bin/echo"], &["x"]),
            (Some(&[]), None, &[], &["hello-from-image"]),
            (Some(&[]), Some(&[]), &[], &["hello-from-image"]),
            (Some(&[]), Some(&["x"]), &[], &["x"]),
            (Some(&["a"]), None, &["a"], &[]),
            (Some(&["a"]), Some(&[]), &["a"], &[]),
            (Some(&["a"]), Some(&["x"]), &["a"], &["x"]),
            // `--entrypoint ''`
            (Some(&[""]), Some(&["x"]), &[], &["x"]),
            (Some(&[""]), None, &[], &[]),
        ];
        for (i, (entry, cmd, want_entry, want_cmd)) in cases.iter().enumerate() {
            let entry = entry.map(|v| v.iter().map(|s| s.to_string()).collect());
            let cmd = cmd.map(|v| v.iter().map(|s| s.to_string()).collect());
            let (got_entry, got_cmd) = merge_entry_cmd(entry, cmd, &image_entry, &image_cmd);
            assert_eq!(got_entry, want_entry.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "case {i}: Entrypoint");
            assert_eq!(got_cmd, want_cmd.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "case {i}: Cmd");
        }
    }

    #[test]
    fn kernel_release_is_trimmed_and_empty_is_none() {
        assert_eq!(parse_release("7.0.0-38-generic\n").as_deref(), Some("7.0.0-38-generic"));
        assert_eq!(parse_release(" \n"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_reports_the_host_kernel() {
        let host = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
        assert_eq!(version()["KernelVersion"], host.trim());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn vm_platforms_report_the_guest_kernel() {
        assert_eq!(version()["KernelVersion"], GUEST_KERNEL);
    }

    #[test]
    fn archives_are_sniffed_as_go_archive_does() {
        assert_eq!(Compression::of(&[0x1f, 0x8b, 8, 0, 0, 0]), Compression::Gzip);
        assert_eq!(Compression::of(&[0x1f, 0x8b, 7, 0, 0, 0]), Compression::Tar, "gzip's magic includes deflate");
        assert_eq!(Compression::of(b"BZh91A"), Compression::Bzip2);
        assert_eq!(Compression::of(&[0xfd, b'7', b'z', b'X', b'Z', 0]), Compression::Xz);
        assert_eq!(Compression::of(&[0x28, 0xb5, 0x2f, 0xfd, 0, 0]), Compression::Zstd);
        assert_eq!(Compression::of(b"etc/ho"), Compression::Tar);
        assert_eq!(Compression::of(b""), Compression::Tar);
    }

    fn small_tar() -> Vec<u8> {
        let mut t = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_ustar();
        h.set_size(5);
        h.set_mode(0o644);
        h.set_entry_type(tar::EntryType::Regular);
        t.append_data(&mut h, "traefik/static_config.yaml", &b"hello"[..]).unwrap();
        t.into_inner().unwrap()
    }

    fn read_all(r: &mut dyn io::Read) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        r.read_to_end(&mut v).map(|_| v)
    }

    /// DDEV's CopyIntoVolume sends a gzipped tar: the guest gets the tar.
    #[test]
    fn gzip_uploads_reach_the_guest_as_tar() {
        use std::io::Write;
        let plain = small_tar();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&plain).unwrap();
        let gz = gz.finish().unwrap();
        for upload in [&gz, &plain] {
            let Ok(Ok(got)) = decompressed(Box::new(&upload[..]), read_all) else { panic!("{} bytes did not read", upload.len()) };
            assert_eq!(got, plain);
        }
    }

    #[test]
    fn compressed_archives_reach_the_engine_as_tar() {
        let fixtures: &[&[u8]] = &[
            include_bytes!("../../tests/fixtures/archive-codecs/copy.tar.bz2"),
            include_bytes!("../../tests/fixtures/archive-codecs/copy.tar.xz"),
            include_bytes!("../../tests/fixtures/archive-codecs/copy.tar.zst"),
        ];
        for encoded in fixtures {
            let Ok(Ok(got)) = decompressed(Box::new(*encoded), read_all) else { panic!("archive did not decode") };
            let mut archive = tar::Archive::new(&got[..]);
            let mut found = false;
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                if entry.path().unwrap().as_ref() == std::path::Path::new("x/f") {
                    let mut content = Vec::new();
                    io::Read::read_to_end(&mut entry, &mut content).unwrap();
                    assert_eq!(content, b"hello c7\n");
                    found = true;
                }
            }
            assert!(found);
        }
    }

    #[test]
    fn zstd_with_a_skippable_prefix_reaches_the_engine_as_tar() {
        let prefix = [0x50, 0x2a, 0x4d, 0x18, 1, 0, 0, 0, b'X'];
        let encoded = include_bytes!("../../tests/fixtures/archive-codecs/copy.tar.zst");
        let mut prefixed = prefix.to_vec();
        prefixed.extend_from_slice(encoded);
        let expected = decompressed(Box::new(&encoded[..]), read_all).unwrap().unwrap();
        let actual = decompressed(Box::new(&prefixed[..]), read_all).unwrap().unwrap();
        assert!(actual == expected, "skippable prefix changed the decoded tar");
    }

    /// Every damaged gzip is a 400, including the ones Docker 29 accepts
    /// with 200 because it never reads the trailer: a wrong CRC or length,
    /// no trailer at all, and a byte flipped mid-stream (Docker writes that
    /// file corrupted). Truncated is a 400 here too (500 on Docker).
    #[test]
    fn damaged_gzip_uploads_are_bad_requests() {
        use std::io::Write;
        // Half incompressible, so a flipped byte lands in literal data and
        // the stream still decodes, to the wrong bytes.
        let mut data: Vec<u8> = (0..1u32 << 20).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        data.extend(std::iter::repeat_n(b'x', 1 << 20));
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&data).unwrap();
        let good = gz.finish().unwrap();
        let n = good.len();
        let flip = |at: usize| {
            let mut d = good.clone();
            d[at] ^= 0xff;
            d
        };
        let cases = [
            ("truncated", good[..n / 2].to_vec()),
            ("wrong CRC", flip(n - 8)),
            ("wrong length", flip(n - 1)),
            ("no trailer", good[..n - 8].to_vec()),
            ("flipped mid-stream", flip(n / 4)),
        ];
        for (what, upload) in cases {
            let Ok(Err(Undecoded::Read(e))) = decompressed(Box::new(&upload[..]), |tar| send_chunks(tar, &mut io::sink())) else { panic!("{what} reads") };
            assert!(matches!(upload_error(true, e), Error::BadRequest(m) if m.starts_with("the gzip archive is damaged")), "{what}");
        }
        // The undamaged one reads through.
        assert!(matches!(decompressed(Box::new(&good[..]), |tar| send_chunks(tar, &mut io::sink())), Ok(Ok(()))));
        // A plain body that breaks off stays the server-side error it was.
        assert!(matches!(upload_error(false, io::Error::other("cut")), Error::Io(_)));
    }

    #[test]
    fn copy_in_archives_go_as_chunks_with_an_empty_one_last() {
        let archive = vec![7u8; 300 << 10];
        let mut wire = Vec::new();
        send_chunks(&mut &archive[..], &mut wire).unwrap();
        let (mut at, mut got) = (0, Vec::new());
        loop {
            let len = u32::from_le_bytes(wire[at..at + 4].try_into().unwrap()) as usize;
            at += 4;
            if len == 0 {
                break;
            }
            got.extend_from_slice(&wire[at..at + len]);
            at += len;
        }
        assert_eq!((got, at), (archive, wire.len()));
    }

    #[test]
    fn a_create_without_a_platform_warns_of_an_image_the_host_does_not_run() {
        let host = format!("linux/{}", go_arch());
        assert_eq!(platform_mismatch_warning(&host), None);
        let foreign = if go_arch() == "arm64" { "linux/amd64" } else { "linux/arm64" };
        let warned = platform_mismatch_warning(foreign).expect("a foreign architecture warns");
        assert_eq!(warned, format!("The requested image's platform ({foreign}) does not match the detected host platform ({}) and no specific platform was requested", host_platform_spec()));
        if go_arch() == "arm64" {
            assert_eq!(host_platform_spec(), "linux/arm64/v8");
            assert_eq!(platform_mismatch_warning("linux/arm"), None, "an arm64 host runs 32-bit arm");
        } else {
            assert!(host_platform_spec().starts_with("linux/amd64/v"));
            assert_eq!(platform_mismatch_warning("linux/386"), None, "an amd64 host runs 386");
        }
    }

    #[test]
    fn mac_shares_and_vm_paths() {
        for p in ["/Users", "/Users/me/src", "/Volumes/ext", "/private/tmp/x", "/private/etc/hosts", "/tmp", "/tmp/kind", "/var/folders/ab/T"] {
            assert!(mac_shared(p), "{p} should come from the Mac");
        }
        for p in ["/lib/modules", "/etc/hostname", "/var/lib/x", "/var", "/run/foo", "/Users2", "/tmpx", "/privatefoo", "/var/folders2", "/"] {
            assert!(!mac_shared(p), "{p} should be the VM's");
        }
    }

    /// Bind sources are followed through the Mac's links before the guest
    /// gets them, and the Mac's /etc files are the Mac's (issue 170).
    #[cfg(target_os = "macos")]
    #[test]
    fn mac_sources_follow_links_and_etc_is_the_macs() {
        // /etc -> private/etc: -v /etc/hosts:/etc/hosts is the Mac's hosts file.
        assert_eq!(mac_source("/etc/hosts").as_deref(), Some("/private/etc/hosts"));
        assert_eq!(guest_bind_source("/etc/hosts"), "/mnt/mac/private/etc/hosts");
        // Resolution of absolute links is covered by the synthetic-link case
        // at the bottom of this test; on a Mac the real /etc/localtime case
        // depends on where that host keeps zoneinfo, so it is not asserted.
        // What the Mac lacks, and paths outside the shares, stay the VM's.
        for p in ["/etc/fstab", "/etc/ctrs-no-such-file", "/lib/modules", "/var/lib/docker", "/var/run", "/etcetera"] {
            assert_eq!(mac_source(p), None, "{p} should be the VM's");
            assert_eq!(guest_bind_source(p), p);
        }
        // A link inside a share to another place in the shares is followed;
        // a missing path under a share is passed as given.
        let dir = std::env::temp_dir().join(format!("ctrs-mac-source-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("real")).unwrap();
        std::os::unix::fs::symlink(dir.join("real"), dir.join("link")).unwrap();
        let real = std::fs::canonicalize(dir.join("real")).unwrap();
        assert_eq!(mac_source(dir.join("link").to_str().unwrap()).as_deref(), real.to_str());
        assert_eq!(mac_source("/tmp/ctrs-no-such-path").as_deref(), Some("/tmp/ctrs-no-such-path"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn signals_like_docker() {
        for (raw, n) in [
            ("KILL", 9), ("SIGKILL", 9), ("term", 15), ("SigTerm", 15), ("ALRM", 14), ("PWR", 30), ("SIGPWR", 30), ("TSTP", 20),
            ("PIPE", 13), ("CHLD", 17), ("CLD", 17), ("IOT", 6), ("WINCH", 28), ("9", 9), ("15", 15), ("64", 64),
            ("RTMIN", 34), ("SIGRTMIN+3", 37), ("RTMIN+15", 49), ("RTMAX", 64), ("RTMAX-14", 50), ("rtmax-1", 63),
        ] {
            assert_eq!(parse_signal(raw).ok(), Some(n), "{raw}");
        }
        for raw in ["FOO", "SIG", "", "RTMIN+16", "RTMAX-15", "RTMIN-1", "SIGSIGKILL", "0"] {
            assert_eq!(parse_signal(raw), Err(format!("invalid signal: {raw}")), "{raw}");
        }
        for raw in ["32", "65", "-9"] {
            assert!(parse_signal(raw).is_err_and(|m| m.starts_with("the linux daemon does not support signal")), "{raw}");
        }
        // A stop signal Docker would not parse stops with SIGTERM.
        assert_eq!(signal("BOGUS"), 15);
    }

    /// Reads a socket as `forward_stdin` does, reporting each read's length.
    fn read_to_the_end(mut server: UnixStream) -> std::sync::mpsc::Receiver<usize> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8];
            loop {
                wait_readable(&server);
                let n = io::Read::read(&mut server, &mut buf).unwrap();
                tx.send(n).unwrap();
                if n == 0 {
                    break;
                }
            }
        });
        rx
    }

    // This pins what wait_readable must do. The lost wake-up itself is too rare
    // for a unit test: the SLOW check in tests/e2e.sh is what catches that.
    /// Docker's plain 500 refusals carry their own message: the same status and
    /// body as a failed system call's, kept by `wrapped`, and never taken for a
    /// transient `Error::Io` (the builder retries those). CTRS-198.
    #[test]
    fn a_plain_500_refusal_is_its_own_error_kind() {
        let (mut client, mut server) = UnixStream::pair().unwrap();
        error(&mut server, Error::Internal("Container c is not paused".into())).unwrap();
        drop(server);
        let mut answer = String::new();
        io::Read::read_to_string(&mut client, &mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 500 "), "{answer}");
        assert_eq!(answer.rsplit("\r\n\r\n").next().unwrap().trim_end(), r#"{"message":"Container c is not paused"}"#, "{answer}");
        assert!(matches!(Error::Internal("m".into()).wrapped("ctx"), Error::Internal(m) if m == "ctx: m"));
        assert!(!matches!(Error::Internal("m".into()), Error::Io(_)));
    }

    #[test]
    fn wait_readable_wakes_for_input_and_its_end_and_not_while_idle() {
        let (idle, limit) = (Duration::from_millis(200), Duration::from_secs(10));
        let (mut client, server) = UnixStream::pair().unwrap();
        let rx = read_to_the_end(server);
        assert!(rx.recv_timeout(idle).is_err());
        io::Write::write_all(&mut client, b"in").unwrap();
        assert_eq!(rx.recv_timeout(limit), Ok(2));
        assert!(rx.recv_timeout(idle).is_err());
        client.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(rx.recv_timeout(limit), Ok(0));

        // A client that dies, with no half-close, ends it too.
        let (client, server) = UnixStream::pair().unwrap();
        let rx = read_to_the_end(server);
        drop(client);
        assert_eq!(rx.recv_timeout(limit), Ok(0));
    }

    // Falling through to the read on a signal would bring the lost wake-up back.
    #[test]
    fn wait_readable_keeps_waiting_through_a_signal() {
        use std::os::unix::thread::JoinHandleExt;
        extern "C" fn nothing(_: libc::c_int) {}
        // SAFETY: the handler does nothing, and with no SA_RESTART poll sees EINTR.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = nothing as *const () as libc::sighandler_t;
            libc::sigaction(libc::SIGUSR2, &action, std::ptr::null_mut());
        }
        let (mut client, server) = UnixStream::pair().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            wait_readable(&server);
            tx.send(()).unwrap();
        });
        std::thread::sleep(Duration::from_millis(100));
        // SAFETY: the thread is running, as nothing has woken it yet.
        assert_eq!(unsafe { libc::pthread_kill(waiter.as_pthread_t() as libc::pthread_t, libc::SIGUSR2) }, 0);
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        io::Write::write_all(&mut client, b"in").unwrap();
        assert!(rx.recv_timeout(Duration::from_secs(10)).is_ok());
    }
}

#[cfg(test)]
mod network_option_tests {
    use super::*;

    fn refused(body: Value) -> String {
        match container_mode_allowed(&body, "web") {
            Err(Error::BadRequest(m)) => m,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn interface_sysctls_move_to_the_first_endpoint_as_moby_moves_them() {
        let migrate = |body: Value, api: &str| {
            let mut body = body;
            let req = Request::internal("POST", "/containers/create", &[], Vec::new()).at_api(api);
            migrate_interface_sysctls(&mut body, &req).map(|w| (w, body["HostConfig"]["Sysctls"].clone(), body["NetworkingConfig"]["EndpointsConfig"].clone()))
        };
        let (warning, left, eps) = migrate(json!({"HostConfig": {"Sysctls": {"net.ipv4.conf.eth0.log_martians": "1", "net.ipv4.ip_unprivileged_port_start": "80"}}}), "1.47").unwrap();
        assert_eq!(warning.as_deref(), Some(r#"Migrated sysctl "net.ipv4.conf.eth0.log_martians" to DriverOpts{"com.docker.network.endpoint.sysctls":"net.ipv4.conf.IFNAME.log_martians=1"}."#));
        assert_eq!((left, eps), (json!({"net.ipv4.ip_unprivileged_port_start": "80"}), json!({"default": {"DriverOpts": {"com.docker.network.endpoint.sysctls": "net.ipv4.conf.IFNAME.log_martians=1"}}})));
        let (_, _, eps) = migrate(json!({"HostConfig": {"NetworkMode": "default", "Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}, "NetworkingConfig": {"EndpointsConfig": {"default": {"Aliases": ["a"]}}}}), "1.47").unwrap();
        assert_eq!(eps, json!({"default": {"Aliases": ["a"], "DriverOpts": {"com.docker.network.endpoint.sysctls": "net.ipv4.conf.IFNAME.log_martians=1"}}}), "the CLI names the default network's endpoint as its NetworkMode does");
        let own = json!({"bridge": {"DriverOpts": {"com.docker.network.endpoint.sysctls": "net.ipv4.conf.IFNAME.forwarding=0"}}});
        let (_, left, eps) = migrate(json!({"HostConfig": {"NetworkMode": "bridge", "Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}, "NetworkingConfig": {"EndpointsConfig": own}}), "1.47").unwrap();
        assert_eq!((left, &eps["bridge"]["DriverOpts"]["com.docker.network.endpoint.sysctls"]), (Value::Null, &json!("net.ipv4.conf.IFNAME.log_martians=1,net.ipv4.conf.IFNAME.forwarding=0")));
        let (_, _, eps) = migrate(json!({"HostConfig": {"NetworkMode": "web", "Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}, "NetworkingConfig": {"EndpointsConfig": {"other": {}}}}), "1.43").unwrap();
        assert_eq!(eps["other"]["DriverOpts"]["com.docker.network.endpoint.sysctls"], "net.ipv4.conf.IFNAME.log_martians=1", "before API 1.44 the one endpoint is the container's");
        let refused = |body: Value| match migrate(body, "1.47") {
            Err(Error::BadRequest(m)) => m,
            Err(Error::Internal(m)) => format!("500 {m}"),
            other => panic!("{other:?}"),
        };
        assert_eq!(refused(json!({"HostConfig": {"Sysctls": {"net.ipv4.conf.eth1.log_martians": "1"}}})), "500 unable to determine network endpoint for sysctl net.ipv4.conf.eth1.log_martians, use driver option 'com.docker.network.endpoint.sysctls' to set per-interface sysctls");
        assert_eq!(refused(json!({"HostConfig": {"NetworkMode": "bridge", "Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}, "NetworkingConfig": {"EndpointsConfig": {"other": {}}}})), "unable to find a network for sysctl net.ipv4.conf.eth0.log_martians: HostConfig.NetworkMode must match the identity of a network in NetworkSettings.Networks");
        let refused_from_1_48 = match migrate(json!({"HostConfig": {"Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}}), "1.48") {
            Err(Error::Internal(m)) => m,
            other => panic!("moby refuses with a plain error, a 500: {other:?}"),
        };
        assert_eq!(refused_from_1_48, r#"interface specific sysctl setting "net.ipv4.conf.eth0.log_martians" must be supplied using driver option 'com.docker.network.endpoint.sysctls'"#);
        let host = json!({"HostConfig": {"NetworkMode": "host", "Sysctls": {"net.ipv4.conf.eth0.log_martians": "1"}}});
        assert_eq!(migrate(host.clone(), "1.54").unwrap(), (None, host["HostConfig"]["Sysctls"].clone(), Value::Null));
    }

    #[test]
    fn container_network_mode_refuses_what_docker_refuses() {
        assert!(container_mode_allowed(&json!({"HostConfig": {"NetworkMode": "container:web"}}), "web").is_ok());
        // Compose sends empty lists and maps for what a service leaves out.
        assert!(container_mode_allowed(&json!({"Hostname": "", "ExposedPorts": {}, "HostConfig": {"PortBindings": {}, "Dns": [], "Links": null}}), "web").is_ok());
        assert!(container_mode_allowed(&json!({}), "").is_err());
        assert_eq!(refused(json!({"HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": "8080"}]}}})), "conflicting options: port publishing and the container type network mode");
        assert_eq!(refused(json!({"HostConfig": {"PublishAllPorts": true}})), "conflicting options: port publishing and the container type network mode");
        assert_eq!(refused(json!({"Hostname": "x"})), "conflicting options: hostname and the network mode");
        assert_eq!(refused(json!({"HostConfig": {"Dns": ["1.1.1.1"]}})), "conflicting options: dns and the network mode");
        assert_eq!(refused(json!({"HostConfig": {"ExtraHosts": ["a:1.2.3.4"]}})), "conflicting options: custom host-to-IP mapping and the network mode");
        assert_eq!(refused(json!({"ExposedPorts": {"80/tcp": {}}})), "conflicting options: port exposing and the container type network mode");
        assert!(refused(json!({"HostConfig": {"Links": ["db:db"]}})).contains("links"));
    }

    #[test]
    fn endpoint_addresses_are_checked_for_form() {
        let ok = endpoint_address(&json!({"IPAMConfig": {"IPv4Address": "10.5.0.9"}, "MacAddress": "02:42:0a:05:00:09"})).unwrap();
        let v6 = endpoint_address(&json!({"IPAMConfig": {"IPv6Address": "fd00::9"}})).unwrap();
        assert_eq!(v6.1, "fd00::9");
        assert!(endpoint_address(&json!({"IPAMConfig": {"IPv6Address": "fd00::zz"}})).is_err());
        assert_eq!(ok, ("10.5.0.9".to_owned(), String::new(), "02:42:0a:05:00:09".to_owned()));
        assert_eq!(endpoint_address(&json!({})).unwrap(), (String::new(), String::new(), String::new()));
        assert!(endpoint_address(&json!({"IPAMConfig": {"IPv4Address": "10.5.0.300"}})).is_err());
        assert!(endpoint_address(&json!({"MacAddress": "02:42:0a"})).is_err());
    }

    #[test]
    fn detach_keys_read_as_moby_term_reads_them() {
        assert_eq!(detach_key_bytes("ctrl-p,ctrl-q"), Some(vec![16, 17]));
        assert_eq!(detach_key_bytes("x"), Some(vec![b'x']));
        assert_eq!(detach_key_bytes("ctrl-@,ctrl-[,ctrl-\\,ctrl-_,DEL"), Some(vec![0, 27, 28, 31, 127]));
        for bad in ["bogus", "ctrl-", "ctrl-~", "ctrl-a,,", "ctrl-P", "del"] {
            assert_eq!(detach_key_bytes(bad), None, "Docker 29 refuses {bad:?}");
        }
    }

    /// moby's `Identity`: the repositories a root was pulled from, and the
    /// builds that made it, by ref in order (daemon/containerd/
    /// image_identity.go); none when both are empty.
    #[test]
    fn an_images_identity_names_its_builds_and_its_pulls() {
        let root_dir = std::env::temp_dir().join(format!("ctrs-identity-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root_dir).unwrap()).unwrap();
        let root = format!("sha256:{}", "6".repeat(64));
        let image = ctrs_image::Image {
            name: "app:latest".into(),
            digest: root.clone(),
            index_digest: None,
            config_digest: format!("sha256:{}", "7".repeat(64)),
            layers: Vec::new(),
            size: 0,
            platform: "linux/arm64".into(),
            created: String::new(),
            pulled_at: 0,
            config: Default::default(),
            root: Some(root.clone()),
        };
        assert_eq!(image_identity(&engine, &image), None, "neither a pull nor a build");
        engine.store.add_build(&root, "refb", "2026-11-30T10:00:00Z").unwrap();
        engine.store.add_build(&root, "refa", "2026-11-30T09:00:00Z").unwrap();
        assert_eq!(
            image_identity(&engine, &image),
            Some(json!({"Build": [{"Ref": "refa", "CreatedAt": "2026-11-30T09:00:00Z"}, {"Ref": "refb", "CreatedAt": "2026-11-30T10:00:00Z"}]}))
        );
        std::fs::remove_dir_all(root_dir).unwrap();
    }

    #[test]
    fn declared_keeps_binds_and_volumes_from_as_given() {
        let kept = |host: Value| {
            let d = declared(&json!({"HostConfig": host}), &Value::Null, None);
            (d.binds, d.volumes_from)
        };
        assert_eq!(kept(json!({"Binds": ["v:/v:ro", "/a:/b"], "VolumesFrom": ["c:rw"]})), (Some(vec!["v:/v:ro".into(), "/a:/b".into()]), Some(vec!["c:rw".into()])));
        assert_eq!(kept(json!({"Binds": [], "VolumesFrom": []})), (Some(Vec::new()), Some(Vec::new())), "an empty list is not an absent one");
        assert_eq!(kept(json!({"Binds": null})), (None, None));
        assert_eq!(kept(json!({})), (None, None));
    }

    /// `docker ps` said `1 minutes` and `1 hours`, and counted no weeks.
    #[test]
    fn a_list_words_times_as_docker_does() {
        let root = std::env::temp_dir().join(format!("ctrs-list-times-{}", super::super::engine::random_hex(8)));
        let store = ctrs_image::Store::open(&root).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64;
        let said = [(61, "About a minute"), (3600, "About an hour"), (47 * 3600, "47 hours"), (15 * 86400, "2 weeks"), (90 * 86400, "3 months")];
        let records: Vec<Value> = said
            .iter()
            .map(|(ago, _)| {
                json!({
                    "id": format!("{ago:064x}"), "name": format!("c{ago}"),
                    "spec": {
                        "image": "app", "image_id": "sha256:x", "entrypoint": [], "cmd": ["sh"], "env": [], "cwd": "", "user": "",
                        "auto_remove": false, "network_mode": "none", "labels": {},
                    },
                    "layers": [], "created_ns": 1, "status": "exited", "started_ns": 1, "finished_ns": now - ago * 1_000_000_000,
                    "exit_code": 0, "stopped_by_user": false, "restart_count": 0,
                })
            })
            .collect();
        std::fs::write(root.join("containers.json"), json!(records).to_string()).unwrap();
        let engine = Engine::boot(store).unwrap();
        let rows = list(&Request::internal("GET", "/containers/json", &[("all", "1")], Vec::new()).at_api("1.54"), &engine).unwrap().value;
        for (ago, words) in said {
            let row = rows.as_array().unwrap().iter().find(|r| r["Names"][0] == format!("/c{ago}")).unwrap();
            assert_eq!(row["Status"], format!("Exited (0) {words} ago"));
        }
        drop(engine);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// What inspect shows of a create request and its image comes from the
    /// container's record when it has it: `Binds`, `VolumesFrom` and the
    /// `ImageManifestDescriptor`, which outlives the image as moby's does
    /// (CTRS-178, CTRS-198). A record from before they were kept shows null
    /// lists and no descriptor once its image is gone, as it did.
    #[test]
    fn inspect_shows_the_recorded_binds_volumes_from_and_manifest_descriptor() {
        let root = std::env::temp_dir().join(format!("ctrs-inspect-record-{}", super::super::engine::random_hex(8)));
        let store = ctrs_image::Store::open(&root).unwrap();
        let descriptor = json!({"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": "sha256:aaaa", "size": 1234, "platform": {"architecture": "arm64", "os": "linux", "variant": "v8"}});
        let record = |name: &str, declared: Value| {
            json!({
                "id": format!("{}{}", name.len(), "a".repeat(63)), "name": name,
                "spec": {
                    "image": "app", "image_id": "sha256:x", "entrypoint": [], "cmd": ["sh"], "env": [], "cwd": "", "user": "",
                    "auto_remove": false, "network_mode": "none", "labels": {}, "declared": declared,
                },
                "layers": [], "created_ns": 1, "status": "created", "started_ns": null, "finished_ns": null,
                "exit_code": 0, "stopped_by_user": false, "restart_count": 0,
            })
        };
        let mut restored = record("restored-old", json!({}));
        restored["spec"]["image_id"] = json!("sha256:old");
        let image = json!({
            "name": "app:latest", "digest": "sha256:manifest", "root": "sha256:index", "config_digest": "sha256:old",
            "layers": [], "size": 0, "platform": "linux/arm64", "pulled_at": 0, "config": {}
        });
        store.put_image(serde_json::from_value(image).unwrap()).unwrap();
        let records = json!([
            restored,
            record("recorded", json!({"binds": ["data:/data", "/srv:/srv:ro"], "volumes_from": ["db:ro"], "image_target": "sha256:target", "image_manifest": descriptor})),
            record("emptied", json!({"binds": [], "volumes_from": []})),
            record("legacy", json!({"port_bindings": {}})),
        ]);
        std::fs::write(root.join("containers.json"), records.to_string()).unwrap();
        let engine = Engine::boot(store).unwrap();
        let inspected = |name: &str| container_inspect(&Request::internal("GET", &format!("/containers/{name}/json"), &[], Vec::new()).at_api("1.54"), &engine, name).unwrap().value;
        let (recorded, emptied, legacy) = (inspected("recorded"), inspected("emptied"), inspected("legacy"));
        assert_eq!(recorded["HostConfig"]["Binds"], json!(["data:/data", "/srv:/srv:ro"]));
        assert_eq!(recorded["HostConfig"]["VolumesFrom"], json!(["db:ro"]));
        assert_eq!(recorded["Image"], "sha256:target");
        assert_eq!(inspected("restored-old")["Image"], "sha256:index");
        assert_eq!(legacy["Image"], "sha256:x");
        let rows = list(&Request::internal("GET", "/containers/json", &[("all", "1")], Vec::new()).at_api("1.54"), &engine).unwrap().value;
        assert!(rows.as_array().unwrap().iter().any(|row| row["ImageID"] == "sha256:target"));
        assert_eq!(recorded["ImageManifestDescriptor"], descriptor, "the image store holds no image, so this is the record's");
        assert_eq!((&emptied["HostConfig"]["Binds"], &emptied["HostConfig"]["VolumesFrom"]), (&json!([]), &json!([])), "an empty list is echoed as moby echoes it");
        assert_eq!((&legacy["HostConfig"]["Binds"], &legacy["HostConfig"]["VolumesFrom"]), (&Value::Null, &Value::Null));
        assert!(legacy.get("ImageManifestDescriptor").is_none() && emptied.get("ImageManifestDescriptor").is_none(), "no record and no image: none");
        for v in [&recorded, &emptied, &legacy] {
            for key in ["ResolvConfPath", "HostnamePath", "HostsPath"] {
                assert_eq!(v[key], "", "{key}: ctrs keeps no such file on the host");
            }
            assert_eq!((&v["NetworkSettings"]["SandboxID"], &v["NetworkSettings"]["SandboxKey"]), (&json!(""), &json!("")));
        }
        drop(engine);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Reads one answer's head and its announced body, leaving the
    /// connection's next request unread.
    fn read_answer(client: &mut UnixStream) -> String {
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = io::Read::read(client, &mut buf).unwrap();
            assert_ne!(n, 0, "the engine closed before it answered");
            got.extend_from_slice(&buf[..n]);
            let Some(head_end) = got.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
            let head = String::from_utf8_lossy(&got[..head_end]).into_owned();
            let length: usize = head.lines().find_map(|l| l.strip_prefix("Content-Length: ")).unwrap().parse().unwrap();
            if got.len() >= head_end + 4 + length {
                return String::from_utf8_lossy(&got[..head_end + 4 + length]).into_owned();
            }
        }
    }

    /// moby's `daemon.ContainerAttach` reads `detachKeys` through
    /// `term.ToBytes` before it looks the container up, so keys it cannot
    /// read are an invalid parameter whatever the name is.
    #[test]
    fn attach_refuses_the_detach_keys_docker_refuses() {
        let root = std::env::temp_dir().join(format!("ctrs-attach-keys-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let answer = |engine: std::sync::Arc<Engine>, request: &'static str| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            io::Write::write_all(&mut client, request.as_bytes()).unwrap();
            let serving = std::thread::spawn(move || serve(server, engine));
            let response = read_answer(&mut client);
            drop(client);
            serving.join().unwrap().unwrap();
            response
        };
        let refused = answer(engine.clone(), "POST /v1.54/containers/nope/attach?detachKeys=bogus&stream=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        assert!(refused.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{refused}");
        assert!(refused.ends_with("{\"message\":\"Invalid detach keys (bogus) provided\"}\n"), "{refused}");
        assert!(refused.contains("Content-Type: application/json"), "{refused}");
        // Keys `term.ToBytes` reads are taken, so only the name fails then.
        let missing = answer(engine, "POST /v1.54/containers/nope/attach?detachKeys=ctrl-p,ctrl-q&stream=1 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        assert!(missing.starts_with("HTTP/1.1 404 Not Found\r\n"), "MISSING={missing} REFUSED={refused}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// dockerode sends the pull's options as a body too, which was then
    /// read as the connection's next request and refused with it.
    #[test]
    fn a_pulls_body_is_not_the_next_request() {
        let root = std::env::temp_dir().join(format!("ctrs-pull-body-{}", super::super::engine::random_hex(8)));
        let engine = Engine::boot(ctrs_image::Store::open(&root).unwrap()).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let serving = std::thread::spawn(move || serve(server, engine));
        let body = r#"{"fromImage":"web","platform":"none"}"#;
        io::Write::write_all(&mut client, format!("POST /v1.54/images/create?fromImage=web&platform=none HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
        let refused = read_answer(&mut client);
        assert!(refused.starts_with("HTTP/1.1 400 ") && refused.contains("invalid platform"), "{refused}");
        io::Write::write_all(&mut client, b"GET /v1.54/_ping HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let ping = read_answer(&mut client);
        assert!(ping.starts_with("HTTP/1.1 200 OK\r\n") && ping.ends_with("\r\n\r\nOK"), "{ping}");
        drop(client);
        serving.join().unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_tars_first_file_is_found_past_pax_and_long_name_headers() {
        let mut ar = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(4);
        h.set_entry_type(tar::EntryType::XHeader);
        ar.append(&h, &b"10 x\n"[..4]).unwrap();
        let mut f = tar::Header::new_ustar();
        f.set_size(9);
        f.set_mode(0o644);
        f.set_entry_type(tar::EntryType::Regular);
        ar.append_data(&mut f, "passwd", &b"root:x:0:"[..]).unwrap();
        let bytes = ar.into_inner().unwrap();
        assert_eq!(tar_first_file(&bytes), Some(&b"root:x:0:"[..]));
        let mut ar = tar::Builder::new(Vec::new());
        let mut l = tar::Header::new_ustar();
        l.set_entry_type(tar::EntryType::Symlink);
        l.set_size(0);
        ar.append_link(&mut l, "passwd", "/elsewhere").unwrap();
        assert_eq!(tar_first_file(&ar.into_inner().unwrap()), None, "a link is no file to read");
    }

    #[test]
    fn links_parse_in_every_form() {
        assert_eq!(parse_link("db:database"), Some(("db", "database")));
        assert_eq!(parse_link("db"), Some(("db", "db")));
        assert_eq!(parse_link("/db:/web/database"), Some(("db", "database")));
        assert_eq!(parse_link(":x"), None);
    }

    #[test]
    fn failed_pulls_say_what_to_fix() {
        use ctrs_image::registry::Error;
        let http = |m: &str| Error::Http(m.into());
        let p = Some("http://127.0.0.1:7892");
        assert_eq!(super::pull_hint(&http("io: Connection refused (os error 111)"), "docker.io", p).unwrap(), "the proxy http://127.0.0.1:7892 refused the connection or closed it: is it running?");
        assert_eq!(super::pull_hint(&http("timeout: connect"), "docker.io", p).unwrap(), "no answer from the proxy http://127.0.0.1:7892");
        assert_eq!(super::pull_hint(&http("timeout: connect"), "docker.io", None).unwrap(), "couldn't reach Docker Hub: check the network, or set a proxy in Settings → Network");
        assert!(super::pull_hint(&http("io: failed to lookup address information"), "ghcr.io", None).unwrap().starts_with("couldn't look up ghcr.io"));
        let status = |status| Error::Status { url: "u".into(), status, body: String::new() };
        assert!(super::pull_hint(&status(429), "docker.io", None).unwrap().starts_with("Docker Hub limits"));
        assert_eq!(super::pull_hint(&status(401), "ghcr.io", None).unwrap(), "ghcr.io asked for a login: docker login ghcr.io");
        assert_eq!(super::pull_hint(&status(401), "docker.io", None).unwrap(), "Docker Hub asked for a login: docker login");
        assert_eq!(super::pull_hint(&status(500), "docker.io", None), None);
        assert_eq!(super::pull_hint(&Error::NotFound("no such image".into()), "docker.io", p), None);
    }
}

#[cfg(test)]
mod resource_tests {
    use super::*;

    fn refused(h: Value, update: bool) -> String {
        match check_resources(&h, update, 6, &mut Vec::new()) {
            Err(Error::BadRequest(m)) => m,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn cpu_shares_become_runc_weights() {
        let weights: Vec<(u64, u32)> = [2, 3, 10, 100, 256, 512, 1000, 1024, 1500, 2048, 4096, 10_000, 100_000, 262_143, 262_144].iter().map(|s| (*s, cpu_weight(*s))).collect();
        assert_eq!(
            weights,
            [(2, 1), (3, 2), (10, 4), (100, 17), (256, 35), (512, 59), (1000, 99), (1024, 100), (1500, 136), (2048, 174), (4096, 303), (10_000, 627), (100_000, 4340), (262_143, 10_000), (262_144, 10_000)]
        );
        assert_eq!(cpu_weight(0), 0);
    }

    #[test]
    fn resources_are_checked_in_dockers_words() {
        let mb = |n: i64| n << 20;
        assert_eq!(refused(json!({"Memory": mb(1)}), false), "Minimum memory limit allowed is 6MB");
        assert_eq!(refused(json!({"Memory": -1}), false), "Minimum memory limit allowed is 6MB");
        assert_eq!(refused(json!({"Memory": mb(64), "MemorySwap": mb(32)}), false), "Minimum memoryswap limit should be larger than memory limit, see usage");
        assert_eq!(refused(json!({"MemorySwap": mb(64)}), false), "You should always set the Memory limit when using Memoryswap limit, see usage");
        assert!(check_resources(&json!({"MemorySwap": mb(64)}), true, 6, &mut Vec::new()).is_ok(), "an update may set swap alone");
        assert_eq!(refused(json!({"MemoryReservation": mb(1)}), false), "Minimum memory reservation allowed is 6MB");
        assert_eq!(refused(json!({"Memory": mb(32), "MemoryReservation": mb(64)}), false), "Minimum memory limit can not be less than memory reservation limit, see usage");
        assert_eq!(refused(json!({"CpusetCpus": "0-63"}), false), "Requested CPUs are not available - requested 0-63, available: 0-5");
        assert_eq!(refused(json!({"CpusetCpus": "5000"}), false), "Requested CPUs are not available - requested 5000, available: 0-5");
        assert_eq!(refused(json!({"CpusetCpus": "abc"}), false), "Invalid value abc for cpuset cpus: invalid format: abc");
        assert_eq!(refused(json!({"CpusetCpus": "3-1"}), false), "Invalid value 3-1 for cpuset cpus: invalid range format: 3-1");
        assert_eq!(refused(json!({"CpusetMems": "x"}), false), "Invalid value x for cpuset mems: invalid format: x");
        assert_eq!(refused(json!({"NanoCpus": 7_000_000_000i64}), false), "range of CPUs is from 0.01 to 6.00, as there are only 6 CPUs available");
        assert_eq!(refused(json!({"NanoCpus": 1_000_000_000, "CpuQuota": 50_000}), false), "Conflicting options: Nano CPUs and CPU Quota cannot both be set");
        assert_eq!(refused(json!({"CpuPeriod": 500}), false), "CPU cfs period can not be less than 1ms (i.e. 1000) or larger than 1s (i.e. 1000000)");
        assert_eq!(refused(json!({"CpuQuota": 500}), false), "CPU cfs quota can not be less than 1ms (i.e. 1000)");
        assert_eq!(refused(json!({"CpuRealtimeRuntime": 950_000}), true), "kernel does not support CPU real-time scheduler");
        assert_eq!(refused(json!({"BlkioWeight": 5}), false), "Range of blkio weight is from 10 to 1000");
        assert_eq!(refused(json!({"IOMaximumIOps": 100}), false), "invalid option: QoS maximum IOPs configuration is not supported on linux");
        // What Docker's CLI sends for every flag left out passes.
        let defaults = json!({"Memory": 0, "MemorySwap": 0, "MemorySwappiness": -1, "CpusetCpus": "", "CpusetMems": "", "BlkioWeight": 0, "CpuRealtimePeriod": 0, "OomKillDisable": false, "CpuPercent": 0});
        let mut warnings = Vec::new();
        check_resources(&defaults, false, 6, &mut warnings).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        check_resources(&json!({"MemorySwappiness": 10, "OomKillDisable": true, "CpuPercent": 50}), false, 6, &mut warnings).unwrap();
        assert_eq!(warnings.len(), 3);
    }

    #[test]
    fn swap_reaches_the_guest_as_docker_sizes_it() {
        let swap = |h: Value| limits_from(&h).wire().swap;
        let mb = |n: u64| n << 20;
        assert_eq!(swap(json!({"Memory": mb(64)})), ctrs_proto::Swap::Bytes(mb(64)), "twice the memory by default");
        assert_eq!(swap(json!({"Memory": mb(64), "MemorySwap": mb(128)})), ctrs_proto::Swap::Bytes(mb(64)));
        assert_eq!(swap(json!({"Memory": mb(64), "MemorySwap": mb(64)})), ctrs_proto::Swap::Bytes(0));
        assert_eq!(swap(json!({"Memory": mb(64), "MemorySwap": -1})), ctrs_proto::Swap::Unlimited);
        assert_eq!(swap(json!({})), ctrs_proto::Swap::Unset);
        assert_eq!(limits_from(&json!({"Memory": mb(64)})).memory_swap, 2 * mb(64) as i64);
    }

    #[test]
    fn updates_merge_over_the_container_as_docker_does() {
        let mb = |n: i64| n << 20;
        let base = limits_from(&json!({"Memory": mb(64), "CpusetCpus": "1", "NanoCpus": 1_000_000_000}));
        let (l, _) = update_limits(&json!({"CpusetCpus": "", "Memory": 0, "MemoryReservation": mb(16), "CpuShares": 2048}), &base, 6).unwrap();
        assert_eq!((l.cpuset_cpus.as_str(), l.memory_max, l.memory_reservation, l.cpu_weight, l.nano_cpus), ("1", mb(64) as u64, mb(16) as u64, 174, 1_000_000_000));
        let (l, _) = update_limits(&json!({"Memory": mb(128), "MemorySwap": mb(256)}), &base, 6).unwrap();
        assert_eq!((l.memory_max, l.memory_swap), (mb(128) as u64, mb(256)));
        let conflict = |b: Value, base: &crate::daemon::engine::Limits| match update_limits(&b, base, 6) {
            Err(Error::Conflict(m)) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(conflict(json!({"Memory": mb(256)}), &base), "Memory limit should be smaller than already set memoryswap limit, update the memoryswap at the same time");
        assert_eq!(conflict(json!({"CpuQuota": 50_000}), &base), "Conflicting options: CPU Quota cannot be updated as NanoCPUs has already been set");
        let quota = limits_from(&json!({"CpuQuota": 50_000}));
        assert_eq!(conflict(json!({"NanoCpus": 500_000_000}), &quota), "Conflicting options: Nano CPUs cannot be updated as CPU Quota has already been set");
        let (l, _) = update_limits(&json!({"CpuPeriod": 200_000}), &quota, 6).unwrap();
        assert_eq!((l.wire().cpu_quota, l.wire().cpu_period), (50_000, 200_000));
        let (l, _) = update_limits(&json!({"CpuQuota": -1}), &quota, 6).unwrap();
        assert_eq!(l.wire().cpu_quota, 0, "the quota is gone");
        assert!(update_limits(&json!({"NanoCpus": 500_000_000}), &l, 6).is_ok(), "and in nothing's way");
        assert_eq!((base.wire().cpu_quota, base.wire().cpu_period), (100_000, 100_000), "--cpus 1: 100 ms every 100 ms");
    }

    #[test]
    fn platform_fields_ctrs_cannot_honor_are_refused() {
        let refused = |h: Value| match check_platform_fields(&h) {
            Err(Error::BadRequest(m)) => m,
            other => panic!("{other:?}"),
        };
        assert_eq!(refused(json!({"Runtime": "runsc"})), "unknown or invalid runtime name: runsc");
        assert_eq!(refused(json!({"Isolation": "hyperv"})), "invalid isolation (hyperv): linux only supports 'default'");
        assert!(refused(json!({"StorageOpt": {"size": "1G"}})).starts_with("--storage-opt is not supported"));
        assert_eq!(refused(json!({"OomScoreAdj": 1001})), "Invalid value 1001, range for oom score adj is [-1000, 1000]");
        assert!(refused(json!({"CgroupParent": "../x"})).contains("invalid cgroup parent"));
        for ok in [json!({"Runtime": "runc"}), json!({"Isolation": "default", "StorageOpt": {}, "OomScoreAdj": -1000, "CgroupParent": "/ci/jobs/"}), json!({})] {
            assert!(check_platform_fields(&ok).is_ok(), "{ok}");
        }
    }
}


/// `docker save --platform`, `docker load --platform` and
/// `docker rmi --platform` over the API, against a store holding one image
/// with a linux/amd64 and a linux/arm64 manifest over one index.
#[cfg(test)]
mod platform_archive_tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    const OCI_MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
    const OCI_INDEX: &str = "application/vnd.oci.image.index.v1+json";
    const OCI_CONFIG: &str = "application/vnd.oci.image.config.v1+json";

    fn scratch(name: &str) -> std::path::PathBuf {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ctrs-platform-{name}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn blob(files: &mut Vec<(String, Vec<u8>)>, bytes: &[u8]) -> String {
        let digest = ctrs_image::store::sha256_digest(bytes);
        files.push((format!("blobs/sha256/{}", &digest[7..]), bytes.to_vec()));
        digest
    }

    /// One platform's config, layer and manifest: the manifest's digest with
    /// its size, then the config's and the layer's digests.
    fn platform(files: &mut Vec<(String, Vec<u8>)>, arch: &str) -> (String, u64, String, String) {
        let config = serde_json::to_vec(&json!({"os": "linux", "architecture": arch, "created": "2026-01-01T00:00:00Z", "config": {"Cmd": ["/bin/true"]}, "rootfs": {"type": "layers", "diff_ids": []}})).unwrap();
        let layer = format!("layer-{arch}").into_bytes();
        let config_digest = blob(files, &config);
        let layer_digest = blob(files, &layer);
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": OCI_MANIFEST,
            "config": {"mediaType": OCI_CONFIG, "digest": config_digest, "size": config.len()},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": layer_digest, "size": layer.len()}],
        }))
        .unwrap();
        let digest = blob(files, &manifest);
        (digest, manifest.len() as u64, config_digest, layer_digest)
    }

    /// An OCI layout archive of one named image whose index lists a
    /// linux/amd64 and a linux/arm64 manifest, as `docker save` of a
    /// multi-platform image writes it.
    struct Multi {
        tar: Vec<u8>,
        index: String,
        /// Each platform's manifest, config and layer, by architecture.
        platforms: [(String, String, String, String); 2],
    }

    fn multi_platform(name: &str) -> Multi {
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut descriptors = Vec::new();
        let mut platforms = Vec::new();
        for arch in ["amd64", "arm64"] {
            let (manifest, size, config, layer) = platform(&mut files, arch);
            descriptors.push(json!({"mediaType": OCI_MANIFEST, "digest": manifest, "size": size, "platform": {"os": "linux", "architecture": arch}}));
            platforms.push((arch.to_owned(), manifest, config, layer));
        }
        let index = serde_json::to_vec(&json!({"schemaVersion": 2, "mediaType": OCI_INDEX, "manifests": descriptors})).unwrap();
        let index_digest = blob(&mut files, &index);
        let root = json!({"mediaType": OCI_INDEX, "digest": index_digest, "size": index.len(), "annotations": {"io.containerd.image.name": format!("docker.io/library/{name}:latest"), "org.opencontainers.image.ref.name": "latest"}});
        files.push(("oci-layout".into(), br#"{"imageLayoutVersion":"1.0.0"}"#.to_vec()));
        files.push(("index.json".into(), serde_json::to_vec(&json!({"schemaVersion": 2, "manifests": [root]})).unwrap()));
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in &files {
            let mut h = tar::Header::new_ustar();
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.set_entry_type(tar::EntryType::Regular);
            builder.append_data(&mut h, path, data.as_slice()).unwrap();
        }
        let [amd, arm] = platforms.try_into().ok().unwrap();
        Multi { tar: builder.into_inner().unwrap(), index: index_digest, platforms: [amd, arm] }
    }

    /// A JSON platform as a query value.
    fn platform_query(json: &str) -> String {
        json.bytes().map(|b| match b { b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(), _ => format!("%{b:02X}") }).collect()
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn dechunk(mut data: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let end = find(data, b"\r\n")?;
            let size = usize::from_str_radix(std::str::from_utf8(&data[..end]).ok()?, 16).ok()?;
            data = &data[end + 2..];
            if size == 0 {
                return Some(out);
            }
            if data.len() < size + 2 {
                return None;
            }
            out.extend_from_slice(&data[..size]);
            data = &data[size + 2..];
        }
    }

    /// One request over a socket pair, answering its status and body.
    fn request(engine: &Arc<Engine>, method: &str, target: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let engine = engine.clone();
        let serving = std::thread::spawn(move || serve(server, engine));
        let head = format!("{method} {target} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n", body.len());
        client.write_all(head.as_bytes()).unwrap();
        client.write_all(body).unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 65536];
        let answer = loop {
            if let Some(pos) = find(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                let rest = &buf[pos + 4..];
                if status == 204 || status == 304 {
                    break (status, Vec::new());
                }
                if head.contains("transfer-encoding: chunked") {
                    if let Some(body) = dechunk(rest) {
                        break (status, body);
                    }
                } else if let Some(length) = head.lines().find_map(|l| l.strip_prefix("content-length: ")).and_then(|n| n.trim().parse::<usize>().ok())
                    && rest.len() >= length
                {
                    break (status, rest[..length].to_vec());
                }
            }
            let n = client.read(&mut chunk).unwrap();
            assert!(n > 0, "the connection closed before the answer ended: {:?}", String::from_utf8_lossy(&buf));
            buf.extend_from_slice(&chunk[..n]);
        };
        drop(client);
        serving.join().unwrap().unwrap();
        answer
    }

    fn member_names(tarball: &[u8]) -> Vec<String> {
        tar::Archive::new(tarball).entries().unwrap().map(|e| e.unwrap().path().unwrap().display().to_string()).collect()
    }

    fn member(tarball: &[u8], name: &str) -> Vec<u8> {
        let mut archive = tar::Archive::new(tarball);
        let mut entries = archive.entries().unwrap().map(Result::unwrap);
        let mut e = entries.find(|e| e.path().unwrap().to_str() == Some(name)).unwrap_or_else(|| panic!("{name}"));
        let mut b = Vec::new();
        e.read_to_end(&mut b).unwrap();
        b
    }

    fn saved_index(tarball: &[u8]) -> Value {
        serde_json::from_slice(&member(tarball, "index.json")).unwrap()
    }

    fn blob_path(digest: &str) -> String {
        format!("blobs/sha256/{}", digest.strip_prefix("sha256:").unwrap_or(digest))
    }

    /// An engine holding the two-platform image, as `docker load` of the
    /// multi-platform archive leaves it.
    fn loaded(name: &str) -> (Arc<Engine>, std::path::PathBuf, Multi) {
        let dir = scratch(name);
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let mp = multi_platform(name);
        let (status, body) = request(&engine, "POST", "/images/load", &mp.tar);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("Loaded image: "), "{}", String::from_utf8_lossy(&body));
        let image = engine.store.find(&format!("{name}:latest")).unwrap().unwrap();
        assert_eq!(image.root.as_deref(), Some(mp.index.as_str()), "a whole load keeps the index as the root");
        (engine, dir, mp)
    }

    #[test]
    fn a_save_of_one_platform_writes_that_platform_alone() {
        let (engine, dir, mp) = loaded("saveone");
        let (arm, arm_config, arm_layer) = (&mp.platforms[1].1, &mp.platforms[1].2, &mp.platforms[1].3);
        let (amd, amd_config, amd_layer) = (&mp.platforms[0].1, &mp.platforms[0].2, &mp.platforms[0].3);
        let target = format!("/v1.48/images/get?names=saveone:latest&platform={}", platform_query(r#"{"os":"linux","architecture":"arm64"}"#));
        let (status, tarball) = request(&engine, "GET", &target, b"");
        assert_eq!(status, 200);
        let index = saved_index(&tarball);
        assert_eq!(index["manifests"].as_array().unwrap().len(), 1, "{index}");
        assert_eq!(index["manifests"][0]["digest"], json!(arm), "index.json names the platform's manifest, not the index");
        assert_eq!(index["manifests"][0]["platform"], json!({"os": "linux", "architecture": "arm64"}));
        assert_eq!(index["manifests"][0]["annotations"]["io.containerd.image.name"], json!("docker.io/library/saveone:latest"));
        let mut want = vec![blob_path(arm), blob_path(arm_config), blob_path(arm_layer)];
        want.sort();
        let mut blobs: Vec<String> = member_names(&tarball).into_iter().filter(|m| m.starts_with("blobs/sha256/") && m.len() > "blobs/sha256/".len()).collect();
        blobs.sort();
        assert_eq!(blobs, want, "that platform's manifest, config and layer alone");
        for other in [amd, amd_config, amd_layer, &mp.index] {
            assert!(!member_names(&tarball).contains(&blob_path(other)), "{other} is not written");
        }
        let legacy: Value = serde_json::from_slice(&member(&tarball, "manifest.json")).unwrap();
        assert_eq!(legacy, json!([{"Config": blob_path(arm_config), "RepoTags": ["saveone:latest"], "Layers": [blob_path(arm_layer)]}]), "manifest.json names the platform too");

        // Two platforms from API 1.52 are the index, holding both.
        let target = format!(
            "/v1.52/images/get?names=saveone:latest&platform={}&platform={}",
            platform_query(r#"{"os":"linux","architecture":"amd64"}"#),
            platform_query(r#"{"os":"linux","architecture":"arm64"}"#)
        );
        let (status, tarball) = request(&engine, "GET", &target, b"");
        assert_eq!(status, 200);
        assert_eq!(saved_index(&tarball)["manifests"][0]["digest"], json!(mp.index), "several platforms keep the index");
        for d in [amd, arm, amd_config, arm_config] {
            assert!(member_names(&tarball).contains(&blob_path(d)), "{d} is written");
        }
        // Before API 1.48 a platform is not read, as moby ignores it there.
        let target = format!("/v1.47/images/get?names=saveone:latest&platform={}", platform_query(r#"{"os":"linux","architecture":"arm64"}"#));
        let (status, tarball) = request(&engine, "GET", &target, b"");
        assert_eq!(status, 200);
        assert_eq!(saved_index(&tarball)["manifests"][0]["digest"], json!(mp.index), "an older API saves the image whole");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `Metadata.LastTagTime` is always there, as moby writes it, and a template over
    /// it (`{{.Metadata.LastTagTime}}`) must not fail. CTRS-178.
    #[test]
    fn image_inspect_has_metadata_with_the_last_tag_time() {
        let (engine, dir, _mp) = loaded("metatag");
        // The platform the record is not for: the fixture's configs name no layers,
        // which the record's own platform's inspect refuses.
        let stored = engine.store.find("metatag:latest").unwrap().unwrap();
        let (status, body) = request(&engine, "GET", "/v1.54/images/json", b"");
        assert_eq!(status, 200);
        let images: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(images[0]["Id"], stored.root.as_deref().unwrap());
        let own = stored.platform;
        let other = if own == "linux/arm64" { "amd64" } else { "arm64" };
        let query = platform_query(&format!(r#"{{"os":"linux","architecture":"{other}"}}"#));
        for version in ["v1.49", "v1.54"] {
            let (status, body) = request(&engine, "GET", &format!("/{version}/images/metatag:latest/json?platform={query}"), b"");
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            let image: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(image["Id"], image["Descriptor"]["digest"]);
            let tagged = image["Metadata"]["LastTagTime"].as_str().unwrap_or_else(|| panic!("{version}: {image}"));
            assert!(tagged.len() >= 20 && tagged.ends_with('Z') && tagged.as_bytes()[4] == b'-', "{version}: {tagged}");
        }
        assert_eq!(last_tag_time(0), "0001-01-01T00:00:00Z", "an image with no arrival time reads as Go's zero time");
        assert_eq!(last_tag_time(1_700_000_000), "2023-11-14T22:13:20.000000000Z");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_save_of_a_platform_the_image_lacks_is_refused_as_moby_does() {
        let (engine, dir, _mp) = loaded("savemissing");
        let target = format!("/v1.48/images/get?names=savemissing:latest&platform={}", platform_query(r#"{"os":"linux","architecture":"arm","variant":"v7"}"#));
        let (status, body) = request(&engine, "GET", &target, b"");
        assert_eq!(status, 404);
        assert_eq!(
            String::from_utf8_lossy(&body).trim_end(),
            "{\"message\":\"no suitable export target found: image with reference savemissing:latest was found but does not provide the specified platform (linux/arm/v7)\"}"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An engine with the image `name` of four layers of 2 MB.
    fn with_layers(name: &str) -> (Arc<Engine>, std::path::PathBuf) {
        use std::io::Write as _;
        let dir = scratch("held");
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let lease = engine.store.lease();
        let put = |bytes: &[u8]| {
            let mut w = lease.ingest().unwrap();
            w.write_all(bytes).unwrap();
            w.finish().unwrap()
        };
        let layers: Vec<ctrs_image::Layer> = (0..4u8).map(|i| put(&vec![i; 2 << 20])).map(|(digest, size)| ctrs_image::Layer { digest, size, media_type: "application/vnd.oci.image.layer.v1.tar".into() }).collect();
        let config = json!({"os": "linux", "architecture": go_arch(), "config": {}, "rootfs": {"type": "layers", "diff_ids": layers.iter().map(|l| l.digest.clone()).collect::<Vec<_>>()}});
        let (digest, _) = put(config.to_string().as_bytes());
        engine.store.put_image(ctrs_image::archive::from_config(name.into(), &digest, &config, layers).unwrap()).unwrap();
        drop(lease);
        (engine, dir)
    }

    /// The image's layers were deleted under the archive, which ended there:
    /// `docker save` said "unexpected EOF".
    #[test]
    fn an_image_removed_while_it_is_saved_is_saved_whole() {
        let (engine, dir) = with_layers("held:1");
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let serving = std::thread::spawn({
            let engine = engine.clone();
            move || serve(server, engine)
        });
        client.write_all(b"GET /images/get?names=held:1 HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut answer = vec![0; 1000];
        client.read_exact(&mut answer).unwrap();
        engine.store.remove_image("held:1").unwrap().unwrap();
        client.read_to_end(&mut answer).unwrap();
        let _ = serving.join();
        let body = find(&answer, b"\r\n\r\n").unwrap() + 4;
        let archive = dechunk(&answer[body..]).expect("the answer ends as it should");
        assert_eq!(member_names(&archive).iter().filter(|m| m.starts_with("blobs/sha256/") && !m.ends_with('/')).count(), 5, "the config and every layer");
        assert_eq!(std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count(), 0, "and they are deleted then");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_image_removed_while_it_is_pushed_is_pushed_whole() {
        use std::io::BufRead as _;
        let registry = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = registry.local_addr().unwrap();
        let name = format!("{host}/held:1");
        let (engine, dir) = with_layers(&name);
        let serving = std::thread::spawn({
            let engine = engine.clone();
            move || {
                let mut sizes = Vec::new();
                loop {
                    let (mut conn, _) = registry.accept().unwrap();
                    let mut r = BufReader::new(conn.try_clone().unwrap());
                    let (mut head, mut length) = (String::new(), 0);
                    while r.read_line(&mut head).unwrap() > 2 {}
                    for l in head.to_ascii_lowercase().lines() {
                        if let Some(n) = l.strip_prefix("content-length: ") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    r.read_exact(&mut body).unwrap();
                    // The first request, before any layer is sent.
                    let _ = engine.store.remove_image(&name).unwrap();
                    let answer = match head.split(' ').next().unwrap() {
                        "HEAD" => "404 Not Found\r\n",
                        "POST" => "202 Accepted\r\nLocation: /upload\r\n",
                        "PUT" => {
                            sizes.push(length);
                            "201 Created\r\n"
                        }
                        _ => return sizes,
                    };
                    conn.write_all(format!("HTTP/1.1 {answer}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
                }
            }
        });
        let (status, body) = request(&engine, "POST", &format!("/images/{host}/held/push?tag=1"), b"");
        let mut end = std::net::TcpStream::connect(host).unwrap();
        end.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let sizes = serving.join().unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(status == 200 && body.contains("1: digest: sha256:") && !body.contains("error"), "{body}");
        assert_eq!(sizes.iter().filter(|s| **s == 2 << 20).count(), 4, "every layer: {sizes:?}");
        assert_eq!(std::fs::read_dir(dir.join("blobs/sha256")).unwrap().count(), 0, "and they are deleted then");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Every docker command failed with `EOF` once the connections were used
    /// up, as by `docker compose logs -f` of a large project.
    #[test]
    fn a_connection_past_the_most_is_told_why() {
        let ask = |request: &str| {
            let (mut client, server) = UnixStream::pair().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let refusing = std::thread::spawn(move || refuse(server, 1024));
            client.write_all(request.as_bytes()).unwrap();
            let mut answer = String::new();
            client.read_to_string(&mut answer).unwrap();
            refusing.join().unwrap().unwrap();
            answer
        };
        let ping = ask("HEAD /_ping HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(ping.starts_with("HTTP/1.1 200 ") && ping.contains("\r\nApi-Version: "), "{ping}");
        for request in ["GET /v1.51/containers/json HTTP/1.1\r\nHost: localhost\r\n\r\n", "POST /v1.51/build HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nabcde"] {
            let answer = ask(request);
            assert!(answer.starts_with("HTTP/1.1 503 ") && answer.contains("\r\nConnection: close\r\n"), "{answer}");
            assert!(answer.contains("the engine serves 1024 connections at most, and all are in use"), "{answer}");
        }
        assert!(ask("HEAD /v1.51/containers/x/archive?path=/ HTTP/1.1\r\nHost: localhost\r\n\r\n").ends_with("\r\n\r\n"), "and an answer to HEAD has no body");
    }

    /// `docker cp` asks this first, on the connection it copies over: the
    /// words after the answer were read as the next one.
    #[test]
    fn an_answer_to_head_has_no_body_for_a_container_that_is_not_there() {
        let dir = scratch("headgone");
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let (mut client, server) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let serving = std::thread::spawn(move || serve(server, engine));
        client.write_all(b"HEAD /v1.51/containers/gone/archive?path=%2Ftmp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        let _ = serving.join().unwrap();
        assert!(answer.starts_with("HTTP/1.1 404 ") && answer.ends_with("\r\n\r\n"), "{answer:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_load_of_one_platform_keeps_that_platform_alone() {
        let dir = scratch("loadone");
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let mp = multi_platform("loadone");
        let (amd, amd_config, amd_layer) = (&mp.platforms[0].1, &mp.platforms[0].2, &mp.platforms[0].3);
        let (arm, arm_config, arm_layer) = (&mp.platforms[1].1, &mp.platforms[1].2, &mp.platforms[1].3);
        let target = format!("/v1.48/images/load?platform={}", platform_query(r#"{"os":"linux","architecture":"amd64"}"#));
        let (status, body) = request(&engine, "POST", &target, &mp.tar);
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains("Loaded image: loadone:latest"), "{}", String::from_utf8_lossy(&body));
        let image = engine.store.find("loadone:latest").unwrap().unwrap();
        assert_eq!((image.platform.as_str(), image.digest.as_str()), ("linux/amd64", amd.as_str()));
        assert_eq!(image.root.as_deref(), Some(amd.as_str()), "the platform's manifest is the root, as a save of it names it");
        for d in [amd, amd_config, amd_layer] {
            assert!(engine.store.blob_path(d).unwrap().is_file(), "{d} stays");
        }
        for d in [arm, arm_config, arm_layer, &mp.index] {
            assert!(!engine.store.blob_path(d).unwrap().is_file(), "{d} is collected");
        }
        // Saving it whole holds the platform the load kept.
        let (status, tarball) = request(&engine, "GET", "/images/get?names=loadone:latest", b"");
        assert_eq!(status, 200);
        assert_eq!(saved_index(&tarball)["manifests"][0]["digest"], json!(amd));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `docker save | gzip`, as images are kept and sent: it was refused, as
    /// the first bytes are no tar header.
    #[test]
    fn a_compressed_archive_is_loaded() {
        use std::io::Write;
        let dir = scratch("loadgzip");
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let mp = multi_platform("loadgzip");
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&mp.tar).unwrap();
        let gz = gz.finish().unwrap();
        let (_, body) = request(&engine, "POST", "/images/load", &gz[..gz.len() / 2]);
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("error") && engine.store.images().unwrap().is_empty(), "{text}");
        let (status, body) = request(&engine, "POST", "/images/load", &gz);
        let text = String::from_utf8_lossy(&body);
        assert!(status == 200 && text.contains("Loaded image: loadgzip:latest"), "{status} {text}");
        assert_eq!(engine.store.find("loadgzip:latest").unwrap().unwrap().root.as_deref(), Some(mp.index.as_str()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_load_of_a_platform_the_archive_lacks_records_nothing() {
        let dir = scratch("loadmissing");
        let engine = Engine::boot(ctrs_image::Store::open(&dir).unwrap()).unwrap();
        let mp = multi_platform("loadmissing");
        let target = format!("/v1.48/images/load?platform={}", platform_query(r#"{"os":"linux","architecture":"arm","variant":"v7"}"#));
        let (status, body) = request(&engine, "POST", &target, &mp.tar);
        assert_eq!(status, 200, "moby answers in the stream, the status already sent");
        let text = String::from_utf8_lossy(&body);
        assert!(text.contains("no images providing the requested platform(s) found: [linux/arm/v7]"), "{text}");
        assert!(engine.store.find("loadmissing:latest").unwrap().is_none(), "nothing is recorded");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_rmi_of_one_platform_frees_that_platform_alone() {
        let (engine, dir, mp) = loaded("rmione");
        let image = engine.store.find("rmione:latest").unwrap().unwrap();
        let own = image.platform.clone();
        let own_arch = own.trim_start_matches("linux/").to_owned();
        let (mine, mine_config, mine_layer) = {
            let (_, manifest, config, layer) = mp.platforms.iter().find(|(arch, ..)| *arch == own_arch).expect("the record's platform is one of the two");
            (manifest.clone(), config.clone(), layer.clone())
        };
        let (other_arch, other, other_config, other_layer) = {
            let (arch, manifest, config, layer) = mp.platforms.iter().find(|(arch, ..)| *arch != own_arch).expect("the other platform");
            (arch.clone(), manifest.clone(), config.clone(), layer.clone())
        };
        let query = |arch: &str| platform_query(&format!(r#"{{"os":"linux","architecture":"{arch}"}}"#));

        // Without force, moby's words for what it would remove.
        let (status, body) = request(&engine, "DELETE", &format!("/v1.50/images/rmione:latest?platforms={}", query(&own_arch)), b"");
        assert_eq!(status, 400);
        assert_eq!(String::from_utf8_lossy(&body).trim_end(), "{\"message\":\"Content will be removed from all images referencing this variant. Use —-force to force delete.\"}");

        // Its own platform's content goes; the image stays, pointing at the
        // platform that is still here.
        let (status, body) = request(&engine, "DELETE", &format!("/v1.50/images/rmione:latest?platforms={}&force=1", query(&own_arch)), b"");
        assert_eq!(status, 200);
        assert_eq!(String::from_utf8_lossy(&body).trim_end(), format!("[{{\"Deleted\":\"{mine}\"}}]"));
        for d in [&mine, &mine_config, &mine_layer] {
            assert!(!engine.store.blob_path(d).unwrap().is_file(), "{d} is freed");
        }
        for d in [&other, &other_config, &other_layer] {
            assert!(engine.store.blob_path(d).unwrap().is_file(), "{d} stays");
        }
        let kept = engine.store.find("rmione:latest").unwrap().expect("the image stays");
        assert_eq!((kept.platform.as_str(), kept.digest.as_str()), (format!("linux/{other_arch}").as_str(), other.as_str()));
        assert_eq!(kept.root.as_deref(), Some(mp.index.as_str()), "the image keeps its root");
        // What is left is what a save of it holds, the image whole.
        let (status, tarball) = request(&engine, "GET", "/images/get?names=rmione:latest", b"");
        assert_eq!(status, 200);
        assert_eq!(saved_index(&tarball)["manifests"][0]["digest"], json!(mp.index));
        assert!(member_names(&tarball).contains(&blob_path(&other)), "the platform that stayed is saved");
        assert!(!member_names(&tarball).contains(&blob_path(&mine)), "the one removed is not");

        // A platform the image does not provide is a 404 naming it.
        let (status, body) = request(&engine, "DELETE", &format!("/v1.50/images/rmione:latest?platforms={}&force=1", platform_query(r#"{"os":"linux","architecture":"arm","variant":"v7"}"#)), b"");
        assert_eq!(status, 404);
        assert_eq!(
            String::from_utf8_lossy(&body).trim_end(),
            format!("{{\"message\":\"failed to delete platform linux/arm/v7 for image {}: image with reference rmione:latest was found but does not provide the specified platform (linux/arm/v7)\"}}", mp.index)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_platform_remove_before_api_1_50_removes_the_image_whole() {
        let (engine, dir, mp) = loaded("rmiold");
        let (status, body) = request(&engine, "DELETE", &format!("/v1.49/images/rmiold:latest?platforms={}", platform_query(r#"{"os":"linux","architecture":"amd64"}"#)), b"");
        assert_eq!(status, 200);
        assert!(String::from_utf8_lossy(&body).contains(r#"{"Untagged":"rmiold:latest"}"#), "{}", String::from_utf8_lossy(&body));
        assert!(engine.store.find("rmiold:latest").unwrap().is_none(), "before 1.50 the platform is not read");
        assert!(!engine.store.blob_path(&mp.index).unwrap().is_file(), "the image went whole");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
