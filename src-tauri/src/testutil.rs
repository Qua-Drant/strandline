//! Test helpers: every test works in a throwaway folder under `<repo>/sandbox/.tests`,
//! never in the system temp folder on C:.

use std::collections::HashSet;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

static RECYCLE_BIN_LOCK: Mutex<()> = Mutex::new(());
static RECYCLED_PATHS: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Guard that serializes all test access to the shared OS Recycle Bin both across threads in this
/// process and across child test processes (such as `migrate::tests::crash_child`).
pub struct RecycleBinGuard {
    #[cfg(windows)]
    _file: Option<std::fs::File>,
    _mem: MutexGuard<'static, ()>,
}

fn tests_base() -> PathBuf {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..").join("sandbox").join(".tests");
    std::fs::create_dir_all(&base).expect("create sandbox/.tests");
    // resolve `..` so paths look like real absolute paths (the guard rejects `..`)
    crate::guard::dunce_canonical(&base).expect("canonical sandbox/.tests")
}

/// Serializes test calls that interact with the host OS Recycle Bin so parallel `cargo test`
/// threads and spawned child processes never race on Windows `$Recycle.Bin` initialization,
/// listing, recycling, or restoring. Recovers from a poisoned mutex so a panic in one test never
/// cascades into later tests.
pub fn recycle_bin_lock() -> RecycleBinGuard {
    let mem = RECYCLE_BIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(windows)]
    let file = {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{LockFileEx, LOCKFILE_EXCLUSIVE_LOCK};
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let lock_path = tests_base().join(".recycle-bin.lock");
        let f = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .expect("open sandbox/.tests/.recycle-bin.lock");
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe { LockFileEx(f.as_raw_handle() as _, LOCKFILE_EXCLUSIVE_LOCK, 0, u32::MAX, u32::MAX, &mut ov) };
        assert!(ok != 0, "LockFileEx(.recycle-bin.lock) failed: {}", std::io::Error::last_os_error());
        Some(f)
    };
    RecycleBinGuard {
        #[cfg(windows)]
        _file: file,
        _mem: mem,
    }
}

/// Record a sandbox test path that entered the OS Recycle Bin so its owning [`TestDir`] can purge
/// any un-restored entry when the test ends.
pub fn note_recycled(p: &Path) {
    let mut set = RECYCLED_PATHS.lock().unwrap_or_else(|e| e.into_inner());
    set.insert(p.to_path_buf());
}

