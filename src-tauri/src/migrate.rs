//! Verified folder migration with resume.
//!
//! 1. guard both ends, refuse links, check the target volume has room
//! 2. copy file by file in chunks; hash the source while reading (BLAKE3), write to a temporary
//!    file of its own (`1.part`, `2.part`… in the migration's own folder for them, beside the
//!    target and named in the journal — never an existing file; the next run clears what a hard
//!    kill left there and nothing else), fsync, read the copy back and compare hashes, check the source's size and modification
//!    time did not change while it was read, then rename into place and record the file in a journal
//!    next to the target — an interrupted run resumes from the journal, but trusts an entry only
//!    if both the source and the copy still hash to the recorded value. The journal is replaced
//!    atomically (written to a temporary file of its own, fsynced, renamed over the old one), and
//!    its keys must be plain relative paths (`RelKey`): a journal that is cut short, not JSON, or
//!    names anything else is treated as damaged and never turned into paths
//! 3. optionally re-read every copied file once more
//! 4. record the switch in the journal, rename the source to `<name>.strandline-old`, re-hash every file in it while it is locked
//!    against writers and compare with the copy (nothing added, nothing missing), create a
//!    directory junction at the old path pointing to the new folder, and check the data is
//!    reachable through it
//! 5. move the backup to the Recycle Bin. If the bin refuses it (too large, set to delete at once,
//!    protected, a file in use), stop and put the original back: a folder left on disk can still
//!    be written through its path after any check, so it cannot be shown to match the copy. Then
//!    re-hash it once more where it now lies: Windows cannot move a folder while any file in it is
//!    open, so a file that reached the bin can no longer be written by path or by an old handle,
//!    and anything written through the backup path after step 4 shows up here
//!
//! A failed check in step 4 or 5 puts the original back (out of the bin, junction removed, old
//! name restored). If that fails too, the error says exactly where the original is.
//!
//! A hard kill or power cut during step 4 or 5 is put right by `recover` (the next run starts with
//! it, and the app runs it at start-up for a migration that was under way): the original comes back
//! to its path. A source that holds far fewer files than the journal recorded is never resumed, so
//! the verified copies of the files it lacks are never sent to the Recycle Bin.
//!
//! The source is never deleted before the copy is verified, and nothing is ever deleted
//! permanently: at worst a complete, verified copy exists in both places.

use crate::guard;
use crate::paths::is_within;
use crate::recycle;
use crate::sandbox::Roots;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const CHUNK: usize = 4 << 20;

pub struct Job {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub link: bool,
    pub verify: bool,
    /// process names that must not be running (lower-case, e.g. "ollama.exe")
    pub apps: Vec<String>,
    pub app_label: String,
}

pub struct Control {
    pub paused: AtomicBool,
    pub cancel: AtomicBool,
}

impl Default for Control {
    fn default() -> Self {
        Control { paused: AtomicBool::new(false), cancel: AtomicBool::new(false) }
    }
}

#[derive(Debug, PartialEq)]
pub enum Event {
    Progress(f64),
    /// paused at pct, with the reason
    Paused(f64, String),
    Done(Finish),
}

#[derive(Debug, PartialEq)]
pub struct Finish {
    pub bytes: u64,
    /// Always `None` now: a migration whose backup the Recycle Bin refuses puts the original back
    /// and fails instead of keeping the backup on disk. The field stays so existing callers and
    /// the result's shape keep working.
    pub kept_backup: Option<PathBuf>,
    /// backup path that went to the Recycle Bin (for undo)
    pub recycled_backup: Option<PathBuf>,
    pub linked: bool,
    /// `.part` files an interrupted `0.1.2` run may have left in the target, moved aside (never
    /// deleted, never recycled: the old journal cannot prove they were its own) to this folder
    /// beside the target, and how many
    pub set_aside: Option<(PathBuf, usize)>,
}

/// What a migration does to the outside world once its content is proven (the user environment
/// variable for Ollama), and how to take it back.
pub struct Commit<'a> {
    /// right after the content check of the backup in the Recycle Bin passes (99.9%), before the
    /// journal is removed; an error rolls the migration back
    pub apply: &'a dyn Fn() -> Result<(), String>,
    /// takes back what `apply` did when the migration is rolled back after it
    pub revert: &'a dyn Fn() -> Result<(), String>,
    /// told the number of this migration's set-aside folder (`.part` files of a `0.1.2` run) as soon
    /// as it is known, well before the journal that records it is removed, so a caller can keep it
    /// for a migration whose journal is gone (scenario F, `set_aside_at`); an error stops the run
    pub aside: &'a dyn Fn(u32) -> Result<(), String>,
}

/// Environment probes, injectable for tests.
pub struct Probes<'a> {
    pub free_bytes: &'a (dyn Fn(&Path) -> u64 + Sync),
    pub running: &'a (dyn Fn(&[String]) -> bool + Sync),
}

mod key {
    use serde::{Deserialize, Deserializer, Serialize};
    use std::fmt;
    use std::path::{Component, Path, PathBuf};

    /// A file's path relative to the folder being migrated, as the journal records it: one or more
    /// plain names (`Component::Normal`) and nothing else — no `..`, `.`, root, drive or `\\?\`
    /// prefix, no empty key. The field is private to this module, so every `RelKey` went through
    /// `parse` (also when read from the journal), and `under` is the only way to make a path of one.
    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
    #[serde(transparent)]
    pub struct RelKey(String);

    impl RelKey {
        pub fn parse(s: &str) -> Result<RelKey, String> {
            // Windows drops trailing dots and spaces from a name (`.. ` would mean `..`), and `:`
            // names a drive or a stream: refuse them, no file the walk finds can have them anyway
            let plain = |c: Component| matches!(c, Component::Normal(n)
                if !n.is_empty() && !n.to_string_lossy().ends_with(['.', ' ']) && !n.to_string_lossy().contains(':'));
            let p = Path::new(s);
            if s.is_empty() || s.contains('\0') || p.components().next().is_none() || !p.components().all(plain) {
                return Err(format!("{s:?} 不是新位置里面的相对路径"));
            }
            Ok(RelKey(s.to_string()))
        }

        /// The key of `file`, which lies under `root`.
        pub fn of(file: &Path, root: &Path) -> Result<RelKey, String> {
            let rel = file.strip_prefix(root).map_err(|e| format!("{}：{e}", file.display()))?;
            RelKey::parse(&rel.to_string_lossy())
        }

        /// This key as a path under `root`.
        pub fn under(&self, root: &Path) -> PathBuf {
            root.join(&self.0)
        }
    }

    impl fmt::Display for RelKey {
        fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl<'de> Deserialize<'de> for RelKey {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            RelKey::parse(&String::deserialize(d)?).map_err(serde::de::Error::custom)
        }
    }
}
use key::RelKey;

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    src: String,
    dst: String,
    /// relative path → (size, hash hex)
    done: BTreeMap<RelKey, (u64, String)>,
    /// Set (and saved) just before the source is renamed for the switch: the backup's number for
    /// `backup_path`. Cleared once the original is back at its path. A journal that still has it
    /// after a crash says where the original is (`recover`). A number, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch: Option<u32>,
    /// This migration's own folder for temporary files, next to the target: the number for
    /// `parts_dir`. Whatever a hard kill leaves in it is cleared by the next run. A number, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parts: Option<u32>,
    /// The folder beside the target where `.part` files of a `0.1.2` run were set aside: the number
    /// for `legacy_parts_dir`. Saved before the first file moves, so every later run (after a
    /// pause, a cancel, a hard kill) reports the same folder. A number, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy: Option<u32>,
}

pub fn journal_path(dst: &Path) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    dst.with_file_name(format!(".{name}.strandline-migrate.json"))
}

/// The name the source has while the switch checks it: `<name>.strandline-old`, or
/// `<name>.strandline-old2`, `…old3`… when that name is taken.
fn backup_path(src: &Path, n: u32) -> PathBuf {
    let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    src.with_file_name(if n <= 1 { format!("{name}.strandline-old") } else { format!("{name}.strandline-old{n}") })
}

/// Which `backup_path(src, n)` the file name `cand` is, if it is one.
fn backup_index(src: &Path, cand: &str) -> Option<u32> {
    let name = src.file_name()?.to_string_lossy().to_lowercase();
    let cand = cand.to_lowercase();
    let rest = cand.strip_prefix(&format!("{name}.strandline-old"))?;
    if rest.is_empty() { return Some(1); }
    if !rest.bytes().all(|b| b.is_ascii_digit()) || rest.starts_with('0') { return None; }
    rest.parse().ok().filter(|n| *n >= 2)
}

/// Backups of `src` that are still on disk beside it (real folders, not links), oldest name first.
fn backups_on_disk(src: &Path) -> Vec<PathBuf> {
    let Some(parent) = src.parent() else { return Vec::new() };
    let mut v: Vec<(u32, PathBuf)> = fs::read_dir(parent).into_iter().flatten().flatten()
        .filter_map(|e| backup_index(src, &e.file_name().to_string_lossy()).map(|n| (n, e.path())))
        .filter(|(_, p)| p.is_dir() && !is_reparse(p)).collect();
    v.sort();
    v.into_iter().map(|(_, p)| p).collect()
}

/// This migration's own folder for temporary files: `.<name>.strandline-parts` next to the target
/// (beside the journal, outside the target, so nothing in it ever shows through the junction).
fn parts_dir(dst: &Path, n: u32) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    dst.with_file_name(if n <= 1 { format!(".{name}.strandline-parts") } else { format!(".{name}.strandline-parts{n}") })
}

/// The folder for this run's temporary files. The one the journal names is reused, after clearing
/// what an interrupted run left in it; otherwise a new one is made — `create_dir`, so a folder that
/// is already there (someone else's) is never taken over.
fn own_parts_dir(dst: &Path, journal: &mut Journal) -> Result<PathBuf, String> {
    if let Some(n) = journal.parts {
        let d = parts_dir(dst, n);
        if d.is_dir() && !is_reparse(&d) {
            clear_parts(&d);
            return Ok(d);
        }
    }
    for n in 1..=1000 {
        let d = parts_dir(dst, n);
        match fs::create_dir(&d) {
            Ok(()) => {
                journal.parts = Some(n);
                return Ok(d);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("建不了临时文件夹 {}：{e}", d.display())),
        }
    }
    Err(format!("{} 旁边的临时文件夹名都被占用了", dst.display()))
}

/// Removes the folder when dropped, if it is empty by then.
struct RemoveIfEmpty<'a>(&'a Path);

impl Drop for RemoveIfEmpty<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir(self.0);
    }
}

/// Candidate `<base>` relative keys for a `0.1.2` inline temporary file (`<base>.part` or
/// `<base>.<2..=1000>.part`, the names `OwnTemp::create` produces).
fn legacy_part_bases(part_rel: &RelKey) -> Vec<RelKey> {
    let s = part_rel.to_string();
    let p = Path::new(&s);
    let Some(file_name) = p.file_name().and_then(|n| n.to_str()) else { return Vec::new() };
    let Some(stem) = file_name.strip_suffix(".part") else { return Vec::new() };
    if stem.is_empty() { return Vec::new(); }
    let parent = p.parent();
    let make = |name: &str| -> Option<RelKey> {
        let cand = match parent {
            Some(par) if !par.as_os_str().is_empty() => par.join(name),
            _ => PathBuf::from(name),
        };
        RelKey::parse(&cand.to_string_lossy()).ok()
    };
    let mut out = Vec::new();
    if let Some(k) = make(stem) { out.push(k); }
    if let Some((base, num)) = stem.rsplit_once('.')
        && !base.is_empty()
        && !num.is_empty()
        && !num.starts_with('0')
        && num.bytes().all(|b| b.is_ascii_digit())
        && num.parse::<u32>().is_ok_and(|n| (2..=1000).contains(&n))
        && let Some(k) = make(base)
        && !out.contains(&k) {
            out.push(k);
        }
    out
}

fn has_reparse_within(p: &Path, root: &Path) -> bool {
    let mut cur = p;
    while cur != root {
        if is_reparse(cur) { return true; }
        let Some(parent) = cur.parent() else { break };
        cur = parent;
    }
    false
}

/// Inline `.part` files left inside `dst` by an interrupted `0.1.2` run (`journal.parts.is_none()`):
/// regular non-reparse files matching `OwnTemp::create` whose `<base>` is an unfinished file in `src`,
/// and whose own relative path exists neither in `src` nor in `journal.done`.
fn legacy_inline_parts(src: &Path, dst: &Path, current: &std::collections::BTreeSet<&RelKey>, journal: &Journal) -> Vec<PathBuf> {
    if !dst.is_dir() || is_reparse(dst) { return Vec::new(); }
    let mut stale = Vec::new();
    for e in jwalk::WalkDir::new(dst).follow_links(false).skip_hidden(false).sort(true).into_iter().flatten() {
        if !e.file_type.is_file() || e.file_type.is_symlink() { continue; }
        let p = e.path();
        if has_reparse_within(&p, dst) { continue; }
        let Ok(part_rel) = RelKey::of(&p, dst) else { continue };
        if current.contains(&part_rel) || journal.done.contains_key(&part_rel) { continue; }
        let matches_pending = legacy_part_bases(&part_rel).into_iter().any(|base| {
            current.contains(&base)
                && !journal.done.get(&base).is_some_and(|(_, h)| still_copied(&base.under(src), &base.under(dst), h).is_some())
        });
        if matches_pending { stale.push(p); }
    }
    stale
}

/// The folder beside the target where `.part` files of a `0.1.2` run are set aside:
/// `.<name>.strandline-legacy-parts`, `…parts2`… (outside the target, so they never show in it).
fn legacy_parts_dir(dst: &Path, n: u32) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    dst.with_file_name(if n <= 1 { format!(".{name}.strandline-legacy-parts") } else { format!(".{name}.strandline-legacy-parts{n}") })
}

/// The list inside a set-aside folder: the target's path on the first line, then each file's path
/// relative to the target. Written before the files move, so the folder can be found again (also
/// after the journal is gone, `set_aside_at`) and says what it holds.
const ASIDE_LIST: &str = ".strandline-set-aside.txt";

fn write_aside_list(dir: &Path, dst: &Path, rels: &[String]) -> Result<(), String> {
    let mut part = OwnTemp::create_in(dir)?;
    let text = std::iter::once(dst.to_string_lossy().to_string()).chain(rels.iter().cloned()).collect::<Vec<_>>().join("\n") + "\n";
    part.file().write_all(text.as_bytes())
        .and_then(|_| part.file().sync_all())
        .and_then(|_| part.place(&dir.join(ASIDE_LIST)))
        .map_err(|e| format!("写不了 {} 里的清单：{e}", dir.display()))
}

/// The files the list in `dir` names, if it is a set-aside folder of `dst`.
fn read_aside_list(dir: &Path, dst: &Path) -> Option<Vec<String>> {
    let text = fs::read_to_string(dir.join(ASIDE_LIST)).ok()?;
    let mut lines = text.lines();
    let same = |a: &str, b: &Path| a.trim_end_matches('\\').eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches('\\'));
    if !same(lines.next()?, dst) { return None; }
    Some(lines.filter(|l| !l.is_empty()).map(String::from).collect())
}

/// Move `files` (under `dst`) into the folder of this migration's own beside the target, keeping
/// their paths relative to `dst`. A `0.1.2` journal never recorded which `.part` name its run
/// actually created (it skipped a name already taken), so a file matching one may be the user's: it
/// is kept whole on the same volume for the user to check, not recycled. The folder is made (and its
/// number saved in the journal) and the list written before anything moves; a later run reuses it.
fn set_aside_legacy_parts(dst: &Path, files: &[PathBuf], journal: &mut Journal, jpath: &Path) -> Result<PathBuf, String> {
    let reuse = journal.legacy.map(|n| legacy_parts_dir(dst, n)).filter(|d| !is_reparse(d) && read_aside_list(d, dst).is_some());
    let dir = match reuse {
        Some(d) => d,
        None => {
            let mut made = None;
            for n in 1..=1000 {
                let d = legacy_parts_dir(dst, n);
                match fs::create_dir(&d) {
                    Ok(()) => { made = Some((n, d)); break; }
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(format!("建不了存放旧版临时文件的文件夹 {}：{e}", d.display())),
                }
            }
            let (n, d) = made.ok_or_else(|| format!("{} 旁边存放旧版临时文件的文件夹名都被占用了", dst.display()))?;
            write_aside_list(&d, dst, &[])?;
            journal.legacy = Some(n);
            write_journal(jpath, journal)?;
            d
        }
    };
    let mut rels = read_aside_list(&dir, dst).unwrap_or_default();
    for f in files {
        let rel = f.strip_prefix(dst).map_err(|e| format!("{}：{e}", f.display()))?.to_string_lossy().to_string();
        if !rels.contains(&rel) { rels.push(rel); }
    }
    write_aside_list(&dir, dst, &rels)?;
    for f in files {
        let rel = f.strip_prefix(dst).map_err(|e| format!("{}：{e}", f.display()))?;
        let to = dir.join(rel);
        if to.exists() {
            return Err(format!("{} 里已经有 {}，没有覆盖", dir.display(), rel.display()));
        }
        if let Some(p) = to.parent() { fs::create_dir_all(p).map_err(|e| format!("建不了 {}：{e}", p.display()))?; }
        rename_retry(f, &to).map_err(|e| format!("没能把上次旧版迁移可能留下的临时文件 {} 移到 {}（{e}）", f.display(), dir.display()))?;
    }
    Ok(dir)
}

