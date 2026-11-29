//! The field order of the responses moby writes straight from its Go types
//! (API types at Docker 29.5.2). Go's `encoding/json` writes a struct's
//! fields in declaration order and a map's keys sorted; a `Value` keeps
//! only sorted keys, which is what moby writes for a response it merges
//! through a map (`compat.Wrap` with extra or omitted fields).

use serde::ser::{Serialize, SerializeMap, SerializeSeq, Serializer};
use serde_json::Value;

/// How one JSON value is laid out.
pub(crate) enum Shape {
    /// As a Go map or `any` writes it: object keys sorted, all the way down.
    Sorted,
    /// A Go struct: these fields first, in this order, then any field the
    /// type has no name for (ctrs's own), sorted.
    Struct(&'static [(&'static str, &'static Shape)]),
    /// A slice or a map: each element, or each value under its sorted key.
    Each(&'static Shape),
}

/// `value` written in `shape`'s order.
pub(crate) fn to_string(value: &Value, shape: &'static Shape) -> String {
    serde_json::to_string(&Ordered(value, shape)).expect("a JSON value always serializes")
}

struct Ordered<'a>(&'a Value, &'static Shape);

impl Serialize for Ordered<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match (self.0, self.1) {
            (Value::Object(m), Shape::Struct(fields)) => {
                let mut out = s.serialize_map(Some(m.len()))?;
                for (name, shape) in *fields {
                    if let Some(v) = m.get(*name) {
                        out.serialize_entry(name, &Ordered(v, shape))?;
                    }
                }
                for (k, v) in m.iter().filter(|(k, _)| !fields.iter().any(|(name, _)| name == k)) {
                    out.serialize_entry(k, v)?;
                }
                out.end()
            }
            (Value::Object(m), Shape::Each(shape)) => {
                let mut out = s.serialize_map(Some(m.len()))?;
                for (k, v) in m {
                    out.serialize_entry(k, &Ordered(v, shape))?;
                }
                out.end()
            }
            (Value::Array(list), Shape::Each(shape)) => {
                let mut out = s.serialize_seq(Some(list.len()))?;
                for v in list {
                    out.serialize_element(&Ordered(v, shape))?;
                }
                out.end()
            }
            (v, _) => v.serialize(s),
        }
    }
}

/// A value written with every object's keys sorted.
pub(crate) static SORTED: Shape = Shape::Sorted;
const S: &Shape = &SORTED;

static PLATFORM: Shape = Shape::Struct(&[("architecture", S), ("os", S), ("os.version", S), ("os.features", S), ("variant", S)]);
/// An OCI descriptor (`ocispec.Descriptor`).
pub(crate) static DESCRIPTOR: Shape = Shape::Struct(&[
    ("mediaType", S),
    ("digest", S),
    ("size", S),
    ("urls", S),
    ("annotations", S),
    ("data", S),
    ("platform", &PLATFORM),
    ("artifactType", S),
]);

static HEALTH_RESULT: Shape = Shape::Struct(&[("Start", S), ("End", S), ("ExitCode", S), ("Output", S)]);
static HEALTH_LOG: Shape = Shape::Each(&HEALTH_RESULT);
static HEALTH: Shape = Shape::Struct(&[("Status", S), ("FailingStreak", S), ("Log", &HEALTH_LOG)]);
static STATE: Shape = Shape::Struct(&[
    ("Status", S),
    ("Running", S),
    ("Paused", S),
    ("Restarting", S),
    ("OOMKilled", S),
    ("Dead", S),
    ("Pid", S),
    ("ExitCode", S),
    ("Error", S),
    ("StartedAt", S),
    ("FinishedAt", S),
    ("Health", &HEALTH),
]);

