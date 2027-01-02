//! Explicit transfers between host directories and guest-local Docker volumes.
mod manifest;
mod publish;

use crate::client;
use crate::docker_client::{TarStream, write_file, transport::{Dialer, Request, RequestBody, Transport}};
use manifest::{Entry, Manifest, Record, Side};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LABEL: &str = "io.ctrs.workspace";

pub(crate) enum Transfer<'a> {
    Import { image: &'a str, source: &'a Path },
    /// Sends one side's changes since the last agreed content to the other.
    Sync { image: &'a str, volume: &'a str, directory: &'a Path, to: Side },
    Export { image: &'a str, volume: &'a str, destination: &'a Path },
    Remove { volume: &'a str },
}

fn token() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

fn is_volume(name: &str) -> bool {
    name.strip_prefix("ctrs-ws-").is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(crate) fn parse(args: &[String]) -> io::Result<Transfer<'_>> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["import", image, source] if !image.is_empty() => Ok(Transfer::Import { image, source: Path::new(source) }),
        [op @ ("update" | "apply"), image, volume, directory] if !image.is_empty() && is_volume(volume) => {
            Ok(Transfer::Sync { image, volume, directory: Path::new(directory), to: if op == "update" { Side::Guest } else { Side::Host } })
        }
        ["export", image, volume, destination] if !image.is_empty() && is_volume(volume) => Ok(Transfer::Export { image, volume, destination: Path::new(destination) }),
        ["rm", volume] if is_volume(volume) => Ok(Transfer::Remove { volume }),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "usage: ctrs workspace import IMAGE DIRECTORY | update IMAGE VOLUME DIRECTORY | apply IMAGE VOLUME DIRECTORY | export IMAGE VOLUME NEW.tar | rm VOLUME")),
    }
}

fn api(method: &str, target: &str, body: Option<&Value>) -> io::Result<Value> {
    let response = client::request(method, target, body)?;
    if !response.ok() {
        return Err(io::Error::other(response.error()));
    }
    Ok(response.json())
}

fn verify(volume: &Value, name: &str) -> io::Result<()> {
    if volume["Name"] != name || volume["Driver"] != "local" || volume["Labels"][LABEL] != "1"
        || !matches!(volume.get("Options"), Some(Value::Null)) {
        return Err(io::Error::other("expected a ctrs workspace without local driver options"));
    }
    Ok(())
}

fn verify_mount(container: &Value, name: &str, readonly: bool) -> io::Result<()> {
    let Some([mount]) = container["Mounts"].as_array().map(Vec::as_slice) else {
        return Err(io::Error::other("workspace image must have no additional volume mounts"));
    };
    if mount["Type"] != "volume" || mount["Name"] != name || mount["Destination"] != "/workspace"
        || mount["Driver"] != "local" || mount["RW"] != !readonly {
        return Err(io::Error::other("workspace mount does not match the requested volume and access mode"));
    }
    Ok(())
}

/// Containers in the engine that match one filter; running ones unless `all`.
fn containers(filter: &str, value: &str, all: bool) -> io::Result<Vec<String>> {
    let found = api("GET", &format!("/containers/json?all={}&filters=%7B%22{filter}%22%3A%5B%22{value}%22%5D%7D", u8::from(all)), None)?;
    let ids = found.as_array().ok_or_else(|| io::Error::other("invalid container list"))?;
    Ok(ids.iter().filter_map(|c| c["Id"].as_str().map(str::to_owned)).collect())
}

/// Mounts `volume` in a new container that would run `argv` from `image`,
/// passes its path to `act` and removes it.
fn with_mount<T>(image: &str, volume: &str, readonly: bool, argv: &[&str], act: impl FnOnce(&str) -> io::Result<T>) -> io::Result<T> {
    let users = containers("volume", volume, false)?;
    if !users.is_empty() {
        return Err(io::Error::other(format!("stop the containers using {volume} first: {}", users.join(" "))));
    }
    let spec = json!({
        "Image": image, "Entrypoint": argv, "User": "0", "NetworkDisabled": true,
        "Labels": {(LABEL): volume},
        "HostConfig": {"NetworkMode": "none", "ReadonlyRootfs": true, "Mounts": [{
            "Type": "volume", "Source": volume, "Target": "/workspace",
            "ReadOnly": readonly, "VolumeOptions": {"NoCopy": true}
        }]}
    });
    let created = api("POST", "/containers/create", Some(&spec))?;
    let id = created["Id"].as_str().filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("invalid workspace container ID"))?;
    let container = format!("/containers/{id}");
    let result = (|| {
        verify_mount(&api("GET", &format!("{container}/json"), None)?, volume, readonly)?;
        verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
        act(&container)
    })();
    let cleanup = api("DELETE", &format!("{container}?v=1&force=1"), None);
    if let Err(e) = cleanup {
        return Err(io::Error::other(format!("{}remove workspace container {id}: {e}",
            result.err().map(|e| format!("{e}. ")).unwrap_or_default())));
    }
    result
}

