//! Which engine's records the data on a Linux host belongs to. The
//! containers, layers and volumes are always under one data root, and the
//! engine's records are wherever `CTRS_DATA_DIR` says. An engine has the
//! agent delete what it has no record of, so one with other records would
//! delete everything (CTRS-265).
//!
//! The daemon gives its records directory an id (`engine.id` in it) and
//! tells the agent both. The agent keeps them in `owner` under the data
//! root: the directory on the first line, the id on the last. Written by
//! hand with the directory alone, the file hands the data to other records
//! without deleting any of it.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The daemon's records: their directory and its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Records {
    dir: PathBuf,
    id: String,
}

/// The engine that started this agent.
#[derive(Debug, Clone)]
pub struct Engine {
    records: Records,
    /// Why data without an owner looks like another engine's.
    doubt: Option<String>,
}

impl Engine {
    /// As its daemon gave it; None from one that predates this.
    pub fn from_env() -> Option<Engine> {
        let records = Records { dir: std::env::var_os(ctrs_proto::RECORDS_DIR_ENV)?.into(), id: std::env::var(ctrs_proto::RECORDS_ID_ENV).ok()? };
        Some(Engine { records, doubt: std::env::var(ctrs_proto::RECORDS_DOUBT_ENV).ok() })
    }
}

/// What `owner` says.
#[derive(Debug, PartialEq, Eq)]
enum Owner {
    Nobody,
    Engine(Records),
    /// Handed over by hand: the directory alone.
    Directory(PathBuf),
}

/// How this engine holds the data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Own,
    /// Handed over by hand, so there may be more here than its records say:
    /// nothing is deleted for having no record.
    HandedOver,
}

/// Why the agent does not start: what the user needs to hear of it, in the
/// daemon's answer.
#[derive(Debug)]
pub struct Refusal(String);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refusal {}

/// The refusal in an error of [`check`] or [`take`].
pub fn refusal(e: &io::Error) -> Option<&Refusal> {
    e.get_ref()?.downcast_ref()
}

fn path(root: &Path) -> PathBuf {
    root.join("owner")
}

fn read(root: &Path) -> io::Result<Owner> {
    let text = match std::fs::read(path(root)) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Owner::Nobody),
        Err(e) => return Err(io::Error::new(e.kind(), format!("{}: {e}", path(root).display()))),
    };
    let text = text.strip_suffix(b"\n").unwrap_or(&text);
    // The id is last: a directory's name can hold a newline.
    let (dir, id) = match text.iter().rposition(|b| *b == b'\n') {
        Some(at) if valid_id(&text[at + 1..]) => (&text[..at], Some(&text[at + 1..])),
        _ => (text, None),
    };
    let dir = PathBuf::from(OsString::from_vec(dir.to_vec()));
    if !dir.is_absolute() {
        return Err(io::Error::other(Refusal(format!(
            "{} does not name a directory, so this engine can't tell whose containers, layers and volumes {} holds. Write the data directory of the engine they belong to into it, the path alone",
            path(root).display(),
            root.display()
        ))));
    }
    Ok(match id {
        Some(id) => Owner::Engine(Records { dir, id: String::from_utf8_lossy(id).into_owned() }),
        None => Owner::Directory(dir),
    })
}

fn valid_id(id: &[u8]) -> bool {
    id.len() == 32 && id.iter().all(u8::is_ascii_hexdigit)
}

