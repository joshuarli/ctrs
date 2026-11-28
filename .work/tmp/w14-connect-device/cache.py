from pathlib import Path

p = Path("crates/ctrs-vmm/src/apple.rs")
source = p.read_text()
source = source.replace("use std::sync::mpsc::{self, Receiver, Sender};",
                        "use std::sync::{OnceLock, mpsc::{self, Receiver, Sender}};")
anchor = 'Connector { queue: self.queue.clone(), vm: self.inner.as_ref().map(|i| OnQueue(i.0.vm.clone())) }'
assert source.count(anchor) == 1
source = source.replace(anchor, '''Connector {
            queue: self.queue.clone(),
            vm: self.inner.as_ref().map(|i| OnQueue(i.0.vm.clone())),
            device: OnceLock::new(),
        }''')
anchor = '    vm: Option<OnQueue<Retained<VZVirtualMachine>>>,'
assert source.count(anchor) == 1
source = source.replace(anchor, anchor + '''
    device: OnceLock<OnQueue<Retained<VZVirtioSocketDevice>>>,''')
a = source.index("impl Connector {")
b = source.index("impl Drop for Vm", a)
original = source[a:b]
candidate = original.replace("        let vm = OnQueue(&vm.0);", """        let vm = OnQueue(&vm.0);
        let cached = OnQueue(&self.device);""")
candidate = candidate.replace("            let vm = vm;", """            let vm = vm;
            let cached = cached;""")
old = """                let device = vm.0.socketDevices().firstObject();
                let Some(device) = device.and_then(|d| Retained::downcast::<VZVirtioSocketDevice>(d).ok()) else {
                    let _ = tx.try_send(Err("VM has no vsock device".into()));
                    return;
                };"""
new = """                if cached.0.get().is_none() {
                    let device = vm.0.socketDevices().firstObject();
                    let Some(device) = device.and_then(|d| Retained::downcast::<VZVirtioSocketDevice>(d).ok()) else {
                        let _ = tx.try_send(Err("VM has no vsock device".into()));
                        return;
                    };
                    let _ = cached.0.set(OnQueue(device));
                }
                let device = &cached.0.get().expect("socket device initialized on VM queue").0;"""
assert candidate.count(old) == 1
candidate = candidate.replace(old, new)
drop = """impl Drop for Connector {
    fn drop(&mut self) {
        if let Some(device) = self.device.take() {
            self.queue.exec_async(move || drop(device));
        }
    }
}

"""
p.write_text(source[:a] + candidate + drop + source[b:])
