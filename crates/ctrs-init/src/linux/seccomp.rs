//! The default syscall filter, after Docker's: syscalls that reach outside
//! the container's namespaces (kernel keyrings, modules, the clock, swap,
//! new mount and user namespaces, io_uring, bpf) fail with EPERM unless the
//! container holds the capability that would make them legitimate. A deny
//! list rather than Docker's allow list: the same protection for a fraction
//! of the program length, so every syscall pays fewer instructions.
//!
//! A container started with `--security-opt seccomp=<profile>` gets that
//! profile instead, compiled here from the rules the daemon resolved (see
//! [`Profile`]); the host boundary (no vsock, no io_uring) comes first in
//! every filter.

use std::collections::BTreeMap;
use std::io;

/// The architecture syscalls must come from. On Apple silicon Rosetta
/// translates x86-64 binaries to arm64 syscalls, so arm64 is the only one.
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH: u32 = 0xC000_00B7; // AUDIT_ARCH_AARCH64
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH: u32 = 0xC000_003E; // AUDIT_ARCH_X86_64

const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_KILL_THREAD: u32 = 0;
const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_TRAP: u32 = 0x0003_0000;
const RET_TRACE: u32 = 0x7ff0_0000;
const RET_LOG: u32 = 0x7ffc_0000;

const LD_W_ABS: u16 = 0x20;
const JEQ_K: u16 = 0x15;
const JSET_K: u16 = 0x45;
const JGE_K: u16 = 0x35;
const JGT_K: u16 = 0x25;
const JA: u16 = 0x05;
const AND_K: u16 = 0x54;
const RET_K: u16 = 0x06;

/// The kernel's limit on a filter's length.
const MAX_INSNS: usize = 4096;

/// Filter flags a profile may ask for.
const SECCOMP_FILTER_FLAG_TSYNC: libc::c_ulong = 1;
const SECCOMP_FILTER_FLAG_LOG: libc::c_ulong = 1 << 1;

/// Without it the kernel turns on the Speculative Store Bypass mitigation
/// for every filtered task, which in a VM is a firmware call on each
/// context switch: half a millisecond on a short-lived container. That
/// mitigation guards a process against itself (JIT sandboxes), not
/// containers against each other, which separate processes already are.
const SECCOMP_FILTER_FLAG_SPEC_ALLOW: libc::c_ulong = 1 << 2;

/// Not in every libc list.
#[cfg(target_arch = "aarch64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 294;
#[cfg(target_arch = "x86_64")]
const SYS_KEXEC_FILE_LOAD: libc::c_long = 320;

/// x86-64's x32 ABI numbers its syscalls from here; they would otherwise
/// slip past every rule.
#[cfg(target_arch = "x86_64")]
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// seccomp_data offsets. The six arguments are 64-bit, little-endian.
const OFF_NR: u32 = 0;
const OFF_ARCH: u32 = 4;
const OFF_ARG0: u32 = 16;

// Capability numbers that relax the filter, as in Docker's profile.
const CAP_SYS_MODULE: u32 = 16;
const CAP_SYS_PACCT: u32 = 20;
const CAP_SYS_ADMIN: u32 = 21;
const CAP_SYS_BOOT: u32 = 22;
const CAP_SYS_NICE: u32 = 23;
const CAP_SYS_TIME: u32 = 25;
const CAP_PERFMON: u32 = 38;
const CAP_BPF: u32 = 39;

const NS_FLAGS: u32 = (libc::CLONE_NEWNS
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET
    | libc::CLONE_NEWCGROUP) as u32;

/// One classic BPF instruction, as `struct sock_filter` lays it out.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Insn {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct Prog {
    len: u16,
    filter: *const Insn,
}

const fn stmt(code: u16, k: u32) -> Insn {
    Insn { code, jt: 0, jf: 0, k }
}

const fn jump(code: u16, k: u32, jt: u8, jf: u8) -> Insn {
    Insn { code, jt, jf, k }
}