/// Refuses an engine whose records are not the ones the data under `root`
/// belongs to. Changes nothing, so it can run before the data root's lock
/// is waited for, and whoever holds it stopped.
pub fn check(root: &Path, engine: Option<&Engine>) -> io::Result<Hold> {
    let owner = read(root)?;
    let doubt = engine.and_then(|e| e.doubt.as_deref());
    let engine = engine.map(|e| &e.records);
    let dir = match (&owner, engine) {
        (Owner::Nobody, Some(engine)) if holds_data(root)? => return unowned(root, engine, doubt),
        (Owner::Nobody, _) => return Ok(Hold::Own),
        // Its directory may have moved. Were it copied, both would have the
        // id, and the one the data was last used from has it.
        (Owner::Engine(owner), Some(e)) if owner.id == e.id && !copied(&owner.dir, e) => return Ok(Hold::Own),
        (Owner::Directory(dir), Some(e)) if same_dir(dir, &e.dir) => return Ok(Hold::HandedOver),
        (Owner::Engine(Records { dir, .. }) | Owner::Directory(dir), _) => dir,
    };
    let root_dir = root.display();
    let Some(engine) = engine else {
        return Err(io::Error::other(Refusal(format!(
            "{root_dir} holds the containers, layers and volumes of the engine with its records in {}, and this one did not say where its records are: it is older than its agent. Restart it",
            dir.display()
        ))));
    };
    let who = if same_dir(dir, &engine.dir) {
        format!(
            "{root_dir} holds the containers, layers and volumes of an engine whose records were in {}, and the records there now are others: that directory was emptied or replaced, or its disk is not mounted",
            dir.display()
        )
    } else {
        format!(
            "{root_dir} holds the containers, layers and volumes of the engine with its records in {}, and this engine's are in {}. To use them, start it with CTRS_DATA_DIR={}",
            dir.display(),
            engine.dir.display(),
            quoted(dir)
        )
    };
    Err(refused(root, engine, &who, "restored from a backup, say"))
}

/// Data that no engine is recorded for, from before this was kept: the first
/// engine's to take, unless its records say that it is another's.
fn unowned(root: &Path, engine: &Records, doubt: Option<&str>) -> io::Result<Hold> {
    let (root_dir, dir) = (root.display(), engine.dir.display());
    let use_it = "To use them, start it with the CTRS_DATA_DIR of that engine: /root/.local/share/ctrs/data for one that ran as `sudo ctrs daemon`, /var/lib/ctrs/engine for the OpenRC service, unless it was set";
    let (who, but) = match doubt {
        None => return Ok(Hold::Own),
        Some(ctrs_proto::DOUBT_UNMATCHED) => (
            format!("{root_dir} holds containers that this engine's records in {dir} do not have, and none of those they do, so they look like another engine's. {use_it}"),
            "another engine deleted this one's before, say",
        ),
        Some(_) => (
            format!("{root_dir} holds containers, layers or volumes, and this engine never ran with its records in {dir}, so they look like another engine's. {use_it}"),
            "what was there before was deleted, say",
        ),
    };
    Err(refused(root, engine, &who, but))
}

/// The refusal of `engine`, with the way for it to have the data all the same.
fn refused(root: &Path, engine: &Records, who: &str, but: &str) -> io::Error {
    io::Error::other(Refusal(format!(
        "{who}. If they do belong to the records in {} ({but}), hand them over with: echo {} > {}. That deletes nothing",
        engine.dir.display(),
        quoted(&engine.dir),
        path(root).display()
    )))
}

