//! What each side of a workspace holds, and which differences may cross.
use crate::docker_client::{TarKind, TarReader};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read, Write};

/// What a path holds. Only these properties cross between host and guest:
/// owners, times, set-ID bits and extended attributes do not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Entry {
    Dir { mode: u32 },
    File { mode: u32, sha256: String },
    Link { target: String },
    /// A device or pipe: tolerated where it is, never transferred by a change.
    Special,
}

pub(super) type Manifest = BTreeMap<String, Entry>;
/// The value each changed path takes; `None` removes it.
pub(super) type Changes = BTreeMap<String, Option<Entry>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Side {
    Host,
    Guest,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    to: Side,
    changes: Changes,
}

/// The last content both sides agreed on, and a transfer that may have
/// stopped part way.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    version: u32,
    pub(super) base: Manifest,
    pending: Option<Pending>,
}

const VERSION: u32 = 1;

impl Record {
    pub(super) fn new(base: Manifest) -> Record {
        Record { version: VERSION, base, pending: None }
    }

    pub(super) fn read(file: File) -> io::Result<Record> {
        let record: Record = serde_json::from_reader(io::BufReader::new(file))?;
        if record.version != VERSION {
            return Err(io::Error::other(format!("workspace record version {} is not supported", record.version)));
        }
        Ok(record)
    }

    pub(super) fn begin(&mut self, to: Side, changes: &Changes) {
        self.pending = Some(Pending { to, changes: changes.clone() });
    }

    /// Adopts the part of an interrupted transfer that reached its receiver.
    pub(super) fn recover(&mut self, host: &Manifest, guest: &Manifest) {
        let Some(pending) = self.pending.take() else { return };
        let receiver = if pending.to == Side::Host { host } else { guest };
        for (path, value) in pending.changes {
            let reached = receiver.get(&path);
            // A new directory gets its mode last, so it counts with any mode.
            let made = matches!((reached, &value), (Some(Entry::Dir { .. }), Some(Entry::Dir { .. })));
            if reached == value.as_ref() || made {
                set(&mut self.base, &path, reached.cloned());
            }
        }
    }

    /// Adopts what the receiver now holds wherever it was changed or the sides agree.
    pub(super) fn settle(&mut self, changes: &Changes, from: &Manifest, into: &Manifest) {
        let paths: BTreeSet<String> = self.base.keys().chain(from.keys()).chain(into.keys()).cloned().collect();
        for path in paths {
            let now = into.get(&path);
            if changes.contains_key(&path) || from.get(&path) == now {
                set(&mut self.base, &path, now.cloned());
            }
        }
        self.pending = None;
    }

    /// Whether `entry` is the agreed or the pending value of a path that
    /// `is_path` accepts, and so not an edit made since.
    pub(super) fn expects(&self, is_path: impl Fn(&str) -> bool, entry: &Entry) -> bool {
        let pending = self.pending.iter().flat_map(|p| &p.changes).filter_map(|(path, new)| Some((path, new.as_ref()?)));
        self.base.iter().chain(pending).any(|(path, value)| value == entry && is_path(path))
    }
}

pub(super) fn set(manifest: &mut Manifest, path: &str, value: Option<Entry>) {
    match value {
        Some(entry) => manifest.insert(path.to_owned(), entry),
        None => manifest.remove(path),
    };
}

/// An entry's path below the archive's `top` directory; `None` is `top`.
fn relative(name: &[u8], top: &str) -> io::Result<Option<String>> {
    let bad = || io::Error::other(format!("unsupported workspace path {:?}", String::from_utf8_lossy(name)));
    let name = std::str::from_utf8(name).map_err(|_| bad())?;
    let mut parts = name.split('/').filter(|p| !p.is_empty());
    if name.starts_with('/') || name.contains('\0') || parts.next() != Some(top) {
        return Err(bad());
    }
    let parts: Vec<&str> = parts.collect();
    if parts.iter().any(|p| matches!(*p, "." | "..")) {
        return Err(bad());
    }
    Ok((!parts.is_empty()).then(|| parts.join("/")))
}

const STAGE: (&str, &str) = (".ctrs-ws-", ".partial");

pub(super) fn stage_name(volume: &str) -> String {
    format!(".{volume}{}", STAGE.1)
}