/// A set-aside folder and how many of the files its list names it still holds.
fn aside_report(dir: PathBuf, dst: &Path) -> Option<(PathBuf, usize)> {
    let rels = read_aside_list(&dir, dst)?;
    let n = rels.iter().filter(|r| dir.join(r).is_file()).count();
    (n > 0).then_some((dir, n))
}

/// The set-aside folder number `n` of the migration to `dst` (as `Commit::aside` was told it) and
/// how many of its listed files it still holds, for a migration whose journal is already gone.
pub fn set_aside_at(dst: &Path, n: u32) -> Option<(PathBuf, usize)> {
    aside_report(legacy_parts_dir(dst, n), dst)
}

/// Remove what an interrupted run left in its own folder for temporary files: files named
/// `<number>.part`, the only names `OwnTemp::create_in` gives. Nothing else in it is touched.
fn clear_parts(dir: &Path) {
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let ours = name.strip_suffix(".part").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if ours && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// The journal at `path`: `Ok(None)` if there is none, `Err` if it exists but is damaged (cannot be
/// read, cut short, not JSON, or a key that is not a plain relative path). A damaged journal is
/// never used: its keys never become paths. The only way the journal is read.
fn load_journal(path: &Path) -> Result<Option<Journal>, String> {
    match fs::read(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| e.to_string()),
    }
}

/// Points where a test can make `write_journal` fail.
#[derive(Clone, Copy, PartialEq, Debug)]
enum FailAt {
    MidWrite,
    BeforeRename,
    RemoveJournal,
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<FailAt>> = const { std::cell::Cell::new(None) };
}

/// Make removing the journal on this thread fail (`true`) or work again, for tests of callers.
#[cfg(test)]
pub fn fail_journal_removal(on: bool) {
    FAIL_AT.with(|f| f.set(on.then_some(FailAt::RemoveJournal)));
}

fn fail_point(at: FailAt) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_AT.with(|f| f.get()) == Some(at) {
        return Err(std::io::Error::other(format!("injected failure: {at:?}")));
    }
    let _ = at;
    Ok(())
}

/// Replace the journal at `path` atomically: write a temporary file of its own next to it
/// (`OwnTemp`, `create_new`), fsync it, rename it over the old journal. A failure at any point
/// leaves the previous journal whole and removes the temporary file. The only way the journal
/// is written.
fn write_journal(path: &Path, j: &Journal) -> Result<(), String> {
    let bytes = serde_json::to_vec(j).map_err(|e| e.to_string())?;
    // in the migration's own folder for temporary files once there is one, where a hard kill's
    // leftover is cleared by the next run
    let temps = j.parts.map(|n| parts_dir(Path::new(&j.dst), n)).filter(|d| d.is_dir());
    let mut part = match &temps {
        Some(d) => OwnTemp::create_in(d)?,
        None => OwnTemp::create(path)?,
    };
    let (head, tail) = bytes.split_at(bytes.len() / 2);
    part.file().write_all(head)
        .and_then(|_| fail_point(FailAt::MidWrite))
        .and_then(|_| part.file().write_all(tail))
        .and_then(|_| part.file().sync_all())
        .and_then(|_| fail_point(FailAt::BeforeRename))
        .and_then(|_| part.place(path))
        .map_err(|e| format!("写不了迁移日志 {}：{e}", path.display()))
}

/// Remove the journal once the migration is done, retrying for a few seconds (antivirus or the
/// indexer may hold it). A journal that is already gone counts as removed.
fn remove_journal(path: &Path) -> std::io::Result<()> {
    let mut wait = 100;
    for i in 0..=8 {
        match fail_point(FailAt::RemoveJournal).and_then(|_| fs::remove_file(path)) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) if i < 8 && (e.kind() == ErrorKind::PermissionDenied || e.raw_os_error() == Some(32)) => {
                std::thread::sleep(Duration::from_millis(wait));
                wait = (wait * 2).min(2000);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the last try returns")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn is_reparse(p: &Path) -> bool {
    fs::symlink_metadata(p).map(|m| m.file_type().is_symlink()).unwrap_or(false) || {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            fs::symlink_metadata(p).map(|m| m.file_attributes() & 0x400 != 0).unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

#[cfg(windows)]
fn is_sparse(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::metadata(p).map(|m| m.file_attributes() & 0x200 != 0).unwrap_or(false)
}
#[cfg(not(windows))]
fn is_sparse(_: &Path) -> bool {
    false
}

#[cfg(windows)]
fn make_sparse(f: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    let mut ret = 0u32;
    unsafe { DeviceIoControl(f.as_raw_handle() as _, FSCTL_SET_SPARSE, std::ptr::null(), 0, std::ptr::null_mut(), 0, &mut ret, std::ptr::null_mut()) };
}
#[cfg(not(windows))]
fn make_sparse(_: &File) {}

fn hash_file(p: &Path) -> std::io::Result<[u8; 32]> {
    hash_open(File::open(p)?)
}

/// Hash a file while no one else may write to it: opening fails if another program already has
/// it open for writing, and no one can open it for writing until the hash is done.
fn hash_file_locked(p: &Path) -> std::io::Result<[u8; 32]> {
    let mut o = File::options();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ);
    }
    hash_open(o.open(p)?)
}

fn hash_open(mut f: File) -> std::io::Result<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 { break; }
        h.update(&buf[..n]);
    }
    Ok(*h.finalize().as_bytes())
}

/// Size and modification time of a file: if either moves while the file is read, the read may
/// mix old and new content.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn stamp(p: &Path) -> std::io::Result<Stamp> {
    let m = fs::metadata(p)?;
    Ok(Stamp { len: m.len(), modified: m.modified().ok() })
}

/// A journal entry from an earlier run is trusted only if the source still hashes to what was
/// copied, did not change while being hashed, and the copy still holds the same bytes.
fn still_copied(src: &Path, out: &Path, want: &str) -> Option<Stamp> {
    let before = stamp(src).ok()?;
    let same = hex(&hash_file(src).ok()?) == want && hex(&hash_file(out).ok()?) == want;
    (same && stamp(src).ok()? == before).then_some(before)
}

/// At the switch, every file under `root` (the renamed source) must hold exactly the bytes that
/// were copied: read each one again while it is locked against writers and compare hashes.
/// Nothing new may have appeared and nothing may be missing.
fn same_as_copy(root: &Path, copied: &BTreeMap<RelKey, Stamp>, hashes: &BTreeMap<RelKey, (u64, String)>, cancel: &AtomicBool, mut on_file: impl FnMut(usize)) -> Result<(), String> {
    let mut seen = 0;
    for e in jwalk::WalkDir::new(root).follow_links(false).skip_hidden(false).sort(true).into_iter().flatten().filter(|e| e.file_type.is_file()) {
        if cancel.load(Ordering::Relaxed) { return Err("已停止，原文件夹没动，新位置的副本保留".into()); }
        let p = e.path();
        let rel = RelKey::of(&p, root)?;
        let changed = || format!("{rel} 在复制之后有改动（或是新加的），原文件夹没动，重试会复制最新的内容");
        let (Some(st), Some((_, want))) = (copied.get(&rel), hashes.get(&rel)) else { return Err(changed()) };
        let got = hash_file_locked(&p).map_err(|e| match e.raw_os_error() {
            Some(32) => format!("有程序正在写入 {rel}，暂时不能切换，原文件夹没动"),
            _ => format!("核对 {rel} 失败：{e}，原文件夹没动"),
        })?;
        if hex(&got) != *want || stamp(&p).ok().as_ref() != Some(st) { return Err(changed()); }
        seen += 1;
        on_file(seen);
    }
    if seen != copied.len() {
        return Err("原文件夹里有文件在复制之后被删掉或改名了，原文件夹没动，请检查后重试".into());
    }
    Ok(())
}

/// A temporary file this copy created itself. Until `place` renames it into position, dropping it
/// deletes it — and only it: `create_new` made the file, so the path never names someone else's file.
struct OwnTemp {
    path: PathBuf,
    file: Option<File>,
    placed: bool,
}

impl OwnTemp {
    /// Create `<name>.part` next to `dst`, or `<name>.2.part`, `<name>.3.part`… when the name is
    /// taken (a browser's unfinished download, a leftover from an interrupted run). An existing file
    /// is never opened, truncated or reused.
    fn create(dst: &Path) -> Result<OwnTemp, String> {
        let name = dst.file_name().unwrap().to_string_lossy().to_string();
        Self::create_first(|n| dst.with_file_name(if n == 1 { format!("{name}.part") } else { format!("{name}.{n}.part") }), dst)
    }

    /// Create `1.part`, or `2.part`… when that is taken, in `dir`: a migration's own folder for
    /// temporary files (`own_parts_dir`).
    fn create_in(dir: &Path) -> Result<OwnTemp, String> {
        Self::create_first(|n| dir.join(format!("{n}.part")), dir)
    }

    fn create_first(name: impl Fn(u32) -> PathBuf, near: &Path) -> Result<OwnTemp, String> {
        for n in 1..=1000 {
            let path = name(n);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(f) => return Ok(OwnTemp { path, file: Some(f), placed: false }),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("写不了 {}：{e}", path.display())),
            }
        }
        Err(format!("{} 旁边的临时文件名都被占用了", near.display()))
    }

    fn file(&mut self) -> &mut File {
        self.file.as_mut().expect("temp file is open until closed")
    }

    /// Close the handle (Windows cannot rename or delete a file that is still open).
    fn close(&mut self) {
        self.file = None;
    }

    fn place(mut self, dst: &Path) -> std::io::Result<()> {
        self.close();
        // antivirus or the indexer may briefly hold the file being replaced (the journal)
        rename_retry(&self.path, dst)?;
        self.placed = true;
        Ok(())
    }
}

impl Drop for OwnTemp {
    fn drop(&mut self) {
        self.close();
        if !self.placed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Copy one file and prove the copy: hash while reading the source, fsync, re-read the copy,
/// and make sure the source did not change underneath. The copy goes to a temporary file of its
/// own, removed on every failure. Returns the hash and the source's stamp.
fn copy_verified(src: &Path, dst: &Path, cancel: &AtomicBool, on_bytes: impl FnMut(u64)) -> Result<(String, Stamp), String> {
    copy_verified_in(src, dst, None, cancel, on_bytes)
}

/// `copy_verified`, with the temporary file in `temps` (a migration's own folder for them) instead
/// of next to `dst`.
fn copy_verified_in(src: &Path, dst: &Path, temps: Option<&Path>, cancel: &AtomicBool, mut on_bytes: impl FnMut(u64)) -> Result<(String, Stamp), String> {
    if crate::winfs::is_cloud(src) {
        return Err(format!("{} 只在云端，没有复制（避免触发下载）", src.display()));
    }
    let before = stamp(src).map_err(|e| format!("读不了 {}：{e}", src.display()))?;
    let mut r = File::open(src).map_err(|e| format!("读不了 {}：{e}", src.display()))?;
    let len = r.metadata().map(|m| m.len()).unwrap_or(0);
    let mut part = match temps {
        Some(d) => OwnTemp::create_in(d)?,
        None => OwnTemp::create(dst)?,
    };
    let sparse = is_sparse(src);
    if sparse { make_sparse(part.file()); }
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0u8; CHUNK];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("已停止".into());
        }
        let n = r.read(&mut buf).map_err(|e| format!("读 {} 时出错：{e}", src.display()))?;
        if n == 0 { break; }
        h.update(&buf[..n]);
        if sparse && buf[..n].iter().all(|&b| b == 0) {
            part.file().seek(SeekFrom::Current(n as i64)).map_err(|e| e.to_string())?;
        } else {
            part.file().write_all(&buf[..n]).map_err(|e| format!("写 {} 时出错：{e}", part.path.display()))?;
        }
        on_bytes(n as u64);
    }
    let w = part.file();
    w.set_len(len).map_err(|e| e.to_string())?;
    w.sync_all().map_err(|e| format!("落盘失败：{e}"))?;
    if let Ok(t) = fs::metadata(src).and_then(|m| m.modified()) {
        let _ = w.set_times(fs::FileTimes::new().set_modified(t));
    }
    part.close();
    let want = *h.finalize().as_bytes();
    let got = hash_file(&part.path).map_err(|e| format!("读回副本失败：{e}"))?;
    if got != want {
        return Err(format!("{} 复制后校验和不一致，已丢弃这份副本", src.display()));
    }
    if stamp(src).ok() != Some(before) {
        return Err(format!("{} 在复制过程中有改动，已丢弃这份副本，原文件没动", src.display()));
    }
    part.place(dst).map_err(|e| format!("整理副本失败：{e}"))?;
    Ok((hex(&want), before))
}

/// Copy one file with the same verification (used by rules moving across volumes).
pub fn copy_verified_pub(src: &Path, dst: &Path) -> Result<(), String> {
    copy_verified(src, dst, &AtomicBool::new(false), |_| {}).map(|_| ())
}

