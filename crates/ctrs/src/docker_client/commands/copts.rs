//! The options of `create` and `run`, turned into the Engine API's
//! `Config`, `HostConfig` and `NetworkingConfig` as Docker's
//! `cli/command/container/opts.go` `parse` builds them, with the value
//! checks of the CLI's `opts` package. Options this client does not carry
//! yet fail before anything is sent; none is dropped.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::json;
use serde_json::Map;
use serde_json::Value;

use super::super::flags::Parsed;
use super::super::flags::Spec;
use super::super::Environment;
use super::super::units;

/// The flags `create` and `run` share, then each one's own.
pub const COMMON: &[Spec] = &[
    Spec::checked("add-host", None, "list", check_extra_host),
    Spec::value("annotation", None, "map"),
    Spec::checked("attach", Some('a'), "list", check_attach),
    Spec::checked("blkio-weight", None, "uint16", units::check_uint16),
    Spec::checked("blkio-weight-device", None, "list", check_weight_device),
    Spec::value("cap-add", None, "list"),
    Spec::value("cap-drop", None, "list"),
    Spec::value("cgroup-parent", None, "string"),
    Spec::value("cgroupns", None, "string"),
    Spec::value("cidfile", None, "string"),
    Spec::checked("cpu-count", None, "int", units::check_int),
    Spec::checked("cpu-percent", None, "int", units::check_int),
    Spec::checked("cpu-period", None, "int", units::check_int),
    Spec::checked("cpu-quota", None, "int", units::check_int),
    Spec::checked("cpu-rt-period", None, "int", units::check_int),
    Spec::checked("cpu-rt-runtime", None, "int", units::check_int),
    Spec::checked("cpu-shares", Some('c'), "int", units::check_int),
    Spec::checked("cpus", None, "decimal", units::check_nano_cpus),
    Spec::value("cpuset-cpus", None, "string"),
    Spec::value("cpuset-mems", None, "string"),
    Spec::value("device", None, "list"),
    Spec::checked("device-cgroup-rule", None, "list", check_device_cgroup_rule),
    Spec::checked("device-read-bps", None, "list", check_bps_device),
    Spec::checked("device-read-iops", None, "list", check_iops_device),
    Spec::checked("device-write-bps", None, "list", check_bps_device),
    Spec::checked("device-write-iops", None, "list", check_iops_device),
    Spec::value("disable-content-trust", None, "bool"),
    Spec::checked("dns", None, "list", check_ip),
    Spec::value("dns-opt", None, "list"),
    Spec::value("dns-option", None, "list"),
    Spec::value("dns-search", None, "list"),
    Spec::value("domainname", None, "string"),
    Spec::value("entrypoint", None, "string"),
    Spec::checked("env", Some('e'), "list", check_env),
    Spec::value("env-file", None, "list"),
    Spec::value("expose", None, "list"),
    Spec::checked("gpus", None, "gpu", check_gpus),
    Spec::value("group-add", None, "list"),
    Spec::value("health-cmd", None, "string"),
    Spec::checked("health-interval", None, "duration", units::check_duration),
    Spec::checked("health-retries", None, "int", units::check_int),
    Spec::checked("health-start-interval", None, "duration", units::check_duration),
    Spec::checked("health-start-period", None, "duration", units::check_duration),
    Spec::checked("health-timeout", None, "duration", units::check_duration),
    Spec::value("hostname", Some('h'), "string"),
    Spec::bool("init", None),
    Spec::bool("interactive", Some('i')),
    Spec::checked("io-maxbandwidth", None, "bytes", units::check_bytes),
    Spec::checked("io-maxiops", None, "uint", units::check_uint64),
    Spec::checked("ip", None, "ip", check_ip_flag),
    Spec::checked("ip6", None, "ip", check_ip_flag),
    Spec::value("ipc", None, "string"),
    Spec::value("isolation", None, "string"),
    Spec::checked("kernel-memory", None, "bytes", units::check_bytes),
    Spec::checked("label", Some('l'), "list", check_label),
    Spec::value("label-file", None, "list"),
    Spec::value("link", None, "list"),
    Spec::value("link-local-ip", None, "list"),
    Spec::value("log-driver", None, "string"),
    Spec::value("log-opt", None, "list"),
    Spec::value("mac-address", None, "string"),
    Spec::checked("memory", Some('m'), "bytes", units::check_bytes),
    Spec::checked("memory-reservation", None, "bytes", units::check_bytes),
    Spec::checked("memory-swap", None, "bytes", units::check_memory_swap),
    Spec::checked("memory-swappiness", None, "int", units::check_int),
    Spec::checked("mount", None, "mount", check_mount),
    Spec::value("name", None, "string"),
    Spec::checked("net", None, "network", check_network),
    Spec::value("net-alias", None, "list"),
    Spec::checked("network", None, "network", check_network),
    Spec::value("network-alias", None, "list"),
    Spec::bool("no-healthcheck", None),
    Spec::bool("oom-kill-disable", None),
    Spec::checked("oom-score-adj", None, "int", units::check_int),
    Spec::value("pid", None, "string"),
    Spec::checked("pids-limit", None, "int", units::check_int),
    Spec::value("platform", None, "string"),
    Spec::bool("privileged", None),
    Spec::value("publish", Some('p'), "list"),
    Spec::bool("publish-all", Some('P')),
    Spec::value("pull", None, "string"),
    Spec::bool("quiet", Some('q')),
    Spec::bool("read-only", None),
    Spec::value("restart", None, "string"),
    Spec::bool("rm", None),
    Spec::value("runtime", None, "string"),
    Spec::value("security-opt", None, "list"),
    Spec::checked("shm-size", None, "bytes", units::check_bytes),
    Spec::value("stop-signal", None, "string"),
    Spec::checked("stop-timeout", None, "int", units::check_int),
    Spec::value("storage-opt", None, "list"),
    Spec::checked("sysctl", None, "map", check_sysctl),
    Spec::value("tmpfs", None, "list"),
    Spec::bool("tty", Some('t')),
    Spec::checked("ulimit", None, "ulimit", check_ulimit),
    Spec::checked("umask", None, "umask", check_umask),
    Spec::bool("use-api-socket", None),
    Spec::value("user", Some('u'), "string"),
    Spec::value("userns", None, "string"),
    Spec::value("uts", None, "string"),
    Spec::value("volume", Some('v'), "list"),
    Spec::value("volume-driver", None, "string"),
    Spec::value("volumes-from", None, "list"),
    Spec::value("workdir", Some('w'), "string"),
];

/// Options this client refuses; each fails explicitly. Docker's
/// `--use-api-socket` (an experimental option) bind-mounts the engine
/// host's `/var/run/docker.sock`, a fixed path, which on a ctrs engine
/// names another engine's socket, and copies every stored credential
/// into the container.
pub const REFUSED: &[&str] = &["use-api-socket"];

/// A container's request: what `ContainerCreate` sends, and the options
/// that steer the client.
#[derive(Debug)]
pub struct Container {
    pub config: Map<String, Value>,
    pub host_config: Map<String, Value>,
    pub networking: Value,
    pub attach_stdin: bool,
    pub attach_stdout: bool,
    pub attach_stderr: bool,
    pub tty: bool,
    pub auto_remove: bool,
    /// `-a` was given.
    pub attach_given: bool,
}

fn values<'a>(parsed: &'a Parsed, flag: &str) -> Vec<&'a str> {
    parsed.all(flag)
}

