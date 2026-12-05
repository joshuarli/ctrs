use std::io::{self, Read, Seek, SeekFrom};

#[derive(Debug, PartialEq)]
pub struct Geometry {
    pub block_bytes: u64,
    pub cluster_bytes: u64,
    pub filesystem_bytes: u64,
}

#[derive(Debug, PartialEq)]
pub struct ErrorRecord {
    pub unix_secs: u64,
    pub function: String,
    pub code: u8,
}

#[derive(Debug, PartialEq)]
pub struct RecordedErrors {
    pub count: u32,
    pub first: Option<ErrorRecord>,
    pub last: Option<ErrorRecord>,
}

const ERROR_FS: u16 = 0x0002;
const RO_COMPAT_BIGALLOC: u32 = 0x0200;

fn superblock(reader: &mut (impl Read + Seek)) -> io::Result<[u8; 1024]> {
    let mut bytes = [0u8; 1024];
    reader.seek(SeekFrom::Start(1024))?;
    reader.read_exact(&mut bytes)?;
    if u16::from_le_bytes(bytes[0x38..0x3a].try_into().unwrap()) != 0xef53 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "data disk is not ext4"));
    }
    Ok(bytes)
}

/// Read fixed ext4 geometry fields; mounting remains the filesystem validator.
/// Field offsets and little-endian encoding follow the Linux ext4 superblock ABI.
pub fn geometry(reader: &mut (impl Read + Seek)) -> io::Result<Geometry> {
    let bytes = superblock(reader)?;
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let log = word(0x18);
    let cluster_log = if word(0x64) & RO_COMPAT_BIGALLOC != 0 { word(0x1c) } else { log };
    if log > 6 || cluster_log > 29 || cluster_log < log {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported ext4 block size"));
    }
    let block_bytes = 1024u64 << log;
    let blocks = u64::from(word(4)) | if word(0x60) & 0x80 != 0 { u64::from(word(0x150)) << 32 } else { 0 };
    let filesystem_bytes = blocks.checked_mul(block_bytes).filter(|n| *n >= 2048)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid ext4 block count"))?;
    Ok(Geometry { block_bytes, cluster_bytes: 1024u64 << cluster_log, filesystem_bytes })
}

/// The errors the kernel records in the superblock (`s_state`'s error bit
/// and the `s_*_error_*` fields); only e2fsck clears them. None when the
/// filesystem records none.
pub fn recorded_errors(reader: &mut (impl Read + Seek)) -> io::Result<Option<RecordedErrors>> {
    let bytes = superblock(reader)?;
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let state = u16::from_le_bytes(bytes[0x3a..0x3c].try_into().unwrap());
    let count = word(0x194);
    if state & ERROR_FS == 0 && count == 0 {
        return Ok(None);
    }
    let record = |time: usize, time_hi: usize, function: usize, code: usize| {
        let unix_secs = u64::from(word(time)) | u64::from(bytes[time_hi]) << 32;
        let name = &bytes[function..function + 32];
        let function = String::from_utf8_lossy(&name[..name.iter().position(|b| *b == 0).unwrap_or(32)]).into_owned();
        (unix_secs != 0 || !function.is_empty()).then_some(ErrorRecord { unix_secs, function, code: bytes[code] })
    };
    Ok(Some(RecordedErrors { count, first: record(0x198, 0x278, 0x1a8, 0x27a), last: record(0x1cc, 0x279, 0x1e0, 0x27b) }))
}

/// The kernel's `EXT4_ERR_*` codes, as it stores them in the superblock.
pub fn error_code_name(code: u8) -> &'static str {
    match code {
        2 => "EIO",
        3 => "ENOMEM",
        4 => "EFSBADCRC",
        5 => "EFSCORRUPTED",
        6 => "ENOSPC",
        7 => "ENOKEY",
        8 => "EROFS",
        9 => "EFBIG",
        10 => "EEXIST",
        11 => "ERANGE",
        12 => "EOVERFLOW",
        13 => "EBUSY",
        14 => "ENOTDIR",
        15 => "ENOTEMPTY",
        16 => "ESHUTDOWN",
        17 => "EFAULT",
        _ => "unknown error",
    }
}

