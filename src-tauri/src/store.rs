//! Local persistence in the app data folder (%APPDATA%\Strandline): settings, rules, the 90-day
//! activity log, daily free-space samples and undo receipts. Plain JSON files, written atomically
//! and durably (flushed to the disk before they replace the old file). A file that cannot be read
//! or parsed is never silently replaced by defaults: it is kept and the problem is reported.

use crate::model::{ActivityEvent, Receipt, Rule, RuleTemplate, Settings};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DAY_MS: i64 = 86_400_000;

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Which store a migration's user environment variable lives in. Chosen once, from the roots of the
/// scan the migration ran on, and kept with the pending and undo records: recovery and undo use the
/// recorded store, never the current settings (which may have switched between sandbox and disk).
/// A record without it is treated as the sandbox file, so it can never reach the real registry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnvTarget {
    /// `sandbox-env.json` in the app-data folder (sandbox scans, tests, custom data folders)
    #[default]
    Sandbox,
    /// the real `HKCU\Environment`
    Registry,
}

/// Saved state of a user environment variable (e.g. `HKCU\Environment\OLLAMA_MODELS`) before a
/// migration modified it, so rollback or undo can restore or remove it accurately.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EnvBackup {
    pub name: String,
    #[serde(default)]
    pub target: EnvTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    #[serde(default)]
    pub expand_sz: bool,
    #[serde(default)]
    pub set_to: String,
}

/// What undoing one receipt needs: where each recycled item came from.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UndoRecord {
    pub receipt: Receipt,
    /// receipt item id → original paths that went to the Recycle Bin
    pub recycled: BTreeMap<String, Vec<String>>,
    /// receipt item id → (from, to) moves done by a rule, undone by moving back
    #[serde(default)]
    pub moved: BTreeMap<String, Vec<(String, String)>>,
    /// a finished migration: (original path, backup path, backup is in the Recycle Bin)
    #[serde(default)]
    pub migration: Option<(String, String, bool)>,
    /// user environment variable written by a migration (e.g. `OLLAMA_MODELS`), `None` for legacy / linked moves
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_undo: Option<EnvBackup>,
    /// how far undoing the migration got: the folder step is saved before and after it runs, so a
    /// failure or hard kill after the folder is back retries only the environment variable step
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_stage: Option<UndoStage>,
    /// map block ids to mark as cleaned / not cleaned
    #[serde(default)]
    pub blocks: Vec<String>,
    pub at: i64,
}

/// Progress of undoing a finished migration (`actions::undo_whole`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UndoStage {
    /// putting the original folder back has started (it may or may not have landed). `id` is the
    /// backup folder's file-system identity (`migrate::folder_id`), saved just before it is renamed
    /// back: the original counts as landed only if the folder at its path has that identity.
    FilesStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// the original folder is back at its path; only the environment variable step is left
    FilesDone,
}

/// What start-up recovery still owes a migration that a hard kill or power cut stopped. Saved
/// before each step that changes the environment variable, so a second kill or a failed write
/// leaves a state the next start-up retries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationStage {
    /// copying or switching; the folders have not been looked at by recovery yet
    #[default]
    Running,
    /// the original folder is back at its path; the environment variable may still point at the copy
    RollbackEnv,
    /// the migration finished on disk (backup in the Recycle Bin at this path); the environment
    /// variable and the undo record are still owed
    Record { backup: String },
}

impl MigrationStage {
    fn is_running(&self) -> bool { *self == MigrationStage::Running }
}