/// Docker's `opts.ListOpts.GetMap` keeps one entry per value; flags that
/// are maps keep the last value of a key.
fn kv_map(entries: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    for e in entries {
        let (k, v) = e.split_once('=').unwrap_or((e, ""));
        out.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    out
}

/// `parse`: the API objects for the given options, or Docker's error text.
pub fn parse(parsed: &Parsed, env: &Environment, os_type: &str, cwd: &Path) -> Result<Container, String> {
    let given = |flag: &str| parsed.is_set(flag);
    let text = |flag: &str| parsed.last(flag).unwrap_or("").to_owned();
    let int = |flag: &str| parsed.last(flag).map_or(0, |v| units::parse_int(v, 64).unwrap_or(0));
    let attach: Vec<String> = values(parsed, "attach").iter().map(|a| a.to_ascii_lowercase()).collect();
    let mut attach_stdin = attach.iter().any(|a| a == "stdin");
    let mut attach_stdout = attach.iter().any(|a| a == "stdout");
    let mut attach_stderr = attach.iter().any(|a| a == "stderr");
    let mac = text("mac-address");
    if !mac.is_empty() && !valid_mac(mac.trim()) {
        return Err(format!("{mac} is not a valid mac address"));
    }
    let open_stdin = parsed.bool("interactive");
    if open_stdin {
        attach_stdin = true;
    }
    if attach.is_empty() {
        attach_stdout = true;
        attach_stderr = true;
    }
    let swappiness = parsed.last("memory-swappiness").map_or(-1, |v| units::parse_int(v, 64).unwrap_or(-1));
    if swappiness != -1 && !(0..=100).contains(&swappiness) {
        return Err(format!("invalid value: {swappiness}. Valid memory swappiness range is 0-100"));
    }
    let mut volumes: Vec<&str> = Vec::new();
    for v in values(parsed, "volume") {
        if !volumes.contains(&v) {
            volumes.push(v);
        }
    }
    let mut binds = Vec::new();
    let mut anonymous = Map::new();
    for spec in volumes {
        let (source, kind) = volume_spec(spec)?;
        if source.is_empty() {
            anonymous.insert(spec.to_owned(), json!({}));
            continue;
        }
        let mut bind = spec.to_owned();
        if kind == "bind"
            && let Some((host, target)) = spec.split_once(':')
            && !host.starts_with('/')
            && host.starts_with('.')
        {
            bind = format!("{}:{target}", absolute(cwd, host));
        }
        binds.push(Value::String(bind));
    }
    let mut tmpfs = Map::new();
    for t in values(parsed, "tmpfs") {
        let (k, v) = t.split_once(':').unwrap_or((t, ""));
        tmpfs.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    let cmd: Vec<String> = parsed.args[1..].to_vec();
    let entrypoint = if !text("entrypoint").is_empty() {
        Some(vec![text("entrypoint")])
    } else if given("entrypoint") {
        Some(vec![String::new()])
    } else {
        None
    };
    let (exposed, bindings) = publish(&values(parsed, "publish"), &values(parsed, "expose"))?;
    let mut devices = Vec::new();
    let mut cdi_devices = Vec::new();
    for device in values(parsed, "device") {
        if is_cdi_name(device) {
            cdi_devices.push(device.to_owned());
            continue;
        }
        devices.push(linux_device(device, os_type)?);
    }
    let mut device_requests: Vec<Value> = values(parsed, "gpus").into_iter().map(gpu_request).collect::<Result<_, _>>()?;
    if !cdi_devices.is_empty() {
        device_requests.push(json!({"Driver": "cdi", "Count": 0, "DeviceIDs": cdi_devices, "Capabilities": null, "Options": null}));
    }
    let env_vars = read_kv_env(&values(parsed, "env-file"), &values(parsed, "env"), env).map_err(|e| format!("--env-file: {e}"))?;
    let labels = read_kv(&values(parsed, "label-file"), &values(parsed, "label")).map_err(|e| format!("--label-file: {e}"))?;
    let pid = text("pid");
    if !(pid.is_empty() || pid == "host" || pid.strip_prefix("container:").is_some_and(|c| !c.is_empty())) {
        return Err("--pid: invalid PID mode".to_owned());
    }
    let uts = text("uts");
    if !(uts.is_empty() || uts == "host") {
        return Err("--uts: invalid UTS mode".to_owned());
    }
    let userns = text("userns");
    if !(userns.is_empty() || userns == "host") {
        return Err("--userns: invalid USER mode".to_owned());
    }
    let cgroupns = text("cgroupns");
    if !matches!(cgroupns.as_str(), "" | "host" | "private") {
        return Err("--cgroupns: invalid CGROUP mode".to_owned());
    }
    let restart = restart_policy(parsed.last("restart").unwrap_or("no"))?;
    let log_driver = text("log-driver");
    let log_opts = values(parsed, "log-opt");
    if log_driver == "none" && !log_opts.is_empty() {
        return Err(format!("invalid logging opts for driver {log_driver}"));
    }
    let (security, masked) = security_opts(&values(parsed, "security-opt"))?;
    let mut storage = Map::new();
    for option in values(parsed, "storage-opt") {
        let Some((k, v)) = option.split_once('=') else { return Err("invalid storage option".to_owned()) };
        storage.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    let health = healthcheck(parsed)?;
    let mut config = Map::new();
    let put = |m: &mut Map<String, Value>, k: &str, v: Value| {
        m.insert(k.to_owned(), v);
    };
    put(&mut config, "Hostname", json!(text("hostname")));
    put(&mut config, "Domainname", json!(text("domainname")));
    put(&mut config, "User", json!(text("user")));
    put(&mut config, "AttachStdin", json!(attach_stdin));
    put(&mut config, "AttachStdout", json!(attach_stdout));
    put(&mut config, "AttachStderr", json!(attach_stderr));
    if !exposed.is_empty() {
        put(&mut config, "ExposedPorts", Value::Object(exposed));
    }
    put(&mut config, "Tty", json!(parsed.bool("tty")));
    put(&mut config, "OpenStdin", json!(open_stdin));
    put(&mut config, "StdinOnce", json!(open_stdin && attach_stdin));
    put(&mut config, "Env", if env_vars.is_empty() { Value::Null } else { json!(env_vars) });
    put(&mut config, "Cmd", if cmd.is_empty() { Value::Null } else { json!(cmd) });
    if let Some(h) = health {
        put(&mut config, "Healthcheck", h);
    }
    put(&mut config, "Image", json!(parsed.args[0]));
    put(&mut config, "Volumes", if anonymous.is_empty() { Value::Null } else { Value::Object(anonymous) });
    put(&mut config, "WorkingDir", json!(text("workdir")));
    put(&mut config, "Entrypoint", entrypoint.map_or(Value::Null, |e| json!(e)));
    put(&mut config, "Labels", Value::Object(kv_map(&labels.iter().map(String::as_str).collect::<Vec<_>>())));
    if given("stop-signal") {
        put(&mut config, "StopSignal", json!(text("stop-signal")));
    }
    if given("stop-timeout") {
        put(&mut config, "StopTimeout", json!(int("stop-timeout")));
    }
    let mut host = Map::new();
    put(&mut host, "Binds", if binds.is_empty() { Value::Null } else { Value::Array(binds) });
    put(&mut host, "ContainerIDFile", json!(text("cidfile")));
    put(&mut host, "LogConfig", json!({"Type": log_driver, "Config": kv_map(&log_opts)}));
    let net_mode = values(parsed, "network").first().copied().or_else(|| values(parsed, "net").first().copied()).map(|n| network_target(n).to_owned()).unwrap_or_else(|| "default".to_owned());
    put(&mut host, "NetworkMode", json!(net_mode));
    put(&mut host, "PortBindings", Value::Object(bindings));
    put(&mut host, "RestartPolicy", restart.clone());
    put(&mut host, "AutoRemove", json!(parsed.bool("rm")));
    put(&mut host, "VolumeDriver", json!(text("volume-driver")));
    put(&mut host, "VolumesFrom", list_or_null(&values(parsed, "volumes-from")));
    put(&mut host, "CapAdd", capabilities(&values(parsed, "cap-add")));
    put(&mut host, "CapDrop", capabilities(&values(parsed, "cap-drop")));
    put(&mut host, "CgroupnsMode", json!(cgroupns));
    let dns: Vec<String> = values(parsed, "dns").iter().map(|d| normalize_ip(d.trim())).collect();
    put(&mut host, "Dns", json!(dns));
    let dns_options: Vec<&str> = parsed.flags.iter().filter(|(n, _)| *n == "dns-opt" || *n == "dns-option").map(|(_, v)| v.as_str()).collect();
    put(&mut host, "DnsOptions", json!(dns_options));
    let mut dns_search = Vec::new();
    for d in values(parsed, "dns-search") {
        dns_search.push(dns_search_domain(d)?);
    }
    put(&mut host, "DnsSearch", json!(dns_search));
    let hosts: Vec<String> = values(parsed, "add-host").iter().map(|h| extra_host(h)).collect();
    put(&mut host, "ExtraHosts", if hosts.is_empty() { Value::Null } else { json!(hosts) });
    put(&mut host, "GroupAdd", list_or_null(&values(parsed, "group-add")));
    put(&mut host, "IpcMode", json!(text("ipc")));
    put(&mut host, "Links", list_or_null(&values(parsed, "link")));
    put(&mut host, "OomScoreAdj", json!(int("oom-score-adj")));
    put(&mut host, "PidMode", json!(pid));
    put(&mut host, "Privileged", json!(parsed.bool("privileged")));
    put(&mut host, "PublishAllPorts", json!(parsed.bool("publish-all")));
    put(&mut host, "ReadonlyRootfs", json!(parsed.bool("read-only")));
    put(&mut host, "SecurityOpt", if security.is_empty() { Value::Null } else { json!(security) });
    if !storage.is_empty() {
        put(&mut host, "StorageOpt", Value::Object(storage));
    }
    if !tmpfs.is_empty() {
        put(&mut host, "Tmpfs", Value::Object(tmpfs));
    }
    put(&mut host, "UTSMode", json!(uts));
    put(&mut host, "UsernsMode", json!(userns));
    put(&mut host, "ShmSize", json!(bytes(parsed, "shm-size")));
    let sysctls = kv_map(&values(parsed, "sysctl"));
    if !sysctls.is_empty() {
        put(&mut host, "Sysctls", Value::Object(sysctls));
    }
    put(&mut host, "Runtime", json!(text("runtime")));
    put(&mut host, "Isolation", json!(text("isolation")));
    put(&mut host, "CgroupParent", json!(text("cgroup-parent")));
    put(&mut host, "BlkioWeight", json!(parsed.last("blkio-weight").map_or(0, |v| units::parse_uint(v, 16).unwrap_or(0))));
    put(&mut host, "BlkioWeightDevice", Value::Array(values(parsed, "blkio-weight-device").into_iter().map(weight_device).collect::<Result<_, _>>()?));
    for (flag, key, rate) in [("device-read-bps", "BlkioDeviceReadBps", bps_device as fn(&str) -> Result<Value, String>), ("device-write-bps", "BlkioDeviceWriteBps", bps_device), ("device-read-iops", "BlkioDeviceReadIOps", iops_device), ("device-write-iops", "BlkioDeviceWriteIOps", iops_device)] {
        put(&mut host, key, Value::Array(values(parsed, flag).into_iter().map(rate).collect::<Result<_, _>>()?));
    }
    put(&mut host, "CpuShares", json!(int("cpu-shares")));
    put(&mut host, "Memory", json!(bytes(parsed, "memory")));
    put(&mut host, "NanoCpus", json!(parsed.last("cpus").map_or(0, |v| units::nano_cpus(v).unwrap_or(0))));
    put(&mut host, "CpuPeriod", json!(int("cpu-period")));
    put(&mut host, "CpuQuota", json!(int("cpu-quota")));
    put(&mut host, "CpuRealtimePeriod", json!(int("cpu-rt-period")));
    put(&mut host, "CpuRealtimeRuntime", json!(int("cpu-rt-runtime")));
    put(&mut host, "CpusetCpus", json!(text("cpuset-cpus")));
    put(&mut host, "CpusetMems", json!(text("cpuset-mems")));
    put(&mut host, "Devices", json!(devices));
    put(&mut host, "DeviceCgroupRules", list_or_null(&values(parsed, "device-cgroup-rule")));
    put(&mut host, "DeviceRequests", if device_requests.is_empty() { Value::Null } else { Value::Array(device_requests) });
    put(&mut host, "MemoryReservation", json!(bytes(parsed, "memory-reservation")));
    put(&mut host, "MemorySwap", json!(parsed.last("memory-swap").map_or(0, |v| units::memory_swap(v).unwrap_or(0))));
    put(&mut host, "MemorySwappiness", json!(swappiness));
    put(&mut host, "OomKillDisable", json!(parsed.bool("oom-kill-disable")));
    put(&mut host, "PidsLimit", json!(int("pids-limit")));
    put(&mut host, "CpuCount", json!(int("cpu-count")));
    put(&mut host, "CpuPercent", json!(int("cpu-percent")));
    put(&mut host, "IOMaximumIOps", json!(parsed.last("io-maxiops").map_or(0, |v| units::parse_uint(v, 64).unwrap_or(0))));
    put(&mut host, "IOMaximumBandwidth", json!(bytes(parsed, "io-maxbandwidth")));
    let mut ulimits = BTreeMap::new();
    for u in values(parsed, "ulimit") {
        let (name, soft, hard) = ulimit(u)?;
        ulimits.insert(name.clone(), json!({"Name": name, "Hard": hard, "Soft": soft}));
    }
    if !ulimits.is_empty() {
        put(&mut host, "Ulimits", json!(ulimits.into_values().collect::<Vec<_>>()));
    }
    let mut mounts = Vec::new();
    for m in values(parsed, "mount") {
        mounts.push(mount(m, cwd)?);
    }
    if !mounts.is_empty() {
        put(&mut host, "Mounts", json!(mounts));
    }
    if let Some(paths) = masked {
        put(&mut host, "MaskedPaths", json!(paths));
        put(&mut host, "ReadonlyPaths", json!(paths));
    }
    let annotations = kv_map(&values(parsed, "annotation"));
    if !annotations.is_empty() {
        put(&mut host, "Annotations", Value::Object(annotations));
    }
    if let Some(mask) = parsed.last("umask") {
        put(&mut host, "Umask", json!(umask(mask).unwrap_or(0)));
    }
    let auto_remove = parsed.bool("rm");
    if auto_remove && restart.get("Name").and_then(Value::as_str).is_some_and(|n| !n.is_empty() && n != "no") {
        return Err("conflicting options: cannot specify both --restart and --rm".to_owned());
    }
    if given("init") {
        put(&mut host, "Init", json!(parsed.bool("init")));
    }
    let networking = networks(parsed, &mac)?;
    Ok(Container { config, host_config: host, networking, attach_stdin, attach_stdout, attach_stderr, tty: parsed.bool("tty"), auto_remove, attach_given: !attach.is_empty() })
}

fn bytes(parsed: &Parsed, flag: &str) -> i64 {
    parsed.last(flag).map_or(0, |v| units::ram_in_bytes(v).unwrap_or(0))
}

/// moby's `normalizeCapabilities`: upper case, a `CAP_` prefix but on
/// `ALL`, sorted, without repeats.
fn capabilities(values: &[&str]) -> Value {
    if values.is_empty() {
        return Value::Null;
    }
    let mut caps: Vec<String> = values
        .iter()
        .map(|c| {
            let c = c.to_ascii_uppercase();
            if c == "ALL" || c.starts_with("CAP_") { c } else { format!("CAP_{c}") }
        })
        .collect();
    caps.sort();
    caps.dedup();
    json!(caps)
}

/// `ValidateExtraHost`'s value: `name:address`, brackets taken off.
fn extra_host(value: &str) -> String {
    let (k, v) = value.split_once('=').or_else(|| value.split_once(':')).unwrap_or((value, ""));
    let v = if v.len() > 2 && v.starts_with('[') && v.ends_with(']') { &v[1..v.len() - 1] } else { v };
    format!("{k}:{v}")
}

fn list_or_null(values: &[&str]) -> Value {
    if values.is_empty() { Value::Null } else { json!(values) }
}

fn absolute(cwd: &Path, path: &str) -> String {
    let joined = cwd.join(path);
    let mut out: Vec<String> = Vec::new();
    for part in joined.to_string_lossy().split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            p => out.push(p.to_owned()),
        }
    }
    format!("/{}", out.join("/"))
}

/// The CLI's `volumespec.Parse`, as far as `parse` uses it: the source, and
/// whether it is a bind (a path) or a named volume.
fn volume_spec(spec: &str) -> Result<(String, &'static str), String> {
    match spec.chars().count() {
        0 => return Err("invalid empty volume spec".to_owned()),
        1 | 2 => return Ok((String::new(), "volume")),
        _ => {}
    }
    let fields: Vec<&str> = spec.split(':').collect();
    for f in &fields {
        if f.is_empty() {
            return Err(format!("invalid spec: {spec}: empty section between colons"));
        }
    }
    if fields.len() > 3 {
        return Err(format!("invalid spec: {spec}: too many colons"));
    }
    if fields.len() == 1 {
        return Ok((String::new(), "volume"));
    }
    let source = fields[0].to_owned();
    let kind = if source.starts_with(['.', '/', '~']) || source.starts_with("\\\\") { "bind" } else { "volume" };
    Ok((source, kind))
}

/// `nat.ParsePortSpecs` and `--expose`: the exposed ports and the bindings.
/// Exposed ports and their bindings, as the API's two port maps.
type Ports = (Map<String, Value>, Map<String, Value>);

fn publish(specs: &[&str], expose: &[&str]) -> Result<Ports, String> {
    let mut exposed = Map::new();
    let mut bindings: Map<String, Value> = Map::new();
    for spec in specs {
        let spec = if spec.contains('=') {
            let mut params: BTreeMap<String, String> = BTreeMap::from([("protocol".to_owned(), "tcp".to_owned())]);
            for param in spec.split(',') {
                match param.split_once('=') {
                    Some((k, v)) if !k.is_empty() => {
                        params.insert(k.to_owned(), v.to_owned());
                    }
                    _ => return Err(format!("invalid publish opts format (should be name=value but got '{param}')")),
                }
            }
            let get = |k: &str| params.get(k).cloned().unwrap_or_default();
            format!("{}:{}/{}", get("published"), get("target"), get("protocol"))
        } else {
            (*spec).to_owned()
        };
        for (port, ip, host_port) in port_spec(&spec)? {
            exposed.insert(port.clone(), json!({}));
            let list = bindings.entry(port).or_insert_with(|| json!([]));
            if let Value::Array(items) = list {
                items.push(json!({"HostIp": ip, "HostPort": host_port}));
            }
        }
    }
    for e in expose {
        let (range, proto) = e.split_once('/').unwrap_or((e, "tcp"));
        let (start, end) = port_range(range).map_err(|err| format!("invalid range format for --expose: {err}"))?;
        let proto = proto.to_ascii_lowercase();
        for p in start..=end {
            exposed.insert(format!("{p}/{proto}"), json!({}));
        }
    }
    Ok((exposed, bindings))
}

fn port_spec(raw: &str) -> Result<Vec<(String, String, String)>, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    let (ip, host_port, container) = match parts.len() {
        1 => ("".to_owned(), "", parts[0]),
        2 => ("".to_owned(), parts[0], parts[1]),
        3 => (parts[0].to_owned(), parts[1], parts[2]),
        n => (parts[..n - 2].join(":"), parts[n - 2], parts[n - 1]),
    };
    let (container, proto) = match container.split_once('/') {
        Some((p, proto)) => (p, if proto.is_empty() { "tcp" } else { proto }),
        None => (container, "tcp"),
    };
    if container.is_empty() {
        return Err(format!("no port specified: {raw}<empty>"));
    }
    let proto = proto.to_ascii_lowercase();
    if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
        return Err(format!("invalid proto: {proto}"));
    }
    let mut ip = ip;
    if ip.starts_with('[') {
        match ip.strip_prefix('[').and_then(|i| i.strip_suffix(']')) {
            Some(inner) => ip = inner.to_owned(),
            None => return Err(format!("invalid IP address {ip}: address {ip}:: missing ']' in address")),
        }
    }
    if !ip.is_empty() && ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("invalid IP address: {ip}"));
    }
    let (start, end) = port_range(container).map_err(|_| format!("invalid containerPort: {container}"))?;
    let (mut host_start, mut host_end) = (0, 0);
    if !host_port.is_empty() {
        (host_start, host_end) = port_range(host_port).map_err(|_| format!("invalid hostPort: {host_port}"))?;
        if end - start != host_end - host_start && end != start {
            return Err(format!("invalid ranges specified for container and host Ports: {container} and {host_port}"));
        }
    }
    let count = end - start + 1;
    let ip = if ip.is_empty() { String::new() } else { normalize_ip(&ip) };
    Ok((0..count)
        .map(|i| {
            let mut h = String::new();
            if !host_port.is_empty() {
                h = (host_start + i).to_string();
                if count == 1 && host_start != host_end {
                    h.push_str(&format!("-{host_end}"));
                }
            }
            (format!("{}/{proto}", start + i), ip.clone(), h)
        })
        .collect())
}

