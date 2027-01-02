//! Explicit transfers between host directories and guest-local Docker volumes.
use crate::client;
use crate::docker_client::{TarStream, transport::{Dialer, Request, RequestBody, Transport}};
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

const LABEL: &str = "io.ctrs.workspace";

pub(crate) enum Transfer<'a> {
    Import { image: &'a str, source: &'a Path },
    Export { image: &'a str, volume: &'a str, destination: &'a Path },
}

fn token() -> io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_ne_bytes(bytes)))
}

pub(crate) fn parse(args: &[String]) -> io::Result<Transfer<'_>> {
    match args {
        [op, image, dir] if op == "import" && !image.is_empty() => Ok(Transfer::Import { image, source: Path::new(dir) }),
        [op, image, volume, path] if op == "export" && !image.is_empty() && volume.strip_prefix("ctrs-ws-").is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())) =>
            Ok(Transfer::Export { image, volume, destination: Path::new(path) }),
        _ => Err(io::Error::new(io::ErrorKind::InvalidInput, "usage: ctrs workspace import IMAGE DIRECTORY | export IMAGE VOLUME NEW.tar")),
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

fn with_mount(image: &str, volume: &str, readonly: bool, transfer: impl FnOnce(&str) -> io::Result<()>) -> io::Result<()> {
    let spec = json!({
        "Image": image, "Cmd": ["/bin/false"], "NetworkDisabled": true,
        "Labels": {(LABEL): volume},
        "HostConfig": {"NetworkMode": "none", "Mounts": [{
            "Type": "volume", "Source": volume, "Target": "/workspace",
            "ReadOnly": readonly, "VolumeOptions": {"NoCopy": true}
        }]}
    });
    let created = api("POST", "/containers/create", Some(&spec))?;
    let id = created["Id"].as_str().filter(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| io::Error::other("invalid workspace container ID"))?;
    let result = (|| {
        let inspected = api("GET", &format!("/containers/{id}/json"), None)?;
        verify_mount(&inspected, volume, readonly)?;
        verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
        transfer(&format!("/containers/{id}/archive?path=/workspace"))
    })();
    let cleanup = api("DELETE", &format!("/containers/{id}?v=1"), None);
    if let Err(e) = cleanup {
        return Err(io::Error::other(format!("{}remove stopped workspace container {id}: {e}",
            result.err().map(|e| format!("{e}. ")).unwrap_or_default())));
    }
    result
}

fn archive(target: &str, source: Option<&mut TarStream>) -> io::Result<impl Read> {
    let (method, body) = match source {
        Some(reader) => ("PUT", RequestBody::Stream { content_type: "application/x-tar", reader }),
        None => ("GET", RequestBody::Empty),
    };
    let transport = Transport::new(Dialer::Unix(client::socket()?));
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

pub(crate) fn run(args: &[String]) -> io::Result<()> {
    match parse(args)? {
        Transfer::Import { image, source } => {
            if !source.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("expected a source directory"));
            }
            let name = format!("ctrs-ws-{}", token()?);
            let created = api("POST", "/volumes/create", Some(&json!({"Name": name, "Labels": {(LABEL): "1"}})))?;
            verify(&created, &name)?;
            let result = with_mount(image, &name, false, |target| {
                let mut stream = TarStream::new(source, b".", Vec::new());
                io::copy(&mut archive(target, Some(&mut stream))?, &mut io::sink())?;
                if let Some(problem) = stream.skipped.first() {
                    return Err(io::Error::other(problem.clone()));
                }
                Ok(())
            });
            if let Err(e) = result {
                if let Err(cleanup) = api("DELETE", &format!("/volumes/{name}"), None) {
                    return Err(io::Error::other(format!("{e}. Failed to remove incomplete {name}: {cleanup}")));
                }
                return Err(e);
            }
            println!("{name}");
            Ok(())
        }
        Transfer::Export { image, volume, destination } => {
            verify(&api("GET", &format!("/volumes/{volume}"), None)?, volume)?;
            with_mount(image, volume, true, |target| publish(destination, archive(target, None)?))
        }
    }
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