/// Denied syscalls, each with the capability that would allow it (or none).
fn denied() -> Vec<(libc::c_long, Option<u32>)> {
    use libc::*;
    vec![
        // Kernel keyrings are not namespaced.
        (SYS_add_key, None),
        (SYS_keyctl, None),
        // Kernel log and KASLR hints; Docker allows it only with CAP_SYSLOG.
        (libc::SYS_syslog, None),
        (SYS_request_key, None),
        // Modules and kexec.
        (SYS_init_module, Some(CAP_SYS_MODULE)),
        (SYS_finit_module, Some(CAP_SYS_MODULE)),
        (SYS_delete_module, Some(CAP_SYS_MODULE)),
        (SYS_kexec_load, Some(CAP_SYS_BOOT)),
        (SYS_KEXEC_FILE_LOAD, Some(CAP_SYS_BOOT)),
        (SYS_reboot, Some(CAP_SYS_BOOT)),
        // The VM's clock and accounting.
        (SYS_clock_settime, Some(CAP_SYS_TIME)),
        (SYS_clock_adjtime, Some(CAP_SYS_TIME)),
        (SYS_settimeofday, Some(CAP_SYS_TIME)),
        (SYS_acct, Some(CAP_SYS_PACCT)),
        // Swap, quotas, NUMA policy.
        (SYS_swapon, Some(CAP_SYS_ADMIN)),
        (SYS_swapoff, Some(CAP_SYS_ADMIN)),
        (SYS_quotactl, Some(CAP_SYS_ADMIN)),
        (SYS_mbind, Some(CAP_SYS_NICE)),
        (SYS_set_mempolicy, Some(CAP_SYS_NICE)),
        (SYS_migrate_pages, Some(CAP_SYS_NICE)),
        (SYS_move_pages, Some(CAP_SYS_NICE)),
        // Mounts and namespaces.
        (SYS_mount, Some(CAP_SYS_ADMIN)),
        (SYS_umount2, Some(CAP_SYS_ADMIN)),
        (SYS_pivot_root, Some(CAP_SYS_ADMIN)),
        (SYS_open_tree, Some(CAP_SYS_ADMIN)),
        (SYS_move_mount, Some(CAP_SYS_ADMIN)),
        (SYS_fsopen, Some(CAP_SYS_ADMIN)),
        (SYS_fsconfig, Some(CAP_SYS_ADMIN)),
        (SYS_fsmount, Some(CAP_SYS_ADMIN)),
        (SYS_fspick, Some(CAP_SYS_ADMIN)),
        (SYS_mount_setattr, Some(CAP_SYS_ADMIN)),
        (SYS_unshare, Some(CAP_SYS_ADMIN)),
        (SYS_setns, Some(CAP_SYS_ADMIN)),
        (SYS_name_to_handle_at, Some(CAP_SYS_ADMIN)),
        (SYS_open_by_handle_at, Some(CAP_SYS_ADMIN)),
        (SYS_lookup_dcookie, Some(CAP_SYS_ADMIN)),
        (SYS_vhangup, Some(CAP_SYS_ADMIN)),
        // Kernel attack surface Docker also closes.
        (SYS_bpf, Some(CAP_BPF)),
        (SYS_perf_event_open, Some(CAP_PERFMON)),
        (SYS_userfaultfd, None),
        (SYS_io_uring_setup, None),
        (SYS_io_uring_enter, None),
        (SYS_io_uring_register, None),
    ]
}

/// Every program starts here: the native architecture only, then the
/// syscall number loaded for the rules that follow.
fn head() -> Vec<Insn> {
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
    let mut p = vec![
        stmt(LD_W_ABS, OFF_ARCH),
        jump(JEQ_K, AUDIT_ARCH, 1, 0),
        stmt(RET_K, RET_ERRNO | libc::EPERM as u32),
        stmt(LD_W_ABS, OFF_NR),
    ];
    #[cfg(target_arch = "x86_64")]
    {
        p.push(jump(JGE_K, X32_SYSCALL_BIT, 0, 1));
        p.push(stmt(RET_K, RET_ERRNO | libc::EPERM as u32));
    }
    p
}

fn deny(p: &mut Vec<Insn>, nr: libc::c_long) {
    p.push(jump(JEQ_K, nr as u32, 0, 1));
    p.push(stmt(RET_K, RET_ERRNO | libc::EPERM as u32));
}