fn port_range(ports: &str) -> Result<(u32, u32), String> {
    if ports.is_empty() {
        return Err("empty string specified for ports".to_owned());
    }
    let number = |p: &str| -> Result<u32, String> {
        if p.is_empty() {
            return Err("value is empty".to_owned());
        }
        let n: i64 = p.parse().map_err(|_| "invalid syntax".to_owned())?;
        if !(0..=65535).contains(&n) {
            return Err("value out of range (0–65535)".to_owned());
        }
        Ok(n as u32)
    };
    let (start, end) = ports.split_once('-').map_or((ports, None), |(s, e)| (s, Some(e)));
    let s = number(start).map_err(|e| format!("invalid start port '{start}': {e}"))?;
    let Some(end) = end.filter(|e| *e != start) else { return Ok((s, s)) };
    let e = number(end).map_err(|err| format!("invalid end port '{end}': {err}"))?;
    if e < s {
        return Err(format!("invalid port range: {ports}"));
    }
    Ok((s, e))
}

fn normalize_ip(ip: &str) -> String {
    ip.parse::<std::net::IpAddr>().map_or_else(|_| ip.to_owned(), |a| a.to_string())
}

/// The CDI parser's `IsQualifiedName`: `vendor/class=name`, each part of
/// its allowed characters.
fn is_cdi_name(device: &str) -> bool {
    fn vendor_or_class(name: &str) -> bool {
        let b = name.as_bytes();
        b[0].is_ascii_alphabetic() && (b.len() == 1 || (b[1..b.len() - 1].iter().all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(c)) && b[b.len() - 1].is_ascii_alphanumeric()))
    }
    fn device_name(name: &str) -> bool {
        let b = name.as_bytes();
        b[0].is_ascii_alphanumeric() && (b.len() == 1 || (b[1..b.len() - 1].iter().all(|c| c.is_ascii_alphanumeric() || b"_-.:".contains(c)) && b[b.len() - 1].is_ascii_alphanumeric()))
    }
    if device.starts_with('/') {
        return false;
    }
    let Some((qualifier, name)) = device.split_once('=') else { return false };
    let Some((vendor, class)) = qualifier.split_once('/') else { return false };
    !vendor.is_empty() && !class.is_empty() && !name.is_empty() && vendor_or_class(vendor) && vendor_or_class(class) && device_name(name)
}

