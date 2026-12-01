//! Test helpers: every test works in a throwaway folder under `<repo>/sandbox/.tests`,
//! never in the system temp folder on C:.

use std::path::PathBuf;

pub fn tmp() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("sandbox").join(".tests");
    std::fs::create_dir_all(&base).expect("create sandbox/.tests");
    // resolve `..` so paths look like real absolute paths (the guard rejects `..`)
    let base = crate::guard::dunce_canonical(&base).expect("canonical sandbox/.tests");
    tempfile::Builder::new().prefix("t").tempdir_in(base).expect("temp dir in sandbox")
}

/// File names directly inside `dir`, sorted.
pub fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    v.sort();
    v
}

/// Lock `f` from byte `from` to the end of any file size, through another handle than the copier's.
/// Reads of that range through other handles then fail (ERROR_LOCK_VIOLATION): a real mid-copy I/O
/// error with no hook in the code under test. The lock goes away when `f` is dropped.
#[cfg(windows)]
pub fn lock_from(f: &std::fs::File, from: u64) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY};
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = from as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (from >> 32) as u32;
    let ok = unsafe { LockFileEx(f.as_raw_handle() as _, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, 0, u32::MAX, 0x7fff_ffff, &mut ov) };
    assert!(ok != 0, "LockFileEx failed: {}", std::io::Error::last_os_error());
}