/// Whether there is a container, a layer or a volume. Names with a dot are
/// the agent's own: a lock, and what an unpack cut short left.
fn holds_data(root: &Path) -> io::Result<bool> {
    for of in ["containers", "layers", "volumes"] {
        match std::fs::read_dir(root.join(of)) {
            Ok(mut entries) => {
                if entries.any(|e| e.is_ok_and(|e| !e.file_name().as_bytes().starts_with(b"."))) {
                    return Ok(true);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(false)
}

/// [`check`], under the data root's lock, and records this engine as the
/// owner of data that has none, or whose records moved.
pub fn take(root: &Path, engine: Option<&Engine>) -> io::Result<Hold> {
    let hold = check(root, engine)?;
    if let (Hold::Own, Some(Engine { records, .. })) = (hold, engine)
        && read(root)? != Owner::Engine(records.clone())
    {
        write(root, records)?;
    }
    Ok(hold)
}

/// Whole or not at all: a cut-short file would refuse the owner too.
fn write(root: &Path, engine: &Records) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = root.join("owner.tmp");
    let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
    file.write_all(engine.dir.as_os_str().as_bytes())?;
    file.write_all(format!("\n{}\n", engine.id).as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path(root))?;
    std::fs::File::open(root)?.sync_all()
}

/// Whether the directory `was` still holds the records that `engine` has
/// elsewhere.
fn copied(was: &Path, engine: &Records) -> bool {
    !same_dir(was, &engine.dir) && std::fs::read(was.join(ctrs_proto::RECORDS_ID_FILE)).is_ok_and(|id| id.trim_ascii() == engine.id.as_bytes())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let inode = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    a == b || inode(a).is_some_and(|a| inode(b) == Some(a))
}

/// `dir` as a shell takes it.
fn quoted(dir: &Path) -> String {
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"/._-+:@".contains(b);
    let text = dir.as_os_str();
    if text.as_bytes().iter().all(plain) {
        return text.to_string_lossy().into_owned();
    }
    format!("'{}'", OsStr::to_string_lossy(text).replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A data root, and a function that makes the records directory `name`
    /// with an id made of `id`.
    fn scratch(name: &str) -> (PathBuf, impl Fn(&str, char) -> Records) {
        let dir = std::env::temp_dir().join(format!("ctrs-owner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        (root, move |name, id| {
            let engine = Records { dir: dir.join(name), id: id.to_string().repeat(32) };
            std::fs::create_dir_all(&engine.dir).unwrap();
            std::fs::write(engine.dir.join(ctrs_proto::RECORDS_ID_FILE), format!("{}\n", engine.id)).unwrap();
            engine
        })
    }

    fn doubted(records: &Records, doubt: Option<&str>) -> Engine {
        Engine { records: records.clone(), doubt: doubt.map(str::to_owned) }
    }

    fn check(root: &Path, engine: Option<&Records>) -> io::Result<Hold> {
        super::check(root, engine.map(|r| doubted(r, None)).as_ref())
    }

    fn take(root: &Path, engine: Option<&Records>) -> io::Result<Hold> {
        super::take(root, engine.map(|r| doubted(r, None)).as_ref())
    }

    fn refused(root: &Path, engine: Option<&Records>) -> String {
        let e = take(root, engine).unwrap_err();
        refusal(&e).unwrap_or_else(|| panic!("not a refusal: {e}")).to_string()
    }

    #[test]
    fn the_first_engine_owns_the_data_and_others_are_refused() {
        let (root, records) = scratch("first");
        let (a, b) = (records("a", 'a'), records("b's", 'b'));
        assert_eq!(check(&root, Some(&a)).unwrap(), Hold::Own);
        assert_eq!(read(&root).unwrap(), Owner::Nobody, "a check records nothing");
        for _ in 0..2 {
            assert_eq!(take(&root, Some(&a)).unwrap(), Hold::Own);
            assert_eq!(read(&root).unwrap(), Owner::Engine(a.clone()));
        }
        let why = refused(&root, Some(&b));
        assert!(why.contains(&format!("records in {}, and this engine's are in {}. To use them, start it with CTRS_DATA_DIR={}.", a.dir.display(), b.dir.display(), a.dir.display())), "{why}");
        assert!(why.contains(&format!("echo '{}' > {}", b.dir.display().to_string().replace('\'', r"'\''"), root.join("owner").display())), "{why}");
        assert_eq!(read(&root).unwrap(), Owner::Engine(a), "a refusal changes nothing");
    }

    /// An engine from before this says nothing of its records: it goes on
    /// with data that has no owner, and leaves it without one.
    #[test]
    fn an_engine_that_names_no_records_takes_only_data_without_an_owner() {
        let (root, records) = scratch("older");
        assert_eq!(take(&root, None).unwrap(), Hold::Own);
        assert_eq!(read(&root).unwrap(), Owner::Nobody);
        take(&root, Some(&records("a", 'a'))).unwrap();
        assert!(refused(&root, None).contains("it is older than its agent"));
    }

    #[test]
    fn moved_records_keep_the_data_and_copied_ones_do_not_share_it() {
        let (root, records) = scratch("moved");
        let a = records("a", 'a');
        take(&root, Some(&a)).unwrap();
        let copy = records("copy", 'a');
        assert!(refused(&root, Some(&copy)).contains(&*a.dir.to_string_lossy()));
        std::fs::remove_dir_all(&a.dir).unwrap();
        assert_eq!(take(&root, Some(&copy)).unwrap(), Hold::Own, "the first is gone: it moved");
        assert_eq!(read(&root).unwrap(), Owner::Engine(copy));
        assert!(refused(&root, Some(&records("a", 'a'))).contains("copy"), "and its old place is the copy now");
    }

    /// The same directory with another id: emptied, or a disk that is not
    /// mounted there.
    #[test]
    fn other_records_in_the_same_place_are_refused_until_handed_the_data() {
        let (root, records) = scratch("replaced");
        let a = records("a", 'a');
        take(&root, Some(&a)).unwrap();
        let replaced = records("a", 'b');
        let why = refused(&root, Some(&replaced));
        assert!(why.contains("the records there now are others") && !why.contains("CTRS_DATA_DIR"), "{why}");

        // What the message says to do, for as long as the file stays so.
        std::fs::write(root.join("owner"), format!("{}\n", a.dir.display())).unwrap();
        for _ in 0..2 {
            assert_eq!(take(&root, Some(&replaced)).unwrap(), Hold::HandedOver);
        }
        assert!(refused(&root, Some(&records("b", 'c'))).contains(&*a.dir.to_string_lossy()));
        std::fs::remove_file(root.join("owner")).unwrap();
        assert_eq!(take(&root, Some(&replaced)).unwrap(), Hold::Own);
        assert_eq!(read(&root).unwrap(), Owner::Engine(replaced));
    }

    /// Data from before owners were kept, and an engine whose records say
    /// that it is another's: refused until handed over, and only while there
    /// is data.
    #[test]
    fn a_doubt_refuses_data_without_an_owner() {
        let (root, records) = scratch("doubt");
        let a = records("a", 'a');
        for (doubt, says) in [(ctrs_proto::DOUBT_NEW, "never ran with its records in"), (ctrs_proto::DOUBT_UNMATCHED, "do not have, and none of those they do")] {
            let engine = doubted(&a, Some(doubt));
            for data in ["containers/c", "layers/l", "volumes/v"] {
                std::fs::create_dir_all(root.join(data)).unwrap();
                let why = super::take(&root, Some(&engine)).unwrap_err().to_string();
                assert!(why.contains(says) && why.contains(&format!("echo {} > {}. That deletes nothing", a.dir.display(), root.join("owner").display())), "{why}");
                assert_eq!(read(&root).unwrap(), Owner::Nobody);
                assert_eq!(take(&root, Some(&a)).unwrap(), Hold::Own, "without a doubt it is the engine's, as before");
                assert_eq!(super::take(&root, Some(&engine)).unwrap(), Hold::Own, "and a doubt is no matter once it is");
                std::fs::remove_file(root.join("owner")).unwrap();
                std::fs::remove_dir(root.join(data)).unwrap();
            }
            std::fs::write(root.join("layers/.lock"), "").unwrap();
            assert_eq!(super::check(&root, Some(&engine)).unwrap(), Hold::Own, "nothing there");
            std::fs::create_dir(root.join("volumes/v")).unwrap();
            std::fs::write(root.join("owner"), format!("{}\n", a.dir.display())).unwrap();
            assert_eq!(super::take(&root, Some(&engine)).unwrap(), Hold::HandedOver);
            std::fs::remove_file(root.join("owner")).unwrap();
            std::fs::remove_dir(root.join("volumes/v")).unwrap();
        }
    }

    #[test]
    fn a_file_that_names_nobody_refuses_everybody() {
        let (root, records) = scratch("damaged");
        for text in ["", "\n", "relative/dir\n"] {
            std::fs::write(root.join("owner"), text).unwrap();
            assert!(refused(&root, Some(&records("a", 'a'))).contains("does not name a directory"), "{text:?}");
        }
    }

    #[test]
    fn any_directory_name_survives_the_file() {
        let (root, records) = scratch("names");
        for name in ["with space", "new\nline", "0123456789abcdef0123456789abcdef"] {
            let engine = records(name, 'a');
            write(&root, &engine).unwrap();
            assert_eq!(read(&root).unwrap(), Owner::Engine(engine), "{name:?}");
        }
    }
}