/// `path:value` with a `/dev/` path, as Docker's blkio validators split it.
fn device_value(value: &str) -> Result<(&str, &str), String> {
    match value.split_once(':') {
        Some(("", _)) | None => Err(format!("bad format: {value}")),
        Some((path, _)) if !path.starts_with("/dev/") => Err(format!("bad format for device path: {value}")),
        Some(split) => Ok(split),
    }
}

/// `opts.ValidateWeightDevice`.
fn weight_device(value: &str) -> Result<Value, String> {
    let (path, weight) = device_value(value)?;
    let weight = units::parse_uint(weight, 16).ok().filter(|w| *w == 0 || (10..=1000).contains(w)).ok_or_else(|| format!("invalid weight for device: {value}"))?;
    Ok(json!({"Path": path, "Weight": weight}))
}

/// `opts.ValidateThrottleBpsDevice`.
fn bps_device(value: &str) -> Result<Value, String> {
    let (path, rate) = device_value(value)?;
    let rate = units::ram_in_bytes(rate).ok().filter(|r| *r >= 0).ok_or_else(|| format!("invalid rate for device: {value}. The correct format is <device-path>:<number>[<unit>]. Number must be a positive integer. Unit is optional and can be kb, mb, or gb"))?;
    Ok(json!({"Path": path, "Rate": rate}))
}

/// `opts.ValidateThrottleIOpsDevice`.
fn iops_device(value: &str) -> Result<Value, String> {
    let (path, rate) = device_value(value)?;
    let rate = units::parse_uint(rate, 64).map_err(|_| format!("invalid rate for device: {value}. The correct format is <device-path>:<number>. Number must be a positive integer"))?;
    Ok(json!({"Path": path, "Rate": rate}))
}

fn check_weight_device(value: &str) -> Result<(), String> {
    weight_device(value).map(|_| ())
}

fn check_bps_device(value: &str) -> Result<(), String> {
    bps_device(value).map(|_| ())
}

fn check_iops_device(value: &str) -> Result<(), String> {
    iops_device(value).map(|_| ())
}