/// vsock is not namespaced: with a socket a container could dial the
/// host's ports (the host.docker.internal relay, the SSH agent, the
/// control channel) past `--network none` and the SSH-agent opt-in.
/// Docker's profile refuses it for everyone; so do we, whatever the
/// capabilities.
fn deny_vsock(p: &mut Vec<Insn>) {
    deny_family(p, libc::AF_VSOCK, libc::EAFNOSUPPORT);
}

/// Refuses sockets of `family` with `errno`. Leaves the syscall number
/// loaded.
fn deny_family(p: &mut Vec<Insn>, family: libc::c_int, errno: libc::c_int) {
    p.push(jump(JEQ_K, libc::SYS_socket as u32, 0, 4));
    p.push(stmt(LD_W_ABS, OFF_ARG0));
    p.push(jump(JEQ_K, family as u32, 0, 1));
    p.push(stmt(RET_K, RET_ERRNO | errno as u32));
    p.push(stmt(LD_W_ABS, OFF_NR));
}

/// The filter for `--privileged` and `seccomp=unconfined`: nothing of the
/// default profile, only the host boundary. io_uring goes too, since its
/// socket operation makes a socket without the syscall a filter sees.
fn boundary() -> Vec<Insn> {
    let mut p = head();
    for nr in [libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register] {
        deny(&mut p, nr);
    }
    deny_vsock(&mut p);
    p.push(stmt(RET_K, RET_ALLOW));
    p
}

/// Builds the filter for a container that keeps `caps` (one bit each).
fn program(caps: u64) -> Vec<Insn> {
    let has = |cap: u32| caps & (1u64 << cap) != 0;
    let mut p = head();
    for (nr, cap) in denied() {
        if cap.is_some_and(has) {
            continue;
        }
        deny(&mut p, nr);
    }
    deny_vsock(&mut p);
    // The kernel's crypto sockets: attack surface that Docker closes for
    // everyone.
    deny_family(&mut p, libc::AF_ALG, libc::EPERM);
    if !has(CAP_SYS_ADMIN) {
        // clone3 hides its flags in memory a filter cannot read: ENOSYS
        // makes libc fall back to clone, whose flags it can.
        p.push(jump(JEQ_K, libc::SYS_clone3 as u32, 0, 1));
        p.push(stmt(RET_K, RET_ERRNO | libc::ENOSYS as u32));
        p.push(jump(JEQ_K, libc::SYS_clone as u32, 0, 3));
        p.push(stmt(LD_W_ABS, OFF_ARG0));
        p.push(jump(JSET_K, NS_FLAGS, 0, 1));
        p.push(stmt(RET_K, RET_ERRNO | libc::EPERM as u32));
    }
    p.push(stmt(RET_K, RET_ALLOW));
    p
}

/// The filter a process gets.
#[derive(Debug)]
pub enum Filter {
    /// `--privileged` and `seccomp=unconfined`: only the host boundary.
    Boundary,
    /// ctrs's default profile for a container keeping these capabilities.
    Default(u64),
    /// A `--security-opt seccomp=<profile>` profile, compiled.
    Custom { insns: Vec<Insn>, flags: libc::c_ulong },
}

/// Installs the filter on this process; what it execs inherits it. Needs
/// CAP_SYS_ADMIN (or no_new_privs), so it runs before the user switch.
pub fn install(filter: &Filter) -> io::Result<()> {
    let (insns, flags) = match filter {
        Filter::Boundary => (boundary(), SECCOMP_FILTER_FLAG_SPEC_ALLOW),
        Filter::Default(caps) => (program(*caps), SECCOMP_FILTER_FLAG_SPEC_ALLOW),
        Filter::Custom { insns, flags } => (insns.clone(), *flags),
    };
    let prog = Prog { len: insns.len() as u16, filter: insns.as_ptr() };
    // SAFETY: a valid sock_fprog whose instructions outlive the call.
    let ret = unsafe { libc::syscall(libc::SYS_seccomp, 1 /* SECCOMP_SET_MODE_FILTER */, flags, &prog as *const Prog) };
    if ret != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// What a rule (or the profile's default) does to a syscall.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Allow,
    Errno(u16),
    KillThread,
    KillProcess,
    Trap,
    Trace(u16),
    Log,
}