/// A migration under way: recorded before it starts and dropped when it ends, so that after a hard
/// kill or power cut the next start-up knows what to put right (`actions::recover_migrations`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PendingMigration {
    pub move_id: String,
    pub src: String,
    pub dst: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_env: Option<EnvBackup>,
    #[serde(default, skip_serializing_if = "MigrationStage::is_running")]
    pub stage: MigrationStage,
    /// this migration is about to write, or wrote, the environment variable (saved before the
    /// write): only then may a rollback take the value back
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub env_written: bool,
    /// the number of its folder for `.part` files of a `0.1.2` run (`migrate::set_aside_at`), saved
    /// as soon as it is known, so scenario F names exactly this migration's folder
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aside: Option<u32>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Data {
    #[serde(default)]
    pub settings: Settings,
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub activity: Vec<ActivityEvent>,
    /// drive → day index (days since epoch) → free GB
    #[serde(default)]
    pub history: BTreeMap<String, BTreeMap<i64, f64>>,
    #[serde(default)]
    pub undo: BTreeMap<String, UndoRecord>,
    /// drive → day → block name → GB, one snapshot per day (for "30 天里涨得最多")
    #[serde(default)]
    pub sizes: BTreeMap<String, BTreeMap<i64, BTreeMap<String, f64>>>,
    #[serde(default)]
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub migrating: Vec<PendingMigration>,
}

pub struct Store {
    dir: PathBuf,
    pub data: Data,
    /// Why the saved data could not be used, if so (also in the activity log).
    pub problem: Option<String>,
    /// The file could not be read or set aside: never write over it.
    keep_file: bool,
}

/// How reading a JSON file went.
enum Read<T> {
    Missing,
    Ok(T),
    /// read, but not valid (cut short, empty, not JSON, wrong shape)
    Damaged(String),
    /// there, but could not be read (locked, no permission)
    Unreadable(String),
}

fn read_json<T: DeserializeOwned>(p: &Path) -> Read<T> {
    let mut tries = 0;
    loop {
        match fs::read(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Read::Missing,
            // antivirus or a backup tool may hold it for a moment
            Err(_) if tries < 5 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(e) => return Read::Unreadable(e.to_string()),
            Ok(b) => return serde_json::from_slice(&b).map_or_else(|e| Read::Damaged(e.to_string()), Read::Ok),
        }
    }
}

/// Points where a test can make `write_json` fail.
#[derive(Clone, Copy, PartialEq, Debug)]
enum FailAt {
    BeforeReplace,
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<FailAt>> = const { std::cell::Cell::new(None) };
}

/// Make every save on this thread fail (`true`) or work again (`false`), for tests of callers.
#[cfg(test)]
pub fn fail_saves(on: bool) {
    FAIL_AT.with(|f| f.set(on.then_some(FailAt::BeforeReplace)));
}

fn fail_point(at: FailAt) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_AT.with(|f| f.get()) == Some(at) {
        return Err(std::io::Error::other(format!("injected failure: {at:?}")));
    }
    let _ = at;
    Ok(())
}

/// Write `v` to `p` atomically and durably: to a temporary file, flushed to the disk (`sync_all`),
/// then put in place of the old file in one step. A failure or a power cut at any point leaves
/// either the old file or the new one, whole.
fn write_json<T: Serialize>(p: &Path, v: &T) -> std::io::Result<()> {
    let tmp = p.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(v)?;
    let written = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fail_point(FailAt::BeforeReplace)?;
        replace(&tmp, p)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Put `from` in place of `to` in one step, and wait until the change is on the disk.
#[cfg(windows)]
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH};
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let (f, t) = (wide(from), wide(to));
    let mut wait = 50;
    loop {
        if unsafe { MoveFileExW(f.as_ptr(), t.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) } != 0 {
            return Ok(());
        }
        let e = std::io::Error::last_os_error();
        // antivirus or the indexer may hold the old file for a moment
        if wait > 1600 || !(e.kind() == std::io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(32)) {
            return Err(e);
        }
        std::thread::sleep(std::time::Duration::from_millis(wait));
        wait *= 2;
    }
}