/// `opts.GpuOpts.Set`: a CSV record of `count`, `driver`, `device`,
/// `capabilities` and `options`, a bare value being the count.
pub(crate) fn gpu_request(value: &str) -> Result<Value, String> {
    if value.is_empty() {
        return Err("EOF".to_owned());
    }
    let mut request = Map::new();
    let mut seen: Vec<String> = Vec::new();
    let (mut count, mut device_ids, mut capabilities, mut options) = (None, Value::Null, None, None);
    let mut driver = String::new();
    for field in super::super::opts::csv_record(value)? {
        let (key, val) = match field.split_once('=') {
            Some((k, v)) => (k.to_owned(), v.to_owned()),
            None => ("count".to_owned(), field.clone()),
        };
        if seen.contains(&key) {
            return Err(format!("gpu request key '{key}' can be specified only once"));
        }
        seen.push(key.clone());
        match key.as_str() {
            "driver" => driver = val,
            "count" if val == "all" => count = Some(-1),
            "count" => count = Some(val.parse::<i64>().map_err(|_| format!("invalid count ({val}): value must be either \"all\" or an integer: {}", go_atoi_error(&val)))?),
            "device" => device_ids = json!(val.split(',').collect::<Vec<_>>()),
            "capabilities" => capabilities = Some(json!([val.split(',').chain(["gpu"]).collect::<Vec<_>>()])),
            "options" => {
                let read = if val.is_empty() { Err("EOF".to_owned()) } else { super::super::opts::csv_record(&val) };
                let fields = read.map_err(|e| format!("failed to read gpu options: {e}"))?;
                options = Some(Value::Object(fields.iter().map(|f| f.split_once('=').map_or((f.clone(), String::new()), |(k, v)| (k.to_owned(), v.to_owned()))).map(|(k, v)| (k, Value::String(v))).collect()));
            }
            _ => return Err(format!("unexpected key '{key}' in '{field}'")),
        }
    }
    let count = count.unwrap_or(if device_ids.is_null() { 1 } else { 0 });
    request.insert("Driver".to_owned(), json!(driver));
    request.insert("Count".to_owned(), json!(count));
    request.insert("DeviceIDs".to_owned(), device_ids);
    request.insert("Capabilities".to_owned(), capabilities.unwrap_or_else(|| json!([["gpu"]])));
    request.insert("Options".to_owned(), options.unwrap_or_else(|| json!({})));
    Ok(Value::Object(request))
}

/// The `strconv.Atoi` error `parseCount` wraps: its `NumError` cause.
fn go_atoi_error(text: &str) -> &'static str {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) { "value out of range" } else { "invalid syntax" }
}

fn check_gpus(value: &str) -> Result<(), String> {
    gpu_request(value).map(|_| ())
}

fn valid_device_mode(mode: &str) -> bool {
    let mut seen = Vec::new();
    !mode.is_empty()
        && mode.chars().all(|c| {
            let ok = matches!(c, 'r' | 'w' | 'm') && !seen.contains(&c);
            seen.push(c);
            ok
        })
}

fn linux_device(device: &str, os_type: &str) -> Result<Value, String> {
    if os_type == "windows" {
        return Ok(json!({"PathOnHost": device, "PathInContainer": "", "CgroupPermissions": ""}));
    }
    if os_type != "linux" {
        return Err(format!("unknown server OS: {os_type}"));
    }
    let parts: Vec<&str> = device.split(':').collect();
    if parts.len() > 3 {
        return Err(format!("bad format for path: {device}"));
    }
    let container = match parts.len() {
        1 => parts[0],
        2 if valid_device_mode(parts[1]) => parts[0],
        2 => parts[1],
        _ => {
            if !valid_device_mode(parts[2]) {
                return Err(format!("bad mode specified: {}", parts[2]));
            }
            parts[1]
        }
    };
    if !container.starts_with('/') {
        return Err(format!("{container} is not an absolute path"));
    }
    let mut permissions = "rwm";
    let mut dst = "";
    if parts.len() >= 2 {
        if valid_device_mode(parts[1]) {
            permissions = parts[1];
        } else {
            dst = parts[1];
        }
    }
    if parts.len() == 3 {
        permissions = parts[2];
    }
    let src = parts[0];
    Ok(json!({"PathOnHost": src, "PathInContainer": if dst.is_empty() { src } else { dst }, "CgroupPermissions": permissions}))
}

fn restart_policy(policy: &str) -> Result<Value, String> {
    if policy.is_empty() {
        return Ok(json!({"Name": "", "MaximumRetryCount": 0}));
    }
    let (name, count) = policy.split_once(':').map_or((policy, ""), |(n, c)| (n, c));
    if policy.contains(':') && name.is_empty() {
        return Err("invalid restart policy format: no policy provided before colon".to_owned());
    }
    let retries: i64 = if count.is_empty() { 0 } else { count.parse().map_err(|_| "invalid restart policy format: maximum retry count must be an integer".to_owned())? };
    Ok(json!({"Name": name, "MaximumRetryCount": retries}))
}

/// `parseSecurityOpts` and `parseSystemPaths`: a seccomp profile file is
/// read and sent compacted; `systempaths=unconfined` empties the masked and
/// read-only paths.
fn security_opts(options: &[&str]) -> Result<(Vec<String>, Option<Vec<String>>), String> {
    let mut out = Vec::new();
    let mut masked = None;
    for opt in options {
        let (k, v, ok) = match opt.split_once('=') {
            Some((k, v)) => (k, v, true),
            None if *opt == "no-new-privileges" => (*opt, "", false),
            None => match opt.split_once(':') {
                Some((k, v)) => (k, v, true),
                None => (*opt, "", false),
            },
        };
        if (!ok || v.is_empty()) && k != "no-new-privileges" {
            return Err(format!("invalid --security-opt: {:?}", opt));
        }
        if *opt == "systempaths=unconfined" {
            masked = Some(Vec::new());
            continue;
        }
        if k == "seccomp" && v != "builtin" && v != "unconfined" {
            let profile = std::fs::read(v).map_err(|e| format!("opening seccomp profile ({v}) failed: open {v}: {}", super::super::errno_text(&e)))?;
            super::super::value::parse_json(&profile).map_err(|e| format!("compacting json for seccomp profile ({v}) failed: {}", e.0))?;
            out.push(format!("seccomp={}", String::from_utf8_lossy(&super::super::value::compact(&profile))));
            continue;
        }
        out.push((*opt).to_owned());
    }
    Ok((out, masked))
}

fn healthcheck(parsed: &Parsed) -> Result<Option<Value>, String> {
    let dur = |flag: &str| parsed.last(flag).map_or(0, |v| units::parse_duration(v).unwrap_or(0));
    let cmd = parsed.last("health-cmd").unwrap_or("");
    let (interval, timeout, start_period, start_interval) = (dur("health-interval"), dur("health-timeout"), dur("health-start-period"), dur("health-start-interval"));
    let retries = parsed.last("health-retries").map_or(0, |v| units::parse_int(v, 64).unwrap_or(0));
    let have = !cmd.is_empty() || interval != 0 || timeout != 0 || start_period != 0 || retries != 0 || start_interval != 0;
    if parsed.bool("no-healthcheck") {
        if have {
            return Err("--no-healthcheck conflicts with --health-* options".to_owned());
        }
        return Ok(Some(json!({"Test": ["NONE"]})));
    }
    if !have {
        return Ok(None);
    }
    for (value, flag) in [(interval, "interval"), (timeout, "timeout")] {
        if value < 0 {
            return Err(format!("--health-{flag} cannot be negative"));
        }
    }
    if retries < 0 {
        return Err("--health-retries cannot be negative".to_owned());
    }
    if start_period < 0 {
        return Err("--health-start-period cannot be negative".to_owned());
    }
    if start_interval < 0 {
        return Err("--health-start-interval cannot be negative".to_owned());
    }
    let test = if cmd.is_empty() { Value::Null } else { json!(["CMD-SHELL", cmd]) };
    Ok(Some(json!({"Test": test, "Interval": interval, "Timeout": timeout, "StartPeriod": start_period, "StartInterval": start_interval, "Retries": retries})))
}

pub(crate) fn ulimit(value: &str) -> Result<(String, i64, i64), String> {
    const NAMES: [&str; 15] = ["core", "cpu", "data", "fsize", "locks", "memlock", "msgqueue", "nice", "nofile", "nproc", "rss", "rtprio", "rttime", "sigpending", "stack"];
    let Some((name, limits)) = value.split_once('=') else { return Err(format!("invalid ulimit argument: {value}")) };
    if !NAMES.contains(&name) {
        return Err(format!("invalid ulimit type: {name}"));
    }
    let parts: Vec<&str> = limits.split(':').collect();
    if parts.len() > 2 {
        return Err(format!("too many limit value arguments - {limits}, can only have up to two, `soft[:hard]`"));
    }
    let parse = |p: &str| units::parse_int(p, 64);
    let soft = parse(parts[0])?;
    let hard = if parts.len() == 2 { parse(parts[1])? } else { soft };
    if soft > hard {
        return Err(format!("ulimit soft limit must be less than or equal to hard limit: {soft} > {hard}"));
    }
    Ok((name.to_owned(), soft, hard))
}

