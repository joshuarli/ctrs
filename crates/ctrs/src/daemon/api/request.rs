//! The bodies of the requests that moby decodes into its Go types (API types
//! at Docker 29.5.2), read as Go's `encoding/json` reads them: a field's name
//! in any case, null as nothing, and a value of another kind refused. Taken
//! as it came, `"Memory": "100m"` was no limit and `"ReadonlyRootfs": "true"`
//! no read-only root.

use serde_json::{Map, Value};

use super::Error;
use super::Request;

/// What a Go field holds.
pub(crate) enum Kind {
    Str,
    Bool,
    /// A whole number of this Go type, from the first number to the second.
    Int(&'static str, i64, u64),
    /// A list of strings, or one alone, as Docker took it before 29.
    Strs,
    List(&'static Kind),
    Map(&'static Kind),
    /// A type and its fields. A field that it doesn't have is let through.
    Struct(&'static str, &'static [(&'static str, &'static Kind)]),
}

use Kind::{Bool, Int, List, Str, Strs, Struct};

const INT: Kind = Int("int", i64::MIN, i64::MAX as u64);
const INT64: Kind = Int("int64", i64::MIN, i64::MAX as u64);
const DURATION: Kind = Int("time.Duration", i64::MIN, i64::MAX as u64);
const UINT: Kind = Int("uint", 0, u64::MAX);
const UINT16: Kind = Int("uint16", 0, u16::MAX as u64);
const UINT64: Kind = Int("uint64", 0, u64::MAX);
const FILE_MODE: Kind = Int("fs.FileMode", 0, u32::MAX as u64);
const LIST: Kind = List(&Str);
const TEXTS: Kind = Kind::Map(&Str);
/// `map[string]struct{}`.
const SET: Kind = Kind::Map(&Struct("struct {}", &[]));

const HEALTHCHECK: Kind = Struct("HealthcheckConfig", &[("Test", &LIST), ("Interval", &DURATION), ("Timeout", &DURATION), ("StartPeriod", &DURATION), ("StartInterval", &DURATION), ("Retries", &INT)]);

/// `container.Config`, with the fields that older versions of the API have.
macro_rules! config {
    ($name:literal $(, $more:expr)*) => {
        Struct($name, &[
            ("Hostname", &Str), ("Domainname", &Str), ("User", &Str), ("AttachStdin", &Bool), ("AttachStdout", &Bool), ("AttachStderr", &Bool),
            ("ExposedPorts", &SET), ("Tty", &Bool), ("OpenStdin", &Bool), ("StdinOnce", &Bool), ("Env", &LIST), ("Cmd", &Strs),
            ("Healthcheck", &HEALTHCHECK), ("ArgsEscaped", &Bool), ("Image", &Str), ("Volumes", &SET), ("WorkingDir", &Str), ("Entrypoint", &Strs),
            ("NetworkDisabled", &Bool), ("MacAddress", &Str), ("OnBuild", &LIST), ("Labels", &TEXTS), ("StopSignal", &Str), ("StopTimeout", &INT), ("Shell", &Strs),
            $($more,)*
        ])
    };
}

const RESTART_POLICY: Kind = Struct("RestartPolicy", &[("Name", &Str), ("MaximumRetryCount", &INT)]);
const WEIGHTS: Kind = List(&Struct("WeightDevice", &[("Path", &Str), ("Weight", &UINT16)]));
const THROTTLES: Kind = List(&Struct("ThrottleDevice", &[("Path", &Str), ("Rate", &UINT64)]));
const DEVICES: Kind = List(&Struct("DeviceMapping", &[("PathOnHost", &Str), ("PathInContainer", &Str), ("CgroupPermissions", &Str)]));
const DEVICE_REQUESTS: Kind = List(&Struct("DeviceRequest", &[("Driver", &Str), ("Count", &INT), ("DeviceIDs", &LIST), ("Capabilities", &List(&LIST)), ("Options", &TEXTS)]));
const ULIMITS: Kind = List(&Struct("Ulimit", &[("Name", &Str), ("Hard", &INT64), ("Soft", &INT64)]));

/// A type that has `container.Resources`, whose fields count as its own.
macro_rules! resources {
    ($name:literal $(, $more:expr)*) => {
        Struct($name, &[
            ("CpuShares", &INT64), ("Memory", &INT64), ("NanoCpus", &INT64), ("CgroupParent", &Str), ("BlkioWeight", &UINT16), ("BlkioWeightDevice", &WEIGHTS),
            ("BlkioDeviceReadBps", &THROTTLES), ("BlkioDeviceWriteBps", &THROTTLES), ("BlkioDeviceReadIOps", &THROTTLES), ("BlkioDeviceWriteIOps", &THROTTLES),
            ("CpuPeriod", &INT64), ("CpuQuota", &INT64), ("CpuRealtimePeriod", &INT64), ("CpuRealtimeRuntime", &INT64), ("CpusetCpus", &Str), ("CpusetMems", &Str),
            ("Devices", &DEVICES), ("DeviceCgroupRules", &LIST), ("DeviceRequests", &DEVICE_REQUESTS), ("MemoryReservation", &INT64), ("MemorySwap", &INT64),
            ("MemorySwappiness", &INT64), ("OomKillDisable", &Bool), ("PidsLimit", &INT64), ("Ulimits", &ULIMITS), ("CpuCount", &INT64), ("CpuPercent", &INT64),
            ("IOMaximumIOps", &UINT64), ("IOMaximumBandwidth", &UINT64), ("RestartPolicy", &RESTART_POLICY),
            $($more,)*
        ])
    };
}

const MOUNTS: Kind = List(&Struct("Mount", &[
    ("Type", &Str), ("Source", &Str), ("Target", &Str), ("ReadOnly", &Bool), ("Consistency", &Str),
    ("BindOptions", &Struct("BindOptions", &[("Propagation", &Str), ("NonRecursive", &Bool), ("CreateMountpoint", &Bool), ("ReadOnlyNonRecursive", &Bool), ("ReadOnlyForceRecursive", &Bool)])),
    ("VolumeOptions", &Struct("VolumeOptions", &[("NoCopy", &Bool), ("Labels", &TEXTS), ("Subpath", &Str), ("DriverConfig", &Struct("Driver", &[("Name", &Str), ("Options", &TEXTS)]))])),
    ("ImageOptions", &Struct("ImageOptions", &[("Subpath", &Str)])),
    ("TmpfsOptions", &Struct("TmpfsOptions", &[("SizeBytes", &INT64), ("Mode", &FILE_MODE), ("Options", &List(&LIST))])),
    ("ClusterOptions", &Struct("ClusterOptions", &[])),
]));

const HOST_CONFIG: Kind = resources!("HostConfig",
    ("Binds", &LIST), ("ContainerIDFile", &Str), ("LogConfig", &Struct("LogConfig", &[("Type", &Str), ("Config", &TEXTS)])), ("NetworkMode", &Str),
    ("PortBindings", &Kind::Map(&List(&Struct("PortBinding", &[("HostIp", &Str), ("HostPort", &Str)])))), ("AutoRemove", &Bool), ("VolumeDriver", &Str),
    ("VolumesFrom", &LIST), ("ConsoleSize", &List(&UINT)), ("Annotations", &TEXTS), ("CapAdd", &LIST), ("CapDrop", &LIST), ("CgroupnsMode", &Str), ("Dns", &LIST),
    ("DnsOptions", &LIST), ("DnsSearch", &LIST), ("ExtraHosts", &LIST), ("GroupAdd", &LIST), ("IpcMode", &Str), ("Cgroup", &Str), ("Links", &LIST), ("OomScoreAdj", &INT),
    ("PidMode", &Str), ("Privileged", &Bool), ("PublishAllPorts", &Bool), ("ReadonlyRootfs", &Bool), ("SecurityOpt", &LIST), ("StorageOpt", &TEXTS), ("Tmpfs", &TEXTS),
    ("UTSMode", &Str), ("UsernsMode", &Str), ("ShmSize", &INT64), ("Sysctls", &TEXTS), ("Runtime", &Str), ("Isolation", &Str), ("Mounts", &MOUNTS), ("MaskedPaths", &LIST),
    ("ReadonlyPaths", &LIST), ("Init", &Bool)
);

const ENDPOINT: Kind = Struct("EndpointSettings", &[
    ("IPAMConfig", &Struct("EndpointIPAMConfig", &[("IPv4Address", &Str), ("IPv6Address", &Str), ("LinkLocalIPs", &LIST)])),
    ("Links", &LIST), ("Aliases", &LIST), ("DriverOpts", &TEXTS), ("GwPriority", &INT), ("NetworkID", &Str), ("EndpointID", &Str), ("Gateway", &Str), ("IPAddress", &Str),
    ("MacAddress", &Str), ("IPPrefixLen", &INT), ("IPv6Gateway", &Str), ("GlobalIPv6Address", &Str), ("GlobalIPv6PrefixLen", &INT), ("DNSNames", &LIST),
]);

pub(crate) static CONTAINER_CREATE: Kind = config!("CreateRequest",
    ("HostConfig", &HOST_CONFIG), ("NetworkingConfig", &Struct("NetworkingConfig", &[("EndpointsConfig", &Kind::Map(&ENDPOINT))]))
);
pub(crate) static CONTAINER_UPDATE: Kind = resources!("UpdateConfig");
pub(crate) static COMMIT: Kind = config!("Config");
pub(crate) static EXEC_CREATE: Kind = Struct("ExecCreateRequest", &[
    ("User", &Str), ("Privileged", &Bool), ("Tty", &Bool), ("ConsoleSize", &List(&UINT)), ("AttachStdin", &Bool), ("AttachStderr", &Bool), ("AttachStdout", &Bool),
    ("DetachKeys", &Str), ("Env", &LIST), ("WorkingDir", &Str), ("Cmd", &Strs),
]);
pub(crate) static EXEC_START: Kind = Struct("ExecStartRequest", &[("Detach", &Bool), ("Tty", &Bool), ("ConsoleSize", &List(&UINT))]);
pub(crate) static NETWORK_CREATE: Kind = Struct("CreateRequest", &[
    ("Name", &Str), ("Driver", &Str), ("Scope", &Str), ("EnableIPv4", &Bool), ("EnableIPv6", &Bool), ("Internal", &Bool), ("Attachable", &Bool), ("Ingress", &Bool),
    ("ConfigOnly", &Bool), ("ConfigFrom", &Struct("ConfigReference", &[("Network", &Str)])), ("Options", &TEXTS), ("Labels", &TEXTS), ("CheckDuplicate", &Bool),
    ("IPAM", &Struct("IPAM", &[
        ("Driver", &Str), ("Options", &TEXTS),
        ("Config", &List(&Struct("IPAMConfig", &[("Subnet", &Str), ("IPRange", &Str), ("Gateway", &Str), ("AuxiliaryAddresses", &TEXTS)]))),
    ])),
]);
pub(crate) static NETWORK_CONNECT: Kind = Struct("ConnectRequest", &[("Container", &Str), ("EndpointConfig", &ENDPOINT)]);
pub(crate) static NETWORK_DISCONNECT: Kind = Struct("DisconnectRequest", &[("Container", &Str), ("Force", &Bool)]);
pub(crate) static VOLUME_CREATE: Kind = Struct("CreateRequest", &[("Name", &Str), ("Driver", &Str), ("DriverOpts", &TEXTS), ("Labels", &TEXTS)]);

/// The body of `req` as moby's `ReadJSON` decodes it: an object with its
/// fields named as in `kind`, or null for a body that is null or empty.
pub(crate) fn read(req: &Request, kind: &Kind) -> Result<Value, Error> {
    if req.body.is_empty() {
        return Ok(Value::Null);
    }
    let mut body = serde_json::from_slice(&req.body).map_err(|e| Error::BadRequest(format!("invalid JSON: {e}")))?;
    decode(&mut body, kind, &mut Vec::new(), "").map_err(|e| Error::BadRequest(format!("invalid JSON: json: cannot unmarshal {e}")))?;
    Ok(body)
}

impl Kind {
    /// The names of a type's fields.
    pub(crate) fn has(&self, name: &str) -> bool {
        matches!(self, Struct(_, fields) if fields.iter().any(|(field, _)| *field == name))
    }

    fn go_name(&self) -> String {
        match self {
            Str => "string".to_owned(),
            Bool => "bool".to_owned(),
            Strs => "[]string".to_owned(),
            Int(name, ..) | Struct(name, _) => (*name).to_owned(),
            List(of) => format!("[]{}", of.go_name()),
            Kind::Map(of) => format!("map[string]{}", of.go_name()),
        }
    }
}

/// Checks `value` and names its fields as `kind` does. `at` is the way to it
/// by fields, the last of them one of `holder`'s.
fn decode(value: &mut Value, kind: &Kind, at: &mut Vec<&'static str>, holder: &str) -> Result<(), String> {
    match (&mut *value, kind) {
        (Value::Null, _) | (Value::String(_), Str) | (Value::Bool(_), Bool) => {}
        (Value::Number(n), Int(_, least, most)) if n.as_i64().is_some_and(|n| n >= *least && (n < 0 || n as u64 <= *most)) || n.as_u64().is_some_and(|n| n <= *most) => {}
        (Value::String(one), Strs) => *value = vec![std::mem::take(one)].into(),
        (Value::Array(items), Strs) => {
            for item in items {
                decode(item, &Str, at, holder)?;
            }
        }
        (Value::Array(items), List(of)) => {
            for item in items {
                decode(item, of, at, holder)?;
            }
        }
        (Value::Object(entries), Kind::Map(of)) => {
            for (_, entry) in entries {
                decode(entry, of, at, holder)?;
            }
        }
        (Value::Object(entries), Struct(name, fields)) => {
            for (field, _) in *fields {
                rename(entries, field);
            }
            for (field, of) in *fields {
                if let Some(entry) = entries.get_mut(*field) {
                    at.push(field);
                    decode(entry, of, at, name)?;
                    at.pop();
                }
            }
        }
        (value, kind) => {
            let what = match value {
                Value::Number(n) if matches!(kind, Int(..)) => format!("number {n}"),
                Value::Number(_) => "number".to_owned(),
                Value::String(_) => "string".to_owned(),
                Value::Bool(_) => "bool".to_owned(),
                Value::Array(_) => "array".to_owned(),
                _ => "object".to_owned(),
            };
            let kind = kind.go_name();
            return Err(if at.is_empty() { format!("{what} into Go value of type {kind}") } else { format!("{what} into Go struct field {holder}.{} of type {kind}", at.join(".")) });
        }
    }
    Ok(())
}

/// Gives `field` what an object holds under that name in another case, unless
/// it has the name itself.
fn rename(entries: &mut Map<String, Value>, field: &str) {
    if entries.contains_key(field) {
        return;
    }
    let found = entries.keys().find(|k| k.eq_ignore_ascii_case(field)).cloned();
    if let Some(value) = found.and_then(|k| entries.remove(&k)) {
        entries.insert(field.to_owned(), value);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn decoded(mut body: Value, kind: &Kind) -> Result<Value, String> {
        decode(&mut body, kind, &mut Vec::new(), "").map(|()| body)
    }

    #[test]
    fn a_field_is_found_in_any_case() {
        let body = json!({"image": "a", "HOSTCONFIG": {"readonlyrootfs": true, "mounts": [{"type": "tmpfs", "tmpfsoptions": {"sizebytes": 1}}]}, "labels": {"image": "kept"}, "Other": 1});
        let read = json!({"Image": "a", "HostConfig": {"ReadonlyRootfs": true, "Mounts": [{"Type": "tmpfs", "TmpfsOptions": {"SizeBytes": 1}}]}, "Labels": {"image": "kept"}, "Other": 1});
        assert_eq!(decoded(body, &CONTAINER_CREATE), Ok(read));
        assert_eq!(decoded(json!({"image": "a", "Image": "b"}), &CONTAINER_CREATE).unwrap()["Image"], "b");
    }

    #[test]
    fn a_value_of_another_kind_is_refused_as_go_refuses_it() {
        let create = |body: Value| decoded(body, &CONTAINER_CREATE).unwrap_err();
        assert_eq!(create(json!([])), "array into Go value of type CreateRequest");
        assert_eq!(create(json!({"HostConfig": []})), "array into Go struct field CreateRequest.HostConfig of type HostConfig");
        assert_eq!(create(json!({"HostConfig": {"Memory": "100m"}})), "string into Go struct field HostConfig.HostConfig.Memory of type int64");
        assert_eq!(create(json!({"HostConfig": {"Memory": 1.5}})), "number 1.5 into Go struct field HostConfig.HostConfig.Memory of type int64");
        assert_eq!(create(json!({"HostConfig": {"BlkioWeight": 65536}})), "number 65536 into Go struct field HostConfig.HostConfig.BlkioWeight of type uint16");
        assert_eq!(create(json!({"HostConfig": {"Binds": "/a:/b"}})), "string into Go struct field HostConfig.HostConfig.Binds of type []string");
        assert_eq!(create(json!({"HostConfig": {"PortBindings": {"80/tcp": [{"HostPort": 80}]}}})), "number into Go struct field PortBinding.HostConfig.PortBindings.HostPort of type string");
        assert_eq!(create(json!({"Env": ["a", 1]})), "number into Go struct field CreateRequest.Env of type string");
        assert_eq!(create(json!({"Volumes": {"/v": 1}})), "number into Go struct field CreateRequest.Volumes of type struct {}");
    }

    #[test]
    fn what_docker_takes_is_taken() {
        let body = json!({"Env": null, "Cmd": ["a", null], "StopTimeout": null, "Volumes": {"/v": {}, "/w": null}, "HostConfig": {"PidsLimit": -1, "BlkioWeight": 0, "ConsoleSize": [0, 0], "IOMaximumIOps": u64::MAX}, "NetworkingConfig": {"EndpointsConfig": {"n": null}}});
        assert_eq!(decoded(body.clone(), &CONTAINER_CREATE), Ok(body));
        assert_eq!(decoded(json!({"Cmd": "true"}), &CONTAINER_CREATE), Ok(json!({"Cmd": ["true"]})));
        assert_eq!(decoded(Value::Null, &CONTAINER_CREATE), Ok(Value::Null));
    }
}