/// What a container that only carries a mount would run; it is never started.
const UNUSED: &[&str] = &["/bin/false"];

fn archive(container: &str, source: Option<&mut TarStream>) -> io::Result<impl Read> {
    let (method, body) = match source {
        Some(reader) => ("PUT", RequestBody::Stream { content_type: "application/x-tar", reader }),
        None => ("GET", RequestBody::Empty),
    };
    let transport = Transport::new(Dialer::Unix(client::socket()?));
    let target = &format!("{container}/archive?path=/workspace");
    let mut response = transport.send(Request { method, target, headers: Vec::new(), body }, Some(Duration::from_secs(120)))
        .map_err(|e| io::Error::other(format!("workspace transfer: {e:?}")))?;
    if response.status != 200 {
        let detail = response.body.read_to_end_limited(8192)?;
        return Err(io::Error::other(format!("workspace transfer HTTP {}: {}", response.status, String::from_utf8_lossy(&detail))));
    }
    Ok(response.body)
}

fn publish(destination: &Path, mut data: impl Read) -> io::Result<()> {
    let tmp = destination.with_file_name(format!(".ctrs-{}.partial", token()?));
    let mut output = File::options().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let result = (|| {
        io::copy(&mut data, &mut output)?;
        output.sync_all()?;
        fs::hard_link(&tmp, destination)
    })();
    let cleanup = fs::remove_file(&tmp);
    result.and(cleanup)
}

fn send(container: &str, mut stream: TarStream) -> io::Result<()> {
    io::copy(&mut archive(container, Some(&mut stream))?, &mut io::sink())?;
    complete(&stream)
}

fn complete(stream: &TarStream) -> io::Result<()> {
    stream.skipped.first().map_or(Ok(()), |problem| Err(io::Error::other(problem.clone())))
}

fn scan_guest(container: &str, keep: impl FnMut(&str) -> io::Result<Option<File>>) -> io::Result<Manifest> {
    let mut body = archive(container, None)?;
    let manifest = manifest::scan(&mut body, "workspace", keep)?;
    // A response cut short fails here instead of reading as removed files.
    io::copy(&mut body, &mut io::sink())?;
    Ok(manifest)
}

fn scan_host(directory: &Path) -> io::Result<Manifest> {
    let mut stream = TarStream::new(directory, b".", Vec::new());
    let manifest = manifest::scan(&mut stream, ".", |_| Ok(None))?;
    complete(&stream)?;
    Ok(manifest)
}

fn require_directory(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() { Ok(()) } else { Err(io::Error::other(format!("{} is not a directory", path.display()))) }
}

/// The host's record of one volume, locked against another transfer.
struct Saved {
    path: PathBuf,
    lock_path: PathBuf,
    _lock: File,
}