fn staged(path: &str) -> bool {
    path.split('/').next().is_some_and(|p| p.starts_with(STAGE.0) && p.ends_with(STAGE.1))
}

pub(super) fn digest(mut data: impl Read, mut copy: Option<File>) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    loop {
        let n = match data.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash.update(&buffer[..n]);
        if let Some(copy) = &mut copy {
            copy.write_all(&buffer[..n])?;
        }
    }
    let mut out = String::with_capacity(64);
    for byte in hash.finalize() {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Reads an archive of `top`. Each regular file `keep` returns a file for is copied there.
pub(super) fn scan(tar: impl Read, top: &str, mut keep: impl FnMut(&str) -> io::Result<Option<File>>) -> io::Result<Manifest> {
    let mut reader = TarReader::new(tar);
    let mut manifest = Manifest::new();
    while let Some(header) = reader.next()? {
        let Some(path) = relative(&header.name, top)? else { continue };
        if staged(&path) {
            continue;
        }
        let mode = header.mode & 0o777;
        let entry = match header.kind {
            TarKind::Dir => Entry::Dir { mode },
            TarKind::Regular => Entry::File { mode, sha256: digest(&mut reader, keep(&path)?)? },
            TarKind::Link => relative(&header.linkname, top)?.and_then(|p| manifest.get(&p).cloned())
                .ok_or_else(|| io::Error::other(format!("{path:?} links to no earlier entry")))?,
            TarKind::Symlink => Entry::Link {
                target: String::from_utf8(header.linkname).map_err(|_| io::Error::other(format!("{path:?} has a target that is not UTF-8")))?,
            },
            TarKind::Char | TarKind::Block | TarKind::Fifo => Entry::Special,
            TarKind::Other(_) => return Err(io::Error::other(format!("{path:?} has an unsupported archive type"))),
        };
        if manifest.insert(path.clone(), entry).is_some() {
            return Err(io::Error::other(format!("{path:?} appears twice in the archive")));
        }
    }
    Ok(manifest)
}

fn refusal(problems: &[String]) -> io::Error {
    let mut text = format!("nothing transferred, {} refused:", problems.len());
    for problem in problems.iter().take(20) {
        let _ = write!(text, "\n  {problem}");
    }
    if problems.len() > 20 {
        let _ = write!(text, "\n  and {} more", problems.len() - 20);
    }
    io::Error::other(text)
}

fn parent(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(parent, _)| parent)
}

/// What `from` changed since `base` and `into` did not. Any path both
/// changed differently refuses the whole transfer.
pub(super) fn plan(base: &Manifest, from: &Manifest, into: &Manifest) -> io::Result<Changes> {
    let mut changes = Changes::new();
    let mut problems = Vec::new();
    for path in base.keys().chain(from.keys()).collect::<BTreeSet<_>>() {
        let (old, new, current) = (base.get(path), from.get(path), into.get(path));
        if new == old || new == current {
            continue;
        }
        if current != old {
            problems.push(format!("{path:?} changed on both sides"));
        } else if matches!((old, new), (Some(Entry::Special), _) | (_, Some(Entry::Special)))
            || matches!((old, new), (Some(a), Some(b)) if matches!(a, Entry::Dir { .. }) != matches!(b, Entry::Dir { .. }))
        {
            problems.push(format!("{path:?} changed to or from a type that cannot be replaced safely"));
        } else {
            changes.insert(path.clone(), new.cloned());
        }
    }
    let after = |path: &str| changes.get(path).map_or_else(|| into.get(path), Option::as_ref);
    for (path, value) in &changes {
        if value.is_some() && parent(path).is_some_and(|p| !matches!(after(p), Some(Entry::Dir { .. }))) {
            problems.push(format!("{path:?} changed but its directory was removed on the other side"));
        }
    }
    for path in into.keys().filter(|p| !changes.contains_key(*p)) {
        if let Some(removed) = parent(path).filter(|p| changes.get(*p) == Some(&None)) {
            problems.push(format!("{removed:?} was removed but the other side has {path:?}"));
        }
    }
    if problems.is_empty() { Ok(changes) } else { Err(refusal(&problems)) }
}

