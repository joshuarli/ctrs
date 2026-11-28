use std::ffi::{CString, c_char, c_int, c_uint};
use std::os::unix::ffi::OsStrExt;

unsafe extern "C" {
    fn statx(fd: c_int, path: *const c_char, flags: c_int, mask: c_uint, output: *mut Statx) -> c_int;
}

#[repr(C)]
struct Statx {
    mask: u32,
    block_size: u32,
    attributes: u64,
    links: u32,
    uid: u32,
    gid: u32,
    mode: u16,
    padding: u16,
    inode: u64,
    size: u64,
    rest: [u64; 26],
}

fn main() {
    const AT_FDCWD: c_int = -100;
    const BASIC: c_uint = 0x07ff;
    const BTIME: c_uint = 0x0800;
    let mut args = std::env::args_os().skip(1);
    let mode = args.next().expect("statx mask");
    let input = args.next().expect("input directory");
    let mask = match mode.to_str() {
        Some("basic") => BASIC,
        Some("btime") => BASIC | BTIME,
        _ => panic!("unknown stat mask"),
    };
    assert_eq!(std::mem::size_of::<Statx>(), 256);
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut birth = 0u64;
    for dir in std::fs::read_dir(input).expect("read root") {
        for item in std::fs::read_dir(dir.expect("directory entry").path()).expect("read leaves") {
            let entry = item.expect("file entry");
            let path = CString::new(entry.path().as_os_str().as_bytes()).expect("path");
            let mut stat = std::mem::MaybeUninit::zeroed();
            let result = unsafe { statx(AT_FDCWD, path.as_ptr(), 0, mask, stat.as_mut_ptr()) };
            assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
            let stat = unsafe { stat.assume_init() };
            assert_eq!(stat.mask & BASIC, BASIC);
            assert_eq!(stat.mode & 0xf000, 0x8000);
            files += 1;
            bytes += stat.size;
            birth += u64::from(stat.mask & BTIME != 0);
        }
    }
    println!("{{\"files\":{files},\"bytes\":{bytes},\"birth_times\":{birth}}}");
}