impl Action {
    /// `allow`, `errno=1`, `kill_thread`, `kill_process`, `trap`, `trace=1`, `log`.
    fn parse(s: &str) -> Option<Action> {
        let number = |v: &str| v.parse::<u16>().ok();
        Some(match s.split_once('=') {
            Some(("errno", n)) => Action::Errno(number(n)?),
            Some(("trace", n)) => Action::Trace(number(n)?),
            Some(_) => return None,
            None => match s {
                "allow" => Action::Allow,
                "kill_thread" => Action::KillThread,
                "kill_process" => Action::KillProcess,
                "trap" => Action::Trap,
                "log" => Action::Log,
                _ => return None,
            },
        })
    }

    fn ret(self) -> Insn {
        let k = match self {
            Action::Allow => RET_ALLOW,
            Action::Errno(n) => RET_ERRNO | u32::from(n),
            Action::KillThread => RET_KILL_THREAD,
            Action::KillProcess => RET_KILL_PROCESS,
            Action::Trap => RET_TRAP,
            Action::Trace(n) => RET_TRACE | u32::from(n),
            Action::Log => RET_LOG,
        };
        stmt(RET_K, k)
    }
}

/// libseccomp's argument comparisons, on the whole 64-bit argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Ne,
    Lt,
    Le,
    Eq,
    Ge,
    Gt,
    /// `(arg & value) == value_two`.
    MaskedEq,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cond {
    pub index: u8,
    pub op: Op,
    pub value: u64,
    pub value_two: u64,
}

impl Cond {
    /// `index,op,value,value_two`, the op as `ne`, `lt`, `le`, `eq`, `ge`, `gt` or `masked_eq`.
    fn parse(s: &str) -> Option<Cond> {
        let mut f = s.split(',');
        let index: u8 = f.next()?.parse().ok().filter(|i| *i < 6)?;
        let op = match f.next()? {
            "ne" => Op::Ne,
            "lt" => Op::Lt,
            "le" => Op::Le,
            "eq" => Op::Eq,
            "ge" => Op::Ge,
            "gt" => Op::Gt,
            "masked_eq" => Op::MaskedEq,
            _ => return None,
        };
        let (value, value_two) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
        f.next().is_none().then_some(Cond { index, op, value, value_two })
    }
}

/// One profile rule: these syscalls get `action` when every condition
/// holds, on kernels from `min_kernel` and below `below_kernel` (Docker's
/// `includes.minKernel` and `excludes.minKernel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub action: Action,
    pub min_kernel: Option<(u32, u32)>,
    pub below_kernel: Option<(u32, u32)>,
    pub names: Vec<String>,
    pub conds: Vec<Cond>,
}

/// A profile as the daemon sends it: Docker's JSON with its capability and
/// architecture filters already applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub default: Action,
    pub flags: libc::c_ulong,
    pub rules: Vec<Rule>,
}

fn kernel_version(s: &str) -> Option<(u32, u32)> {
    let mut f = s.split(['.', '-']);
    Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
}

impl Profile {
    pub fn new(default: &str) -> Option<Profile> {
        Some(Profile { default: Action::parse(default)?, flags: 0, rules: Vec::new() })
    }

    /// A `flag` line: `log`, `spec_allow` or `tsync`.
    pub fn flag(&mut self, name: &str) -> Option<()> {
        self.flags |= match name {
            "log" => SECCOMP_FILTER_FLAG_LOG,
            "spec_allow" => SECCOMP_FILTER_FLAG_SPEC_ALLOW,
            "tsync" => SECCOMP_FILTER_FLAG_TSYNC,
            _ => return None,
        };
        Some(())
    }