/// Check the job before anything is written.
pub fn preflight(job: &Job, target: &Roots, app_data: &Path, probes: &Probes) -> Result<u64, String> {
    let (src, dst) = (&job.src, &job.dst);
    guard::check_write(src, target, app_data).map_err(|b| format!("源文件夹不能迁移：{b}"))?;
    if !dst.is_absolute() || dst.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err("目标必须是完整路径".into());
    }
    if let Err(b) = guard::check_write(dst, target, app_data)
        && !(target.sandbox && b.0.contains("根文件夹")) { return Err(format!("目标位置不行：{b}")); }
    if is_within(dst, src) || is_within(src, dst) {
        return Err("目标不能在源文件夹里面（或反过来）".into());
    }
    if is_reparse(src) {
        return Err(format!("{} 已经是一个链接（可能已经迁移过）", src.display()));
    }
    if !src.is_dir() {
        if let Some(b) = backups_on_disk(src).last() {
            return Err(format!("找不到 {}。旁边的 {} 可能就是原文件夹（迁移被打断时留下的），请确认后把它改回原名再重试", src.display(), b.display()));
        }
        return Err(format!("找不到 {}", src.display()));
    }
    let src_drive = src.to_string_lossy().chars().next().map(|c| c.to_ascii_uppercase());
    let dst_drive = dst.to_string_lossy().chars().next().map(|c| c.to_ascii_uppercase());
    if !target.sandbox && src_drive == dst_drive {
        return Err("目标还在同一块磁盘上，迁移不会腾出空间".into());
    }
    let mut total = 0u64;
    for e in jwalk::WalkDir::new(src).follow_links(false).skip_hidden(false) {
        let e = e.map_err(|e| format!("读不了源文件夹：{e}"))?;
        if e.file_type.is_symlink() || (e.depth > 0 && is_reparse(&e.path())) {
            return Err(format!("{} 里有链接或联接，暂不支持自动迁移", e.path().display()));
        }
        if e.file_type.is_file() {
            if crate::winfs::is_cloud(&e.path()) {
                return Err(format!("{} 只在云端（OneDrive 等的在线文件），复制会触发下载，暂不支持迁移这个文件夹", e.path().display()));
            }
            total += e.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    let loaded = load_journal(&journal_path(dst));
    let journal = loaded.as_ref().ok().and_then(Option::as_ref);
    let already: u64 = journal.map(|j| j.done.values().map(|v| v.0).sum()).unwrap_or(0);
    // a journal for this same source means an interrupted run we can resume
    let resumable = journal.is_some_and(|j| Path::new(&j.src) == src.as_path());
    if let Some(j) = journal.filter(|_| resumable) {
        // a switch that was cut short and that `recover` could not put right
        if let Some(b) = j.switch.map(|n| backup_path(src, n)).filter(|b| b.exists()) {
            return Err(cut_short(src, &b));
        }
        // A source missing most of the files the journal recorded is not the folder that was being
        // copied (e.g. renamed away by a switch cut short, and recreated by its app). Resuming would
        // send the verified copies of everything it lacks to the Recycle Bin.
        let missing = j.done.keys().filter(|k| !k.under(src).is_file()).count();
        if missing > 0 && missing * 2 > j.done.len() {
            let hint = backups_on_disk(src).last().map(|b| format!("旁边的 {} 可能就是原来的文件夹。", b.display())).unwrap_or_default();
            return Err(format!("迁移日志 {} 记录了 {} 个已复制的文件，但 {} 里只找到其中 {} 个，这可能已经不是当初迁移的那个文件夹。{hint}为免把已校验的副本移进回收站，没有续传：原文件夹和新位置都没动。请确认原文件夹的内容，确实不要这些文件时，先移走 {} 再重新迁移",
                journal_path(dst).display(), j.done.len(), src.display(), j.done.len() - missing, dst.display()));
        }
    }
    if dst.exists() && fs::read_dir(dst).map(|mut d| d.next().is_some()).unwrap_or(false) && !resumable {
        if let Err(e) = &loaded {
            return Err(format!("迁移日志 {} 已损坏（{e}），不能据此续传。{} 里已有内容，没有动它，原文件夹也没动", journal_path(dst).display(), dst.display()));
        }
        return Err(format!("{} 已经存在且不是空文件夹", dst.display()));
    }
    let need = total.saturating_sub(already) + total / 100 + (256 << 20);
    let probe = dst.ancestors().find(|a| a.exists()).unwrap_or(dst);
    if (probes.free_bytes)(probe) < need {
        return Err(format!("目标磁盘剩余空间不够（需要约 {:.1} GB）", need as f64 / 1073741824.0));
    }
    Ok(total)
}

/// Run (or resume) a migration. `emit` receives progress; returns the result when finished.
pub fn run(job: &Job, target: &Roots, app_data: &Path, ctl: &Control, probes: &Probes, emit: impl FnMut(Event)) -> Result<Finish, String> {
    run_with_commit(job, target, app_data, ctl, probes, emit, None)
}

/// [`run`], calling `commit.apply` right after the post-recycle content check passes (99.9%) and
/// before the journal is removed, and `commit.revert` if the migration is rolled back after that.
pub fn run_with_commit(
    job: &Job,
    target: &Roots,
    app_data: &Path,
    ctl: &Control,
    probes: &Probes,
    mut emit: impl FnMut(Event),
    commit: Option<&Commit>,
) -> Result<Finish, String> {
    guard::check_write(&job.src, target, app_data).map_err(|b| format!("源文件夹不能迁移：{b}"))?;
    // an earlier run of this job cut short during the switch (hard kill, power cut): put the
    // original back first. A finished one is left alone (preflight then says it is a link already)
    recover_for(&job.src, &job.dst, job.link)?;
    let total = preflight(job, target, app_data, probes)?.max(1);
    let (src, dst) = (&job.src, &job.dst);
    let jpath = journal_path(dst);
    // preflight refuses a damaged journal unless the target is empty: then this run starts over
    let loaded_journal = load_journal(&jpath).ok().flatten();
    let legacy_resumed = loaded_journal.as_ref().is_some_and(|j| j.parts.is_none() && Path::new(&j.src) == src.as_path());
    let mut journal = loaded_journal.unwrap_or_default();
    journal.src = src.to_string_lossy().to_string();
    journal.dst = dst.to_string_lossy().to_string();
    journal.switch = None;
    fs::create_dir_all(dst).map_err(|e| format!("建不了目标文件夹：{e}"))?;

    let mut files: Vec<PathBuf> = jwalk::WalkDir::new(src).follow_links(false).skip_hidden(false).sort(true).into_iter().flatten()
        .filter(|e| e.file_type.is_file()).map(|e| e.path()).collect();
    files.sort();
    let rels: Vec<RelKey> = files.iter()
        .map(|f| RelKey::of(f, src).map_err(|e| format!("{} 的名字没法记进迁移日志（{e}），原文件夹没动", f.display())))
        .collect::<Result<_, _>>()?;
    let current: std::collections::BTreeSet<&RelKey> = rels.iter().collect();

    if legacy_resumed {
        let stale = legacy_inline_parts(src, dst, &current, &journal);
        if !stale.is_empty() {
            set_aside_legacy_parts(dst, &stale, &mut journal, &jpath).map_err(|e| format!("{e}。原文件夹没动"))?;
        }
    }
    if let (Some(c), Some(n)) = (commit, journal.legacy) {
        (c.aside)(n).map_err(|e| format!("{e}。原文件夹没动"))?;
    }

    let parts = own_parts_dir(dst, &mut journal)?;
    // however this run ends (short of a hard kill), its folder for temporary files goes if empty
    let _parts_gone = RemoveIfEmpty(&parts);
    // write the journal before anything else lands in the target, so any interruption is resumable
    write_journal(&jpath, &journal)?;

    let wait_if_running = |pct: f64, emit: &mut dyn FnMut(Event)| -> Result<(), String> {
        let mut announced = false;
        while (probes.running)(&job.apps) || ctl.paused.load(Ordering::Relaxed) {
            if !announced {
                ctl.paused.store(true, Ordering::Relaxed);
                emit(Event::Paused(pct, format!("{} 正在运行，迁移已暂停", job.app_label)));
                announced = true;
            }
            if ctl.cancel.load(Ordering::Relaxed) { return Err("已停止".into()); }
            std::thread::sleep(Duration::from_millis(250));
            // stay paused until the user presses 重试 (clears `paused`) and the app is closed
            if !ctl.paused.load(Ordering::Relaxed) && (probes.running)(&job.apps) {
                ctl.paused.store(true, Ordering::Relaxed);
                emit(Event::Paused(pct, format!("{} 还在运行，请先退出再重试", job.app_label)));
            }
        }
        Ok(())
    };
    wait_if_running(0.0, &mut emit)?;

    let mut done_bytes: u64 = 0;
    let mut last_emit = Instant::now();
    let mut last_check = Instant::now();
    let save = |j: &Journal| write_journal(&jpath, j);

    // a file an earlier run copied but that is no longer in the source (removed, or renamed) must
    // not reach the new folder: the junction would bring it back. Its copy goes to the Recycle Bin
    let gone: Vec<RelKey> = journal.done.keys().filter(|rel| !current.contains(rel)).cloned().collect();
    if !gone.is_empty() {
        let copies: Vec<PathBuf> = gone.iter().map(|rel| rel.under(dst)).collect();
        if let Some(s) = recycle::recycle(&copies, target, app_data).skipped.first() {
            return Err(format!("{} 已经不在原文件夹里，但新位置还有它之前的副本，没能移进回收站（{}）。原文件夹没动", s.name, s.reason));
        }
        for rel in gone { journal.done.remove(&rel); }
        save(&journal)?;
    }

    // empty folders too
    for e in jwalk::WalkDir::new(src).follow_links(false).skip_hidden(false).into_iter().flatten().filter(|e| e.file_type.is_dir()) {
        let sub = e.path().strip_prefix(src).map(|p| p.to_path_buf()).unwrap_or_default();
        let _ = fs::create_dir_all(dst.join(sub));
    }
    // what each source file looked like when it was copied (or re-checked), for the switch
    let mut copied: BTreeMap<RelKey, Stamp> = BTreeMap::new();
    for (f, rel) in files.iter().zip(rels) {
        let out = rel.under(dst);
        if let Some((_, h)) = journal.done.get(&rel) {
            if ctl.cancel.load(Ordering::Relaxed) { return Err("已停止".into()); }
            if let Some(st) = still_copied(f, &out, h) {
                done_bytes += st.len;
                copied.insert(rel, st);
                if last_emit.elapsed() > Duration::from_millis(150) {
                    last_emit = Instant::now();
                    emit(Event::Progress(done_bytes as f64 / total as f64 * 90.0));
                }
                continue;
            }
            // the source or the copy changed since the earlier run: copy it again
            journal.done.remove(&rel);
            save(&journal)?;
        }
        if last_check.elapsed() > Duration::from_secs(2) {
            last_check = Instant::now();
            wait_if_running(done_bytes as f64 / total as f64 * 90.0, &mut emit)?;
        }
        if let Some(d) = out.parent() { fs::create_dir_all(d).map_err(|e| e.to_string())?; }
        let base = done_bytes;
        let mut read = 0u64;
        let (hash, st) = copy_verified_in(f, &out, Some(&parts), &ctl.cancel, |n| {
            read += n;
            if last_emit.elapsed() > Duration::from_millis(150) {
                last_emit = Instant::now();
                emit(Event::Progress((base + read) as f64 / total as f64 * 90.0));
            }
        }).inspect_err(|_| { let _ = save(&journal); })?;
        done_bytes += st.len;
        journal.done.insert(rel.clone(), (st.len, hash));
        copied.insert(rel, st);
        save(&journal)?;
    }
    emit(Event::Progress(90.0));

    if job.verify {
        for (i, (rel, (_, h))) in journal.done.iter().enumerate() {
            if ctl.cancel.load(Ordering::Relaxed) { return Err("已停止".into()); }
            let got = hash_file(&rel.under(dst)).map_err(|e| format!("复查 {rel} 失败：{e}"))?;
            if hex(&got) != *h {
                return Err(format!("复查发现 {rel} 和原件不一致，原文件夹没动"));
            }
            if i % 16 == 0 { emit(Event::Progress(90.0 + 6.0 * i as f64 / journal.done.len().max(1) as f64)); }
        }
    }

    // switch: keep the original as a backup, point the old path at the new folder
    wait_if_running(96.0, &mut emit)?;
    let mut n = 1;
    while backup_path(src, n).exists() { n += 1; }
    let backup = backup_path(src, n);
    // saved before the rename: from here on a crash leaves a journal that says where the original
    // is, and `recover` puts it back
    journal.switch = Some(n);
    save(&journal)?;
    // the original is back at its path: the switch is over
    let unswitch = |j: &mut Journal| {
        j.switch = None;
        let _ = write_journal(&jpath, j);
    };
    // another program (an editor, a file watcher, antivirus) may hold the folder open: pause and let
    // the user retry instead of failing — the verified copy is already complete
    while let Err(e) = rename_retry(src, &backup) {
        ctl.paused.store(true, Ordering::Relaxed);
        emit(Event::Paused(96.0, format!("有程序正在使用原文件夹，暂时不能切换（{e}）。新位置已有校验过的完整副本，关掉相关程序后点重试")));
        while ctl.paused.load(Ordering::Relaxed) {
            if ctl.cancel.load(Ordering::Relaxed) {
                unswitch(&mut journal);
                return Err("已停止，原文件夹没动，新位置的副本保留".into());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    // checked after the rename, so a change made while the switch was paused is caught too, and
    // nothing can open the old path for writing any more
    let n_files = copied.len().max(1);
    let checked = same_as_copy(&backup, &copied, &journal.done, &ctl.cancel, |i| {
        if i % 16 == 0 { emit(Event::Progress(96.0 + 1.9 * i as f64 / n_files as f64)); }
    });
    if let Err(e) = checked {
        rename_retry(&backup, src).map_err(|e2| format!("{e}；但没能把原文件夹改回名字（{e2}）。原数据在 {}", backup.display()))?;
        unswitch(&mut journal);
        return Err(e);
    }
    // undo the switch: drop the junction (if any) and give the original its name back
    let put_back = || {
        if job.link { let _ = junction::delete(src).or_else(|_| fs::remove_dir(src)); }
        fs::rename(&backup, src)
    };
    if job.link {
        let linked = junction::create(dst, src).map_err(|e| e.to_string()).and_then(|_| {
            // prove the data is reachable through the old path
            let probe = journal.done.keys().next().cloned();
            match probe {
                Some(rel) if !rel.under(src).exists() => Err("通过原路径读不到文件".to_string()),
                _ => Ok(()),
            }
        });
        if let Err(e) = linked {
            put_back().map_err(|e2| format!("建立联接失败（{e}），而且没能把原文件夹改回名字（{e2}）。原数据在 {}", backup.display()))?;
            unswitch(&mut journal);
            return Err(format!("建立目录联接失败，已恢复原样：{e}"));
        }
    }
    emit(Event::Progress(98.0));

    // backup → Recycle Bin, then the last content check where it now lies: something may have
    // written through the backup path since the check above
    let o = recycle::recycle(std::slice::from_ref(&backup), target, app_data);
    if o.recycled.is_empty() {
        let why = o.skipped.first().map(|s| s.reason.clone()).unwrap_or_default();
        put_back().map_err(|e2| format!("旧文件夹没能移进回收站（{why}），迁移已停止，但没能把它改回原名（{e2}）。原数据在 {}", backup.display()))?;
        unswitch(&mut journal);
        return Err(format!("旧文件夹没能移进回收站（{why}），无法确认切换期间没有程序改过它，迁移已停止，原文件夹已放回 {}。新位置的副本保留，处理好之后重试会接着迁移", src.display()));
    }
    emit(Event::Progress(98.5));
    // something failed after the backup reached the Recycle Bin: bring it back and give the
    // original its name back. Returns the error to report.
    let roll_back_from_bin = |e: String, journal: &mut Journal| -> String {
        if let Err(e2) = recycle::restore(std::slice::from_ref(&backup))
            .and_then(|missing| if missing.is_empty() { Ok(()) } else { Err("回收站里找不到它".into()) }) {
            // leave the old path empty rather than pointing at a copy that is not the latest
            if job.link {
                let _ = junction::delete(src);
                let _ = fs::remove_dir(src);
            }
            return format!("{e}。原文件夹在回收站里（原位置 {}），没能自动还原（{e2}）：请从回收站还原它，再把它改名为 {}", backup.display(), src.display());
        }
        if let Err(e2) = put_back() {
            return format!("{e}；但没能把原文件夹改回名字（{e2}）。原数据在 {}", backup.display());
        }
        unswitch(journal);
        e
    };
    let last = recycle::in_bin(&backup).and_then(|p| same_as_copy(&p, &copied, &journal.done, &ctl.cancel, |i| {
        if i % 16 == 0 { emit(Event::Progress(98.5 + 1.4 * i as f64 / n_files as f64)); }
    }));
    if let Err(e) = last {
        return Err(roll_back_from_bin(e, &mut journal));
    }
    emit(Event::Progress(99.9));
    if let Some(c) = commit
        && let Err(e) = (c.apply)() {
            return Err(roll_back_from_bin(e, &mut journal));
        }
    // a journal left behind would make the next start-up take this finished migration for a switch
    // cut short: if it cannot go, the migration is rolled back instead of reported done
    if let Err(e) = remove_journal(&jpath) {
        let mut e = format!("迁移已核对完，但删不掉迁移日志 {}（{e}），为免下次启动误判，已撤回这次迁移，新位置的副本保留", jpath.display());
        if let Some(Err(e2)) = commit.map(|c| (c.revert)()) {
            e.push_str(&format!("；环境变量没能改回（{e2}）"));
        }
        return Err(roll_back_from_bin(e, &mut journal));
    }
    emit(Event::Progress(100.0));
    let set_aside = journal.legacy.and_then(|n| aside_report(legacy_parts_dir(dst, n), dst));
    Ok(Finish { bytes: done_bytes, kept_backup: None, recycled_backup: Some(backup), linked: job.link, set_aside })
}

/// Rename, retrying for a few seconds: antivirus and the search indexer briefly hold files that
/// were just read, which makes a folder rename fail with "access denied".
fn rename_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut wait = 100;
    for _ in 0..8 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32) => {
                std::thread::sleep(Duration::from_millis(wait));
                wait = (wait * 2).min(2000);
            }
            Err(e) => return Err(e),
        }
    }
    fs::rename(from, to)
}

/// What `recover` found and did.
#[derive(Debug, PartialEq)]
pub enum Recovery {
    /// No switch was under way: nothing to put right. An interrupted copy resumes from the journal.
    Nothing,
    /// A switch was cut short. The original folder, which had been renamed to this path, is back at
    /// its own path; the copy is kept and a retry resumes.
    PutBack(PathBuf),
    /// The migration had finished, and only its record may be missing: the old path is a junction
    /// to the new folder and the original went to the Recycle Bin from this path (for undo).
    Finished(PathBuf),
}

