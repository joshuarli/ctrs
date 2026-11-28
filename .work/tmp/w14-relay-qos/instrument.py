from pathlib import Path

p = Path('.work/wt/w14-relay-qos/crates/ctrs/src/daemon/ports.rs')
s = p.read_text()
needle = 'fn relay(client: TcpStream,'
helper = '''#[cfg(target_os = "macos")]
fn idle_qos_probe(client_port: u16, direction: &'static str, raised: bool) {
    use libc::qos_class_t::{QOS_CLASS_UNSPECIFIED, QOS_CLASS_USER_INITIATED};
    // SAFETY: this changes only the current pthread, with a valid class and relative priority.
    let set = if raised { unsafe { libc::pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0) } } else { 0 };
    let mut observed = QOS_CLASS_UNSPECIFIED;
    let mut relative = 0;
    // SAFETY: both outputs are writable stack values, and pthread_self returns the running thread.
    let get = unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut observed, &mut relative) };
    crate::diag::info!("w14-qos", client_port = client_port, direction = direction,
                     raised = raised, set = set, get = get, observed = observed as u32, relative = relative);
}

#[cfg(target_os = "macos")]
fn idle_qos_active() -> bool {
    std::env::var_os("CTRS_W14_QOS_GATE").is_some_and(|p| std::path::Path::new(&p).is_file())
}

'''
s = s.replace(needle, helper + needle, 1)
start = s.index(needle)
end = s.index('/// How long a Linux host waits', start)
region = s[start:end]
spot = '    if let Some((id, leg)) = take_leg() {'
assert region.count(spot) == 1
region = region.replace(spot, '''    #[cfg(target_os = "macos")]
    let raised = idle_qos_active();
    #[cfg(target_os = "macos")]
    idle_qos_probe(client_port, "down", raised);
''' + spot)
region = region.replace('relay_leg(client, leg, std::fs::File::from(up.fd.try_clone()?), ip, port)', 'relay_leg(client, leg, std::fs::File::from(up.fd.try_clone()?), ip, port, client_port)')
region = region.replace('relay_tcp(client, guest)', 'relay_tcp(client, guest, client_port)')
region = region.replace('mut to_guest: std::fs::File, ip: [u8; 4], port: u16) -> io::Result<()> {', 'mut to_guest: std::fs::File, ip: [u8; 4], port: u16, client_port: u16) -> io::Result<()> {\n    #[cfg(target_os = "macos")]\n    let raised = idle_qos_active();')
region = region.replace('fn relay_tcp(client: TcpStream, guest: TcpStream) -> io::Result<()> {', 'fn relay_tcp(client: TcpStream, guest: TcpStream, client_port: u16) -> io::Result<()> {\n    #[cfg(target_os = "macos")]\n    let raised = idle_qos_active();')
spot = 'let up = std::thread::Builder::new().name("ctrs-conn-up".into()).spawn(move || {'
assert region.count(spot) == 3
region = region.replace(spot, spot + '\n        #[cfg(target_os = "macos")]\n        idle_qos_probe(client_port, "up", raised);')
p.write_text(s[:start] + region + s[end:])