#[cfg(not(windows))]
fn replace(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::rename(from, to)?;
    if let Some(dir) = to.parent() {
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

impl Store {
    /// Open the store in `dir` (created if needed). A missing file starts empty. A file that is
    /// damaged is set aside (renamed, kept as it is) and the app starts with defaults; one that
    /// cannot be read, or set aside, is left where it is and never written over. Either way the
    /// problem is reported (`problem`, the activity log), never silently reset.
    pub fn open(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        let file = dir.join("strandline.json");
        let (mut data, mut problem, mut keep_file) = (Data::default(), None, false);
        match read_json::<Data>(&file) {
            Read::Missing => {}
            Read::Ok(d) => data = d,
            Read::Damaged(e) => {
                let aside = dir.join(format!("strandline.json.damaged-{}", now_ms()));
                match fs::rename(&file, &aside) {
                    Ok(()) => problem = Some(format!("设置文件 strandline.json 已损坏（{e}），可能是写入时断电或被强退。原文件已原样保留为 {}，这次先用默认设置、规则和记录", aside.display())),
                    Err(e2) => {
                        keep_file = true;
                        problem = Some(format!("设置文件 {} 已损坏（{e}），也没能把它另存（{e2}）。为免覆盖它，这次运行不会保存任何改动", file.display()));
                    }
                }
            }
            Read::Unreadable(e) => {
                keep_file = true;
                problem = Some(format!("读不了设置文件 {}（{e}），没有当成损坏处理。为免覆盖它，这次运行不会保存任何改动，请关掉占用它的程序后重开 Strandline", file.display()));
            }
        }
        if data.rules.is_empty() {
            data.rules = default_rules();
        }
        let mut store = Store { dir, data, problem: problem.clone(), keep_file };
        if let Some(p) = problem {
            log::error!("{p}");
            store.log(note("设置文件没能读出".into(), p));
            store.save();
        }
        store
    }

    /// %APPDATA%\Strandline, or `STRANDLINE_DATA_DIR` (used for development and end-to-end tests).
    pub fn default_dir() -> PathBuf {
        if let Ok(d) = std::env::var("STRANDLINE_DATA_DIR")
            && !d.trim().is_empty() {
                return PathBuf::from(d);
            }
        dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("Strandline")
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            log::warn!("{e}");
        }
    }

    /// [`save`](Self::save), saying whether the data reached the disk. Steps that must not run
    /// unless their stage is on disk (migration recovery, undo) use this.
    pub fn try_save(&self) -> Result<(), String> {
        if self.keep_file {
            return Err("strandline.json 读不了，按原样保留，没有写入".into());
        }
        write_json(&self.dir.join("strandline.json"), &self.data).map_err(|e| format!("没能保存 strandline.json：{e}"))
    }

    pub fn next_id(&mut self, prefix: &str) -> String {
        self.data.seq += 1;
        format!("{prefix}{}", self.data.seq)
    }

    /// Record today's free space for a drive (one sample per day, latest wins).
    pub fn sample_free(&mut self, drive: &str, free_gb: f64) {
        let day = now_ms() / DAY_MS;
        let h = self.data.history.entry(drive.to_string()).or_default();
        h.insert(day, free_gb);
        let keep_from = day - 120;
        h.retain(|d, _| *d >= keep_from);
    }

    /// Free GB on `days_ago` (nearest earlier sample), if any.
    pub fn free_days_ago(&self, drive: &str, days_ago: i64) -> Option<f64> {
        let day = now_ms() / DAY_MS - days_ago;
        self.data.history.get(drive)?.range(..=day).next_back().map(|(_, v)| *v)
    }

    /// Keep today's block sizes for a drive (40 days kept).
    pub fn snapshot_sizes(&mut self, drive: &str, sizes: BTreeMap<String, f64>) {
        let day = now_ms() / DAY_MS;
        let h = self.data.sizes.entry(drive.to_string()).or_default();
        h.insert(day, sizes);
        h.retain(|d, _| *d >= day - 40);
    }

    /// The oldest snapshot from 1–35 days ago.
    pub fn old_sizes(&self, drive: &str) -> Option<&BTreeMap<String, f64>> {
        let day = now_ms() / DAY_MS;
        self.data.sizes.get(drive)?.range(day - 35..day).next().map(|(_, v)| v)
    }

    pub fn log(&mut self, mut e: ActivityEvent) -> String {
        e.id = self.next_id("e");
        e.at = now_ms();
        let id = e.id.clone();
        self.data.activity.insert(0, e);
        let cutoff = now_ms() - 90 * DAY_MS;
        self.data.activity.retain(|a| a.at >= cutoff);
        self.data.undo.retain(|_, u| u.at >= cutoff);
        id
    }
}

/// An activity entry that only tells the user something (nothing to undo).
pub fn note(title: String, detail: String) -> ActivityEvent {
    ActivityEvent { id: String::new(), day: String::new(), time: String::new(), kind: "note".into(), title, detail,
        amount: String::new(), undo: String::new(), items: vec![], undone: false, at: 0, receipt: None }
}

fn when(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// Built-in rules. All start disabled: nothing runs until the user has looked at the preview.
pub fn default_rules() -> Vec<Rule> {
    let r = |id: &str, name: &str, sched: &str, lv: &str, action: &str, w: &[(&str, &str)]| Rule {
        id: id.into(), name: name.into(), on: false, sched: sched.into(), lv: lv.into(), action: action.into(),
        when: when(w), last: "尚未运行".into(), files: vec![], last_run: 0,
    };
    vec![
        r("r1", "安装包放了 30 天后移入回收站", "day", "L2", "移入回收站 · 可撤销", &[("位置", "下载"), ("类型", ".exe .msi"), ("早于", "30 天")]),
        r("r2", "截图按月归档", "new", "L4", "移到 图片\\截图\\年-月", &[("位置", "桌面、图片"), ("名称包含", "截图 / Screenshot"), ("类型", ".png .jpg")]),
        r("r3", "论文 PDF 归档", "new", "L4", "移到 文稿\\文献\\年份", &[("位置", "下载"), ("类型", ".pdf")]),
    ]
}

pub fn templates() -> Vec<RuleTemplate> {
    let t = |name: &str, w: &[(&str, &str)], action: &str, lv: &str, sched: &str| RuleTemplate {
        name: name.into(), when: when(w), action: action.into(), lv: lv.into(), sched: sched.into(),
    };
    vec![
        t("桌面文件每周收进「待整理」", &[("位置", "桌面"), ("早于", "7 天")], "移到 桌面\\待整理", "L4", "week"),
        t("压缩包放了 7 天后移入回收站", &[("位置", "下载"), ("类型", ".zip .7z"), ("早于", "7 天")], "移入回收站 · 可撤销", "L2", "day"),
        t("大于 2 GB 的视频移到「视频」", &[("位置", "下载、桌面"), ("类型", ".mp4 .mov .mkv"), ("大于", "2 GB")], "移到 视频", "L4", "week"),
        t("下载里的旧文件移入回收站", &[("位置", "下载"), ("早于", "180 天")], "移入回收站 · 可撤销", "L2", "month"),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_defaults() {
        let dir = crate::testutil::tmp();
        {
            let mut s = Store::open(dir.path().to_path_buf());
            assert_eq!(s.data.rules.len(), 3);
            assert!(s.data.rules.iter().all(|r| !r.on), "built-in rules must start disabled");
            s.data.settings.scan_root = "X:\\sandbox".into();
            s.sample_free("C", 42.0);
            s.save();
        }
        let s = Store::open(dir.path().to_path_buf());
        assert_eq!(s.data.settings.scan_root, "X:\\sandbox");
        assert_eq!(s.free_days_ago("C", 0), Some(42.0));
    }

    /// Every file in `dir` that holds exactly `bytes`.
    fn holding(dir: &Path, bytes: &[u8]) -> Vec<String> {
        crate::testutil::names(dir).into_iter().filter(|n| fs::read(dir.join(n)).ok().as_deref() == Some(bytes)).collect()
    }

    /// A damaged settings file (cut short by a power cut, emptied, not JSON) is never silently
    /// replaced by defaults: its bytes are kept, and the problem is reported.
    #[test]
    fn a_damaged_settings_file_is_kept_and_reported() {
        for (name, bytes) in [("cut short", &br#"{"settings":{"scanRoot":"X:\\a"},"rules":[{"id":"#[..]), ("empty", &b""[..]), ("not json", &b"\x00\x00\x00\x00"[..])] {
            let dir = crate::testutil::tmp();
            let file = dir.path().join("strandline.json");
            fs::write(&file, bytes).unwrap();
            let mut s = Store::open(dir.path().to_path_buf());
            let problem = s.data.activity.iter().map(|e| format!("{} {}", e.title, e.detail)).find(|t| t.contains("损坏"))
                .unwrap_or_else(|| panic!("{name}: not reported in the activity log"));
            s.data.settings.scan_root = "Y:\\b".into();
            s.save();
            let kept = holding(dir.path(), bytes);
            assert_eq!(kept.len(), 1, "{name}: the damaged file's bytes are kept (as {kept:?})");
            assert!(problem.contains(&kept[0]), "{name}: the report names where they are: {problem}");
        }
    }

    /// A save that fails after the new content was written and flushed, before it replaced the
    /// file, leaves the old file byte for byte and no temporary file.
    #[test]
    fn a_failed_save_keeps_the_old_file_whole() {
        let dir = crate::testutil::tmp();
        let mut s = Store::open(dir.path().to_path_buf());
        s.data.settings.scan_root = "X:\\old".into();
        s.save();
        let file = dir.path().join("strandline.json");
        let old = fs::read(&file).unwrap();
        s.data.settings.scan_root = "X:\\new".into();
        FAIL_AT.with(|f| f.set(Some(FailAt::BeforeReplace)));
        let res = write_json(&file, &s.data);
        FAIL_AT.with(|f| f.set(None));
        assert!(res.is_err_and(|e| e.to_string().contains("injected")));
        assert_eq!(fs::read(&file).unwrap(), old);
        assert_eq!(crate::testutil::names(dir.path()), ["strandline.json"]);
        assert_eq!(Store::open(dir.path().to_path_buf()).data.settings.scan_root, "X:\\old");
    }

    /// A settings file that is there but cannot be read (another program holds it) is not taken for
    /// damaged and never written over; the problem is reported.
    #[cfg(windows)]
    #[test]
    fn an_unreadable_settings_file_is_never_written_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = crate::testutil::tmp();
        let mut s = Store::open(dir.path().to_path_buf());
        s.data.settings.scan_root = "X:\\mine".into();
        s.save();
        let file = dir.path().join("strandline.json");
        let old = fs::read(&file).unwrap();
        let s = {
            let _holder = fs::File::options().read(true).share_mode(0).open(&file).unwrap();
            Store::open(dir.path().to_path_buf())
        };
        assert!(s.problem.as_deref().is_some_and(|p| p.contains("读不了")), "{:?}", s.problem);
        s.save();
        assert_eq!(fs::read(&file).unwrap(), old, "not written over");
    }

    /// The settings file is replaced atomically and durably: written to a temporary file, flushed
    /// to the disk (`sync_all`), then renamed over the old one.
    #[test]
    fn settings_writes_are_flushed_before_they_replace_the_file() {
        let text = include_str!("store.rs");
        let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
        let start = code.find("fn write_json").expect("write_json");
        let body = &code[start..start + code[start..].find("\n}\n").unwrap()];
        let (sync, replace) = (body.find("sync_all()").expect("write_json must fsync the temporary file"), body.rfind("replace").or_else(|| body.rfind("rename")).unwrap());
        assert!(sync < replace, "fsync before the rename");
    }
}