    /// A `rule` line's fields: action, minimum kernel and kernel to stay
    /// below (`-` for none), syscall names joined by commas, then conditions.
    pub fn rule(&mut self, f: &[&str]) -> Option<()> {
        let (action, min, below, names) = (f.first()?, f.get(1)?, f.get(2)?, f.get(3)?);
        let kernel = |k: &str| if k == "-" { Some(None) } else { kernel_version(k).map(Some) };
        let conds = f[4..].iter().map(|c| Cond::parse(c)).collect::<Option<Vec<_>>>()?;
        let names: Vec<String> = names.split(',').filter(|n| !n.is_empty()).map(str::to_owned).collect();
        if names.is_empty() || names.iter().any(|n| !n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
            return None;
        }
        self.rules.push(Rule { action: Action::parse(action)?, min_kernel: kernel(min)?, below_kernel: kernel(below)?, names, conds });
        Some(())
    }

    /// The filter for this kernel (`release` as uname gives it).
    pub fn filter(&self, release: &str) -> io::Result<Filter> {
        Ok(Filter::Custom { insns: self.compile(release)?, flags: self.flags })
    }

    /// Names this architecture or kernel lacks are left out, as runc leaves them.
    fn compile(&self, release: &str) -> io::Result<Vec<Insn>> {
        let kernel = kernel_version(release).unwrap_or((0, 0));
        let mut by_nr: BTreeMap<u32, Vec<&Rule>> = BTreeMap::new();
        for r in &self.rules {
            if r.min_kernel.is_some_and(|m| kernel < m) || r.below_kernel.is_some_and(|b| kernel >= b) {
                continue;
            }
            for name in &r.names {
                if let Ok(i) = super::syscalls::SYSCALLS.binary_search_by(|(n, _)| (*n).cmp(name.as_str())) {
                    let list = by_nr.entry(super::syscalls::SYSCALLS[i].1).or_default();
                    if !list.contains(&r) {
                        list.push(r);
                    }
                }
            }
        }
        let mut blocks = Vec::with_capacity(by_nr.len());
        for (nr, rules) in by_nr {
            let mut block = Vec::new();
            for r in rules {
                block.extend(rule_code(r)?);
            }
            block.push(self.default.ret());
            blocks.push((nr, block));
        }
        let mut p = head();
        for nr in [libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register] {
            deny(&mut p, nr);
        }
        deny_vsock(&mut p);
        p.extend(dispatch(&blocks, self.default.ret()));
        if p.len() > MAX_INSNS {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("seccomp profile compiles to {} instructions, over the kernel's {MAX_INSNS}", p.len())));
        }
        Ok(p)
    }
}

/// A rule's code: each condition jumps past the rest of the rule when it
/// fails; when all hold, the rule's action.
fn rule_code(r: &Rule) -> io::Result<Vec<Insn>> {
    const FAIL: u8 = u8::MAX;
    let mut code = Vec::new();
    for c in &r.conds {
        let lo = OFF_ARG0 + 8 * u32::from(c.index);
        let hi = lo + 4;
        let (vhi, vlo) = ((c.value >> 32) as u32, c.value as u32);
        let cond = match c.op {
            Op::Eq => vec![stmt(LD_W_ABS, hi), jump(JEQ_K, vhi, 0, FAIL), stmt(LD_W_ABS, lo), jump(JEQ_K, vlo, 0, FAIL)],
            Op::Ne => vec![stmt(LD_W_ABS, hi), jump(JEQ_K, vhi, 0, 2), stmt(LD_W_ABS, lo), jump(JEQ_K, vlo, FAIL, 0)],
            Op::MaskedEq => {
                let (dhi, dlo) = ((c.value_two >> 32) as u32, c.value_two as u32);
                vec![stmt(LD_W_ABS, hi), stmt(AND_K, vhi), jump(JEQ_K, dhi, 0, FAIL), stmt(LD_W_ABS, lo), stmt(AND_K, vlo), jump(JEQ_K, dlo, 0, FAIL)]
            }
            Op::Gt => vec![stmt(LD_W_ABS, hi), jump(JGT_K, vhi, 3, 0), jump(JEQ_K, vhi, 0, FAIL), stmt(LD_W_ABS, lo), jump(JGT_K, vlo, 0, FAIL)],
            Op::Ge => vec![stmt(LD_W_ABS, hi), jump(JGT_K, vhi, 3, 0), jump(JEQ_K, vhi, 0, FAIL), stmt(LD_W_ABS, lo), jump(JGE_K, vlo, 0, FAIL)],
            Op::Lt => vec![stmt(LD_W_ABS, hi), jump(JGT_K, vhi, FAIL, 0), jump(JEQ_K, vhi, 0, 2), stmt(LD_W_ABS, lo), jump(JGE_K, vlo, FAIL, 0)],
            Op::Le => vec![stmt(LD_W_ABS, hi), jump(JGT_K, vhi, FAIL, 0), jump(JEQ_K, vhi, 0, 2), stmt(LD_W_ABS, lo), jump(JGT_K, vlo, FAIL, 0)],
        };
        code.extend(cond);
    }
    code.push(r.action.ret());
    // The failure target is the first instruction after the rule.
    let len = code.len();
    for (i, insn) in code.iter_mut().enumerate() {
        for off in [&mut insn.jt, &mut insn.jf] {
            if *off == FAIL {
                *off = u8::try_from(len - i - 1).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "seccomp rule too long"))?;
            }
        }
    }
    Ok(code)
}