static HEALTHCHECK: Shape = Shape::Struct(&[("Test", S), ("Interval", S), ("Timeout", S), ("StartPeriod", S), ("StartInterval", S), ("Retries", S)]);
static CONFIG: Shape = Shape::Struct(&[
    ("Hostname", S),
    ("Domainname", S),
    ("User", S),
    ("AttachStdin", S),
    ("AttachStdout", S),
    ("AttachStderr", S),
    ("ExposedPorts", S),
    ("Tty", S),
    ("OpenStdin", S),
    ("StdinOnce", S),
    ("Env", S),
    ("Cmd", S),
    ("Healthcheck", &HEALTHCHECK),
    ("ArgsEscaped", S),
    ("Image", S),
    ("Volumes", S),
    ("WorkingDir", S),
    ("Entrypoint", S),
    ("NetworkDisabled", S),
    ("OnBuild", S),
    ("Labels", S),
    ("StopSignal", S),
    ("StopTimeout", S),
    ("Shell", S),
]);

static PORT_BINDING: Shape = Shape::Struct(&[("HostIp", S), ("HostPort", S)]);
static PORT_BINDINGS: Shape = Shape::Each(&PORT_BINDING);
static PORT_MAP: Shape = Shape::Each(&PORT_BINDINGS);
static WEIGHT_DEVICE: Shape = Shape::Struct(&[("Path", S), ("Weight", S)]);
static WEIGHT_DEVICES: Shape = Shape::Each(&WEIGHT_DEVICE);
static THROTTLE_DEVICE: Shape = Shape::Struct(&[("Path", S), ("Rate", S)]);
static THROTTLE_DEVICES: Shape = Shape::Each(&THROTTLE_DEVICE);
static DEVICE: Shape = Shape::Struct(&[("PathOnHost", S), ("PathInContainer", S), ("CgroupPermissions", S)]);
static DEVICES: Shape = Shape::Each(&DEVICE);
static DEVICE_REQUEST: Shape = Shape::Struct(&[("Driver", S), ("Count", S), ("DeviceIDs", S), ("Capabilities", S), ("Options", S)]);
static DEVICE_REQUESTS: Shape = Shape::Each(&DEVICE_REQUEST);
static ULIMIT: Shape = Shape::Struct(&[("Name", S), ("Hard", S), ("Soft", S)]);
static ULIMITS: Shape = Shape::Each(&ULIMIT);
static LOG_CONFIG: Shape = Shape::Struct(&[("Type", S), ("Config", S)]);
static RESTART_POLICY: Shape = Shape::Struct(&[("Name", S), ("MaximumRetryCount", S)]);
static BIND_OPTIONS: Shape = Shape::Struct(&[("Propagation", S), ("NonRecursive", S), ("CreateMountpoint", S), ("ReadOnlyNonRecursive", S), ("ReadOnlyForceRecursive", S)]);
static DRIVER: Shape = Shape::Struct(&[("Name", S), ("Options", S)]);
static VOLUME_OPTIONS: Shape = Shape::Struct(&[("NoCopy", S), ("Labels", S), ("Subpath", S), ("DriverConfig", &DRIVER)]);
static IMAGE_OPTIONS: Shape = Shape::Struct(&[("Subpath", S)]);
static TMPFS_OPTIONS: Shape = Shape::Struct(&[("SizeBytes", S), ("Mode", S), ("Options", S)]);
static MOUNT: Shape = Shape::Struct(&[
    ("Type", S),
    ("Source", S),
    ("Target", S),
    ("ReadOnly", S),
    ("Consistency", S),
    ("BindOptions", &BIND_OPTIONS),
    ("VolumeOptions", &VOLUME_OPTIONS),
    ("ImageOptions", &IMAGE_OPTIONS),
    ("TmpfsOptions", &TMPFS_OPTIONS),
    ("ClusterOptions", S),
]);
static MOUNTS: Shape = Shape::Each(&MOUNT);
static HOST_CONFIG: Shape = Shape::Struct(&[
    ("Binds", S),
    ("ContainerIDFile", S),
    ("LogConfig", &LOG_CONFIG),
    ("NetworkMode", S),
    ("PortBindings", &PORT_MAP),
    ("RestartPolicy", &RESTART_POLICY),
    ("AutoRemove", S),
    ("VolumeDriver", S),
    ("VolumesFrom", S),
    ("ConsoleSize", S),
    ("Annotations", S),
    ("CapAdd", S),
    ("CapDrop", S),
    ("CgroupnsMode", S),
    ("Dns", S),
    ("DnsOptions", S),
    ("DnsSearch", S),
    ("ExtraHosts", S),
    ("GroupAdd", S),
    ("IpcMode", S),
    ("Cgroup", S),
    ("Links", S),
    ("OomScoreAdj", S),
    ("PidMode", S),
    ("Privileged", S),
    ("PublishAllPorts", S),
    ("ReadonlyRootfs", S),
    ("SecurityOpt", S),
    ("StorageOpt", S),
    ("Tmpfs", S),
    ("UTSMode", S),
    ("UsernsMode", S),
    ("ShmSize", S),
    ("Sysctls", S),
    ("Runtime", S),
    ("Isolation", S),
    ("CpuShares", S),
    ("Memory", S),
    ("NanoCpus", S),
    ("CgroupParent", S),
    ("BlkioWeight", S),
    ("BlkioWeightDevice", &WEIGHT_DEVICES),
    ("BlkioDeviceReadBps", &THROTTLE_DEVICES),
    ("BlkioDeviceWriteBps", &THROTTLE_DEVICES),
    ("BlkioDeviceReadIOps", &THROTTLE_DEVICES),
    ("BlkioDeviceWriteIOps", &THROTTLE_DEVICES),
    ("CpuPeriod", S),
    ("CpuQuota", S),
    ("CpuRealtimePeriod", S),
    ("CpuRealtimeRuntime", S),
    ("CpusetCpus", S),
    ("CpusetMems", S),
    ("Devices", &DEVICES),
    ("DeviceCgroupRules", S),
    ("DeviceRequests", &DEVICE_REQUESTS),
    ("MemoryReservation", S),
    ("MemorySwap", S),
    ("MemorySwappiness", S),
    ("OomKillDisable", S),
    ("PidsLimit", S),
    ("Ulimits", &ULIMITS),
    ("CpuCount", S),
    ("CpuPercent", S),
    ("IOMaximumIOps", S),
    ("IOMaximumBandwidth", S),
    ("Mounts", &MOUNTS),
    ("MaskedPaths", S),
    ("ReadonlyPaths", S),
    ("Init", S),
]);