impl Saved {
    fn lock(volume: &str) -> io::Result<Saved> {
        let dir = crate::diag::state_dir().ok_or_else(|| io::Error::other("HOME is not set"))?.join("workspaces");
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let lock_path = dir.join(format!("{volume}.lock"));
        let lock = File::options().create(true).truncate(false).write(true).mode(0o600).open(&lock_path)?;
        match lock.try_lock() {
            Ok(()) => Ok(Saved { path: dir.join(format!("{volume}.json")), lock_path, _lock: lock }),
            Err(fs::TryLockError::WouldBlock) => Err(io::Error::other(format!("another transfer of {volume} is running"))),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    fn read(&self) -> io::Result<Record> {
        File::open(&self.path).and_then(Record::read)
            .map_err(|e| io::Error::new(e.kind(), format!("workspace record {}: {e}", self.path.display())))
    }

    fn write(&self, record: &Record) -> io::Result<()> {
        write_file(&self.path, &serde_json::to_vec(record)?, 0o600).map_err(io::Error::other)?;
        File::open(self.path.parent().expect("a record is in a directory"))?.sync_all()
    }

    fn remove(self) -> io::Result<()> {
        let dir = self.path.parent().expect("a record is in a directory");
        let record = self.path.file_name().and_then(|name| name.to_str()).expect("a volume name is UTF-8");
        // A kill while a record was written leaves the file it was staged in.
        let staged = format!(".tmp-{record}");
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(|name| name.starts_with(&staged)) {
                fs::remove_file(entry.path())?;
            }
        }
        for path in [&self.path, &self.lock_path] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }
}

fn import(image: &str, source: &Path) -> io::Result<String> {
    require_directory(source)?;
    let name = format!("ctrs-ws-{}", token()?);
    let saved = Saved::lock(&name)?;
    let result = api("POST", "/volumes/create", Some(&json!({"Name": name, "Labels": {(LABEL): "1"}})))
        .and_then(|created| verify(&created, &name))
        .and_then(|()| with_mount(image, &name, false, UNUSED, |container| {
            send(container, TarStream::new(source, b".", Vec::new()))?;
            // The guest's copy is the base: the host may have changed meanwhile.
            saved.write(&Record::new(scan_guest(container, |_| Ok(None))?))
        }));
    if let Err(e) = result {
        let volume = api("DELETE", &format!("/volumes/{name}"), None);
        if let Err(cleanup) = volume.and(saved.remove()) {
            return Err(io::Error::other(format!("{e}. Failed to remove incomplete {name}: {cleanup}")));
        }
        return Err(e);
    }
    Ok(name)
}

/// Runs `rm` or `rmdir` from `image` on `paths`, in batches an argument list can hold.
fn remove_in_guest(image: &str, volume: &str, command: &[&str], paths: &[String]) -> io::Result<()> {
    let mut rest = paths;
    while !rest.is_empty() {
        let mut bytes = 0;
        let count = rest.iter().take_while(|p| { bytes += p.len() + 1; bytes <= 64 * 1024 }).count().max(1);
        let (batch, later) = rest.split_at(count);
        rest = later;
        let argv: Vec<&str> = command.iter().copied().chain(batch.iter().map(String::as_str)).collect();
        with_mount(image, volume, false, &argv, |container| {
            api("POST", &format!("{container}/start"), None)?;
            let ended = api("POST", &format!("{container}/wait"), None)?;
            if ended["StatusCode"] != 0 {
                return Err(io::Error::other(format!("{} from {image} exited with {}", command[0], ended["StatusCode"])));
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn sync(image: &str, volume: &str, directory: &Path, to: Side) -> io::Result<usize> {
    require_directory(directory)?;
    verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
    let saved = Saved::lock(volume)?;
    let mut record = saved.read()?;
    // The lock makes any transfer container still here an interrupted one's.
    for id in containers("label", &format!("{LABEL}={volume}"), true)? {
        api("DELETE", &format!("/containers/{id}?v=1&force=1"), None)?;
    }
    let host = scan_host(directory)?;
    let guest = with_mount(image, volume, true, UNUSED, |container| scan_guest(container, |_| Ok(None)))?;
    let (from, into) = if to == Side::Host { (&guest, &host) } else { (&host, &guest) };
    // Opened first: it checks leftovers against the interrupted transfer's record.
    let target = if to == Side::Host { Some(publish::Target::open(directory, manifest::stage_name(volume), &record)?) } else { None };
    record.recover(&host, &guest);
    let result = (|| {
        let changes = manifest::plan(&record.base, from, into)?;
        if let Some(target) = &target {
            manifest::refuse_unsafe(&changes, &host)?;
            if !changes.is_empty() {
                let wanted: std::collections::BTreeSet<&str> = changes.values().flatten()
                    .filter_map(|e| match e { Entry::File { sha256, .. } => Some(sha256.as_str()), _ => None }).collect();
                let again = with_mount(image, volume, true, UNUSED, |container| scan_guest(container, |path| match guest.get(path) {
                    Some(Entry::File { sha256, .. }) if wanted.contains(sha256.as_str()) => target.stage(sha256),
                    _ => Ok(None),
                }))?;
                if again != guest {
                    return Err(io::Error::other("the workspace changed during the transfer; stop its writers and try again"));
                }
                record.begin(to, &changes);
                saved.write(&record)?;
                target.publish(&host, &changes)?;
            }
            let mut after = host.clone();
            for (path, value) in &changes {
                manifest::set(&mut after, path, value.clone());
            }
            record.settle(&changes, from, &after);
        } else {
            let after = if changes.is_empty() { guest.clone() } else {
                record.begin(to, &changes);
                saved.write(&record)?;
                match update_guest(image, volume, directory, &guest, &changes) {
                    Ok(after) => after,
                    Err(e) => {
                        // A full disk can leave a cut-short file. No container uses the volume, so what
                        // these paths hold is this transfer's, and the next one may replace it.
                        if let Ok(left) = with_mount(image, volume, true, UNUSED, |container| scan_guest(container, |_| Ok(None))) {
                            record.settle(&changes, from, &left);
                            saved.write(&record).map_err(|save| io::Error::other(format!("{e}. {save}")))?;
                        }
                        return Err(e);
                    }
                }
            };
            record.settle(&changes, from, &after);
        }
        saved.write(&record)?;
        Ok(changes.len())
    })();
    let closed = target.map_or(Ok(()), publish::Target::close);
    match (result, closed) {
        (Err(e), Err(close)) => Err(io::Error::other(format!("{e}. {close}"))),
        (Ok(_), Err(e)) | (Err(e), Ok(())) => Err(e),
        (Ok(count), Ok(())) => Ok(count),
    }
}

/// Sends the host's changes and returns what the guest then holds.
fn update_guest(image: &str, volume: &str, directory: &Path, guest: &Manifest, changes: &manifest::Changes) -> io::Result<Manifest> {
    let removed = |dirs: bool| -> Vec<String> {
        changes.iter().rev().filter(|(path, value)| value.is_none() && matches!(guest.get(*path), Some(Entry::Dir { .. })) == dirs)
            .map(|(path, _)| format!("/workspace/{path}")).collect()
    };
    remove_in_guest(image, volume, &["rm", "-f", "--"], &removed(false))?;
    remove_in_guest(image, volume, &["rmdir", "--"], &removed(true))?;
    with_mount(image, volume, false, UNUSED, |container| {
        let mut stream = TarStream::new(directory, b".", Vec::new());
        stream.only = Some(changes.iter().filter(|(_, value)| value.is_some()).map(|(path, _)| path.clone()).collect());
        send(container, stream)?;
        scan_guest(container, |_| Ok(None))
    })
}

pub(crate) fn run(args: &[String]) -> io::Result<()> {
    match parse(args)? {
        Transfer::Import { image, source } => println!("{}", import(image, source)?),
        Transfer::Sync { image, volume, directory, to } => println!("{}", sync(image, volume, directory, to)?),
        Transfer::Export { image, volume, destination } => {
            verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
            let _saved = Saved::lock(volume)?;
            with_mount(image, volume, true, UNUSED, |container| publish(destination, archive(container, None)?))?;
        }
        Transfer::Remove { volume } => {
            verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
            let saved = Saved::lock(volume)?;
            api("DELETE", &format!("/volumes/{volume}"), None)?;
            saved.remove()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reject_overlapping_mounts_and_unexpected_write_access() {
        let mount = json!({"Type":"volume","Name":"stage","Destination":"/workspace","Driver":"local","RW":false});
        let mut c = json!({"Mounts":[mount]});
        verify_mount(&c, "stage", true).unwrap();
        assert!(verify_mount(&c, "other", true).is_err());
        assert!(verify_mount(&c, "stage", false).is_err());
        c["Mounts"].as_array_mut().unwrap().push(json!({"Destination":"/workspace/nested"}));
        assert!(verify_mount(&c, "stage", true).is_err());
    }

    #[test]
    fn refuse_redirected_volumes_and_invalid_names() {
        let name = format!("ctrs-ws-{}", token().unwrap());
        let mut v = json!({"Name":name,"Driver":"local","Labels":{(LABEL):"1"},"Options":null});
        verify(&v, &name).unwrap();
        v["Options"] = json!({"type":"none","o":"bind","device":"/Users/me"});
        assert!(verify(&v, &name).is_err());
        for bad in ["..", "v?force=1", "ctrs-ws-../x", "/"] {
            assert!(parse(&["export".into(), "image".into(), bad.into(), "out".into()]).is_err());
        }
    }

    #[test]
    fn refuse_overwrites_and_remove_incomplete_exports() {
        let dir = std::env::temp_dir().join(token().unwrap());
        fs::create_dir(&dir).unwrap();
        let dest = dir.join("out.tar");
        publish(&dest, &b"saved"[..]).unwrap();
        assert!(publish(&dest, &b"replace"[..]).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"saved");
        let link = dir.join("link");
        std::os::unix::fs::symlink(&dest, &link).unwrap();
        assert!(publish(&link, &b"overwrite"[..]).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"saved");
        assert!(publish(&dir.join("failed"), File::open(&dir).unwrap()).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        fs::remove_dir_all(dir).unwrap();
    }
}
