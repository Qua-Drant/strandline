//! User environment variable management (`HKCU\Environment\OLLAMA_MODELS`) with strict sandbox and
//! test isolation: unit tests, integration tests, sandbox scans and `STRANDLINE_DATA_DIR` sessions
//! only ever read and write a JSON file in the app-data folder, never the host Windows Registry.

use crate::store::{EnvBackup, EnvTarget};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const OLLAMA_MODELS_VAR: &str = "OLLAMA_MODELS";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvVal {
    pub value: String,
    #[serde(default)]
    pub expand_sz: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EnvUndoOutcome {
    Removed,
    Restored(String),
    KeptThirdParty(String),
    /// nothing of this migration's was there to take back (the variable is unset or already the old value)
    Unchanged,
}

/// What writing a migration's value did.
#[derive(Debug, Clone, PartialEq)]
pub enum EnvApply {
    /// written; with any system-wide (`HKLM`) value of the same name that could shadow it
    Written(Option<String>),
    /// it already pointed at the target (set before, or by the user meanwhile): not written, so
    /// nothing of this migration's is there for a rollback to take back
    AlreadyTarget(Option<String>),
    /// the user pointed it somewhere else after the snapshot: left alone
    KeptThirdParty(String),
}

pub trait EnvStore: Send + Sync {
    fn get_user(&self, name: &str) -> Result<Option<EnvVal>, String>;
    fn set_user(&self, name: &str, val: &EnvVal) -> Result<(), String>;
    fn remove_user(&self, name: &str) -> Result<(), String>;
    fn get_system(&self, name: &str) -> Option<String>;
}

/// Normalize a path or environment-expanded path for case-insensitive comparison on Windows.
pub fn norm_env_path(raw: &str) -> String {
    let expanded = crate::paths::expand_env(raw.trim().trim_matches('"'));
    let s = expanded.replace('/', "\\");
    let s = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix(r"\??\")).unwrap_or(&s);
    s.trim_end_matches('\\').to_lowercase()
}

/// True whenever this process must NOT touch the host machine's real `HKCU\Environment`, whatever a
/// record says: unit tests, a custom `STRANDLINE_DATA_DIR`, or any store directory outside the real
/// `%APPDATA%\Strandline`.
pub fn host_isolated(app_data: &Path) -> bool {
    if cfg!(test) || std::env::var_os("STRANDLINE_DATA_DIR").is_some() {
        return true;
    }
    let real = dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("Strandline");
    norm_env_path(&app_data.to_string_lossy()) != norm_env_path(&real.to_string_lossy())
}

/// The store a new migration writes to: the sandbox file for a sandbox scan (`Roots::sandbox` of the
/// scan the migration runs on, not the current settings) or an isolated process, else the registry.
pub fn target_for(sandbox: bool, app_data: &Path) -> EnvTarget {
    if sandbox || host_isolated(app_data) { EnvTarget::Sandbox } else { EnvTarget::Registry }
}

/// The store a recorded migration is recovered or undone through: the one it recorded, except that
/// an isolated process never reaches the registry.
pub fn resolve(recorded: EnvTarget, host_isolated: bool) -> EnvTarget {
    if host_isolated { EnvTarget::Sandbox } else { recorded }
}

/// The store for `recorded` in this process (see [`resolve`]).
pub fn env_store_at(recorded: EnvTarget, app_data: &Path) -> Box<dyn EnvStore> {
    match resolve(recorded, host_isolated(app_data)) {
        EnvTarget::Sandbox => Box::new(FileEnvStore::new(app_data.to_path_buf())),
        EnvTarget::Registry => Box::new(RealRegistryEnv),
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MockEnvData {
    #[serde(default)]
    user: BTreeMap<String, EnvVal>,
    #[serde(default)]
    system: BTreeMap<String, String>,
}

/// Sandbox / test environment store backed by `sandbox-env.json` inside `app_data`.
pub struct FileEnvStore {
    file: PathBuf,
}

impl FileEnvStore {
    pub fn new(app_data: PathBuf) -> Self {
        Self { file: app_data.join("sandbox-env.json") }
    }

    fn load(&self) -> Result<MockEnvData, String> {
        match fs::read(&self.file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(MockEnvData::default()),
            Err(e) => Err(format!("读不了沙盒环境变量文件：{e}")),
            Ok(b) => serde_json::from_slice(&b).map_err(|e| format!("沙盒环境变量文件格式损坏：{e}")),
        }
    }

    fn save(&self, data: &MockEnvData) -> Result<(), String> {
        if let Some(p) = self.file.parent() {
            fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        let bytes = serde_json::to_vec_pretty(data).map_err(|e| e.to_string())?;
        fs::write(&self.file, bytes).map_err(|e| format!("写不了沙盒环境变量文件：{e}"))
    }

    pub fn set_system_mock(&self, name: &str, val: Option<&str>) -> Result<(), String> {
        let mut d = self.load()?;
        match val {
            Some(v) => { d.system.insert(name.to_string(), v.to_string()); }
            None => { d.system.remove(name); }
        }
        self.save(&d)
    }
}

impl EnvStore for FileEnvStore {
    fn get_user(&self, name: &str) -> Result<Option<EnvVal>, String> {
        Ok(self.load()?.user.get(name).cloned())
    }

    fn set_user(&self, name: &str, val: &EnvVal) -> Result<(), String> {
        let mut d = self.load()?;
        d.user.insert(name.to_string(), val.clone());
        self.save(&d)
    }

    fn remove_user(&self, name: &str) -> Result<(), String> {
        let mut d = self.load()?;
        d.user.remove(name);
        self.save(&d)
    }

    fn get_system(&self, name: &str) -> Option<String> {
        self.load().ok()?.system.get(name).cloned().filter(|v| !v.trim().is_empty())
    }
}

/// Production Windows Registry store (`HKCU\Environment`), never instantiated in tests or sandboxes.
pub struct RealRegistryEnv;

#[cfg(windows)]
fn broadcast_env_change() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
    };
    let param: Vec<u16> = "Environment".encode_utf16().chain(std::iter::once(0)).collect();
    let mut result: usize = 0;
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            param.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1000,
            &mut result,
        );
    }
}

#[cfg(windows)]
impl EnvStore for RealRegistryEnv {
    fn get_user(&self, name: &str) -> Result<Option<EnvVal>, String> {
        if cfg!(test) {
            unreachable!("unit tests must never read real HKCU\\Environment");
        }
        use winreg::enums::{RegType, HKEY_CURRENT_USER};
        use winreg::RegKey;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        match hkcu.open_subkey("Environment") {
            Ok(env_key) => match env_key.get_raw_value(name) {
                Ok(raw) => {
                    let expand_sz = raw.vtype == RegType::REG_EXPAND_SZ;
                    let u16s: Vec<u16> = raw.bytes.as_chunks::<2>().0.iter().copied().map(u16::from_le_bytes).collect();
                    let end = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
                    let value = String::from_utf16_lossy(&u16s[..end]);
                    Ok(Some(EnvVal { value, expand_sz }))
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(format!("读不了用户环境变量 {name}：{e}")),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("打不开注册表 HKCU\\Environment：{e}")),
        }
    }

    fn set_user(&self, name: &str, val: &EnvVal) -> Result<(), String> {
        if cfg!(test) {
            unreachable!("unit tests must never write real HKCU\\Environment");
        }
        use winreg::enums::{RegType, HKEY_CURRENT_USER};
        use winreg::{RegKey, RegValue};
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let (env_key, _) = hkcu.create_subkey("Environment").map_err(|e| format!("打不开注册表 HKCU\\Environment：{e}"))?;
        let mut u16s: Vec<u16> = val.value.encode_utf16().collect();
        u16s.push(0);
        let bytes: Vec<u8> = u16s.into_iter().flat_map(|u| u.to_le_bytes()).collect();
        let raw = RegValue {
            bytes,
            vtype: if val.expand_sz { RegType::REG_EXPAND_SZ } else { RegType::REG_SZ },
        };
        env_key.set_raw_value(name, &raw).map_err(|e| format!("写不了用户环境变量 {name}：{e}"))?;
        broadcast_env_change();
        Ok(())
    }

    fn remove_user(&self, name: &str) -> Result<(), String> {
        if cfg!(test) {
            unreachable!("unit tests must never modify real HKCU\\Environment");
        }
        use winreg::enums::HKEY_CURRENT_USER;
        use winreg::RegKey;
        use winreg::enums::KEY_SET_VALUE;
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let env_key = match hkcu.open_subkey_with_flags("Environment", KEY_SET_VALUE) {
            Ok(k) => k,
            // no Environment key at all: there is no value to remove
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(format!("打不开注册表 HKCU\\Environment：{e}")),
        };
        match env_key.delete_value(name) {
            Ok(()) => broadcast_env_change(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("删不掉用户环境变量 {name}：{e}")),
        }
        Ok(())
    }

    fn get_system(&self, name: &str) -> Option<String> {
        if cfg!(test) {
            return None;
        }
        use winreg::enums::HKEY_LOCAL_MACHINE;
        use winreg::RegKey;
        let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
        let sys_env = hklm.open_subkey("SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment").ok()?;
        sys_env.get_value::<String, _>(name).ok().filter(|v| !v.trim().is_empty())
    }
}

#[cfg(not(windows))]
impl EnvStore for RealRegistryEnv {
    fn get_user(&self, _: &str) -> Result<Option<EnvVal>, String> { Ok(None) }
    fn set_user(&self, _: &str, _: &EnvVal) -> Result<(), String> { Ok(()) }
    fn remove_user(&self, _: &str) -> Result<(), String> { Ok(()) }
    fn get_system(&self, _: &str) -> Option<String> { None }
}

pub fn env_var_for_move(move_id: &str) -> Option<&'static str> {
    match move_id {
        "m_ollama" => Some(OLLAMA_MODELS_VAR),
        _ => None,
    }
}

/// Check `HKCU\Environment\OLLAMA_MODELS` before migrating `m_ollama`: refuse to overwrite a
/// non-empty third-party path (neither `src` nor `dst`), and capture the prior state for rollback/undo.
pub fn preflight_env(env: &dyn EnvStore, target: EnvTarget, move_id: &str, src: &Path, dst: &Path) -> Result<Option<EnvBackup>, String> {
    let Some(var) = env_var_for_move(move_id) else { return Ok(None) };
    let cur = env.get_user(var)?;
    if let Some(v) = &cur {
        let trimmed = v.value.trim();
        if !trimmed.is_empty() {
            let cur_n = norm_env_path(trimmed);
            let src_n = norm_env_path(&src.to_string_lossy());
            let dst_n = norm_env_path(&dst.to_string_lossy());
            if cur_n != src_n && cur_n != dst_n {
                return Err(format!(
                    "用户环境变量 {var} 已经指向其他位置（{}），为免覆盖你现有的配置，没有自动迁移。请先确认或清除该环境变量后再试",
                    v.value
                ));
            }
        }
    }
    Ok(Some(EnvBackup {
        name: var.to_string(),
        target,
        prev: cur.as_ref().map(|v| v.value.clone()),
        expand_sz: cur.as_ref().is_some_and(|v| v.expand_sz),
        set_to: dst.to_string_lossy().to_string(),
    }))
}

/// Who the current value belongs to, measured against a migration's snapshot.
enum Owner {
    Unset,
    /// the value this migration writes (`set_to`)
    Ours,
    /// the value it found before it started (`prev`)
    Prior,
    /// anything else: the user (or another program) set it since the snapshot
    Other(String),
}

fn owner(cur: Option<&EnvVal>, eb: &EnvBackup) -> Owner {
    let Some(v) = cur.filter(|v| !v.value.trim().is_empty()) else { return Owner::Unset };
    let n = norm_env_path(v.value.trim());
    if n == norm_env_path(&eb.set_to) {
        Owner::Ours
    } else if eb.prev.as_deref().is_some_and(|p| !p.trim().is_empty() && n == norm_env_path(p)) {
        Owner::Prior
    } else {
        Owner::Other(v.value.clone())
    }
}

/// Set `OLLAMA_MODELS = dst` (`REG_SZ` for the concrete target path) unless the current value is
/// neither the snapshot taken before the migration nor already `dst`: a path the user chose while
/// the copy ran (or before a restart finished the migration) is never overwritten.
///
/// A value that already points at `dst` is left exactly as it is (its bytes and its `REG_SZ` /
/// `REG_EXPAND_SZ` type) and reported as `AlreadyTarget`, never as written: the caller then has
/// nothing to roll back. `before_write` runs just before an actual write (the caller records there
/// that this migration wrote the variable); its error stops the write.
pub fn apply_env(env: &dyn EnvStore, eb: &EnvBackup, before_write: impl FnOnce() -> Result<(), String>) -> Result<EnvApply, String> {
    match owner(env.get_user(&eb.name)?.as_ref(), eb) {
        Owner::Other(v) => return Ok(EnvApply::KeptThirdParty(v)),
        Owner::Ours => return Ok(EnvApply::AlreadyTarget(env.get_system(&eb.name))),
        Owner::Unset | Owner::Prior => {}
    }
    before_write()?;
    let expand_sz = eb.set_to.contains('%');
    env.set_user(&eb.name, &EnvVal { value: eb.set_to.clone(), expand_sz })?;
    Ok(EnvApply::Written(env.get_system(&eb.name)))
}

/// Take back what [`apply_env`] wrote when an interrupted switch rolls back (`PutBack`) — callers
/// call it only for a migration that recorded an actual write — and only while the variable still
/// holds this migration's value. Unset or the old value: nothing to do. Anything
/// else is the user's: kept.
pub fn rollback_env(env: &dyn EnvStore, eb: &EnvBackup) -> Result<EnvUndoOutcome, String> {
    match owner(env.get_user(&eb.name)?.as_ref(), eb) {
        Owner::Unset | Owner::Prior => Ok(EnvUndoOutcome::Unchanged),
        Owner::Other(v) => Ok(EnvUndoOutcome::KeptThirdParty(v)),
        Owner::Ours => match &eb.prev {
            Some(prev) if norm_env_path(prev) == norm_env_path(&eb.set_to) => Ok(EnvUndoOutcome::Unchanged),
            Some(prev) => {
                env.set_user(&eb.name, &EnvVal { value: prev.clone(), expand_sz: eb.expand_sz })?;
                Ok(EnvUndoOutcome::Restored(prev.clone()))
            }
            None => {
                env.remove_user(&eb.name)?;
                Ok(EnvUndoOutcome::Removed)
            }
        },
    }
}

/// Restore or remove `OLLAMA_MODELS` after `migrate::undo` put `src` back, without overwriting a
/// third-party path the user set in the meantime.
pub fn undo_env(env: &dyn EnvStore, eb: &EnvBackup) -> Result<EnvUndoOutcome, String> {
    if let Owner::Other(v) = owner(env.get_user(&eb.name)?.as_ref(), eb) {
        return Ok(EnvUndoOutcome::KeptThirdParty(v));
    }
    match &eb.prev {
        Some(prev) => {
            env.set_user(&eb.name, &EnvVal { value: prev.clone(), expand_sz: eb.expand_sz })?;
            Ok(EnvUndoOutcome::Restored(prev.clone()))
        }
        None => {
            env.remove_user(&eb.name)?;
            Ok(EnvUndoOutcome::Removed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eb(prev: Option<&str>, set_to: &str) -> EnvBackup {
        EnvBackup { name: OLLAMA_MODELS_VAR.into(), prev: prev.map(String::from), set_to: set_to.into(), ..Default::default() }
    }

    fn val(v: &str) -> EnvVal { EnvVal { value: v.into(), expand_sz: false } }

    /// Recovery and undo use the store a migration recorded, never the current settings; an
    /// isolated process (tests, custom data folder) never reaches the registry whatever is recorded.
    #[test]
    fn the_store_is_the_recorded_one_and_isolation_always_wins() {
        assert_eq!(resolve(EnvTarget::Registry, false), EnvTarget::Registry);
        assert_eq!(resolve(EnvTarget::Sandbox, false), EnvTarget::Sandbox);
        assert_eq!(resolve(EnvTarget::Registry, true), EnvTarget::Sandbox);
        let d = crate::testutil::tmp();
        assert!(host_isolated(d.path()));
        assert_eq!(target_for(true, d.path()), EnvTarget::Sandbox);
        assert_eq!(target_for(false, d.path()), EnvTarget::Sandbox, "tests are isolated");
        // a record without the field (written before it existed) is the sandbox file
        let old: EnvBackup = serde_json::from_str(r#"{"name":"OLLAMA_MODELS","set_to":"D:\\Ollama\\models"}"#).unwrap();
        assert_eq!(old.target, EnvTarget::Sandbox);
        let reg: EnvBackup = serde_json::from_str(r#"{"name":"OLLAMA_MODELS","target":"registry"}"#).unwrap();
        assert_eq!(reg.target, EnvTarget::Registry);
    }

    /// r3 item 4: a value that already pointed at the target before the migration (here a
    /// `REG_EXPAND_SZ` spelling of it) is left byte for byte and type for type by the commit, and the
    /// rollback leaves it so too.
    #[test]
    fn a_value_already_pointing_at_the_target_keeps_its_bytes_and_type() {
        let d = crate::testutil::tmp();
        let env = FileEnvStore::new(d.path().to_path_buf());
        let orig = EnvVal { value: r"D:\Ollama\models\".into(), expand_sz: true };
        env.set_user(OLLAMA_MODELS_VAR, &orig).unwrap();
        let b = EnvBackup { name: OLLAMA_MODELS_VAR.into(), prev: Some(orig.value.clone()), expand_sz: true, set_to: r"D:\Ollama\models".into(), ..Default::default() };
        let mut wrote = false;
        assert_eq!(apply_env(&env, &b, || { wrote = true; Ok(()) }).unwrap(), EnvApply::AlreadyTarget(None));
        assert!(!wrote, "reported as not written");
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(orig.clone()), "not rewritten");
        assert_eq!(rollback_env(&env, &b).unwrap(), EnvUndoOutcome::Unchanged);
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(orig));
    }

    /// Committing and rolling back only touch a value this migration owns: a third path set after
    /// the snapshot is kept by both; a rollback finding the old value (or nothing) does nothing.
    #[test]
    fn commit_and_rollback_never_overwrite_a_value_set_after_the_snapshot() {
        let d = crate::testutil::tmp();
        let env = FileEnvStore::new(d.path().to_path_buf());
        let b = eb(Some(r"C:\Users\u\.ollama\models"), r"D:\Ollama\models");
        // the user changed it while the copy ran
        env.set_user(OLLAMA_MODELS_VAR, &val(r"E:\Mine")).unwrap();
        assert_eq!(apply_env(&env, &b, || Ok(())).unwrap(), EnvApply::KeptThirdParty(r"E:\Mine".into()));
        assert_eq!(rollback_env(&env, &b).unwrap(), EnvUndoOutcome::KeptThirdParty(r"E:\Mine".into()));
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(val(r"E:\Mine")));
        // still the snapshot: written; then rolled back to the snapshot
        env.set_user(OLLAMA_MODELS_VAR, &val(r"C:\Users\u\.ollama\models")).unwrap();
        assert_eq!(apply_env(&env, &b, || Ok(())).unwrap(), EnvApply::Written(None));
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(val(r"D:\Ollama\models")));
        assert!(matches!(rollback_env(&env, &b).unwrap(), EnvUndoOutcome::Restored(_)));
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(val(r"C:\Users\u\.ollama\models")));
        // a second rollback (retry after a kill) finds the old value: nothing to do
        assert_eq!(rollback_env(&env, &b).unwrap(), EnvUndoOutcome::Unchanged);
        // unset before the migration: a rollback removes only our value
        let b2 = eb(None, r"D:\Ollama\models");
        env.remove_user(OLLAMA_MODELS_VAR).unwrap();
        assert_eq!(rollback_env(&env, &b2).unwrap(), EnvUndoOutcome::Unchanged);
        apply_env(&env, &b2, || Ok(())).unwrap();
        assert_eq!(rollback_env(&env, &b2).unwrap(), EnvUndoOutcome::Removed);
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), None);
    }

    #[test]
    fn never_uses_blocking_send_message_w_anywhere() {
        for (name, src) in [
            ("user_env.rs", include_str!("user_env.rs")),
            ("actions.rs", include_str!("actions.rs")),
            ("migrate.rs", include_str!("migrate.rs")),
            ("commands.rs", include_str!("commands.rs")),
        ] {
            let code = src.split("#[cfg(test)]").next().unwrap();
            assert!(!code.contains("SendMessageW("), "{name} must use SendMessageTimeoutW with SMTO_ABORTIFHUNG, never blocking SendMessageW");
        }
        let ue = include_str!("user_env.rs").split("#[cfg(test)]").next().unwrap();
        assert!(ue.contains("SendMessageTimeoutW") && ue.contains("SMTO_ABORTIFHUNG"));
    }
}