static MOUNT_POINT: Shape = Shape::Struct(&[("Type", S), ("Name", S), ("Source", S), ("Destination", S), ("Driver", S), ("Mode", S), ("RW", S), ("Propagation", S)]);
static MOUNT_POINTS: Shape = Shape::Each(&MOUNT_POINT);
static ENDPOINT_IPAM: Shape = Shape::Struct(&[("IPv4Address", S), ("IPv6Address", S), ("LinkLocalIPs", S)]);
static ENDPOINT: Shape = Shape::Struct(&[
    ("IPAMConfig", &ENDPOINT_IPAM),
    ("Links", S),
    ("Aliases", S),
    ("DriverOpts", S),
    ("GwPriority", S),
    ("NetworkID", S),
    ("EndpointID", S),
    ("Gateway", S),
    ("IPAddress", S),
    ("MacAddress", S),
    ("IPPrefixLen", S),
    ("IPv6Gateway", S),
    ("GlobalIPv6Address", S),
    ("GlobalIPv6PrefixLen", S),
    ("DNSNames", S),
]);
static ENDPOINTS: Shape = Shape::Each(&ENDPOINT);
static NETWORK_SETTINGS: Shape = Shape::Struct(&[("SandboxID", S), ("SandboxKey", S), ("Ports", &PORT_MAP), ("Networks", &ENDPOINTS)]);
static DRIVER_DATA: Shape = Shape::Struct(&[("Data", S), ("Name", S)]);
static SNAPSHOT: Shape = Shape::Struct(&[("Name", S)]);
static ROOTFS_STORAGE: Shape = Shape::Struct(&[("Snapshot", &SNAPSHOT)]);
static STORAGE: Shape = Shape::Struct(&[("RootFS", &ROOTFS_STORAGE)]);

