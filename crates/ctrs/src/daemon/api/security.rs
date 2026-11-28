//! `HostConfig.SecurityOpt` as Docker reads it, and a seccomp profile's
//! JSON turned into the rule lines the guest compiles. Docker clients send
//! the profile itself (the CLI reads the file), so a profile that does not
//! parse is refused at create rather than at the first start.

use serde::Deserialize;
use serde_json::Value;

/// The seccomp filter a container asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Seccomp {
    /// ctrs's default profile (`builtin`, or nothing given).
    Default,
    /// `seccomp=unconfined`, or a profile with no default action and no rules.
    Unconfined,
    /// A profile, as its JSON.
    Profile(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityOpts {
    pub no_new_privileges: bool,
    pub seccomp: Seccomp,
    pub writable_cgroups: bool,
}

/// Go's `strconv.ParseBool`.
fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Docker's `parseSecurityOpt`: `key=value` (or the deprecated `key:value`)
/// for `label`, `apparmor`, `seccomp`, `no-new-privileges` and
/// `writable-cgroups`, plus bare `no-new-privileges` and `disable`. The
/// guest kernel has no SELinux or AppArmor, so on it, as on Docker on
/// such a kernel, labels and AppArmor profiles change nothing.
pub fn parse(opts: &[String]) -> Result<SecurityOpts, String> {
    let mut out = SecurityOpts { no_new_privileges: false, seccomp: Seccomp::Default, writable_cgroups: false };
    for opt in opts {
        if opt == "no-new-privileges" {
            out.no_new_privileges = true;
            continue;
        }
        if opt == "disable" {
            continue;
        }
        let split = if opt.contains('=') { opt.split_once('=') } else { opt.split_once(':') };
        let Some((key, value)) = split else { return Err(format!("invalid --security-opt 1: {opt:?}")) };
        let invalid = || format!("invalid --security-opt 2: {opt:?}");
        match key {
            "label" | "apparmor" => {}
            "seccomp" => {
                out.seccomp = match value {
                    "unconfined" => Seccomp::Unconfined,
                    "builtin" => Seccomp::Default,
                    json => Seccomp::Profile(json.to_owned()),
                }
            }
            "no-new-privileges" => out.no_new_privileges = parse_bool(value).ok_or_else(invalid)?,
            "writable-cgroups" => out.writable_cgroups = parse_bool(value).ok_or_else(invalid)?,
            _ => return Err(invalid()),
        }
    }
    Ok(out)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    #[serde(default)]
    default_action: String,
    default_errno_ret: Option<u16>,
    #[serde(default)]
    architectures: Vec<String>,
    #[serde(default)]
    arch_map: Vec<Value>,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    listener_path: String,
    #[serde(default)]
    syscalls: Vec<Syscall>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Syscall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    names: Vec<String>,
    action: String,
    errno_ret: Option<u16>,
    #[serde(default)]
    args: Vec<Arg>,
    includes: Option<Filter>,
    excludes: Option<Filter>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Arg {
    index: u32,
    value: u64,
    #[serde(default)]
    value_two: u64,
    op: String,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Filter {
    #[serde(default)]
    arches: Vec<String>,
    #[serde(default)]
    caps: Vec<String>,
    min_kernel: Option<String>,
}

/// Docker's name for the architecture containers run on.
fn native_arch() -> &'static str {
    if cfg!(target_arch = "x86_64") { "amd64" } else { "arm64" }
}

/// An action as the guest names it; `errno` is the profile's for ERRNO and TRACE.
fn action(name: &str, errno: Option<u16>) -> Result<String, String> {
    let errno = errno.unwrap_or(libc::EPERM as u16);
    Ok(match name {
        "SCMP_ACT_ALLOW" => "allow".into(),
        "SCMP_ACT_ERRNO" => format!("errno={errno}"),
        "SCMP_ACT_KILL" | "SCMP_ACT_KILL_THREAD" => "kill_thread".into(),
        "SCMP_ACT_KILL_PROCESS" => "kill_process".into(),
        "SCMP_ACT_TRAP" => "trap".into(),
        "SCMP_ACT_TRACE" => format!("trace={errno}"),
        "SCMP_ACT_LOG" => "log".into(),
        "SCMP_ACT_NOTIFY" => return Err("seccomp: SCMP_ACT_NOTIFY needs a listener, which ctrs does not run".into()),
        other => return Err(format!("seccomp: string {other} is not a valid action for seccomp")),
    })
}

fn op(name: &str) -> Result<&'static str, String> {
    Ok(match name {
        "SCMP_CMP_NE" => "ne",
        "SCMP_CMP_LT" => "lt",
        "SCMP_CMP_LE" => "le",
        "SCMP_CMP_EQ" => "eq",
        "SCMP_CMP_GE" => "ge",
        "SCMP_CMP_GT" => "gt",
        "SCMP_CMP_MASKED_EQ" => "masked_eq",
        other => return Err(format!("seccomp: string {other} is not a valid operator for seccomp")),
    })
}

/// `4.8` (or `5.10.1`) as the guest's `major.minor`.
fn kernel(v: &Option<String>) -> Result<String, String> {
    let Some(v) = v else { return Ok("-".into()) };
    let mut parts = v.split('.');
    match (parts.next().and_then(|m| m.parse::<u32>().ok()), parts.next().map_or(Some(0), |m| m.parse::<u32>().ok())) {
        (Some(major), Some(minor)) => Ok(format!("{major}.{minor}")),
        _ => Err(format!("seccomp: invalid kernel version {v:?}")),
    }
}

/// The guest's `seccomp` lines for a profile, for a container whose
/// bounding set holds `caps` (`CAP_NET_ADMIN` and so on). Rules for other
/// architectures and capabilities are left out as Docker leaves them;
/// `minKernel` goes to the guest, which knows its kernel. `None` for a
/// profile that turns seccomp off.
pub fn profile_lines(json: &str, caps: &[String]) -> Result<Option<Vec<String>>, String> {
    let p: Profile = serde_json::from_str(json).map_err(|e| format!("Decoding seccomp profile failed: {e}"))?;
    if p.default_action.is_empty() && p.syscalls.is_empty() {
        return Ok(None);
    }
    if !p.architectures.is_empty() && !p.arch_map.is_empty() {
        return Err("both 'architectures' and 'archMap' are specified in the seccomp profile, use either 'architectures' or 'archMap'".into());
    }
    if !p.listener_path.is_empty() {
        return Err("seccomp: listenerPath needs a notify listener, which ctrs does not run".into());
    }
    let mut lines = vec![format!("seccomp\tdefault\t{}", action(&p.default_action, p.default_errno_ret)?)];
    for f in &p.flags {
        let flag = match f.as_str() {
            "SECCOMP_FILTER_FLAG_TSYNC" => "tsync",
            "SECCOMP_FILTER_FLAG_LOG" => "log",
            "SECCOMP_FILTER_FLAG_SPEC_ALLOW" => "spec_allow",
            other => return Err(format!("seccomp: flag {other} is not supported")),
        };
        lines.push(format!("seccomp\tflag\t{flag}"));
    }
    let arch = native_arch();
    let has = |c: &String| caps.iter().any(|have| have == c);
    'calls: for call in &p.syscalls {
        let mut names = call.names.clone();
        if !call.name.is_empty() {
            if !names.is_empty() {
                return Err("both 'name' and 'names' are specified in the seccomp profile, use either 'name' or 'names'".into());
            }
            names.push(call.name.clone());
        }
        let (inc, exc) = (call.includes.as_ref(), call.excludes.as_ref());
        if let Some(e) = exc {
            if e.arches.iter().any(|a| a == arch) || e.caps.iter().any(has) {
                continue 'calls;
            }
        }
        if let Some(i) = inc {
            if (!i.arches.is_empty() && !i.arches.iter().any(|a| a == arch)) || !i.caps.iter().all(has) {
                continue 'calls;
            }
        }
        names.retain(|n| !n.is_empty());
        if names.is_empty() {
            continue;
        }
        if let Some(bad) = names.iter().find(|n| !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
            return Err(format!("seccomp: invalid syscall name {bad:?}"));
        }
        let mut line = format!(
            "seccomp\trule\t{}\t{}\t{}\t{}",
            action(&call.action, call.errno_ret)?,
            kernel(&inc.and_then(|i| i.min_kernel.clone()))?,
            kernel(&exc.and_then(|e| e.min_kernel.clone()))?,
            names.join(",")
        );
        for a in &call.args {
            if a.index > 5 {
                return Err(format!("seccomp: argument index {} is out of range", a.index));
            }
            line.push_str(&format!("\t{},{},{},{}", a.index, op(&a.op)?, a.value, a.value_two));
        }
        lines.push(line);
    }
    Ok(Some(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(o: &[&str]) -> Result<SecurityOpts, String> {
        parse(&o.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn security_opts_are_read_as_docker_reads_them() {
        let o = opts(&["no-new-privileges", "label=disable", "apparmor=docker-default", "seccomp:unconfined", "writable-cgroups=true"]).unwrap();
        assert_eq!(o, SecurityOpts { no_new_privileges: true, seccomp: Seccomp::Unconfined, writable_cgroups: true });
        assert!(!opts(&["no-new-privileges=false"]).unwrap().no_new_privileges);
        assert!(opts(&["no-new-privileges:true"]).unwrap().no_new_privileges);
        assert_eq!(opts(&["seccomp=builtin"]).unwrap().seccomp, Seccomp::Default);
        assert_eq!(opts(&["disable"]).unwrap().seccomp, Seccomp::Default);
        assert_eq!(opts(&["seccomp={\"a\":1}"]).unwrap().seccomp, Seccomp::Profile("{\"a\":1}".into()));
        assert_eq!(opts(&["apparmor"]).unwrap_err(), "invalid --security-opt 1: \"apparmor\"");
        assert_eq!(opts(&["foo=bar"]).unwrap_err(), "invalid --security-opt 2: \"foo=bar\"");
        assert_eq!(opts(&["no-new-privileges=maybe"]).unwrap_err(), "invalid --security-opt 2: \"no-new-privileges=maybe\"");
        assert_eq!(opts(&["systempaths=unconfined"]).unwrap_err(), "invalid --security-opt 2: \"systempaths=unconfined\"");
    }

    #[test]
    fn profiles_become_rules_for_this_container() {
        let json = r#"{
            "defaultAction": "SCMP_ACT_ERRNO", "defaultErrnoRet": 1,
            "archMap": [{"architecture": "SCMP_ARCH_AARCH64"}],
            "flags": ["SECCOMP_FILTER_FLAG_LOG"],
            "syscalls": [
                {"names": ["read", "write"], "action": "SCMP_ACT_ALLOW"},
                {"name": "uname", "action": "SCMP_ACT_ERRNO", "errnoRet": 38},
                {"names": ["ptrace"], "action": "SCMP_ACT_ALLOW", "includes": {"minKernel": "4.8"}},
                {"names": ["mount"], "action": "SCMP_ACT_ALLOW", "includes": {"caps": ["CAP_SYS_ADMIN"]}},
                {"names": ["clone"], "action": "SCMP_ACT_ALLOW", "args": [{"index": 0, "value": 2114060288, "op": "SCMP_CMP_MASKED_EQ"}], "excludes": {"caps": ["CAP_SYS_ADMIN"], "arches": ["s390x"]}},
                {"names": ["s390_only"], "action": "SCMP_ACT_ALLOW", "includes": {"arches": ["s390x"]}}
            ]
        }"#;
        let plain = profile_lines(json, &["CAP_CHOWN".into()]).unwrap().unwrap();
        assert_eq!(
            plain,
            [
                "seccomp\tdefault\terrno=1",
                "seccomp\tflag\tlog",
                "seccomp\trule\tallow\t-\t-\tread,write",
                "seccomp\trule\terrno=38\t-\t-\tuname",
                "seccomp\trule\tallow\t4.8\t-\tptrace",
                "seccomp\trule\tallow\t-\t-\tclone\t0,masked_eq,2114060288,0",
            ]
        );
        let admin = profile_lines(json, &["CAP_SYS_ADMIN".into()]).unwrap().unwrap();
        assert!(admin.iter().any(|l| l.ends_with("\tmount")) && !admin.iter().any(|l| l.contains("clone")));
        assert_eq!(profile_lines("{}", &[]).unwrap(), None, "an empty profile turns seccomp off, as on Docker");
        assert!(profile_lines("/etc/x.json", &[]).unwrap_err().starts_with("Decoding seccomp profile failed: "));
        assert_eq!(profile_lines(r#"{"defaultAction":"SCMP_ACT_FOO"}"#, &[]).unwrap_err(), "seccomp: string SCMP_ACT_FOO is not a valid action for seccomp");
        assert!(profile_lines(r#"{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["x"],"action":"SCMP_ACT_ALLOW","args":[{"index":0,"value":1,"op":"SCMP_CMP_APPROX"}]}]}"#, &[]).unwrap_err().contains("SCMP_CMP_APPROX"));
        assert!(profile_lines(r#"{"defaultAction":"SCMP_ACT_ALLOW","syscalls":[{"names":["x\ty"],"action":"SCMP_ACT_ALLOW"}]}"#, &[]).is_err());
        assert!(profile_lines(r#"{"defaultAction":"SCMP_ACT_ALLOW","listenerPath":"/run/l.sock"}"#, &[]).is_err());
    }
}