impl RecordedErrors {
    pub fn summary(&self) -> String {
        let count = match self.count {
            0 => "an error".to_owned(),
            1 => "1 error".to_owned(),
            n => format!("{n} errors"),
        };
        match &self.last {
            Some(last) if !last.function.is_empty() => format!("{count}, the last in {} ({})", last.function, error_code_name(last.code)),
            _ => count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn image(blocks: u64, log: u32, wide: bool) -> Cursor<Vec<u8>> {
        let mut bytes = vec![0; 2048];
        let sb = &mut bytes[1024..];
        sb[0x38..0x3a].copy_from_slice(&0xef53u16.to_le_bytes());
        sb[4..8].copy_from_slice(&(blocks as u32).to_le_bytes());
        sb[0x150..0x154].copy_from_slice(&((blocks >> 32) as u32).to_le_bytes());
        sb[0x18..0x1c].copy_from_slice(&log.to_le_bytes());
        sb[0x60..0x64].copy_from_slice(&(if wide { 0x80u32 } else { 0 }).to_le_bytes());
        Cursor::new(bytes)
    }

    /// The superblock the guest kernel wrote after Virtualization.framework
    /// failed its writes on a full host volume and ext4 aborted its journal.
    const AFTER_JOURNAL_ABORT: &[u8; 1024] = include_bytes!("testdata/journal-abort.sb");
    /// The same filesystem after `e2fsck -f -y`.
    const AFTER_REPAIR: &[u8; 1024] = include_bytes!("testdata/repaired.sb");

    fn disk(superblock: &[u8; 1024]) -> Cursor<Vec<u8>> {
        let mut bytes = vec![0; 2048];
        bytes[1024..].copy_from_slice(superblock);
        Cursor::new(bytes)
    }

    #[test]
    fn ext4_geometry_uses_feature_gated_high_count_and_block_units() {
        assert_eq!(geometry(&mut image(1 << 18, 2, true)).unwrap(), Geometry { block_bytes: 4096, cluster_bytes: 4096, filesystem_bytes: 1 << 30 });
        assert_eq!(geometry(&mut image((1 << 32) + 2, 0, true)).unwrap().filesystem_bytes, ((1 << 32) + 2) * 1024);
        assert_eq!(geometry(&mut image((1 << 32) + 2, 0, false)).unwrap().filesystem_bytes, 2048);
        assert_eq!(geometry(&mut disk(AFTER_JOURNAL_ABORT)).unwrap(), Geometry { block_bytes: 4096, cluster_bytes: 4096, filesystem_bytes: 1 << 40 });
    }

    #[test]
    fn clusters_are_blocks_unless_the_filesystem_has_bigalloc() {
        let bigalloc = |cluster_log: u32| {
            let mut image = image(1 << 18, 2, false);
            let sb = &mut image.get_mut()[1024..];
            sb[0x1c..0x20].copy_from_slice(&cluster_log.to_le_bytes());
            sb[0x64..0x68].copy_from_slice(&RO_COMPAT_BIGALLOC.to_le_bytes());
            image
        };
        assert_eq!(geometry(&mut bigalloc(6)).unwrap().cluster_bytes, 65536);
        assert!(geometry(&mut bigalloc(1)).is_err());
        let mut stale_cluster_field = image(1 << 18, 2, false);
        stale_cluster_field.get_mut()[1024 + 0x1c] = 6;
        assert_eq!(geometry(&mut stale_cluster_field).unwrap().cluster_bytes, 4096);
    }

    #[test]
    fn ext4_geometry_rejects_missing_magic_short_reads_and_overflow() {
        assert!(geometry(&mut Cursor::new(vec![0; 2048])).is_err());
        assert!(geometry(&mut Cursor::new(vec![0; 1800])).is_err());
        assert!(geometry(&mut image(0, 2, true)).is_err());
        assert!(geometry(&mut image(1, 7, true)).is_err());
        assert!(geometry(&mut image(u64::MAX, 6, true)).is_err());
    }

    #[test]
    fn a_journal_abort_is_read_back_from_the_superblock_until_e2fsck_clears_it() {
        let recorded = recorded_errors(&mut disk(AFTER_JOURNAL_ABORT)).unwrap().expect("errors recorded");
        assert_eq!(recorded.count, 4);
        assert_eq!(recorded.first, Some(ErrorRecord { unix_secs: 1_796_481_466, function: "ext4_reserve_inode_write".into(), code: 8 }));
        assert_eq!(recorded.last, Some(ErrorRecord { unix_secs: 1_796_481_466, function: "ext4_journal_check_start".into(), code: 2 }));
        assert_eq!(recorded.summary(), "4 errors, the last in ext4_journal_check_start (EIO)");
        assert_eq!(recorded_errors(&mut disk(AFTER_REPAIR)).unwrap(), None);
    }

    #[test]
    fn the_error_state_alone_counts_as_recorded_errors() {
        let mut sb = *AFTER_REPAIR;
        sb[0x3a] |= ERROR_FS as u8;
        let recorded = recorded_errors(&mut disk(&sb)).unwrap().expect("the error state is set");
        assert_eq!(recorded, RecordedErrors { count: 0, first: None, last: None });
        assert_eq!(recorded.summary(), "an error");
        assert!(recorded_errors(&mut Cursor::new(vec![0; 2048])).is_err());
    }
}