/// Finds the block for the loaded syscall number by binary search over
/// `blocks` (sorted by number, each ending in a return); numbers without
/// one get `default`. Long jumps go through `ja`, whose offset has 32 bits.
fn dispatch(blocks: &[(u32, Vec<Insn>)], default: Insn) -> Vec<Insn> {
    if blocks.len() <= 4 {
        let mut out = Vec::new();
        for (nr, block) in blocks {
            out.push(jump(JEQ_K, *nr, 1, 0));
            out.push(stmt(JA, block.len() as u32));
            out.extend_from_slice(block);
        }
        out.push(default);
        return out;
    }
    let (left, right) = blocks.split_at(blocks.len() / 2);
    let (l, r) = (dispatch(left, default), dispatch(right, default));
    let mut out = vec![jump(JGE_K, right[0].0, 0, 1), stmt(JA, l.len() as u32)];
    out.extend(l);
    out.extend(r);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a classic BPF program over one seccomp_data, as the kernel would.
    fn run(p: &[Insn], nr: u32, args: [u64; 6]) -> u32 {
        let mut data = [0u8; 64];
        data[..4].copy_from_slice(&nr.to_le_bytes());
        data[4..8].copy_from_slice(&AUDIT_ARCH.to_le_bytes());
        for (i, a) in args.iter().enumerate() {
            data[16 + 8 * i..24 + 8 * i].copy_from_slice(&a.to_le_bytes());
        }
        let (mut a, mut pc) = (0u32, 0usize);
        loop {
            let i = p[pc];
            pc += 1;
            match i.code {
                LD_W_ABS => a = u32::from_le_bytes(data[i.k as usize..i.k as usize + 4].try_into().unwrap()),
                AND_K => a &= i.k,
                JA => pc += i.k as usize,
                RET_K => return i.k,
                JEQ_K | JGE_K | JGT_K | JSET_K => {
                    let t = match i.code {
                        JEQ_K => a == i.k,
                        JGE_K => a >= i.k,
                        JGT_K => a > i.k,
                        _ => a & i.k != 0,
                    };
                    pc += usize::from(if t { i.jt } else { i.jf });
                }
                other => panic!("opcode {other:#x}"),
            }
        }
    }

    fn profile(lines: &[&str]) -> Profile {
        let mut p = Profile::new("allow").unwrap();
        for l in lines {
            let f: Vec<&str> = l.split('\t').collect();
            p.rule(&f).unwrap();
        }
        p
    }

    fn nr(name: &str) -> u32 {
        super::super::syscalls::SYSCALLS.iter().find(|(n, _)| *n == name).unwrap().1
    }

    #[test]
    fn profiles_compile_to_what_their_rules_say() {
        let p = profile(&[
            "errno=1\t-\t-\tuname,no_such_call",
            "errno=22\t-\t-\tpersonality\t0,eq,291,0",
            "errno=93\t-\t-\tsocket\t1,masked_eq,15,2",
            "errno=75\t-\t-\tgetpriority\t1,ge,100,0",
            "errno=9\t-\t-\tdup3\t0,gt,4294967296,0",
            "errno=8\t-\t-\tclose\t0,lt,3,0\t0,ne,1,0",
            "kill_process\t-\t5.0\tmkdirat",
            "trap\t99.0\t-\tchdir",
        ]);
        let code = p.compile("6.18.58-ctrs").unwrap();
        let errno = |n: u32| RET_ERRNO | n;
        assert_eq!(run(&code, nr("uname"), [0; 6]), errno(1));
        assert_eq!(run(&code, nr("getpid"), [0; 6]), RET_ALLOW);
        assert_eq!(run(&code, nr("personality"), [291, 0, 0, 0, 0, 0]), errno(22));
        assert_eq!(run(&code, nr("personality"), [0xffff_ffff, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(run(&code, nr("personality"), [291 | 1 << 32, 0, 0, 0, 0, 0]), RET_ALLOW, "all 64 bits compare");
        assert_eq!(run(&code, nr("socket"), [2, 2 | 0x80000, 0, 0, 0, 0]), errno(93), "SOCK_DGRAM with SOCK_CLOEXEC");
        assert_eq!(run(&code, nr("socket"), [2, 1, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(run(&code, nr("getpriority"), [0, 100, 0, 0, 0, 0]), errno(75));
        assert_eq!(run(&code, nr("getpriority"), [0, 99, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(run(&code, nr("getpriority"), [0, 1 << 32, 0, 0, 0, 0]), errno(75));
        assert_eq!(run(&code, nr("dup3"), [1 << 33, 0, 0, 0, 0, 0]), errno(9));
        assert_eq!(run(&code, nr("dup3"), [1 << 32, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(run(&code, nr("close"), [2, 0, 0, 0, 0, 0]), errno(8));
        assert_eq!(run(&code, nr("close"), [1, 0, 0, 0, 0, 0]), RET_ALLOW, "both conditions must hold");
        assert_eq!(run(&code, nr("close"), [3, 0, 0, 0, 0, 0]), RET_ALLOW);
        assert_eq!(run(&code, nr("mkdirat"), [0; 6]), RET_ALLOW, "only below kernel 5.0");
        assert_eq!(run(&code, nr("chdir"), [0; 6]), RET_ALLOW, "only from kernel 99.0");
        // The host boundary comes first whatever the profile allows.
        assert_eq!(run(&code, libc::SYS_io_uring_setup as u32, [0; 6]), errno(libc::EPERM as u32));
        assert_eq!(run(&code, libc::SYS_socket as u32, [libc::AF_VSOCK as u64, 1, 0, 0, 0, 0]), errno(libc::EAFNOSUPPORT as u32));
    }

    #[test]
    fn an_allow_list_profile_denies_the_rest_by_binary_search() {
        let mut p = Profile::new("errno=1").unwrap();
        let names: Vec<&str> = super::super::syscalls::SYSCALLS.iter().map(|(n, _)| *n).filter(|n| *n != "uname").collect();
        let joined = names.join(",");
        p.rule(&["allow", "-", "-", &joined]).unwrap();
        let code = p.compile("6.18").unwrap();
        assert!(code.len() < MAX_INSNS, "{}", code.len());
        for (name, n) in super::super::syscalls::SYSCALLS {
            let want = match name {
                "uname" => RET_ERRNO | 1,
                n if n.starts_with("io_uring_") => RET_ERRNO | libc::EPERM as u32,
                _ => RET_ALLOW,
            };
            assert_eq!(run(&code, n, [0; 6]), want, "{name}");
        }
        assert_eq!(run(&code, 9999, [0; 6]), RET_ERRNO | 1, "a number no name has");
    }

    #[test]
    fn malformed_rules_are_refused() {
        let mut p = Profile::new("allow").unwrap();
        for bad in [&["allow", "-", "-", ""][..], &["nope", "-", "-", "uname"], &["allow", "x", "-", "uname"], &["allow", "-", "-", "uname", "6,eq,1,0"], &["allow", "-", "-", "uname", "0,approx,1,0"], &["allow", "-", "-", "../x"]] {
            assert!(p.rule(bad).is_none(), "{bad:?}");
        }
        assert!(Profile::new("errno=x").is_none());
        assert!(p.flag("new_listener").is_none());
    }

    #[test]
    fn capabilities_relax_the_filter() {
        let plain = program(0).len();
        let admin = program(1 << CAP_SYS_ADMIN).len();
        assert!(admin < plain, "SYS_ADMIN allows mounts and namespaces");
        // Every jump lands inside the program.
        for p in [program(0), program(u64::MAX)] {
            for (i, insn) in p.iter().enumerate() {
                if insn.code == JEQ_K || insn.code == JSET_K {
                    assert!(i + 1 + (insn.jt.max(insn.jf) as usize) < p.len());
                }
            }
            assert_eq!(p.last().map(|i| (i.code, i.k)), Some((RET_K, RET_ALLOW)));
        }
    }

    #[test]
    fn vsock_sockets_are_refused_for_everyone() {
        for p in [program(0), program(u64::MAX), boundary()] {
            // socket(AF_VSOCK, …): the number, then arg0, then EAFNOSUPPORT.
            let at = p.iter().position(|i| i.code == JEQ_K && i.k == libc::SYS_socket as u32).expect("a socket rule");
            assert_eq!((p[at + 1].code, p[at + 1].k), (LD_W_ABS, OFF_ARG0));
            assert_eq!((p[at + 2].code, p[at + 2].k, p[at + 2].jf), (JEQ_K, libc::AF_VSOCK as u32, 1));
            assert_eq!((p[at + 3].code, p[at + 3].k), (RET_K, RET_ERRNO | libc::EAFNOSUPPORT as u32));
            // Other sockets fall through with the syscall number reloaded.
            assert_eq!((p[at + 4].code, p[at + 4].k), (LD_W_ABS, OFF_NR));
            assert_eq!(p[at].jf as usize, 4);
        }
    }

    /// The kernel's crypto sockets have had faults that any program could
    /// use. Docker 29.5.2's default profile refuses them whatever the
    /// capabilities; a container without that profile gets them.
    #[test]
    fn crypto_sockets_are_refused_by_the_default_profile() {
        let socket = |p: &[Insn], family: libc::c_int| run(p, libc::SYS_socket as u32, [family as u64, 5, 0, 0, 0, 0]);
        for p in [program(0), program(u64::MAX)] {
            assert_eq!(socket(&p, libc::AF_ALG), RET_ERRNO | libc::EPERM as u32);
            for family in [libc::AF_UNIX, libc::AF_INET6, libc::AF_NETLINK, libc::AF_ALG - 1, libc::AF_ALG + 1, libc::AF_XDP] {
                assert_eq!(socket(&p, family), RET_ALLOW, "{family}");
            }
            assert_eq!(run(&p, libc::SYS_listen as u32, [libc::AF_ALG as u64, 0, 0, 0, 0, 0]), RET_ALLOW, "another call's argument");
        }
        assert_eq!(socket(&boundary(), libc::AF_ALG), RET_ALLOW);
    }

    #[test]
    fn boundary_keeps_only_the_host_boundary() {
        let p = boundary();
        let denies = |nr: libc::c_long| p.windows(2).any(|w| w[0].code == JEQ_K && w[0].k == nr as u32 && w[1].k == RET_ERRNO | libc::EPERM as u32);
        for nr in [libc::SYS_io_uring_setup, libc::SYS_io_uring_enter, libc::SYS_io_uring_register] {
            assert!(denies(nr), "io_uring makes sockets the filter cannot see");
        }
        // Nothing of the default profile: mounts, namespaces, keyrings pass.
        for nr in [libc::SYS_mount, libc::SYS_unshare, libc::SYS_keyctl, libc::SYS_clone3] {
            assert!(!denies(nr), "{nr} filtered");
        }
        assert!(!p.windows(2).any(|w| w[1].k == RET_ERRNO | libc::ENOSYS as u32), "clone3 left alone");
        for (i, insn) in p.iter().enumerate() {
            if insn.code == JEQ_K || insn.code == JSET_K {
                assert!(i + 1 + (insn.jt.max(insn.jf) as usize) < p.len());
            }
        }
        assert_eq!(p.last().map(|i| (i.code, i.k)), Some((RET_K, RET_ALLOW)));
    }
}
