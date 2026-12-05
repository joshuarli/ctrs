/// Space the guest leaves free on the host volume that holds the data disk.
/// Ext4 counts its journal and lazily initialized inode tables as used, yet
/// the sparse disk takes host space for them only on first write (the 1 TiB
/// template's journal is 1 GiB), and Virtualization.framework fails a write
/// the host cannot store as a virtio-blk I/O error, which aborts the journal.
pub const HEADROOM_BYTES: u64 = 2 << 30;

/// The kernel command-line parameter naming the host directory of the data
/// disk; the kernel hands a parameter it does not know, without a dot in its
/// name, to init as an environment variable.
pub const DIR_PARAMETER: &str = "ctrs_data_disk_dir";