/// A target below the tree whose `..` components all come first, so that
/// only a link the host already had can carry it outside.
fn link_stays_inside(path: &str, target: &str) -> bool {
    let depth = path.matches('/').count();
    let parts: Vec<&str> = target.split('/').collect();
    let up = parts.iter().take_while(|p| **p == "..").count();
    !target.is_empty() && !target.starts_with('/') && up <= depth && !parts[up..].contains(&"..")
}

/// Refuses guest changes that could act on the host beyond the files they name.
pub(super) fn refuse_unsafe(changes: &Changes, host: &Manifest) -> io::Result<()> {
    let mut problems = Vec::new();
    for (path, value) in changes {
        if path.split('/').any(|p| p.eq_ignore_ascii_case(".git")) {
            problems.push(format!("{path:?} is Git's own data, which can run commands on the host"));
        }
        if let Some(Entry::Link { target }) = value
            && !link_stays_inside(path, target)
        {
            problems.push(format!("{path:?} links outside the workspace"));
        }
    }
    // APFS is case-insensitive by default, so two guest names can be one host file.
    if cfg!(target_os = "macos") {
        let mut names: BTreeMap<String, &str> = BTreeMap::new();
        let kept = host.keys().filter(|p| !changes.contains_key(*p));
        for path in kept.chain(changes.iter().filter(|(_, v)| v.is_some()).map(|(p, _)| p)) {
            if let Some(other) = names.insert(path.to_lowercase(), path)
                && (changes.contains_key(path) || changes.contains_key(other))
            {
                problems.push(format!("{path:?} and {other:?} differ only in case"));
            }
        }
    }
    if problems.is_empty() { Ok(()) } else { Err(refusal(&problems)) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_client::TarStream;
    use std::fs;

    fn file(text: &str) -> Entry {
        Entry::File { mode: 0o644, sha256: digest(text.as_bytes(), None).unwrap() }
    }

    fn tree(entries: &[(&str, Entry)]) -> Manifest {
        entries.iter().map(|(p, e)| ((*p).to_owned(), e.clone())).collect()
    }

    const DIR: Entry = Entry::Dir { mode: 0o755 };

    #[test]
    fn only_one_sided_changes_cross() {
        let base = tree(&[("same", file("1")), ("theirs", file("1")), ("ours", file("1")), ("gone", file("1")), ("both", file("1"))]);
        let guest = tree(&[("same", file("1")), ("theirs", file("2")), ("ours", file("1")), ("new", file("3")), ("both", file("4"))]);
        let host = tree(&[("same", file("1")), ("theirs", file("1")), ("ours", file("5")), ("gone", file("1")), ("both", file("4")), ("extra", file("6"))]);
        let changes = plan(&base, &guest, &host).unwrap();
        assert_eq!(changes, Changes::from([("gone".into(), None), ("new".into(), Some(file("3"))), ("theirs".into(), Some(file("2")))]));
    }

    #[test]
    fn edits_deletes_and_directory_changes_on_both_sides_are_refused() {
        let base = tree(&[("d", DIR), ("d/f", file("1"))]);
        let empty = tree(&[("d", DIR)]);
        for (from, into) in [
            (tree(&[("d", DIR), ("d/f", file("2"))]), tree(&[("d", DIR), ("d/f", file("3"))])),
            (tree(&[("d", DIR), ("d/f", file("2"))]), empty.clone()),
            (empty.clone(), tree(&[("d", DIR), ("d/f", file("3"))])),
            // A directory removed on one side and filled on the other.
            (tree(&[]), tree(&[("d", DIR), ("d/f", file("1")), ("d/kept", file("9"))])),
            (tree(&[("d", DIR), ("d/f", file("1")), ("d/new", file("9"))]), tree(&[])),
            (tree(&[("d", file("now a file"))]), base.clone()),
            (tree(&[("d", DIR), ("d/f", Entry::Special)]), base.clone()),
        ] {
            assert!(plan(&base, &from, &into).is_err(), "{from:?} {into:?}");
        }
    }

    #[test]
    fn an_interrupted_transfer_is_not_a_later_conflict() {
        let base = tree(&[("a", file("1")), ("b", file("1"))]);
        let guest = tree(&[("a", file("2")), ("b", file("2"))]);
        let mut record = Record::new(base);
        record.begin(Side::Host, &plan(&record.base, &guest, &record.base).unwrap());
        assert!(record.expects(|p| p == "a", &file("1")) && record.expects(|p| p == "a", &file("2")));
        assert!(!record.expects(|p| p == "a", &file("3")) && !record.expects(|p| p == "c", &file("1")));
        // It stopped after `a`, and the guest then edited `a` again.
        let host = tree(&[("a", file("2")), ("b", file("1"))]);
        let guest = tree(&[("a", file("3")), ("b", file("2"))]);
        record.recover(&host, &guest);
        assert_eq!(record.base, host);
        let changes = plan(&record.base, &guest, &host).unwrap();
        assert_eq!(changes.len(), 2);
        record.settle(&changes, &guest, &guest);
        assert_eq!(record, Record::new(guest));
    }

    #[test]
    fn a_file_cut_short_by_a_failed_update_is_sent_again_and_never_applied() {
        let base = tree(&[("a", file("1")), ("gone", file("1"))]);
        let host = tree(&[("a", file("2")), ("new", file("2"))]);
        let mut record = Record::new(base.clone());
        let changes = plan(&base, &host, &base).unwrap();
        record.begin(Side::Guest, &changes);
        let guest = tree(&[("a", file("cut short"))]);
        record.settle(&changes, &host, &guest);
        let again = Changes::from([("a".into(), Some(file("2"))), ("new".into(), Some(file("2")))]);
        assert_eq!(plan(&record.base, &host, &guest).unwrap(), again);
        assert!(plan(&record.base, &guest, &host).unwrap().is_empty());
    }

    #[test]
    fn guest_names_and_links_cannot_reach_outside() {
        for name in ["/etc/passwd", "workspace/../x", "other/x", "workspace/a/./b", "workspace/a\0b"] {
            assert!(relative(name.as_bytes(), "workspace").is_err(), "{name:?}");
        }
        assert_eq!(relative(b"workspace/a/b/", "workspace").unwrap().as_deref(), Some("a/b"));
        for (path, target, safe) in [
            ("a/b", "../c", true), ("b", "a/c", true), ("b", "../c", false), ("b", "/c", false),
            // `d` may itself be a link to the top.
            ("x/y", "d/../../c", false), ("a/b/c", "../../../d", false),
        ] {
            let changes = Changes::from([(path.to_owned(), Some(Entry::Link { target: target.to_owned() }))]);
            assert_eq!(refuse_unsafe(&changes, &Manifest::new()).is_ok(), safe, "{path} -> {target}");
        }
        let hook = Changes::from([("sub/.GIT/hooks/post-checkout".to_owned(), Some(file("x")))]);
        assert!(refuse_unsafe(&hook, &Manifest::new()).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn names_that_differ_in_case_are_refused_but_a_case_rename_is_not() {
        let host = tree(&[("A", file("1"))]);
        let add = Changes::from([("a".to_owned(), Some(file("2")))]);
        assert!(refuse_unsafe(&add, &host).is_err());
        let rename = Changes::from([("A".to_owned(), None), ("a".to_owned(), Some(file("1")))]);
        refuse_unsafe(&rename, &host).unwrap();
    }

    #[test]
    fn a_selected_stream_carries_only_those_paths_and_links_keep_their_data() {
        let dir = std::env::temp_dir().join(format!("ctrs-manifest-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        fs::create_dir(dir.join(stage_name("ctrs-ws-0"))).unwrap();
        fs::write(dir.join("d/one"), "1").unwrap();
        fs::write(dir.join("two"), "2").unwrap();
        fs::hard_link(dir.join("d/one"), dir.join("z")).unwrap();
        let all = scan(TarStream::new(&dir, b".", Vec::new()), ".", |_| Ok(None)).unwrap();
        assert_eq!(all.keys().collect::<Vec<_>>(), ["d", "d/one", "two", "z"]);
        assert_eq!(all["z"], all["d/one"]);
        let mut some = TarStream::new(&dir, b".", Vec::new());
        some.only = Some(["z".to_owned()].into());
        let some = scan(some, ".", |_| Ok(None)).unwrap();
        assert_eq!(some, Manifest::from([("z".to_owned(), all["z"].clone())]));
        fs::remove_dir_all(dir).unwrap();
    }
}