/// `GET /containers/{id}/json` (`container.InspectResponse`).
pub(crate) static CONTAINER: Shape = Shape::Struct(&[
    ("Id", S),
    ("Created", S),
    ("Path", S),
    ("Args", S),
    ("State", &STATE),
    ("Image", S),
    ("ResolvConfPath", S),
    ("HostnamePath", S),
    ("HostsPath", S),
    ("LogPath", S),
    ("Name", S),
    ("RestartCount", S),
    ("Driver", S),
    ("Platform", S),
    ("MountLabel", S),
    ("ProcessLabel", S),
    ("AppArmorProfile", S),
    ("ExecIDs", S),
    ("HostConfig", &HOST_CONFIG),
    ("GraphDriver", &DRIVER_DATA),
    ("Storage", &STORAGE),
    ("SizeRw", S),
    ("SizeRootFs", S),
    ("Mounts", &MOUNT_POINTS),
    ("Config", &CONFIG),
    ("NetworkSettings", &NETWORK_SETTINGS),
    ("ImageManifestDescriptor", &DESCRIPTOR),
]);

static PORT_SUMMARY: Shape = Shape::Struct(&[("IP", S), ("PrivatePort", S), ("PublicPort", S), ("Type", S)]);
static PORT_SUMMARIES: Shape = Shape::Each(&PORT_SUMMARY);
static SUMMARY_HOST_CONFIG: Shape = Shape::Struct(&[("NetworkMode", S), ("Annotations", S)]);
static HEALTH_SUMMARY: Shape = Shape::Struct(&[("Status", S), ("FailingStreak", S)]);
static SUMMARY_NETWORK_SETTINGS: Shape = Shape::Struct(&[("Networks", &ENDPOINTS)]);
static CONTAINER_SUMMARY: Shape = Shape::Struct(&[
    ("Id", S),
    ("Names", S),
    ("Image", S),
    ("ImageID", S),
    ("ImageManifestDescriptor", &DESCRIPTOR),
    ("Command", S),
    ("Created", S),
    ("Ports", &PORT_SUMMARIES),
    ("SizeRw", S),
    ("SizeRootFs", S),
    ("Labels", S),
    ("State", S),
    ("Status", S),
    ("HostConfig", &SUMMARY_HOST_CONFIG),
    ("Health", &HEALTH_SUMMARY),
    ("NetworkSettings", &SUMMARY_NETWORK_SETTINGS),
    ("Mounts", &MOUNT_POINTS),
]);
/// `GET /containers/json` (`[]container.Summary`).
pub(crate) static CONTAINER_LIST: Shape = Shape::Each(&CONTAINER_SUMMARY);

static PULL_IDENTITY: Shape = Shape::Struct(&[("Repository", S)]);
static PULL_IDENTITIES: Shape = Shape::Each(&PULL_IDENTITY);
static IDENTITY: Shape = Shape::Struct(&[("Signature", S), ("Pull", &PULL_IDENTITIES), ("Build", S)]);
static UNPACKED_SIZE: Shape = Shape::Struct(&[("Unpacked", S)]);
static IMAGE_PROPERTIES: Shape = Shape::Struct(&[("Platform", &PLATFORM), ("Identity", &IDENTITY), ("Size", &UNPACKED_SIZE), ("Containers", S)]);
static ATTESTATION_PROPERTIES: Shape = Shape::Struct(&[("For", S)]);
static MANIFEST_SIZE: Shape = Shape::Struct(&[("Content", S), ("Total", S)]);
static MANIFEST: Shape = Shape::Struct(&[
    ("ID", S),
    ("Descriptor", &DESCRIPTOR),
    ("Available", S),
    ("Size", &MANIFEST_SIZE),
    ("Kind", S),
    ("ImageData", &IMAGE_PROPERTIES),
    ("AttestationData", &ATTESTATION_PROPERTIES),
]);
static MANIFESTS: Shape = Shape::Each(&MANIFEST);
static IMAGE_CONFIG: Shape = Shape::Struct(&[
    ("User", S),
    ("ExposedPorts", S),
    ("Env", S),
    ("Entrypoint", S),
    ("Cmd", S),
    ("Volumes", S),
    ("WorkingDir", S),
    ("Labels", S),
    ("StopSignal", S),
    ("ArgsEscaped", S),
    ("Healthcheck", &HEALTHCHECK),
    ("OnBuild", S),
    ("Shell", S),
]);
static ROOTFS: Shape = Shape::Struct(&[("Type", S), ("Layers", S)]);
static METADATA: Shape = Shape::Struct(&[("LastTagTime", S)]);