/// `opts.MountOpt.Set`: one `--mount` value as an API `Mount`.
pub(crate) fn mount(value: &str, cwd: &Path) -> Result<Value, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("value is empty".to_owned());
    }
    let mut m = Map::new();
    m.insert("Type".to_owned(), json!("volume"));
    let (mut bind, mut volume, mut tmpfs, mut image, mut driver) = (Map::new(), Map::new(), Map::new(), Map::new(), Map::new());
    let mut readonly = false;
    for field in super::super::opts::csv_record(value)? {
        let (key, val, has_value) = match field.split_once('=') {
            Some((k, v)) => (k.to_owned(), v.to_owned(), true),
            None => (field.clone(), String::new(), false),
        };
        if key.trim() != key {
            return Err(format!("invalid option '{}' in '{field}': option should not have whitespace", key.trim()));
        }
        if has_value {
            if val.trim().is_empty() {
                return Err(format!("invalid value for '{key}': value is empty"));
            }
            if val.trim() != val {
                return Err(format!("invalid value for '{key}' in '{field}': value should not have whitespace"));
            }
        }
        let key = key.to_ascii_lowercase();
        if !has_value && !matches!(key.as_str(), "readonly" | "ro" | "volume-nocopy" | "bind-nonrecursive" | "bind-create-src") {
            return Err(format!("invalid field '{field}' must be a key=value pair"));
        }
        let boolean = |key: &str| -> Result<bool, String> {
            if !has_value {
                return Ok(true);
            }
            match val.as_str() {
                "1" | "true" => Ok(true),
                "0" | "false" => Ok(false),
                _ => Err(format!("invalid value for '{key}': invalid boolean value ({val:?}): must be one of \"true\", \"1\", \"false\", or \"0\" (default \"true\")")),
            }
        };
        match key.as_str() {
            "type" => {
                m.insert("Type".to_owned(), json!(val.to_ascii_lowercase()));
            }
            "source" | "src" => {
                let source = if !val.starts_with('/') && val.starts_with('.') { absolute(cwd, &val) } else { val.clone() };
                m.insert("Source".to_owned(), json!(source));
            }
            "target" | "dst" | "destination" => {
                m.insert("Target".to_owned(), json!(val));
            }
            "readonly" | "ro" => readonly = boolean(&key)?,
            "consistency" => {
                m.insert("Consistency".to_owned(), json!(val.to_ascii_lowercase()));
            }
            "bind-propagation" => {
                bind.insert("Propagation".to_owned(), json!(val.to_ascii_lowercase()));
            }
            "bind-nonrecursive" => return Err("bind-nonrecursive is deprecated, use bind-recursive=disabled instead".to_owned()),
            "bind-recursive" => {
                let option = match val.as_str() {
                    "enabled" => None,
                    "disabled" => Some("NonRecursive"),
                    "writable" => Some("ReadOnlyNonRecursive"),
                    "readonly" => Some("ReadOnlyForceRecursive"),
                    _ => return Err(format!("invalid value for {key}: {val} (must be \"enabled\", \"disabled\", \"writable\", or \"readonly\")")),
                };
                if let Some(option) = option {
                    bind.insert(option.to_owned(), json!(true));
                }
            }
            "bind-create-src" => {
                bind.insert("CreateMountpoint".to_owned(), json!(boolean(&key)?));
            }
            "volume-subpath" => {
                volume.insert("Subpath".to_owned(), json!(val));
            }
            "volume-nocopy" => {
                volume.insert("NoCopy".to_owned(), json!(boolean(&key)?));
            }
            "volume-label" => {
                let (k, v) = val.split_once('=').unwrap_or((&val, ""));
                if !k.is_empty() {
                    volume.entry("Labels").or_insert_with(|| json!({}))[k] = json!(v);
                }
            }
            "volume-driver" => {
                driver.insert("Name".to_owned(), json!(val));
            }
            "volume-opt" => {
                let (k, v) = val.split_once('=').unwrap_or((&val, ""));
                if !k.is_empty() {
                    driver.entry("Options").or_insert_with(|| json!({}))[k] = json!(v);
                }
            }
            "image-subpath" => {
                image.insert("Subpath".to_owned(), json!(val));
            }
            "tmpfs-size" => {
                let size = units::ram_in_bytes(&val).map_err(|_| format!("invalid value for {key}: {val}"))?;
                tmpfs.insert("SizeBytes".to_owned(), json!(size));
            }
            "tmpfs-mode" => {
                let mode = u32::from_str_radix(&val, 8).map_err(|_| format!("invalid value for {key}: {val}"))?;
                tmpfs.insert("Mode".to_owned(), json!(mode));
            }
            _ => return Err(format!("unknown option '{key}' in '{field}'")),
        }
    }
    if !driver.is_empty() {
        volume.insert("DriverConfig".to_owned(), Value::Object(driver));
    }
    let kind = m.get("Type").and_then(Value::as_str).unwrap_or("").to_owned();
    if kind.is_empty() {
        return Err("type is required".to_owned());
    }
    for (options, prefix, wanted) in [(&bind, "bind", "bind"), (&volume, "volume", "volume"), (&image, "image", "image"), (&tmpfs, "tmpfs", "tmpfs")] {
        if !options.is_empty() && kind != wanted {
            return Err(format!("cannot mix '{prefix}-*' options with mount type '{kind}'"));
        }
    }
    if bind.get("ReadOnlyNonRecursive").is_some() && !readonly {
        return Err("option 'bind-recursive=writable' requires 'readonly' to be specified in conjunction".to_owned());
    }
    if bind.get("ReadOnlyForceRecursive").is_some() {
        if !readonly {
            return Err("option 'bind-recursive=readonly' requires 'readonly' to be specified in conjunction".to_owned());
        }
        if bind.get("Propagation").and_then(Value::as_str) != Some("rprivate") {
            return Err("option 'bind-recursive=readonly' requires 'bind-propagation=rprivate' to be specified in conjunction".to_owned());
        }
    }
    if readonly {
        m.insert("ReadOnly".to_owned(), json!(true));
    }
    for (options, key) in [(bind, "BindOptions"), (volume, "VolumeOptions"), (image, "ImageOptions"), (tmpfs, "TmpfsOptions")] {
        if !options.is_empty() {
            m.insert(key.to_owned(), Value::Object(options));
        }
    }
    Ok(Value::Object(m))
}

/// The network a `--network` value names: the value, or its `name=` field.
fn network_target(value: &str) -> &str {
    if !value.contains('=') {
        return value;
    }
    value.split(',').find_map(|f| f.strip_prefix("name=")).unwrap_or("")
}

fn is_user_defined(network: &str) -> bool {
    !matches!(network, "default" | "bridge" | "host" | "none") && !network.starts_with("container:")
}