/// The message for a switch cut short whose original cannot go back because something new is at
/// its path (typically the app recreated its folder at start-up).
fn cut_short(src: &Path, backup: &Path) -> String {
    format!("上次迁移在切换时被打断，原文件夹的数据在 {}。原路径 {} 里又有了新内容（可能是应用重新建的），为免覆盖任何一边，没有自动改回，也没有续传，新位置的副本保留。请先退出相关应用，把 {} 改名或移到别处（里面的新内容需要的话之后再合并），然后重试：会先把原文件夹改回原名，再接着迁移",
        backup.display(), src.display(), src.display())
}

/// Remove `dir` if it holds nothing but folders — what an app that recreates its data folder at
/// start-up leaves. Any file, link or junction in it and it stays as it is (returns false);
/// `remove_dir` refuses a folder that is not empty, so a file that appears meanwhile stops it too.
fn remove_empty_tree(dir: &Path) -> bool {
    if is_reparse(dir) || !dir.is_dir() { return false; }
    let mut dirs = Vec::new();
    for e in jwalk::WalkDir::new(dir).follow_links(false).skip_hidden(false) {
        let Ok(e) = e else { return false };
        if !e.file_type.is_dir() || (e.depth > 0 && is_reparse(&e.path())) { return false; }
        dirs.push(e.path());
    }
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    dirs.iter().all(|d| fs::remove_dir(d).is_ok())
}

/// Whether `link` is a junction to `target`.
fn links_to(link: &Path, target: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\??\")).unwrap_or(&s).trim_end_matches('\\').to_lowercase()
    };
    junction::get_target(link).is_ok_and(|t| norm(&t) == norm(target))
}

/// Put back the original of `src` from `backup` (on disk, or in the Recycle Bin) after a switch was
/// cut short, removing the junction at `src` if there is one and empty folders an app recreated.
fn put_back_original(src: &Path, dst: &Path, backup: &Path) -> Result<(), String> {
    if !backup.exists() {
        match recycle::restore(&[backup.to_path_buf()]) {
            Ok(missing) if missing.is_empty() => {}
            Ok(_) => return Err(format!("上次迁移在切换时被打断，但原文件夹 {} 不在原处，回收站里也找不到。新位置 {} 的副本完整，没有动", backup.display(), dst.display())),
            Err(e) => return Err(format!("上次迁移在切换时被打断，原文件夹在回收站里（原位置 {}），没能自动还原（{e}）。新位置 {} 的副本完整，没有动。请从回收站还原它，再把它改名为 {}（原路径如果是联接，先删除联接）", backup.display(), dst.display(), src.display())),
        }
    }
    if is_reparse(src) {
        junction::delete(src).map_err(|e| format!("删不掉联接 {}：{e}。原数据在 {}", src.display(), backup.display()))?;
        let _ = fs::remove_dir(src);
    } else if fs::symlink_metadata(src).is_ok() && !remove_empty_tree(src) {
        return Err(cut_short(src, backup));
    }
    rename_retry(backup, src).map_err(|e| format!("上次迁移在切换时被打断，没能把原文件夹改回原名（{e}）。原数据在 {}", backup.display()))
}

/// Put right a migration of `src` to `dst` that a hard kill or power cut stopped during the switch,
/// before anything else looks at `src` (`run` starts with this; so does the app, at start-up, for a
/// migration that was under way). Uses the journal next to `dst`:
/// - the original renamed to its backup and not back (with or without a junction made, the backup
///   on disk or already in the Recycle Bin): the junction goes, the original comes back to `src`,
///   the copy stays and the journal resumes. Empty folders an app recreated at `src` give way; any
///   file there stops it with an error naming both places, and nothing is touched;
/// - a junction to `dst` and no journal (the journal goes last): `Finished` with the backup in the
///   Recycle Bin, so the caller can record the migration for undo.
///
/// Nothing is deleted or recycled: at most a junction or empty folders are removed and folders renamed.
pub fn recover(src: &Path, dst: &Path) -> Result<Recovery, String> {
    recover_for(src, dst, true)
}

/// [`recover`], with `expect_link` distinguishing linked migrations (`src` becomes a junction to
/// `dst`) from unlinked folder moves (`src` is gone and `dst` holds the moved folder).
pub fn recover_for(src: &Path, dst: &Path, expect_link: bool) -> Result<Recovery, String> {
    let jpath = journal_path(dst);
    let mut journal = load_journal(&jpath).ok().flatten().filter(|j| Path::new(&j.src) == src);
    let Some(parent) = src.parent() else { return Ok(Recovery::Nothing) };
    let linked = is_reparse(src);
    if linked && !links_to(src, dst) { return Ok(Recovery::Nothing); }
    let Some(j) = journal.as_mut() else {
        let finished = if expect_link {
            linked
        } else {
            // the app may have recreated empty folders at the old path since (Ollama does at start-up)
            !linked && (fs::symlink_metadata(src).is_err() || has_only_empty_dirs(src)) && dst.is_dir() && !is_reparse(dst)
        };
        if !finished { return Ok(Recovery::Nothing); }
        let b = recycle::newest_recycled_from(parent, |name| backup_index(src, name).is_some())?;
        if b.is_some() { let _ = fs::remove_dir(parts_dir(dst, 1)); }
        return Ok(b.map_or(Recovery::Nothing, Recovery::Finished));
    };
    let backup = match j.switch {
        Some(n) => backup_path(src, n),
        // a journal from before the switch was recorded (0.1.3 and earlier): only for a junction,
        // or a source that is gone or holds nothing but folders, and only one backup beside it
        None => {
            let on_disk = backups_on_disk(src);
            let empty = !linked && fs::symlink_metadata(src).is_ok() && jwalk::WalkDir::new(src).skip_hidden(false).into_iter().flatten().all(|e| e.file_type.is_dir());
            if !linked && src.exists() && !empty { return Ok(Recovery::Nothing); }
            match on_disk.as_slice() {
                [one] => one.clone(),
                [] if linked => match recycle::newest_recycled_from(parent, |name| backup_index(src, name).is_some())? {
                    Some(b) => b,
                    None => return Ok(Recovery::Nothing),
                },
                [] => return Ok(Recovery::Nothing),
                many => return Err(format!("上次迁移在切换时被打断，{} 旁边有几个备份（{}），无法确定哪个是原文件夹，没有动它们。请确认后把原文件夹改回 {}",
                    src.display(), many.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join("、"), src.display())),
            }
        }
    };
    // the rename never happened, or the original was put back already: the switch is over. Unless
    // the backup is in the Recycle Bin (scenario E) and the old path holds only folders an app
    // recreated: then the original is in the bin and must come back
    if !linked && src.is_dir() && !backup.exists() {
        let in_bin = match recycle::in_bin(&backup) {
            Ok(_) => true,
            Err(e) if e.starts_with("回收站里找不到") => false,
            Err(e) => return Err(format!("上次迁移在切换时被打断，没能确认原文件夹 {} 是否在回收站里（{e}），没有动任何文件，下次启动会再试", backup.display())),
        };
        // the folder at the old path is the original when it still holds every file the journal
        // recorded (the rename never happened; a backup of that name in the bin is an older one)
        let holds_original = !j.done.is_empty() && j.done.iter().all(|(k, (len, _))| fs::metadata(k.under(src)).is_ok_and(|m| m.is_file() && m.len() == *len));
        if !in_bin || holds_original {
            j.switch = None;
            let _ = write_journal(&jpath, j);
            return Ok(Recovery::Nothing);
        }
        // the original is in the bin and something new is at its path: a conflict for the user,
        // with the switch kept on record so nothing is decided until it is resolved
        if !has_only_empty_dirs(src) {
            return Err(format!("上次迁移在切换时被打断，原文件夹已在回收站里（原位置 {}）。原路径 {} 里又有了新内容（可能是应用重新建的），为免覆盖任何一边，没有自动还原，新位置的副本保留。请先退出相关应用，把 {} 改名或移到别处，然后重启 Strandline 或重试：会先把原文件夹从回收站放回，再接着迁移",
                backup.display(), src.display(), src.display()));
        }
    }
    put_back_original(src, dst, &backup)?;
    j.switch = None;
    j.dst = dst.to_string_lossy().to_string();
    let _ = write_journal(&jpath, j);
    Ok(Recovery::PutBack(backup))
}

fn has_only_empty_dirs(dir: &Path) -> bool {
    if is_reparse(dir) || !dir.is_dir() { return false; }
    jwalk::WalkDir::new(dir).follow_links(false).skip_hidden(false)
        .into_iter().all(|e| e.is_ok_and(|x| x.file_type.is_dir() && (x.depth == 0 || !is_reparse(&x.path()))))
}

/// Undo a finished migration: remove the junction and put the original folder back.
/// Empty directory skeletons an app auto-created at `src` give way; any real file refuses to overwrite.
/// The copy at the new location is left in place (nothing is deleted).
pub fn undo(src: &Path, backup: &Path, from_bin: bool) -> Result<(), String> {
    undo_with(src, backup, from_bin, |_| Ok(()))
}

/// [`undo`], calling `before_rename` with the backup folder's identity ([`folder_id`]) once it is on
/// disk and the old path is clear, just before it is renamed back. An error from it stops the undo
/// there (nothing renamed).
pub fn undo_with(src: &Path, backup: &Path, from_bin: bool, before_rename: impl FnOnce(Option<String>) -> Result<(), String>) -> Result<(), String> {
    if !is_reparse(src) && fs::symlink_metadata(src).is_ok() && !has_only_empty_dirs(src) {
        return Err(format!("{} 已经有内容，没有覆盖", src.display()));
    }
    // an undo cut short after the restore from the bin finds the backup on disk already
    if from_bin && !backup.exists() {
        let missing = recycle::restore(&[backup.to_path_buf()])?;
        if !missing.is_empty() { return Err(format!("回收站里找不到 {}", backup.display())); }
    }
    if !backup.exists() {
        return Err(format!("找不到备份 {}", backup.display()));
    }
    if is_reparse(src) {
        junction::delete(src).map_err(|e| format!("删不掉联接：{e}"))?;
        let _ = fs::remove_dir(src);
    } else if fs::symlink_metadata(src).is_ok() && !remove_empty_tree(src) {
        return Err(format!("{} 已经有内容，没有覆盖", src.display()));
    }
    before_rename(folder_id(backup))?;
    rename_retry(backup, src).map_err(|e| format!("没能把原文件夹放回去：{e}"))
}