/// `GET /images/{name}/json` (`image.InspectResponse`).
pub(crate) static IMAGE: Shape = Shape::Struct(&[
    ("Id", S),
    ("RepoTags", S),
    ("RepoDigests", S),
    ("Comment", S),
    ("Created", S),
    ("Author", S),
    ("Config", &IMAGE_CONFIG),
    ("Architecture", S),
    ("Variant", S),
    ("Os", S),
    ("OsVersion", S),
    ("Size", S),
    ("GraphDriver", &DRIVER_DATA),
    ("RootFS", &ROOTFS),
    ("Metadata", &METADATA),
    ("Descriptor", &DESCRIPTOR),
    ("Manifests", &MANIFESTS),
    ("Identity", &IDENTITY),
]);

static IMAGE_SUMMARY: Shape = Shape::Struct(&[
    ("Containers", S),
    ("Created", S),
    ("Id", S),
    ("Labels", S),
    ("ParentId", S),
    ("Descriptor", &DESCRIPTOR),
    ("Manifests", &MANIFESTS),
    ("RepoDigests", S),
    ("RepoTags", S),
    ("SharedSize", S),
    ("Size", S),
]);
/// `GET /images/json` (`[]image.Summary`).
pub(crate) static IMAGE_LIST: Shape = Shape::Each(&IMAGE_SUMMARY);

static IMAGE_SUMMARIES: Shape = Shape::Each(&IMAGE_SUMMARY);
static CONTAINER_SUMMARIES: Shape = Shape::Each(&CONTAINER_SUMMARY);
static IMAGE_USAGE: Shape = Shape::Struct(&[("ActiveCount", S), ("Items", &IMAGE_SUMMARIES), ("Reclaimable", S), ("TotalCount", S), ("TotalSize", S)]);
static CONTAINER_USAGE: Shape = Shape::Struct(&[("ActiveCount", S), ("Items", &CONTAINER_SUMMARIES), ("Reclaimable", S), ("TotalCount", S), ("TotalSize", S)]);
/// `GET /system/df`: the legacy fields moby embeds first, then each
/// kind's usage (`system.DiskUsage`, API 1.52).
pub(crate) static DISK_USAGE: Shape = Shape::Struct(&[
    ("LayersSize", S),
    ("Images", &IMAGE_SUMMARIES),
    ("Containers", &CONTAINER_SUMMARIES),
    ("Volumes", S),
    ("BuildCache", S),
    ("ImageUsage", &IMAGE_USAGE),
    ("ContainerUsage", &CONTAINER_USAGE),
    ("VolumeUsage", S),
    ("BuildCacheUsage", S),
]);

static ACTOR: Shape = Shape::Struct(&[("ID", S), ("Attributes", S)]);
/// An event (`events.Message`).
pub(crate) static EVENT: Shape = Shape::Struct(&[("Type", S), ("Action", S), ("Actor", &ACTOR), ("scope", S), ("time", S), ("timeNano", S)]);

/// A container log entry of the JSON log stream (API 1.54, moby's
/// `jsonLogMessage`).
pub(crate) static LOG_MESSAGE: Shape = Shape::Struct(&[("Line", S), ("Source", S), ("Timestamp", S), ("Attrs", S), ("MetaData", S), ("Error", S)]);