/// `parseNetworkOpts`: one endpoint per network, with the legacy options
/// applied to the first.
fn networks(parsed: &Parsed, mac: &str) -> Result<Value, String> {
    let mut given: Vec<&str> = parsed.flags.iter().filter(|(n, _)| *n == "network" || *n == "net").map(|(_, v)| v.as_str()).collect();
    let single = given.len() == 1;
    if given.is_empty() {
        given.push("default");
    }
    let aliases: Vec<&str> = parsed.flags.iter().filter(|(n, _)| *n == "network-alias" || *n == "net-alias").map(|(_, v)| v.as_str()).collect();
    let links = parsed.all("link");
    let link_local = parsed.all("link-local-ip");
    let mut endpoints = Map::new();
    let (mut user, mut other) = (false, false);
    for (i, value) in given.iter().enumerate() {
        let attachment = attachment(value)?;
        let target = attachment.get("name").and_then(|v| v.first()).cloned().unwrap_or_default();
        if is_user_defined(&target) {
            user = true;
        } else {
            other = true;
        }
        let mut ep_aliases: Vec<String> = attachment.get("alias").cloned().unwrap_or_default();
        let mut ep_links: Vec<String> = Vec::new();
        let mut ipv4 = attachment.get("ip").and_then(|v| v.first()).cloned();
        let mut ipv6 = attachment.get("ip6").and_then(|v| v.first()).cloned();
        let mut ep_mac = attachment.get("mac-address").and_then(|v| v.first()).cloned().unwrap_or_default();
        let mut ep_link_local: Vec<String> = attachment.get("link-local-ip").cloned().unwrap_or_default();
        if i == 0 {
            if !ep_aliases.is_empty() && !aliases.is_empty() {
                return Err("conflicting options: cannot specify both --network-alias and per-network alias".to_owned());
            }
            if ipv4.is_some() && parsed.is_set("ip") {
                return Err("conflicting options: cannot specify both --ip and per-network IPv4 address".to_owned());
            }
            if ipv6.is_some() && parsed.is_set("ip6") {
                return Err("conflicting options: cannot specify both --ip6 and per-network IPv6 address".to_owned());
            }
            if !ep_mac.is_empty() && !mac.is_empty() {
                return Err("conflicting options: cannot specify both --mac-address and per-network MAC address".to_owned());
            }
            if !ep_link_local.is_empty() && !link_local.is_empty() {
                return Err("conflicting options: cannot specify both --link-local-ip and per-network link-local IP addresses".to_owned());
            }
            if !aliases.is_empty() {
                ep_aliases = aliases.iter().map(|a| (*a).to_owned()).collect();
            }
            if is_user_defined(&target) && !links.is_empty() {
                ep_links = links.iter().map(|l| (*l).to_owned()).collect();
            }
            if let Some(ip) = parsed.last("ip") {
                ipv4 = Some(normalize_ip(ip));
            }
            if let Some(ip) = parsed.last("ip6") {
                ipv6 = Some(normalize_ip(ip));
            }
            if !mac.is_empty() {
                ep_mac = mac.to_owned();
            }
            if !link_local.is_empty() {
                ep_link_local = link_local.iter().map(|l| (*l).to_owned()).collect();
            }
        }
        if target.trim().is_empty() {
            return Err("no name set for network".to_owned());
        }
        if !is_user_defined(&target) {
            if !ep_aliases.is_empty() {
                return Err("network-scoped aliases are only supported for user-defined networks".to_owned());
            }
            if !ep_links.is_empty() {
                return Err("links are only supported for user-defined networks".to_owned());
            }
        }
        let mut ep = Map::new();
        if !ep_aliases.is_empty() {
            ep.insert("Aliases".to_owned(), json!(ep_aliases));
        }
        if let Some(opts) = attachment.get("driver-opt") {
            ep.insert("DriverOpts".to_owned(), Value::Object(kv_map(&opts.iter().map(String::as_str).collect::<Vec<_>>())));
        }
        if !ep_links.is_empty() {
            ep.insert("Links".to_owned(), json!(ep_links));
        }
        if ipv4.is_some() || ipv6.is_some() || !ep_link_local.is_empty() {
            let mut ipam = Map::new();
            if let Some(ip) = ipv4 {
                ipam.insert("IPv4Address".to_owned(), json!(ip));
            }
            if let Some(ip) = ipv6 {
                ipam.insert("IPv6Address".to_owned(), json!(ip));
            }
            if !ep_link_local.is_empty() {
                ipam.insert("LinkLocalIPs".to_owned(), json!(ep_link_local));
            }
            ep.insert("IPAMConfig".to_owned(), Value::Object(ipam));
        }
        if !ep_mac.is_empty() {
            if !valid_mac(ep_mac.trim()) {
                return Err(format!("{ep_mac} is not a valid mac address"));
            }
            ep.insert("MacAddress".to_owned(), json!(ep_mac.trim().to_ascii_lowercase()));
        }
        if let Some(p) = attachment.get("gw-priority").and_then(|v| v.first()) {
            ep.insert("GwPriority".to_owned(), json!(p.parse::<i64>().unwrap_or(0)));
        }
        if endpoints.contains_key(&target) {
            return Err(format!("network {target:?} is specified multiple times"));
        }
        if i == 0 && single && ep.is_empty() {
            continue;
        }
        endpoints.insert(target, Value::Object(ep));
    }
    if user && other {
        return Err("conflicting options: cannot attach both user-defined and non-user-defined network-modes".to_owned());
    }
    Ok(json!({"EndpointsConfig": endpoints}))
}

/// `opts.NetworkOpt.Set` for one value: a plain name, or `key=value` fields.
fn attachment(value: &str) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if !value.contains('=') {
        out.insert("name".to_owned(), vec![value.to_owned()]);
        return Ok(out);
    }
    for field in super::super::opts::csv_record(value)? {
        let Some((k, v)) = field.split_once('=') else { return Err(format!("invalid field '{field}' must be a key=value pair")) };
        let key = k.trim().to_ascii_lowercase();
        if !matches!(key.as_str(), "name" | "alias" | "ip" | "ip6" | "mac-address" | "link-local-ip" | "driver-opt" | "gw-priority") {
            return Err(format!("invalid field key {key}"));
        }
        out.entry(key).or_default().push(v.to_owned());
    }
    Ok(out)
}

fn valid_mac(mac: &str) -> bool {
    let parts: Vec<&str> = if mac.contains(':') { mac.split(':').collect() } else { mac.split('-').collect() };
    matches!(parts.len(), 6 | 8 | 20) && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn dns_search_domain(value: &str) -> Result<String, String> {
    let v = value.trim_matches(' ');
    if v == "." {
        return Ok(v.to_owned());
    }
    let domain = v.strip_suffix('.').unwrap_or(v);
    if !domain.bytes().any(|b| b.is_ascii_alphabetic()) || domain.len() >= 255 || domain.split('.').any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-') || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')) {
        return Err(format!("{v} is not a valid domain"));
    }
    Ok(domain.to_owned())
}

/// `opts.ValidateEnv`: a name without a value takes the client's value.
pub fn check_env(value: &str) -> Result<(), String> {
    if value.split_once('=').map_or(value, |(k, _)| k).is_empty() {
        return Err(format!("invalid environment variable: {value}"));
    }
    Ok(())
}

fn expand_env(value: &str, env: &Environment) -> String {
    if value.contains('=') {
        return value.to_owned();
    }
    match lookup(env, value) {
        Some(v) => format!("{value}={v}"),
        None => value.to_owned(),
    }
}

/// Go's `os.LookupEnv`: a variable set to the empty string is set.
fn lookup(env: &Environment, name: &str) -> Option<String> {
    env.0.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.to_string_lossy().into_owned())
}

/// `opts.ReadKVEnvStrings`: the env files' lines, then the `-e` values; a
/// name without a value takes the client's value, and is left out of a file
/// when the client has none.
pub fn read_kv_env(files: &[&str], overrides: &[&str], env: &Environment) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for file in files {
        out.extend(kv_file(file, Some(env))?);
    }
    out.extend(overrides.iter().map(|o| expand_env(o, env)));
    Ok(out)
}

/// `opts.ReadKVStrings`: label files, then the `-l` values.
fn read_kv(files: &[&str], overrides: &[&str]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for file in files {
        out.extend(kv_file(file, None)?);
    }
    out.extend(overrides.iter().map(|o| (*o).to_owned()));
    Ok(out)
}

/// `kvfile.Parse`.
fn kv_file(path: &str, env: Option<&Environment>) -> Result<Vec<String>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("open {path}: {}", super::super::errno_text(&e)))?;
    let mut out = Vec::new();
    for (n, raw) in bytes.split(|b| *b == b'\n').enumerate() {
        if n + 1 == bytes.split(|b| *b == b'\n').count() && raw.is_empty() {
            break;
        }
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        let raw = if n == 0 { raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(raw) } else { raw };
        let Ok(text) = std::str::from_utf8(raw) else {
            return Err(format!("invalid env file ({path}): invalid utf8 bytes at line {}: {:?}", n + 1, raw));
        };
        let line = text.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, has_value) = line.split_once('=').map_or((line, false), |(k, _)| (k, true));
        if key.is_empty() {
            return Err(format!("invalid env file ({path}): no variable name on line '{line}'"));
        }
        if key.contains([' ', '\t']) {
            return Err(format!("invalid env file ({path}): variable '{key}' contains whitespaces"));
        }
        if has_value {
            out.push(line.to_owned());
        } else if let Some(v) = env.and_then(|env| lookup(env, line)) {
            out.push(format!("{key}={v}"));
        }
    }
    Ok(out)
}

fn check_attach(value: &str) -> Result<(), String> {
    if matches!(value.to_ascii_lowercase().as_str(), "stdin" | "stdout" | "stderr") {
        return Ok(());
    }
    Err("valid streams are STDIN, STDOUT and STDERR".to_owned())
}

fn check_ip(value: &str) -> Result<(), String> {
    value.trim().parse::<std::net::IpAddr>().map(|_| ()).map_err(|_| format!("IP address is not correctly formatted: {value}"))
}