/// Mark a previously recycled sandbox test path as restored so [`TestDir`] skips cleanup for it.
pub fn forget_recycled(p: &Path) {
    let mut set = RECYCLED_PATHS.lock().unwrap_or_else(|e| e.into_inner());
    set.retain(|q| !same_path(q, p));
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Throwaway folder under `<repo>/sandbox/.tests` that also purges any un-restored Recycle Bin
/// items originating strictly inside this test folder when dropped.
pub struct TestDir(tempfile::TempDir);

impl TestDir {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Deref for TestDir {
    type Target = tempfile::TempDir;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let root = self.0.path().to_path_buf();
        let has_leftovers = {
            let mut set = RECYCLED_PATHS.lock().unwrap_or_else(|e| e.into_inner());
            let before = set.len();
            set.retain(|p| !crate::paths::is_within(p, &root));
            set.len() < before
        };
        if has_leftovers {
            let _bin = recycle_bin_lock();
            if let Ok(items) = trash::os_limited::list() {
                let mine: Vec<_> = items
                    .into_iter()
                    .filter(|it| crate::paths::is_within(&it.original_path(), &root))
                    .collect();
                if !mine.is_empty() {
                    let _ = trash::os_limited::purge_all(mine);
                }
            }
        }
    }
}

pub fn tmp() -> TestDir {
    let base = tests_base();
    TestDir(tempfile::Builder::new().prefix("t").tempdir_in(base).expect("temp dir in sandbox"))
}

/// File names directly inside `dir`, sorted.
pub fn names(dir: &Path) -> Vec<String> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    /// Extract `(fn_name, body)` for every top-level `pub fn` or `fn` in `code`.
    fn top_level_fns(code: &str) -> Vec<(String, String)> {
        let lines: Vec<&str> = code.lines().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if line.starts_with("pub fn ") || line.starts_with("fn ") {
                let name = line
                    .strip_prefix("pub fn ")
                    .or_else(|| line.strip_prefix("fn "))
                    .and_then(|s| s.split(['(', '<']).next())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mut body = Vec::new();
                let mut k = i;
                while k < lines.len() {
                    body.push(lines[k]);
                    if k > i && lines[k] == "}" {
                        break;
                    }
                    k += 1;
                }
                out.push((name, body.join("\n")));
                i = k + 1;
            } else {
                i += 1;
            }
        }
        out
    }

    /// Deterministic regression guard:
    /// 1. Every OS Recycle Bin call (`trash::`) in the crate lives in `recycle.rs` (or `testutil.rs`
    ///    cleanup), and every function in `recycle.rs` that invokes `trash::` holds
    ///    `crate::testutil::recycle_bin_lock()` under `#[cfg(test)]`.
    /// 2. `migrate::tests::crash_child` aborts synchronously inside the progress callback rather
    ///    than spawning a racing background thread.
    #[test]
    fn every_trash_call_is_serialized_in_tests_and_crash_child_is_synchronous() {
        for (file, src) in [
            ("actions.rs", include_str!("actions.rs")),
            ("catalog.rs", include_str!("catalog.rs")),
            ("commands.rs", include_str!("commands.rs")),
            ("drives.rs", include_str!("drives.rs")),
            ("finder.rs", include_str!("finder.rs")),
            ("guard.rs", include_str!("guard.rs")),
            ("migrate.rs", include_str!("migrate.rs")),
            ("paths.rs", include_str!("paths.rs")),
            ("rules.rs", include_str!("rules.rs")),
            ("sandbox.rs", include_str!("sandbox.rs")),
            ("scan.rs", include_str!("scan.rs")),
            ("store.rs", include_str!("store.rs")),
            ("user_env.rs", include_str!("user_env.rs")),
        ] {
            assert!(
                !src.contains("trash::"),
                "{file} must not call `trash::` directly: route Recycle Bin operations through recycle.rs"
            );
        }

        let recycle_prod = include_str!("recycle.rs")
            .split("#[cfg(test)]\nmod tests")
            .next()
            .expect("recycle.rs non-test section");
        let trash_fns: Vec<(String, String)> = top_level_fns(recycle_prod)
            .into_iter()
            .filter(|(_, body)| body.contains("trash::"))
            .collect();
        assert!(!trash_fns.is_empty(), "expected recycle.rs to call trash::");
        let missing_lock: Vec<String> = trash_fns
            .into_iter()
            .filter(|(_, body)| !body.contains("crate::testutil::recycle_bin_lock()"))
            .map(|(name, _)| name)
            .collect();
        assert!(
            missing_lock.is_empty(),
            "recycle.rs functions calling trash:: must guard calls with #[cfg(test)] crate::testutil::recycle_bin_lock(): {missing_lock:?}"
        );

        let migrate_tests = include_str!("migrate.rs")
            .split("#[cfg(test)]\nmod tests")
            .nth(1)
            .expect("migrate.rs tests");
        let start = migrate_tests.find("fn crash_child()").expect("crash_child");
        let rest = &migrate_tests[start..];
        let end = rest.find("\n    }\n").expect("end of crash_child");
        let crash_child_body = &rest[..end];
        assert!(
            !crash_child_body.contains("thread::spawn"),
            "migrate::tests::crash_child must abort synchronously inside the progress callback, not from a racing background thread"
        );
    }

    #[test]
    fn recycle_bin_lock_serializes_concurrent_threads_and_recovers_from_panic() {
        const THREADS: usize = 6;
        let barrier = Arc::new(Barrier::new(THREADS));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..THREADS)
            .map(|_| {
                let b = Arc::clone(&barrier);
                let act = Arc::clone(&active);
                let max = Arc::clone(&max_active);
                std::thread::spawn(move || {
                    b.wait();
                    let _guard = recycle_bin_lock();
                    let cur = act.fetch_add(1, Ordering::SeqCst) + 1;
                    max.fetch_max(cur, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(10));
                    act.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_active.load(Ordering::SeqCst), 1, "recycle_bin_lock must enforce mutual exclusion");

        // Poisoning the mutex in one panicking test must not poison later tests.
        let panicked = std::thread::spawn(|| {
            let _guard = recycle_bin_lock();
            panic!("simulated test failure while holding recycle_bin_lock");
        })
        .join();
        assert!(panicked.is_err());
        let recovered = recycle_bin_lock();
        drop(recovered);
        RECYCLE_BIN_LOCK.clear_poison();
    }
}