static EXEC_PROCESS: Shape = Shape::Struct(&[("tty", S), ("entrypoint", S), ("arguments", S), ("privileged", S), ("user", S)]);
/// `GET /exec/{id}/json` (`container.ExecInspectResponse`).
pub(crate) static EXEC: Shape = Shape::Struct(&[
    ("ID", S),
    ("Running", S),
    ("ExitCode", S),
    ("ProcessConfig", &EXEC_PROCESS),
    ("OpenStdin", S),
    ("OpenStderr", S),
    ("OpenStdout", S),
    ("CanRemove", S),
    ("ContainerID", S),
    ("DetachKeys", S),
    ("Pid", S),
]);

static IPAM_CONFIG: Shape = Shape::Struct(&[("Subnet", S), ("IPRange", S), ("Gateway", S), ("AuxiliaryAddresses", S)]);
static IPAM_CONFIGS: Shape = Shape::Each(&IPAM_CONFIG);
static IPAM: Shape = Shape::Struct(&[("Driver", S), ("Options", S), ("Config", &IPAM_CONFIGS)]);
static CONFIG_FROM: Shape = Shape::Struct(&[("Network", S)]);
static ENDPOINT_RESOURCE: Shape = Shape::Struct(&[("Name", S), ("EndpointID", S), ("MacAddress", S), ("IPv4Address", S), ("IPv6Address", S)]);
static ENDPOINT_RESOURCES: Shape = Shape::Each(&ENDPOINT_RESOURCE);
static SUBNET_STATUS: Shape = Shape::Struct(&[("IPsInUse", S), ("DynamicIPsAvailable", S)]);
static SUBNET_STATUSES: Shape = Shape::Each(&SUBNET_STATUS);
static IPAM_STATUS: Shape = Shape::Struct(&[("Subnets", &SUBNET_STATUSES)]);
static NETWORK_STATUS: Shape = Shape::Struct(&[("IPAM", &IPAM_STATUS)]);

/// `GET /networks/{id}` (`network.Inspect`) and each `GET /networks` row.
pub(crate) static NETWORK: Shape = Shape::Struct(&[
    ("Name", S),
    ("Id", S),
    ("Created", S),
    ("Scope", S),
    ("Driver", S),
    ("EnableIPv4", S),
    ("EnableIPv6", S),
    ("IPAM", &IPAM),
    ("Internal", S),
    ("Attachable", S),
    ("Ingress", S),
    ("ConfigFrom", &CONFIG_FROM),
    ("ConfigOnly", S),
    ("Options", S),
    ("Labels", S),
    ("Peers", S),
    ("Containers", &ENDPOINT_RESOURCES),
    ("Services", S),
    ("Status", &NETWORK_STATUS),
]);
/// `GET /networks` (`[]network.Summary`).
pub(crate) static NETWORK_LIST: Shape = Shape::Each(&NETWORK);

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_struct_is_written_in_field_order_and_maps_sorted() {
        static INNER: Shape = Shape::Struct(&[("b", S), ("a", S)]);
        static EACH: Shape = Shape::Each(&INNER);
        static OUTER: Shape = Shape::Struct(&[("z", &EACH), ("y", &EACH), ("x", S)]);
        let v = json!({"x": {"q": 1, "p": 2}, "y": [{"a": 1, "b": 2, "c": 3}], "z": {"n": {"a": 1, "b": 2}, "m": {"b": 3}}, "own": 0});
        assert_eq!(to_string(&v, &OUTER), r#"{"z":{"m":{"b":3},"n":{"b":2,"a":1}},"y":[{"b":2,"a":1,"c":3}],"x":{"p":2,"q":1},"own":0}"#);
    }

    #[test]
    fn a_value_of_another_kind_than_its_shape_is_written_as_it_is() {
        assert_eq!(to_string(&json!(null), &CONTAINER), "null");
        assert_eq!(to_string(&json!({"Networks": null}), &SUMMARY_NETWORK_SETTINGS), r#"{"Networks":null}"#);
        assert_eq!(to_string(&json!([{"b": 1, "a": 2}]), &SORTED), r#"[{"a":2,"b":1}]"#);
    }
}