fn check_ip_flag(value: &str) -> Result<(), String> {
    value.parse::<std::net::IpAddr>().map(|_| ()).map_err(|_| format!("failed to parse IP: {value:?}"))
}

fn check_extra_host(value: &str) -> Result<(), String> {
    let (k, v) = match value.split_once('=') {
        Some(kv) => kv,
        None => value.split_once(':').ok_or_else(|| format!("bad format for add-host: {value:?}"))?,
    };
    if k.is_empty() || k.contains(':') {
        return Err(format!("bad format for add-host: {value:?}"));
    }
    let ip = v.strip_prefix('[').and_then(|i| i.strip_suffix(']')).unwrap_or(v);
    if ip != "host-gateway" && ip.parse::<std::net::IpAddr>().is_err() {
        return Err(format!("invalid IP address in add-host: {v:?}"));
    }
    Ok(())
}

fn check_label(value: &str) -> Result<(), String> {
    let key = value.split_once('=').map_or(value, |(k, _)| k).trim_start_matches([' ', '\t']);
    if key.is_empty() {
        return Err(format!("invalid label '{value}': empty name"));
    }
    if key.contains([' ', '\t']) {
        return Err(format!("label '{key}' contains whitespaces"));
    }
    Ok(())
}

fn check_device_cgroup_rule(value: &str) -> Result<(), String> {
    let ok = (|| {
        let (kind, rest) = value.split_once(' ')?;
        let (numbers, perms) = rest.split_once(' ')?;
        let (major, minor) = numbers.split_once(':')?;
        let num = |n: &str| n == "*" || (!n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        (matches!(kind, "a" | "c" | "b") && num(major) && num(minor) && (1..=3).contains(&perms.len()) && perms.bytes().all(|b| matches!(b, b'r' | b'w' | b'm'))).then_some(())
    })();
    ok.ok_or_else(|| format!("invalid device cgroup format '{value}'"))
}

fn check_sysctl(value: &str) -> Result<(), String> {
    const NAMES: [&str; 8] = ["kernel.msgmax", "kernel.msgmnb", "kernel.msgmni", "kernel.sem", "kernel.shmall", "kernel.shmmax", "kernel.shmmni", "kernel.shm_rmid_forced"];
    let key = value.split_once('=').map_or(value, |(k, _)| k);
    if NAMES.contains(&key) || key.starts_with("net.") || key.starts_with("fs.mqueue.") {
        return Ok(());
    }
    Err(format!("sysctl '{value}' is not allowed"))
}

fn check_ulimit(value: &str) -> Result<(), String> {
    ulimit(value).map(|_| ())
}

fn check_umask(value: &str) -> Result<(), String> {
    umask(value).map(|_| ())
}

/// `opts.UmaskOpt.Set`: Go's `strconv.ParseUint(value, 8, 32)`, its errors
/// worded as `*strconv.NumError` words them. Digits only (no sign, prefix or
/// underscore), at most 32 bits; a value past that is "out of range" at the digit
/// that overflows, even when a bad character follows.
pub(crate) fn umask(value: &str) -> Result<u32, String> {
    let fail = |why: &str| format!("strconv.ParseUint: parsing {}: {why}", super::super::opts::go_quote(value));
    if value.is_empty() {
        return Err(fail("invalid syntax"));
    }
    let cutoff = u64::MAX / 8 + 1;
    let mut n: u64 = 0;
    for byte in value.bytes() {
        let digit = match byte {
            b'0'..=b'7' => u64::from(byte - b'0'),
            _ => return Err(fail("invalid syntax")),
        };
        if n >= cutoff {
            return Err(fail("value out of range"));
        }
        n *= 8;
        match n.checked_add(digit) {
            Some(next) if next <= u64::from(u32::MAX) => n = next,
            _ => return Err(fail("value out of range")),
        }
    }
    u32::try_from(n).map_err(|_| fail("value out of range"))
}

fn check_mount(value: &str) -> Result<(), String> {
    mount(value, Path::new("/")).map(|_| ())
}

fn check_network(value: &str) -> Result<(), String> {
    attachment(value).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers of Docker CLI 29.9.0 to `create --umask VALUE` (`create_bodies.py`, the `umask` cases).
    #[test]
    fn umask_parses_as_parse_uint_in_base_8_with_32_bits() {
        for (value, mask) in [("0", 0), ("022", 0o22), ("0777", 0o777), ("01000", 0o1000), ("07777", 0o7777), ("0177777", 0o177_777), ("0200000", 0o200_000), ("037777777777", u32::MAX)] {
            assert_eq!(umask(value), Ok(mask), "{value}");
            assert_eq!(check_umask(value), Ok(()), "{value}");
        }
        for value in ["", "089", "-1", "+7", "0o17", "0x1ff", "0_7", " 7"] {
            assert_eq!(check_umask(value), Err(format!("strconv.ParseUint: parsing {value:?}: invalid syntax")), "{value:?}");
        }
        for value in ["040000000000", "0777777777777777777777777", "0777777777777777777777777x"] {
            assert_eq!(check_umask(value), Err(format!("strconv.ParseUint: parsing {value:?}: value out of range")), "{value}");
        }
    }

    #[test]
    fn port_specs_bind_ranges_and_addresses_as_nat_does() {
        let (exposed, bindings) = publish(&["127.0.0.1:8080:80", "9000-9001:90-91/udp", "[::1]:53:53/udp", "443"], &["7000-7001"]).unwrap();
        assert_eq!(bindings["80/tcp"], json!([{"HostIp": "127.0.0.1", "HostPort": "8080"}]));
        assert_eq!(bindings["91/udp"], json!([{"HostIp": "", "HostPort": "9001"}]));
        assert_eq!(bindings["53/udp"], json!([{"HostIp": "::1", "HostPort": "53"}]));
        assert_eq!(bindings["443/tcp"], json!([{"HostIp": "", "HostPort": ""}]));
        assert!(exposed.contains_key("7001/tcp") && exposed.contains_key("443/tcp"));
        assert_eq!(publish(&["80/bogus"], &[]).unwrap_err(), "invalid proto: bogus");
        assert_eq!(publish(&["1-3:80-81"], &[]).unwrap_err(), "invalid ranges specified for container and host Ports: 80-81 and 1-3");
    }

    #[test]
    fn mounts_and_volumes_classify_as_the_cli_does() {
        assert_eq!(volume_spec("/data").unwrap(), (String::new(), "volume"));
        assert_eq!(volume_spec("./src:/w:ro").unwrap(), ("./src".to_owned(), "bind"));
        assert_eq!(volume_spec("cache:/c").unwrap(), ("cache".to_owned(), "volume"));
        assert_eq!(volume_spec("a::b").unwrap_err(), "invalid spec: a::b: empty section between colons");
        let m = mount("type=bind,src=./x,dst=/y,readonly,bind-propagation=rshared", Path::new("/home/u")).unwrap();
        assert_eq!(m, json!({"Type": "bind", "Source": "/home/u/x", "Target": "/y", "ReadOnly": true, "BindOptions": {"Propagation": "rshared"}}));
        assert_eq!(mount("type=bind,volume-nocopy", Path::new("/")).unwrap_err(), "cannot mix 'volume-*' options with mount type 'bind'");
        assert_eq!(mount("type=tmpfs,dst=/t,tmpfs-size=1m,tmpfs-mode=1770", Path::new("/")).unwrap(), json!({"Type": "tmpfs", "Target": "/t", "TmpfsOptions": {"SizeBytes": 1_048_576, "Mode": 0o1770}}));
    }

    #[test]
    fn env_files_follow_kvfile() {
        let dir = std::env::temp_dir().join(format!("ctrs-copts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("env");
        std::fs::write(&file, "\u{feff}A=1\r\n  # comment\n\nFROM_ENV\nMISSING\nB = x\n").unwrap();
        let env = Environment::from_pairs([("FROM_ENV".to_owned(), "yes".to_owned()), ("C".to_owned(), "3".to_owned())]);
        let path = file.to_string_lossy().into_owned();
        assert_eq!(read_kv_env(&[&path], &["C", "D=4", "E"], &env).unwrap_err(), format!("invalid env file ({path}): variable 'B ' contains whitespaces"));
        std::fs::write(&file, "A=1\nFROM_ENV\nMISSING\n").unwrap();
        assert_eq!(read_kv_env(&[&path], &["C", "D=4", "E"], &env).unwrap(), vec!["A=1", "FROM_ENV=yes", "C=3", "D=4", "E"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