/// A folder's identity on its volume (volume serial number and file index). A rename on the same
/// volume keeps it, so the folder an undo renamed back is recognised at its new path, and an
/// unrelated folder there is not. `None` where it cannot be read.
#[cfg(windows)]
pub fn folder_id(p: &Path) -> Option<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};
    let f = OpenOptions::new().access_mode(0).custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).open(p).ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    if unsafe { GetFileInformationByHandle(f.as_raw_handle() as _, &mut info) } == 0 { return None; }
    Some(format!("{:08x}-{:08x}{:08x}", info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}
#[cfg(not(windows))]
pub fn folder_id(_: &Path) -> Option<String> {
    None
}

/// Whether the journal next to `dst` still records a switch of `src` under way: the folders are not
/// settled, so the pending record must stay for start-up recovery.
pub fn switch_open(src: &Path, dst: &Path) -> bool {
    load_journal(&journal_path(dst)).ok().flatten().is_some_and(|j| Path::new(&j.src) == src && j.switch.is_some())
}

/// Running process names, lower-cased.
pub fn running(names: &[String]) -> bool {
    if names.is_empty() { return false; }
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    sys.processes().values().any(|p| names.iter().any(|n| p.name().to_string_lossy().eq_ignore_ascii_case(n)))
}

pub fn free_bytes(p: &Path) -> u64 {
    let s = p.to_string_lossy().to_uppercase();
    crate::drives::raw_drives().into_iter().find(|d| s.starts_with(&format!("{}:", d.0))).map(|d| (d.3 * crate::drives::GB) as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox;
    use std::sync::atomic::AtomicUsize;

    fn setup() -> (crate::testutil::TestDir, Roots, PathBuf) {
        let dir = crate::testutil::tmp();
        let root = dir.path().join("sb");
        sandbox::generate(&root).unwrap();
        // a few real-content files so the hashes mean something
        let models = Roots::for_sandbox(&root).user.join(".ollama").join("models");
        for i in 0..6u8 {
            let p = models.join("blobs").join(format!("real{i}"));
            fs::write(&p, vec![i.wrapping_mul(37); 3 * 1024 * 1024 + i as usize]).unwrap();
        }
        fs::create_dir_all(models.join("empty-dir")).unwrap();
        let app = dir.path().join("appdata");
        (dir, Roots::for_sandbox(&root), app)
    }

    fn job(r: &Roots) -> Job {
        Job { src: r.user.join(".ollama").join("models"), dst: r.drive.join("_moved").join("models"), link: true, verify: true, apps: vec!["ollama.exe".into()], app_label: "Ollama".into() }
    }

    fn tree_hashes(p: &Path) -> BTreeMap<String, String> {
        jwalk::WalkDir::new(p).follow_links(false).into_iter().flatten().filter(|e| e.file_type.is_file())
            .map(|e| (e.path().strip_prefix(p).unwrap().to_string_lossy().to_string(), hex(&hash_file(&e.path()).unwrap()))).collect()
    }

    #[test]
    fn migrates_links_and_undoes() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let before = tree_hashes(&j.src);
        let probes = Probes { free_bytes: &|_| u64::MAX, running: &|_| false };
        let mut events = Vec::new();
        let fin = run(&j, &r, &app, &Control::default(), &probes, |e| events.push(e)).unwrap();
        assert!(fin.linked && fin.recycled_backup.is_some());
        assert!(is_reparse(&j.src), "old path is now a junction");
        assert_eq!(tree_hashes(&j.dst), before, "copy is identical");
        assert_eq!(tree_hashes(&j.src), before, "readable through the old path");
        assert!(j.dst.join("empty-dir").is_dir());
        assert!(!journal_path(&j.dst).exists());
        assert!(matches!(events.last(), Some(Event::Progress(p)) if *p == 100.0));
        // the new copy of a sparse file stays sparse
        assert!(is_sparse(&j.dst.join("blobs").join("sha256-6a0746a1ec1a")));

        undo(&j.src, fin.recycled_backup.as_ref().unwrap(), true).unwrap();
        assert!(!is_reparse(&j.src) && tree_hashes(&j.src) == before, "original back in place");
        assert_eq!(tree_hashes(&j.dst), before, "copy left alone");
    }

    #[test]
    fn interrupted_copy_resumes_from_the_journal() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let before = tree_hashes(&j.src);
        let probes = Probes { free_bytes: &|_| u64::MAX, running: &|_| false };
        let ctl = Control::default();
        let n = AtomicUsize::new(0);
        // stop part-way through the copy
        let err = run(&j, &r, &app, &ctl, &probes, |e| { if matches!(e, Event::Progress(_)) && n.fetch_add(1, Ordering::Relaxed) == 2 { ctl.cancel.store(true, Ordering::Relaxed); } }).unwrap_err();
        assert_eq!(err, "已停止");
        assert!(j.src.is_dir() && !is_reparse(&j.src), "source untouched after an interruption");
        assert_eq!(tree_hashes(&j.src), before);
        let journal: Journal = serde_json::from_slice(&fs::read(journal_path(&j.dst)).unwrap()).unwrap();
        assert!(!journal.done.is_empty() && journal.done.len() < before.len(), "partial journal: {}", journal.done.len());
        assert!(!fs::read_dir(j.dst.join("blobs")).unwrap().flatten().any(|e| e.file_name().to_string_lossy().ends_with(".part")), "no half-written files");

        let fin = run(&j, &r, &app, &Control::default(), &probes, |_| {}).unwrap();
        assert!(fin.linked);
        assert_eq!(tree_hashes(&j.src), before);
    }

    fn no_probes() -> Probes<'static> {
        Probes { free_bytes: &|_| u64::MAX, running: &|_| false }
    }

    /// Leave the target exactly as an interrupted run does: the files `pick` chooses copied and
    /// recorded in the journal, nothing else. Deterministic, unlike cancelling on a progress tick.
    fn interrupt_after(j: &Job, pick: impl Fn(&str) -> bool) -> Vec<String> {
        let mut journal = Journal { src: j.src.to_string_lossy().to_string(), dst: j.dst.to_string_lossy().to_string(), ..Default::default() };
        for (rel, _) in tree_hashes(&j.src) {
            if !pick(&rel) { continue; }
            let out = j.dst.join(&rel);
            fs::create_dir_all(out.parent().unwrap()).unwrap();
            fs::copy(j.src.join(&rel), &out).unwrap();
            journal.done.insert(RelKey::parse(&rel).unwrap(), (fs::metadata(&out).unwrap().len(), hex(&hash_file(&out).unwrap())));
        }
        fs::write(journal_path(&j.dst), serde_json::to_vec(&journal).unwrap()).unwrap();
        journal.done.into_keys().map(|k| k.to_string()).collect()
    }

    /// Change every byte of `p` but keep its length; optionally keep its modification time too,
    /// as tools that restore timestamps do.
    fn rewrite_same_len(p: &Path, keep_mtime: bool) {
        let t = fs::metadata(p).unwrap().modified().unwrap();
        let b: Vec<u8> = fs::read(p).unwrap().into_iter().map(|x| !x).collect();
        fs::write(p, &b).unwrap();
        let t = if keep_mtime { t } else { t + Duration::from_secs(3600) };
        File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }

    fn real(j: &Job, i: u8) -> PathBuf {
        j.src.join("blobs").join(format!("real{i}"))
    }

    #[test]
    fn resumes_an_interrupted_copy() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let before = tree_hashes(&j.src);
        let journaled = interrupt_after(&j, |rel| rel.contains("real"));
        assert!(!journaled.is_empty() && journaled.len() < before.len());
        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert!(fin.linked && fin.recycled_backup.is_some());
        assert_eq!(tree_hashes(&j.dst), before);
        assert_eq!(tree_hashes(&j.src), before, "readable through the old path");
    }

    #[test]
    fn a_journaled_file_rewritten_at_the_same_length_is_copied_again() {
        let (_d, r, app) = setup();
        let j = job(&r);
        interrupt_after(&j, |rel| rel.contains("real"));
        let stale = hex(&hash_file(&real(&j, 1)).unwrap());
        // same length and the same modification time: only the content tells it apart
        rewrite_same_len(&real(&j, 1), true);
        let now = tree_hashes(&j.src);
        assert_ne!(now[&format!("blobs{}real1", std::path::MAIN_SEPARATOR)], stale);
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(tree_hashes(&j.dst), now, "the new content was copied, not the stale journal entry");
        assert_eq!(tree_hashes(&j.src), now, "the old path shows the new content");
    }

    #[test]
    fn a_source_changed_after_its_copy_keeps_the_source_and_fails() {
        let (_d, r, app) = setup();
        let j = job(&r);
        interrupt_after(&j, |rel| rel.contains("real"));
        let victim = real(&j, 2);
        let mut changed = None;
        // the resumed run has copied everything (90%); the file changes before the switch
        let err = run(&j, &r, &app, &Control::default(), &no_probes(), |e| {
            if e == Event::Progress(90.0) && changed.is_none() {
                rewrite_same_len(&victim, false);
                changed = Some(fs::read(&victim).unwrap());
            }
        }).unwrap_err();
        assert!(err.contains("改动"), "{err}");
        assert!(j.src.is_dir() && !is_reparse(&j.src), "source folder stays where it was");
        assert_eq!(fs::read(&victim).unwrap(), changed.unwrap(), "the new content is kept in the source");
        assert!(journal_path(&j.dst).exists(), "still resumable");

        // retrying picks up the change
        let now = tree_hashes(&j.src);
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(tree_hashes(&j.dst), now);
    }

    #[test]
    fn a_source_rewritten_after_its_copy_with_the_same_length_and_time_is_caught() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let victim = real(&j, 4);
        let mut changed = None;
        // a fresh run has copied everything (90%); the file then gets new bytes but keeps its
        // length and modification time, so only its content tells it apart
        let err = run(&j, &r, &app, &Control::default(), &no_probes(), |e| {
            if e == Event::Progress(90.0) && changed.is_none() {
                rewrite_same_len(&victim, true);
                changed = Some(fs::read(&victim).unwrap());
            }
        }).unwrap_err();
        assert!(err.contains("改动"), "{err}");
        assert!(j.src.is_dir() && !is_reparse(&j.src), "source folder stays where it was");
        assert_eq!(fs::read(&victim).unwrap(), changed.unwrap(), "the new content is kept in the source");

        let now = tree_hashes(&j.src);
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(tree_hashes(&j.dst), now, "the retry copied the new content");
        assert_eq!(tree_hashes(&j.src), now);
    }

    /// Run a migration and, at the sync point after the switch's content check (98%: junction in
    /// place, backup not yet in the Recycle Bin), let `meddle` act on the backup folder by its path.
    /// Returns the result and what the backup held right after `meddle`.
    fn meddle_after_the_check<T>(j: &Job, r: &Roots, app: &Path, meddle: impl FnOnce(&Path) -> T) -> (Result<Finish, String>, BTreeMap<String, String>, Option<T>) {
        let backup = j.src.with_file_name("models.strandline-old");
        let mut meddle = Some(meddle);
        let (mut seen, mut kept) = (BTreeMap::new(), None);
        let res = run(j, r, app, &Control::default(), &no_probes(), |e| {
            if e == Event::Progress(98.0) && let Some(m) = meddle.take() {
                kept = Some(m(&backup));
                seen = tree_hashes(&backup);
            }
        });
        (res, seen, kept)
    }

    #[test]
    fn a_change_through_the_backup_after_the_check_puts_the_original_back() {
        type Meddle = fn(&Path);
        let cases: [(&str, Meddle); 4] = [
            // same length, same modification time: only the content tells it apart
            ("same size and time", |b| rewrite_same_len(&b.join("blobs").join("real5"), true)),
            ("new time", |b| rewrite_same_len(&b.join("blobs").join("real5"), false)),
            ("file added", |b| fs::write(b.join("blobs").join("added"), b"new").unwrap()),
            ("file removed", |b| fs::remove_file(b.join("blobs").join("real5")).unwrap()),
        ];
        for (name, meddle) in cases {
            let (_d, r, app) = setup();
            let j = job(&r);
            let before = tree_hashes(&j.src);
            let (res, seen, _) = meddle_after_the_check(&j, &r, &app, meddle);
            let err = res.expect_err(name);
            assert!(err.contains("改动") || err.contains("删掉"), "{name}: {err}");
            assert!(j.src.is_dir() && !is_reparse(&j.src), "{name}: the original folder is back at its path");
            assert!(!j.src.with_file_name("models.strandline-old").exists(), "{name}");
            assert_ne!(seen, before, "{name}: the meddling took effect");
            assert_eq!(tree_hashes(&j.src), seen, "{name}: nothing written through the backup is lost");
            assert!(journal_path(&j.dst).exists(), "{name}: still resumable");
        }
    }

    #[test]
    fn a_backup_the_bin_will_not_take_is_put_back_not_reported_done() {
        type Meddle = fn(&Path);
        let cases: [(&str, Option<Meddle>); 4] = [
            ("untouched", None),
            ("same size and time", Some(|b| rewrite_same_len(&b.join("blobs").join("real5"), true))),
            ("file added", Some(|b| fs::write(b.join("blobs").join("added"), b"new").unwrap())),
            ("file removed", Some(|b| fs::remove_file(b.join("blobs").join("real5")).unwrap())),
        ];
        let mut reported_done = Vec::new();
        for (name, mut meddle) in cases {
            let (_d, r, _app) = setup();
            let j = job(&r);
            // 16 files, so a check of the folder reports progress once, right after its last file
            for n in 0..8u8 { fs::write(j.src.join(format!("extra{n}")), [n]).unwrap(); }
            let backup = j.src.with_file_name("models.strandline-old");
            let mut seen = tree_hashes(&j.src);
            // the backup counts as app data, so the Recycle Bin refuses it (as it refuses a folder
            // over its size limit) and it would stay on disk, where anything after a last look at
            // it could still write to it through its path
            let res = run(&j, &r, &backup, &Control::default(), &no_probes(), |e| {
                if let Event::Progress(p) = e && p > 98.5 && let Some(m) = meddle.take() {
                    m(&backup);
                    seen = tree_hashes(&backup);
                }
            });
            let Err(err) = res else { reported_done.push(name); continue };
            assert!(err.contains("回收站") && err.contains(&j.src.display().to_string()), "{name}: {err}");
            assert!(j.src.is_dir() && !is_reparse(&j.src) && !backup.exists(), "{name}: the original is back at its path");
            assert_eq!(tree_hashes(&j.src), seen, "{name}");
            assert!(journal_path(&j.dst).exists(), "{name}: still resumable");
        }
        assert!(reported_done.is_empty(), "reported as done: {reported_done:?}");
    }

    #[test]
    fn a_retry_after_a_rollback_keeps_a_removed_file_removed() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let gone = Path::new("blobs").join("real5");
        let (res, seen, _) = meddle_after_the_check(&j, &r, &app, |b| fs::remove_file(b.join(&gone)).unwrap());
        res.unwrap_err();
        assert!(!j.src.join(&gone).exists() && j.dst.join(&gone).exists(), "rolled back; the earlier copy is still there");

        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(tree_hashes(&j.src), seen, "the old path shows the source as it is now");
        assert_eq!(tree_hashes(&j.dst), seen, "the copy of the removed file is gone too");
    }

    #[test]
    fn a_failed_put_back_says_where_the_original_is() {
        let (_d, r, app) = setup();
        let j = job(&r);
        // after the check, a program rewrites a file through the backup path and keeps it open:
        // the Recycle Bin cannot take the folder, and it cannot be renamed back either
        let (res, seen, writer) = meddle_after_the_check(&j, &r, &app, |b| {
            let p = b.join("blobs").join("real5");
            rewrite_same_len(&p, true);
            File::open(&p).unwrap()
        });
        let err = res.unwrap_err();
        drop(writer);
        let backup = j.src.with_file_name("models.strandline-old");
        assert!(err.contains(&backup.display().to_string()), "{err}");
        assert_eq!(tree_hashes(&backup), seen, "the original, with the late write, is intact at the reported path");
    }

    #[test]
    fn a_failed_restore_from_the_bin_says_where_the_original_is() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let backup = j.src.with_file_name("models.strandline-old");
        let mut seen = None;
        let err = run(&j, &r, &app, &Control::default(), &no_probes(), |e| {
            if e == Event::Progress(98.0) {
                rewrite_same_len(&backup.join("blobs").join("real5"), true);
                seen = Some(tree_hashes(&backup));
            }
            // the backup is in the Recycle Bin now; something takes its old name, so it cannot come back
            if e == Event::Progress(98.5) { fs::create_dir(&backup).unwrap(); }
        }).unwrap_err();
        assert!(err.contains("回收站") && err.contains(&backup.display().to_string()), "{err}");
        assert!(!is_reparse(&j.src) && !j.src.exists(), "the junction to the stale copy is gone");
        let bin = recycle::in_bin(&backup).unwrap();
        assert_eq!(tree_hashes(&bin), seen.unwrap(), "the original, with the late write, is intact in the bin");
        fs::remove_dir(&backup).unwrap();
        assert!(recycle::restore(std::slice::from_ref(&backup)).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn the_switch_check_refuses_a_file_someone_is_writing() {
        let (_d, r, _app) = setup();
        let p = real(&job(&r), 0);
        let writer = File::options().write(true).open(&p).unwrap();
        assert_eq!(hash_file_locked(&p).unwrap_err().raw_os_error(), Some(32));
        drop(writer);
        assert_eq!(hash_file_locked(&p).unwrap(), hash_file(&p).unwrap());
    }

    #[test]
    fn a_source_changed_while_it_is_read_is_not_committed() {
        let (_d, r, _app) = setup();
        let j = job(&r);
        let src = real(&j, 3);
        let out = r.drive.join("copy-of-real3");
        let mut once = false;
        let err = copy_verified(&src, &out, &AtomicBool::new(false), |_| {
            if !once { once = true; rewrite_same_len(&src, false); }
        }).unwrap_err();
        assert!(err.contains("改动"), "{err}");
        assert!(!out.exists(), "nothing committed");
        assert!(!r.drive.join("copy-of-real3.part").exists(), "no leftover part file");
    }

    /// Guard against the whole class: whatever happened to the source or the target between the
    /// interruption and the resume, the finished target equals the source byte for byte.
    #[test]
    fn a_resume_never_trusts_a_journal_entry_the_files_disagree_with() {
        let (_d, r, app) = setup();
        let j = job(&r);
        interrupt_after(&j, |_| true);
        rewrite_same_len(&real(&j, 0), true);
        rewrite_same_len(&real(&j, 1), false);
        fs::write(real(&j, 2), b"shorter now").unwrap();
        // the copy itself went bad without changing length
        rewrite_same_len(&j.dst.join("blobs").join("real3"), true);
        let now = tree_hashes(&j.src);
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(tree_hashes(&j.dst), now);
        assert_eq!(tree_hashes(&j.src), now);
    }

    /// `<dir>/in/<name>` with `len` bytes of non-trivial content, and an empty `<dir>/out`.
    fn one_file(dir: &Path, name: &str, len: usize) -> (PathBuf, PathBuf) {
        let (i, o) = (dir.join("in"), dir.join("out"));
        fs::create_dir_all(&i).unwrap();
        fs::create_dir_all(&o).unwrap();
        let src = i.join(name);
        fs::write(&src, (0..len).map(|k| (k % 251) as u8).collect::<Vec<u8>>()).unwrap();
        (src, o.join(name))
    }

    const USERS: &[u8] = b"someone else's half-finished download";

    #[test]
    fn copy_leaves_no_temp_file_behind() {
        let d = crate::testutil::tmp();
        let (src, out) = one_file(d.path(), "a.bin", CHUNK + 17);
        let (h, _) = copy_verified(&src, &out, &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(h, hex(&hash_file(&src).unwrap()));
        assert!(fs::read(&out).unwrap() == fs::read(&src).unwrap(), "copy differs from the source");
        assert_eq!(crate::testutil::names(out.parent().unwrap()), ["a.bin"]);
    }

    #[test]
    fn copy_never_touches_an_existing_part_file() {
        let d = crate::testutil::tmp();
        let (src, out) = one_file(d.path(), "a.bin", CHUNK + 17);
        let theirs = out.with_file_name("a.bin.part");
        fs::write(&theirs, USERS).unwrap();
        copy_verified(&src, &out, &AtomicBool::new(false), |_| {}).unwrap();
        assert!(fs::read(&theirs).ok().as_deref() == Some(USERS), "existing file changed or gone: {}", theirs.display());
        assert!(fs::read(&out).unwrap() == fs::read(&src).unwrap(), "copy differs from the source");
        assert_eq!(crate::testutil::names(out.parent().unwrap()), ["a.bin", "a.bin.part"]);
    }

    #[cfg(windows)]
    #[test]
    fn failed_copy_removes_only_its_own_temp_file() {
        let d = crate::testutil::tmp();
        let (src, out) = one_file(d.path(), "a.bin", 2 * CHUNK + 17);
        let theirs = out.with_file_name("a.bin.part");
        fs::write(&theirs, USERS).unwrap();
        // the first chunk copies, the second read fails
        let holder = File::open(&src).unwrap();
        crate::testutil::lock_from(&holder, CHUNK as u64);
        let mut seen = 0u64;
        let err = copy_verified(&src, &out, &AtomicBool::new(false), |n| seen += n).unwrap_err();
        drop(holder);
        assert_eq!(seen, CHUNK as u64, "failed part-way through, not before the copy started: {err}");
        assert!(fs::read(&theirs).ok().as_deref() == Some(USERS), "existing file changed or gone: {}", theirs.display());
        assert_eq!(crate::testutil::names(out.parent().unwrap()), ["a.bin.part"], "own temp file cleaned up, nothing else");
        assert!(src.exists());
    }

    #[test]
    fn stopped_copy_removes_only_its_own_temp_file() {
        let d = crate::testutil::tmp();
        let (src, out) = one_file(d.path(), "a.bin", 2 * CHUNK + 17);
        let theirs = out.with_file_name("a.bin.part");
        fs::write(&theirs, USERS).unwrap();
        let cancel = AtomicBool::new(false);
        let err = copy_verified(&src, &out, &cancel, |_| cancel.store(true, Ordering::Relaxed)).unwrap_err();
        assert_eq!(err, "已停止");
        assert!(fs::read(&theirs).ok().as_deref() == Some(USERS), "existing file changed or gone: {}", theirs.display());
        assert_eq!(crate::testutil::names(out.parent().unwrap()), ["a.bin.part"]);
    }

    #[test]
    fn temp_name_skips_every_taken_name() {
        let d = crate::testutil::tmp();
        let (src, out) = one_file(d.path(), "a.bin", 17);
        let taken = [out.with_file_name("a.bin.part"), out.with_file_name("a.bin.2.part")];
        for t in &taken { fs::write(t, USERS).unwrap(); }
        copy_verified(&src, &out, &AtomicBool::new(false), |_| {}).unwrap();
        for t in &taken { assert!(fs::read(t).ok().as_deref() == Some(USERS), "existing file changed or gone: {}", t.display()); }
        assert_eq!(crate::testutil::names(out.parent().unwrap()), ["a.bin", "a.bin.2.part", "a.bin.part"]);
    }

    /// Regression guard: the modules that write next to user files never open a file in a way that
    /// can truncate or replace one that is already there. Temporary files go through `OwnTemp`.
    #[test]
    fn copy_modules_never_truncate_existing_files() {
        for (module, text) in [("migrate.rs", include_str!("migrate.rs")), ("rules.rs", include_str!("rules.rs"))] {
            let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
            for banned in ["File::create", "truncate(true)", "fs::copy("] {
                assert!(!code.contains(banned), "{module} uses {banned}: create temporary files with OwnTemp (create_new) instead");
            }
            assert_eq!(code.matches("create_new(true)").count(), usize::from(module == "migrate.rs"), "{module}: only OwnTemp::create opens new files");
        }
    }

    /// A resumed migration whose target already holds a `<file>.part` for a file still to copy.
    #[test]
    fn resumed_migration_keeps_existing_part_files() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let before = tree_hashes(&j.src);
        let probes = Probes { free_bytes: &|_| u64::MAX, running: &|_| false };
        let ctl = Control::default();
        let n = AtomicUsize::new(0);
        run(&j, &r, &app, &ctl, &probes, |e| { if matches!(e, Event::Progress(_)) && n.fetch_add(1, Ordering::Relaxed) == 2 { ctl.cancel.store(true, Ordering::Relaxed); } }).unwrap_err();
        let journal: Journal = serde_json::from_slice(&fs::read(journal_path(&j.dst)).unwrap()).unwrap();
        let planted: Vec<PathBuf> = before.keys().filter(|k| !journal.done.contains_key(&RelKey::parse(k).unwrap()))
            .map(|k| { let p = j.dst.join(format!("{k}.part")); fs::create_dir_all(p.parent().unwrap()).unwrap(); fs::write(&p, USERS).unwrap(); p }).collect();
        assert!(!planted.is_empty());
        run(&j, &r, &app, &Control::default(), &probes, |_| {}).unwrap();
        for p in &planted { assert!(fs::read(p).ok().as_deref() == Some(USERS), "existing file changed or gone: {}", p.display()); }
        let copied: BTreeMap<String, String> = tree_hashes(&j.dst).into_iter().filter(|(k, _)| !k.ends_with(".part")).collect();
        assert_eq!(copied, before);
    }

    type Entry = (String, Option<(u64, Option<SystemTime>, String)>);

    /// Every file under `root` except those under `skip`: (path, size, modified, hash — of files up
    /// to 1 MiB, the sentinels and the journal among them), and the folders. Equal snapshots mean
    /// nothing was written, created, moved or removed there.
    fn snapshot_outside(root: &Path, skip: &Path) -> Vec<Entry> {
        let mut v: Vec<_> = jwalk::WalkDir::new(root).follow_links(false).skip_hidden(false).sort(true).into_iter().flatten()
            .filter(|e| !is_within(&e.path(), skip))
            .map(|e| {
                let p = e.path();
                let file = e.file_type.is_file().then(|| {
                    let m = fs::metadata(&p).unwrap();
                    (m.len(), m.modified().ok(), if m.len() <= 1 << 20 { hex(&hash_file(&p).unwrap()) } else { String::new() })
                });
                (p.to_string_lossy().to_string(), file)
            }).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// The journal sits next to the target and is read back as data: a key that is not a plain
    /// relative path (`..`, absolute, a drive prefix, a root, `.`, empty) must never become a path.
    /// The run fails as for any damaged journal, and nothing outside the target is touched — the
    /// sentinel files the forged keys point at, the source, the journal itself.
    #[test]
    fn a_forged_journal_key_fails_safe_and_touches_nothing_outside_the_target() {
        let mut failures = Vec::new();
        for case in ["parent", "parent backslash", "nested parent", "absolute", "verbatim", "drive prefix", "root", "root slash", "dot", "empty"] {
            let (dir, r, app) = setup();
            let j = job(&r);
            interrupt_after(&j, |rel| rel.contains("real"));
            // sentinels just outside the target
            let beside = j.dst.parent().unwrap().join("sentinel.txt");
            fs::write(&beside, b"outside the target, beside it").unwrap();
            let abs = r.drive.join("abs-sentinel.txt");
            fs::write(&abs, b"outside the target, elsewhere").unwrap();
            let abs_s = abs.to_string_lossy().to_string();
            let key = match case {
                "parent" => "../sentinel.txt".to_string(),
                "parent backslash" => r"..\sentinel.txt".to_string(),
                "nested parent" => "blobs/../../sentinel.txt".to_string(),
                "absolute" => abs_s.clone(),
                "verbatim" => format!(r"\?\{abs_s}"),
                "drive prefix" => format!("{}sentinel.txt", &abs_s[..2]),
                "root" => r"\sentinel.txt".to_string(),
                "root slash" => "/".to_string(),
                "dot" => ".".to_string(),
                _ => String::new(),
            };
            let jp = journal_path(&j.dst);
            let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&jp).unwrap()).unwrap();
            v["done"][key.as_str()] = serde_json::json!([29, hex(&hash_file(&beside).unwrap())]);
            fs::write(&jp, serde_json::to_vec(&v).unwrap()).unwrap();

            let before = snapshot_outside(dir.path(), &j.dst);
            let res = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {});
            let after = snapshot_outside(dir.path(), &j.dst);
            match &res {
                Err(e) if e.contains("迁移日志") && e.contains("损坏") => {}
                other => failures.push(format!("{case} ({key:?}): expected a damaged-journal failure, got {other:?}")),
            }
            if before != after {
                let gone: Vec<_> = before.iter().filter(|x| !after.contains(x)).map(|x| &x.0).collect();
                let new: Vec<_> = after.iter().filter(|x| !before.contains(x)).map(|x| &x.0).collect();
                failures.push(format!("{case} ({key:?}): outside the target changed; before-only {gone:?}, after-only {new:?}"));
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    /// A journal write that fails part-way must leave the previous journal whole and parseable, and
    /// no temporary file next to it. The failure is a real I/O error with no hook in the code under
    /// test: another handle locks the journal from just past its current end, so reading it still
    /// works, but rewriting it in place once it grows (after the last file is copied) truncates it and
    /// then fails to write the new content.
    #[cfg(windows)]
    #[test]
    fn a_journal_write_that_fails_part_way_leaves_the_old_journal_whole() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let last = "blobs/real5";
        let keys = interrupt_after(&j, |rel| Path::new(rel) != Path::new(last));
        let jp = journal_path(&j.dst);
        let old_len = fs::metadata(&jp).unwrap().len();
        let beside = crate::testutil::names(jp.parent().unwrap());
        let ctl = Control::default();
        {
            let lock = File::open(&jp).unwrap();
            crate::testutil::lock_from(&lock, old_len + 40);
            // stop at the next check once the last file has been copied (and the journal saved)
            let stop = |_: &[String]| { let copied = j.dst.join(last).exists(); if copied { ctl.cancel.store(true, Ordering::Relaxed); } copied };
            let probes = Probes { free_bytes: &|_| u64::MAX, running: &stop };
            let res = run(&j, &r, &app, &ctl, &probes, |_| {});
            assert!(res.is_err(), "{res:?}");
        }
        let now = fs::read(&jp).unwrap();
        let parsed = serde_json::from_slice::<serde_json::Value>(&now);
        let done: Vec<String> = parsed.as_ref().ok().and_then(|v| v["done"].as_object()).map(|m| m.keys().cloned().collect()).unwrap_or_default();
        assert!(parsed.is_ok() && keys.iter().all(|k| done.contains(k)), "journal damaged: {} bytes ({old_len} before): {:?}", now.len(), String::from_utf8_lossy(&now));
        assert_eq!(crate::testutil::names(jp.parent().unwrap()), beside, "no temporary file left next to the journal");
    }

    /// Writing the journal fails part-way (after half of it, or after the fsync and before the
    /// rename): the previous journal stays byte for byte, and no temporary file is left beside it.
    #[test]
    fn a_failed_journal_write_keeps_the_old_journal_and_leaves_no_temp_file() {
        let dir = crate::testutil::tmp();
        let jp = journal_path(&dir.path().join("models"));
        let old = Journal { src: "a".into(), dst: "b".into(), done: [(RelKey::parse("x/y").unwrap(), (1, "00".into()))].into(), ..Default::default() };
        write_journal(&jp, &old).unwrap();
        let old_bytes = fs::read(&jp).unwrap();
        let beside = crate::testutil::names(dir.path());
        assert_eq!(beside, [".models.strandline-migrate.json"]);
        let new = Journal { src: "a".into(), dst: "b".into(), done: [(RelKey::parse("z").unwrap(), (2, "11".into()))].into(), ..Default::default() };
        for at in [FailAt::MidWrite, FailAt::BeforeRename] {
            FAIL_AT.with(|f| f.set(Some(at)));
            let res = write_journal(&jp, &new);
            FAIL_AT.with(|f| f.set(None));
            assert!(res.as_ref().is_err_and(|e| e.contains("injected failure")), "{at:?}: {res:?}");
            assert_eq!(fs::read(&jp).unwrap(), old_bytes, "{at:?}: the old journal is whole");
            assert_eq!(crate::testutil::names(dir.path()), beside, "{at:?}: no temporary file left");
        }
        // a taken temp name is never reused or removed, and the write still lands
        fs::write(dir.path().join(".models.strandline-migrate.json.part"), USERS).unwrap();
        write_journal(&jp, &new).unwrap();
        assert_eq!(load_journal(&jp).unwrap().unwrap().done.keys().map(|k| k.to_string()).collect::<Vec<_>>(), ["z"]);
        assert_eq!(fs::read(dir.path().join(".models.strandline-migrate.json.part")).unwrap(), USERS);
        assert_eq!(crate::testutil::names(dir.path()), [".models.strandline-migrate.json", ".models.strandline-migrate.json.part"]);
    }

    #[test]
    fn journal_keys_are_plain_relative_paths() {
        for ok in ["a", "blobs/real0", r"blobs\sha256-6a", "manifests/qwen2/latest", "a b", ".hidden", "..x", "x..y"] {
            assert!(RelKey::parse(ok).is_ok(), "{ok:?} refused");
        }
        for bad in ["", ".", "./", "..", "../x", r"..\x", "a/../../x", "a/..", "/", r"\", r"\x", "/x", "C:", "C:x", r"C:\x", r"\?\C:\x", r"\server\share\x", "a:b", "x.", "x ", ".. ", "a\0b"] {
            assert!(RelKey::parse(bad).is_err(), "{bad:?} accepted");
        }
        // a journal holding one is damaged as a whole, never partly used
        let dir = crate::testutil::tmp();
        let jp = dir.path().join("j.json");
        fs::write(&jp, br#"{"src":"a","dst":"b","done":{"ok":[1,"00"],"../x":[1,"00"]}}"#).unwrap();
        assert!(load_journal(&jp).is_err());
        fs::write(&jp, br#"{"src":"a","dst":"b","done":{"ok":[1,"00"]"#).unwrap();
        assert!(load_journal(&jp).is_err(), "cut short");
        assert!(load_journal(&dir.path().join("none.json")).unwrap().is_none());
    }

    /// Regression guard for the journal (what it stops is spelled out per check):
    /// - the journal is read only by `load_journal` and written only by `write_journal` (no
    ///   `fs::write`, `fs::read` or JSON (de)serialising anywhere else in the module), so every write
    ///   is the atomic temp-file-and-rename one and every read validates the keys;
    /// - `Journal::done` is keyed by `RelKey`, whose field is private to its own module, which is
    ///   built only by `RelKey::parse` (deserialising included) and has no `AsRef<Path>`/`Deref`/
    ///   `Borrow`: a key cannot be joined to a folder except through `RelKey::under`.
    #[test]
    fn journal_access_goes_through_the_checked_functions() {
        let text = include_str!("migrate.rs");
        let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        let body = |sig: &str| {
            let start = code.find(sig).unwrap_or_else(|| panic!("{sig} not found"));
            &code[start..start + code[start..].find("\n}\n").unwrap()]
        };
        assert!(!code.contains("fs::write("), "write the journal with write_journal (atomic), not fs::write");
        for (needle, owner) in [("fs::read(", "fn load_journal("), ("serde_json::from_slice", "fn load_journal("), ("serde_json::to_vec", "fn write_journal(")] {
            assert_eq!(code.matches(needle).count(), 1, "{needle} outside {owner}");
            assert!(body(owner).contains(needle), "{needle} outside {owner}");
        }
        assert!(body("fn write_journal(").contains("OwnTemp::create(") && body("fn write_journal(").contains(".place(path)"));
        assert!(body("struct Journal").contains("done: BTreeMap<RelKey,"), "journal keys must be RelKey");
        let key = body("mod key {");
        assert!(key.contains("pub struct RelKey(String);"), "RelKey's field must stay private");
        assert_eq!(code.matches("RelKey(").count(), 2, "RelKey is built only in RelKey::parse");
        assert!(key.contains("Ok(RelKey(s.to_string()))"));
        assert!(!key.lines().any(|l| l.contains("derive(") && l.contains("Deserialize")), "RelKey must deserialize through parse");
        assert!(key.contains("RelKey::parse(&String::deserialize(d)?)"));
        for leak in ["AsRef", "Deref", "Borrow", "impl From"] {
            assert!(!key.contains(leak), "RelKey must not turn into a path except through under ({leak})");
        }
    }

    // ---- hard kills: a child process runs the migration and aborts at a chosen point, as killing
    // the app in Task Manager or a power cut would (no unwinding, no destructors, no cleanup)

    const CRASH_ENV: &str = "STRANDLINE_TEST_CRASH";

    /// Run the migration of `job(r)` in a child process (this test binary, running the ignored
    /// test `crash_child`) that aborts at the first progress event in `from..to` — or, with
    /// `on_part`, as soon as any temporary `.part` file of its own appears next to or inside the
    /// target. Returns what the child printed.
    fn crash_at(root: &Path, app: &Path, from: f64, to: f64, on_part: bool) -> String {
        crash_at_with_link(root, app, from, to, on_part, true)
    }

    fn crash_at_with_link(root: &Path, app: &Path, from: f64, to: f64, on_part: bool, link: bool) -> String {
        crate::testutil::note_recycled(root);
        let exe = std::env::current_exe().unwrap();
        let out = std::process::Command::new(exe)
            .args(["--ignored", "--exact", "migrate::tests::crash_child", "--nocapture", "--test-threads=1"])
            .env(CRASH_ENV, format!("{}|{}|{from}|{to}|{on_part}|{link}", root.display(), app.display()))
            .output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success() && text.contains("ABORT"), "the child should have aborted:\n{text}");
        text
    }

    #[test]
    #[ignore = "child process of the hard-kill tests (crash_at); does nothing on its own"]
    fn crash_child() {
        let Ok(spec) = std::env::var(CRASH_ENV) else { return };
        let v: Vec<&str> = spec.split('|').collect();
        let (root, app) = (PathBuf::from(v[0]), PathBuf::from(v[1]));
        let (from, to): (f64, f64) = (v[2].parse().unwrap(), v[3].parse().unwrap());
        let link = v.get(5).map(|s| *s != "false").unwrap_or(true);
        let r = Roots::for_sandbox(&root);
        let j = Job { link, ..job(&r) };
        let abort = |why: String| {
            println!("ABORT {why}");
            std::io::stdout().flush().unwrap();
            std::process::abort();
        };
        let on_part = v[4] == "true";
        let around = j.dst.parent().unwrap().to_path_buf();
        let jp = journal_path(&j.dst);
        let res = run(&j, &r, &app, &Control::default(), &no_probes(), |e| {
            if let Event::Progress(p) = e {
                // Abort synchronously on the copy thread while a `.part` file is open and unplaced,
                // avoiding any race between a background poller and `OwnTemp::place`.
                if on_part
                    && p > 0.0
                    && p <= 90.0
                    && jp.exists()
                    && let Some(part) = parts_under(&around)
                        .into_iter()
                        .find(|p| p.file_name().is_some_and(|n| n != "theirs.part"))
                {
                    abort(format!("while {} exists (at {p:.2}%)", part.display()));
                }
                if p >= from && p < to { abort(format!("at {p:.2}")); }
            }
        });
        panic!("finished without reaching the crash point: {res:?}");
    }

    /// The setup plus enough small files that the switch's content check reports progress (every
    /// 16 files) while it runs, so a crash can land in it.
    fn crash_setup() -> (crate::testutil::TestDir, Roots, PathBuf, BTreeMap<String, String>) {
        let (d, r, app) = setup();
        let j = job(&r);
        for n in 0..20u8 { fs::write(j.src.join("blobs").join(format!("extra{n}")), [n; 64]).unwrap(); }
        let before = tree_hashes(&j.src);
        (d, r, app, before)
    }

    fn backup_of(j: &Job) -> PathBuf {
        j.src.with_file_name("models.strandline-old")
    }

    /// Files under `dir` whose name ends in `.part`, anywhere below it.
    fn parts_under(dir: &Path) -> Vec<PathBuf> {
        jwalk::WalkDir::new(dir).skip_hidden(false).into_iter().flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part")).map(|e| e.path()).collect()
    }

    /// Scenario C (Silas, 2026-12-04): killed while the switch re-checks the renamed original.
    /// The original folder must come back to its path and the retry must finish the migration.
    #[test]
    fn f1_a_crash_during_the_switch_check_is_put_right_on_retry() {
        let (d, r, app, before) = crash_setup();
        let j = job(&r);
        crash_at(&d.path().join("sb"), &app, 96.0001, 98.0, false);
        assert!(backup_of(&j).is_dir(), "the crash landed after the rename");
        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).expect("the retry puts the original back and finishes");
        assert!(fin.linked && fin.recycled_backup.is_some());
        assert_eq!(tree_hashes(&j.src), before, "the old path shows the original content");
        assert_eq!(tree_hashes(&j.dst), before);
        assert!(!backup_of(&j).exists(), "no orphaned backup left on disk");
    }

    /// Scenario C2: after the crash, the app recreated its folder at the old path and wrote a file
    /// into it. The retry must neither recycle the verified copy nor touch either folder.
    #[test]
    fn f1_a_folder_an_app_recreated_after_the_crash_never_costs_the_copy() {
        let (d, r, app, before) = crash_setup();
        let j = job(&r);
        crash_at(&d.path().join("sb"), &app, 96.0001, 98.0, false);
        let fresh = j.src.join("blobs").join("new-by-app");
        fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        fs::write(&fresh, b"written by the app after the crash").unwrap();
        let err = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).expect_err("must not resume over the recreated folder");
        assert!(err.contains(&backup_of(&j).display().to_string()), "the error says where the original is: {err}");
        assert_eq!(tree_hashes(&backup_of(&j)), before, "the original is intact");
        assert_eq!(tree_hashes(&j.dst), before, "every verified copy is still in the new location");
        assert_eq!(fs::read(&fresh).unwrap(), b"written by the app after the crash", "the app's new file is untouched");
        assert!(!is_reparse(&j.src));
    }

    /// The app recreated only empty folders at the old path: they are cleared and the original
    /// comes back.
    #[test]
    fn f1_empty_folders_an_app_recreated_give_way_to_the_original() {
        let (d, r, app, before) = crash_setup();
        let j = job(&r);
        crash_at(&d.path().join("sb"), &app, 96.0001, 98.0, false);
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        fs::create_dir_all(j.src.join("manifests")).unwrap();
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).expect("resumes with the original back in place");
        assert_eq!(tree_hashes(&j.src), before);
        assert_eq!(tree_hashes(&j.dst), before);
    }

    /// Whatever the reason, a source holding far fewer of the files the journal recorded is not the
    /// folder that was being copied: refuse to resume rather than recycle the copies.
    #[test]
    fn f1_a_source_far_behind_its_journal_is_not_resumed() {
        let (_d, r, app) = setup();
        let j = job(&r);
        interrupt_after(&j, |_| true);
        let copy = tree_hashes(&j.dst);
        for i in 0..6u8 { fs::remove_file(real(&j, i)).unwrap(); }
        let err = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).expect_err("refused");
        assert!(err.contains("迁移日志"), "{err}");
        assert_eq!(tree_hashes(&j.dst), copy, "no verified copy went to the Recycle Bin");
        assert!(journal_path(&j.dst).exists());
    }

    /// Scenario B2: killed in the middle of a file copy. The resumed run must leave no temporary
    /// file of its own anywhere in or next to the target, and keep the user's own `.part` file.
    #[test]
    fn f2_a_crash_mid_copy_leaves_no_part_file_behind() {
        let (d, r, app, before) = crash_setup();
        let j = job(&r);
        let said = crash_at(&d.path().join("sb"), &app, f64::MAX, f64::MAX, true);
        assert!(!parts_under(j.dst.parent().unwrap()).is_empty(), "the crash left a temporary file: {said}");
        // a `.part` file of the user's own lands in the target before the retry
        let theirs = j.dst.join("manifests").join("theirs.part");
        fs::create_dir_all(theirs.parent().unwrap()).unwrap();
        fs::write(&theirs, USERS).unwrap();
        run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert_eq!(parts_under(j.dst.parent().unwrap()), std::slice::from_ref(&theirs), "only the user's own .part is left");
        assert_eq!(fs::read(&theirs).unwrap(), USERS);
        let copied: BTreeMap<String, String> = tree_hashes(&j.dst).into_iter().filter(|(k, _)| !k.ends_with(".part")).collect();
        assert_eq!(copied, before);
    }

    /// Scenarios D and E: killed after the junction was made (backup still on disk, or already in
    /// the Recycle Bin). The retry must put things right and finish with something to undo.
    #[test]
    fn f3_a_crash_after_the_junction_is_put_right_and_can_be_undone() {
        for (name, from, to) in [("junction made", 98.0, 98.5), ("backup in the bin", 98.5, 99.99)] {
            let (d, r, app, before) = crash_setup();
            let j = job(&r);
            crash_at(&d.path().join("sb"), &app, from, to, false);
            assert!(is_reparse(&j.src), "{name}: the crash landed after the junction");
            let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap_or_else(|e| panic!("{name}: {e}"));
            let backup = fin.recycled_backup.expect(name);
            assert_eq!(tree_hashes(&j.src), before, "{name}");
            undo(&j.src, &backup, true).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(!is_reparse(&j.src) && tree_hashes(&j.src) == before, "{name}: original back in place");
        }
    }

    /// The app's start-up after a hard kill at every point of the switch (scenarios C, C2, D, E, F):
    /// each migration that was under way is put right before anything else runs, and the user is
    /// told. A finished migration whose record was lost (F: killed after the journal was removed)
    /// gets its undo record, and undoing it brings the original back.
    #[test]
    fn f3_startup_puts_right_a_migration_killed_at_any_point_of_the_switch() {
        use crate::store::{PendingMigration, Store};
        for (name, from, to) in [("C check", 96.0001, 98.0), ("C2 app recreated", 96.0001, 98.0), ("D junction made", 98.0, 98.5), ("E backup in the bin", 98.5, 99.99), ("F journal removed", 100.0, f64::MAX)] {
            let (d, r, app, before) = crash_setup();
            let j = job(&r);
            let pending = PendingMigration { move_id: "m_ollama".into(), src: j.src.to_string_lossy().to_string(), dst: j.dst.to_string_lossy().to_string(), link: Some(true), ..Default::default() };
            let store_dir = d.path().join("store");
            let mut st = Store::open(store_dir.clone());
            st.data.migrating.push(pending);
            st.save();
            crash_at(&d.path().join("sb"), &app, from, to, false);
            let fresh = j.src.join("new-by-app");
            if name.starts_with("C2") {
                fs::create_dir_all(&j.src).unwrap();
                fs::write(&fresh, b"new").unwrap();
            }

            let mut st = Store::open(store_dir.clone());
            crate::actions::recover_migrations(&mut st);
            // C2 cannot be put right without the user: its entry stays for the next try
            let left = usize::from(name.starts_with("C2"));
            assert_eq!(st.data.migrating.len(), left, "{name}: handled once");
            assert_eq!(Store::open(store_dir.clone()).data.migrating.len(), left, "{name}: and saved");
            let said: Vec<String> = st.data.activity.iter().map(|e| format!("[{}] {} {}", e.kind, e.title, e.detail)).collect();
            match name {
                n if n.starts_with("C2") => {
                    assert!(said.iter().any(|t| t.starts_with("[note]") && t.contains(&backup_of(&j).display().to_string())), "{name}: says where the original is: {said:?}");
                    assert_eq!(tree_hashes(&backup_of(&j)), before, "{name}: the original is intact");
                    assert_eq!(fs::read(&fresh).unwrap(), b"new", "{name}");
                    assert_eq!(tree_hashes(&j.dst), before, "{name}: the copy is intact");
                }
                n if n.starts_with('F') => {
                    assert!(is_reparse(&j.src), "{name}: the migration had finished");
                    let (id, rec) = st.data.undo.iter().find(|(_, u)| u.migration.is_some()).unwrap_or_else(|| panic!("{name}: no undo record: {said:?}"));
                    assert!(st.data.activity.iter().any(|e| e.receipt.as_deref() == Some(id.as_str()) && !e.undo.is_empty()), "{name}: undo offered in the activity log");
                    let (src, backup, in_bin) = rec.migration.clone().unwrap();
                    assert!(in_bin);
                    undo(Path::new(&src), Path::new(&backup), in_bin).unwrap_or_else(|e| panic!("{name}: {e}"));
                    assert!(!is_reparse(&j.src) && tree_hashes(&j.src) == before, "{name}: original back in place");
                }
                _ => {
                    assert!(said.iter().any(|t| t.contains("已放回原处")), "{name}: {said:?}");
                    assert!(!is_reparse(&j.src) && tree_hashes(&j.src) == before, "{name}: the original is back at its path");
                    assert!(backups_on_disk(&j.src).is_empty(), "{name}");
                    // and the retry finishes the migration
                    run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap_or_else(|e| panic!("{name}: {e}"));
                    assert_eq!(tree_hashes(&j.src), before, "{name}");
                }
            }
        }
    }

    /// A journal written before the switch was recorded (0.1.3 and earlier) still leads back to
    /// the original: the one backup beside a source that is gone, or holds only empty folders.
    #[test]
    fn f1_a_switch_cut_short_under_an_older_journal_is_put_right_too() {
        for recreated in [false, true] {
            let (d, r, app, before) = crash_setup();
            let j = job(&r);
            crash_at(&d.path().join("sb"), &app, 96.0001, 98.0, false);
            let jp = journal_path(&j.dst);
            let mut v: serde_json::Value = serde_json::from_slice(&fs::read(&jp).unwrap()).unwrap();
            assert!(v.as_object_mut().unwrap().remove("switch").is_some(), "the new journal records the switch");
            fs::write(&jp, serde_json::to_vec(&v).unwrap()).unwrap();
            if recreated { fs::create_dir_all(j.src.join("blobs")).unwrap(); }
            assert_eq!(recover(&j.src, &j.dst), Ok(Recovery::PutBack(backup_of(&j))));
            assert_eq!(tree_hashes(&j.src), before);
            run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
            assert_eq!(tree_hashes(&j.src), before);
        }
    }

    #[test]
    fn backup_names_are_recognised_exactly() {
        let src = Path::new(r"C:\x\models");
        assert_eq!(backup_path(src, 1), Path::new(r"C:\x\models.strandline-old"));
        assert_eq!(backup_path(src, 3), Path::new(r"C:\x\models.strandline-old3"));
        for (name, n) in [("models.strandline-old", Some(1)), ("Models.Strandline-Old2", Some(2)), ("models.strandline-old17", Some(17)),
            ("models.strandline-old1", None), ("models.strandline-old02", None), ("models.strandline-old+3", None), ("models.strandline-oldx", None), ("models2.strandline-old", None), ("other.strandline-old", None)] {
            assert_eq!(backup_index(src, name), n, "{name}");
        }
    }

    #[test]
    fn pauses_while_the_app_runs_and_refuses_unsafe_jobs() {
        let (_d, r, app) = setup();
        let j = job(&r);
        let ctl = Control::default();
        let calls = AtomicUsize::new(0);
        // "Ollama" runs for the first few checks, then quits; the user presses 重试 when paused
        let running = |_: &[String]| calls.fetch_add(1, Ordering::Relaxed) < 3;
        let probes = Probes { free_bytes: &|_| u64::MAX, running: &running };
        let mut paused = 0;
        run(&j, &r, &app, &ctl, &probes, |e| if let Event::Paused(_, m) = e { paused += 1; assert!(m.contains("Ollama")); ctl.paused.store(false, Ordering::Relaxed); }).unwrap();
        assert!(paused >= 1);

        let tight = Probes { free_bytes: &|_| 1024, running: &|_| false };
        let j2 = Job { src: r.user.join("Datasets"), dst: r.drive.join("_moved").join("Datasets"), ..job(&r) };
        assert!(run(&j2, &r, &app, &Control::default(), &tight, |_| {}).unwrap_err().contains("空间不够"));
        let bad = Job { src: r.windows.clone(), dst: r.drive.join("_moved").join("Windows"), ..job(&r) };
        assert!(preflight(&bad, &r, &app, &tight).unwrap_err().contains("不能迁移"));
        let inside = Job { src: r.user.join("Datasets"), dst: r.user.join("Datasets").join("x"), ..job(&r) };
        assert!(preflight(&inside, &r, &app, &Probes { free_bytes: &|_| u64::MAX, running: &|_| false }).is_err());
    }

    /// Cross-version upgrade from 0.1.2 (`parts: None` in an existing journal on disk): inline
    /// `<rel>.part` and `<rel>.<2..=1000>.part` files matching pending source files cannot be proven
    /// to be 0.1.2's own (it skipped names already taken), so they are moved whole into a folder
    /// beside the target, never deleted or recycled, and the result names that folder. `.part` files
    /// that also exist in `src`, belong to an already-verified file, or match no source file stay.
    #[test]
    fn legacy_012_journal_sets_aside_inline_part_files_of_unclear_ownership() {
        let (_d, r, app) = setup();
        let j = job(&r);
        // User's own `.part` file inside `src`: must be migrated and preserved, never recycled
        let src_own_part = j.src.join("blobs").join("keep-me.part");
        fs::write(&src_own_part, b"legitimate source .part file").unwrap();
        let before = tree_hashes(&j.src);

        // Simulate an interrupted 0.1.2 run: journal on disk has `parts: None`, `blobs\real0` is
        // already copied and recorded in `done`, while `blobs\real1` and `blobs\real2` are pending
        fs::create_dir_all(j.dst.join("blobs")).unwrap();
        fs::create_dir_all(j.dst.join("manifests")).unwrap();
        let real0_src = j.src.join("blobs").join("real0");
        let real0_dst = j.dst.join("blobs").join("real0");
        let (h0, st0) = copy_verified(&real0_src, &real0_dst, &AtomicBool::new(false), |_| {}).unwrap();
        let mut legacy_done = BTreeMap::new();
        legacy_done.insert(RelKey::parse(r"blobs\real0").unwrap(), (st0.len, h0));
        let jp = journal_path(&j.dst);
        let legacy_json = serde_json::json!({
            "src": j.src.to_string_lossy(),
            "dst": j.dst.to_string_lossy(),
            "done": { r"blobs\real0": [st0.len, legacy_done.values().next().unwrap().1] }
        });
        fs::write(&jp, serde_json::to_vec(&legacy_json).unwrap()).unwrap();

        // 0.1.2 inline leftovers for pending files (<base>.part and <base>.2.part)
        let stale1 = j.dst.join("blobs").join("real1.part");
        let stale2 = j.dst.join("blobs").join("real2.2.part");
        fs::write(&stale1, b"0.1.2 interrupted chunk 1").unwrap();
        fs::write(&stale2, b"0.1.2 interrupted chunk 2").unwrap();

        // Unrelated user `.part` in dst (no matching <base> in src) + `.part` next to already-done real0
        let unrelated = j.dst.join("manifests").join("browser-download.part");
        let beside_done = j.dst.join("blobs").join("real0.part");
        fs::write(&unrelated, USERS).unwrap();
        fs::write(&beside_done, USERS).unwrap();

        // a folder of that name is already taken (someone else's): never reused
        fs::create_dir_all(legacy_parts_dir(&j.dst, 1)).unwrap();
        fs::write(legacy_parts_dir(&j.dst, 1).join("theirs.txt"), USERS).unwrap();

        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();

        // Both candidates are out of the target, byte for byte in a new folder beside it, and the
        // result says where and how many (the Recycle Bin holds neither)
        let aside = legacy_parts_dir(&j.dst, 2);
        assert_eq!(fin.set_aside, Some((aside.clone(), 2)));
        assert!(!stale1.exists() && !stale2.exists(), "candidates are no longer in the target");
        assert_eq!(fs::read(aside.join("blobs").join("real1.part")).unwrap(), b"0.1.2 interrupted chunk 1");
        assert_eq!(fs::read(aside.join("blobs").join("real2.2.part")).unwrap(), b"0.1.2 interrupted chunk 2");
        assert!(recycle::in_bin(&stale1).is_err() && recycle::in_bin(&stale2).is_err(), "never sent to the Recycle Bin");
        assert_eq!(crate::testutil::names(&legacy_parts_dir(&j.dst, 1)), ["theirs.txt"], "the taken folder is untouched");

        // Unrelated `.part`, `.part` beside already-completed real0, and `src`'s own `keep-me.part` stay
        assert_eq!(fs::read(&unrelated).ok().as_deref(), Some(USERS));
        assert_eq!(fs::read(&beside_done).ok().as_deref(), Some(USERS));
        assert_eq!(fs::read(j.dst.join("blobs").join("keep-me.part")).unwrap(), b"legitimate source .part file");

        let copied: BTreeMap<String, String> = tree_hashes(&j.dst).into_iter()
            .filter(|(k, _)| k != r"manifests\browser-download.part" && k != r"blobs\real0.part")
            .collect();
        assert_eq!(copied, before);
    }

    /// Unlinked migration (`link: false`) killed at every point of the switch — including scenario F
    /// (after the journal is removed, before `strandline.json` records the undo entry) — puts things
    /// right at start-up and still creates a working `UndoRecord`.
    #[test]
    fn unlinked_migration_startup_recovers_all_switch_crashes_including_scenario_f() {
        use crate::store::{PendingMigration, Store};
        for (name, from, to) in [("C check", 96.0001, 98.0), ("E backup in the bin", 98.5, 99.99), ("F journal removed", 100.0, f64::MAX)] {
            let (d, r, app, before) = crash_setup();
            let j = Job { link: false, ..job(&r) };
            let pending = PendingMigration {
                move_id: "m_ollama".into(),
                src: j.src.to_string_lossy().to_string(),
                dst: j.dst.to_string_lossy().to_string(),
                link: Some(false),
                ..Default::default()
            };
            let store_dir = d.path().join("store");
            let mut st = Store::open(store_dir.clone());
            st.data.migrating.push(pending);
            st.save();

            crash_at_with_link(&d.path().join("sb"), &app, from, to, false, false);

            let mut st = Store::open(store_dir.clone());
            crate::actions::recover_migrations(&mut st);
            assert!(st.data.migrating.is_empty(), "{name}: pending entry consumed");
            let said: Vec<String> = st.data.activity.iter().map(|e| format!("[{}] {} {}", e.kind, e.title, e.detail)).collect();

            if name.starts_with('F') {
                assert!(!j.src.exists() && !is_reparse(&j.src), "{name}: unlinked source moved away");
                assert_eq!(tree_hashes(&j.dst), before, "{name}: destination has full verified copy");
                let (id, rec) = st.data.undo.iter().find(|(_, u)| u.migration.is_some())
                    .unwrap_or_else(|| panic!("{name}: scenario F for link:false lost its UndoRecord! activity={said:?}"));
                let act = st.data.activity.iter().find(|e| e.receipt.as_deref() == Some(id.as_str())).expect("activity entry");
                assert!(act.detail.contains("没有保留联接"), "{name}: detail should reflect link=false: {}", act.detail);
                let (src, backup, in_bin) = rec.migration.clone().unwrap();
                assert!(in_bin);
                undo(Path::new(&src), Path::new(&backup), in_bin).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(j.src.is_dir() && !is_reparse(&j.src) && tree_hashes(&j.src) == before, "{name}: undo restored original");
            } else {
                assert!(said.iter().any(|t| t.contains("已放回原处")), "{name}: {said:?}");
                assert!(j.src.is_dir() && !is_reparse(&j.src) && tree_hashes(&j.src) == before, "{name}: original put back");
                let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap_or_else(|e| panic!("{name}: {e}"));
                assert!(!fin.linked && !j.src.exists() && tree_hashes(&j.dst) == before, "{name}: retry finished unlinked");
            }
        }
    }

    #[test]
    fn failed_post_verify_commit_hook_puts_original_back_from_recycle_bin() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let before = tree_hashes(&j.src);
        let fail_hook = || Err("模拟写环境变量失败".to_string());
        let revert = || Ok(());
        let err = run_with_commit(&j, &r, &app, &Control::default(), &no_probes(), |_| {}, Some(&Commit { apply: &fail_hook, revert: &revert, aside: &|_| Ok(()) }))
            .expect_err("commit hook failure at 99.9% must fail the migration");
        assert!(err.contains("模拟写环境变量失败"), "{err}");
        assert!(j.src.is_dir() && !is_reparse(&j.src), "original folder restored from Recycle Bin to src");
        assert_eq!(tree_hashes(&j.src), before, "original content intact");
        assert!(backups_on_disk(&j.src).is_empty(), "no .strandline-old left beside src");
    }

    /// Scenario F for an unlinked move (journal gone, record not saved yet) after Ollama recreated
    /// an empty folder skeleton at the old path: still recognised as finished, so the record is made.
    #[test]
    fn unlinked_scenario_f_is_recognised_after_the_app_recreates_empty_folders() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        fs::create_dir_all(j.src.join("manifests").join("registry")).unwrap();
        assert_eq!(recover_for(&j.src, &j.dst, false).unwrap(), Recovery::Finished(fin.recycled_backup.clone().unwrap()));
        // a real file there is not a skeleton: nothing is assumed
        fs::write(j.src.join("blobs").join("new.bin"), b"x").unwrap();
        assert_eq!(recover_for(&j.src, &j.dst, false).unwrap(), Recovery::Nothing);
    }

    /// A journal that cannot be removed at the end would make the next start-up take the finished
    /// migration for a switch cut short: the migration is rolled back (original back from the bin,
    /// the commit reverted) and reported failed, never done.
    #[test]
    fn a_journal_that_cannot_be_removed_rolls_the_migration_back() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let before = tree_hashes(&j.src);
        let applied = AtomicUsize::new(0);
        let reverted = AtomicUsize::new(0);
        let apply = || { applied.fetch_add(1, Ordering::Relaxed); Ok(()) };
        let revert = || { reverted.fetch_add(1, Ordering::Relaxed); Ok(()) };
        FAIL_AT.with(|f| f.set(Some(FailAt::RemoveJournal)));
        let res = run_with_commit(&j, &r, &app, &Control::default(), &no_probes(), |_| {}, Some(&Commit { apply: &apply, revert: &revert, aside: &|_| Ok(()) }));
        FAIL_AT.with(|f| f.set(None));
        let err = res.expect_err("must not report done");
        assert!(err.contains("删不掉迁移日志"), "{err}");
        assert_eq!((applied.load(Ordering::Relaxed), reverted.load(Ordering::Relaxed)), (1, 1));
        assert!(j.src.is_dir() && !is_reparse(&j.src) && tree_hashes(&j.src) == before, "original back at its path");
        assert!(backups_on_disk(&j.src).is_empty());
        // the journal that stayed no longer claims a switch: a start-up does nothing to the folders
        assert_eq!(recover_for(&j.src, &j.dst, false).unwrap(), Recovery::Nothing);
        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        assert!(!j.src.exists() && tree_hashes(&j.dst) == before && fin.recycled_backup.is_some(), "a retry finishes");
    }

    /// The folder an undo renames back keeps its identity, so a cut-short undo can tell the original
    /// from an unrelated folder at the same path; one cut short between the restore from the bin and
    /// the rename picks up the backup on disk.
    #[test]
    fn an_undo_cut_short_is_told_apart_from_an_unrelated_folder() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let before = tree_hashes(&j.src);
        let backup = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap().recycled_backup.unwrap();
        // killed right after the restore from the bin, before the rename
        assert!(recycle::restore(std::slice::from_ref(&backup)).unwrap().is_empty());
        let mut seen = None;
        undo_with(&j.src, &backup, true, |id| { seen = id; Ok(()) }).expect("a backup already on disk is put back");
        assert_eq!(tree_hashes(&j.src), before);
        let id = seen.expect("identity read before the rename");
        assert_eq!(folder_id(&j.src).as_deref(), Some(id.as_str()), "the rename keeps the identity");
        // an unrelated folder with files at the same path has another identity
        let other = j.src.with_file_name("other");
        fs::rename(&j.src, &other).unwrap();
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        fs::write(j.src.join("blobs").join("x"), b"x").unwrap();
        assert_ne!(folder_id(&j.src), Some(id));
        // a failing step before the rename stops the undo there
        fs::remove_dir_all(&j.src).unwrap();
        fs::rename(&other, &backup).unwrap();
        let err = undo_with(&j.src, &backup, false, |_| Err("保存失败".into())).unwrap_err();
        assert_eq!(err, "保存失败");
        assert!(backup.is_dir() && !j.src.exists(), "nothing renamed");
    }

    /// Scenario E (backup already in the Recycle Bin, journal still recording the switch) after the
    /// app recreated empty folders at the old path: the original comes back from the bin.
    #[test]
    fn scenario_e_with_recreated_empty_folders_puts_the_original_back_from_the_bin() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let before = tree_hashes(&j.src);
        let backup = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap().recycled_backup.unwrap();
        // the journal as it was at scenario E
        let mut jn = Journal { src: j.src.to_string_lossy().to_string(), dst: j.dst.to_string_lossy().to_string(), switch: Some(1), ..Default::default() };
        write_journal(&journal_path(&j.dst), &jn).unwrap();
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        assert!(switch_open(&j.src, &j.dst));
        assert_eq!(recover_for(&j.src, &j.dst, false).unwrap(), Recovery::PutBack(backup.clone()));
        assert_eq!(tree_hashes(&j.src), before, "original back from the bin");
        assert!(!switch_open(&j.src, &j.dst));
        // with new files at the old path and the original in the bin: a conflict that keeps the switch
        let backup = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap().recycled_backup.unwrap();
        jn.switch = Some(1);
        write_journal(&journal_path(&j.dst), &jn).unwrap();
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        fs::write(j.src.join("blobs").join("new.bin"), b"new").unwrap();
        let err = recover_for(&j.src, &j.dst, false).expect_err("conflict");
        assert!(err.contains("回收站") && err.contains(&j.src.display().to_string()), "{err}");
        assert!(switch_open(&j.src, &j.dst), "the switch stays on record");
        assert!(recycle::in_bin(&backup).is_ok(), "the original stays in the bin");
        assert_eq!(fs::read(j.src.join("blobs").join("new.bin")).unwrap(), b"new");
        // the rename never happened (the old path holds every journaled file) while an older backup
        // of that name lies in the bin: the switch is simply over
        fs::remove_dir_all(&j.src).unwrap();
        assert!(recycle::restore(std::slice::from_ref(&backup)).unwrap().is_empty());
        fs::rename(&backup, &j.src).unwrap();
        assert_eq!(tree_hashes(&j.src), before);
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("x"), b"older").unwrap();
        assert!(recycle::recycle(std::slice::from_ref(&backup), &r, &app).skipped.is_empty());
        let done: BTreeMap<RelKey, (u64, String)> = tree_hashes(&j.src).keys().map(|k| (RelKey::parse(k).unwrap(), (fs::metadata(j.src.join(k)).unwrap().len(), String::new()))).collect();
        write_journal(&journal_path(&j.dst), &Journal { done, switch: Some(1), ..jn }).unwrap();
        assert_eq!(recover_for(&j.src, &j.dst, false).unwrap(), Recovery::Nothing);
        assert!(!switch_open(&j.src, &j.dst));
    }

    /// The folder `.part` files of a `0.1.2` run are set aside to is saved in the journal and listed
    /// before anything moves: a run cancelled after the move and then resumed still reports it, a
    /// second set-aside reuses it, and a finished migration whose journal is gone (scenario F) finds
    /// it by its list.
    #[test]
    fn set_aside_files_stay_traceable_across_cancel_resume_and_scenario_f() {
        let (_d, r, app) = setup();
        let j = job(&r);
        fs::create_dir_all(j.dst.join("blobs")).unwrap();
        let jp = journal_path(&j.dst);
        fs::write(&jp, serde_json::to_vec(&serde_json::json!({ "src": j.src.to_string_lossy(), "dst": j.dst.to_string_lossy(), "done": {} })).unwrap()).unwrap();
        let stale = j.dst.join("blobs").join("real1.part");
        fs::write(&stale, b"0.1.2 chunk").unwrap();
        let ctl = Control::default();
        let n = AtomicUsize::new(0);
        run(&j, &r, &app, &ctl, &no_probes(), |e| { if matches!(e, Event::Progress(_)) && n.fetch_add(1, Ordering::Relaxed) == 1 { ctl.cancel.store(true, Ordering::Relaxed); } }).unwrap_err();
        let aside = legacy_parts_dir(&j.dst, 1);
        assert_eq!(fs::read(aside.join("blobs").join("real1.part")).unwrap(), b"0.1.2 chunk", "moved before the cancel");
        assert_eq!(load_journal(&jp).unwrap().unwrap().legacy, Some(1), "folder saved in the journal");
        assert_eq!(read_aside_list(&aside, &j.dst).unwrap(), [r"blobs\real1.part"]);
        let told = std::sync::Mutex::new(Vec::new());
        let aside_hook = |n: u32| { told.lock().unwrap().push(n); Ok(()) };
        let fin = run_with_commit(&j, &r, &app, &Control::default(), &no_probes(), |_| {}, Some(&Commit { apply: &|| Ok(()), revert: &|| Ok(()), aside: &aside_hook })).unwrap();
        assert_eq!(*told.lock().unwrap(), [1], "the caller is told the folder before the journal goes");
        assert_eq!(fin.set_aside, Some((aside.clone(), 1)), "the resumed run reports the same folder");
        assert_eq!(set_aside_at(&j.dst, 1), Some((aside, 1)), "found by its number once the journal is gone");
    }

    #[test]
    fn undo_clears_recreated_empty_skeleton_and_refuses_non_empty_dir() {
        let (_d, r, app) = setup();
        let j = Job { link: false, ..job(&r) };
        let before = tree_hashes(&j.src);
        let fin = run(&j, &r, &app, &Control::default(), &no_probes(), |_| {}).unwrap();
        let backup = fin.recycled_backup.unwrap();

        // 1. Real new file at `src`: undo must refuse WITHOUT losing the backup in the Recycle Bin
        fs::create_dir_all(j.src.join("blobs")).unwrap();
        let user_file = j.src.join("blobs").join("pulled-later.bin");
        fs::write(&user_file, b"do not overwrite").unwrap();
        let err = undo(&j.src, &backup, true).expect_err("must refuse when src holds a real file");
        assert!(err.contains("已经有内容"), "{err}");
        assert_eq!(fs::read(&user_file).unwrap(), b"do not overwrite");

        // 2. Remove the file so only empty folder skeleton (`blobs/`, `manifests/v2`) remains: undo clears skeleton and restores
        fs::remove_file(&user_file).unwrap();
        fs::create_dir_all(j.src.join("manifests").join("v2")).unwrap();
        undo(&j.src, &backup, true).expect("empty folder skeleton must give way on undo");
        assert_eq!(tree_hashes(&j.src), before);
    }
}

