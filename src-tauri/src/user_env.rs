//! User environment variable management (`HKCU\Environment\OLLAMA_MODELS`) with strict sandbox and
//! test isolation: unit tests, integration tests, sandbox scans and `STRANDLINE_DATA_DIR` sessions
//! only ever read and write a JSON file in the app-data folder, never the host Windows Registry.

use crate::store::EnvBackup;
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

/// True whenever we must NOT touch the host machine's real `HKCU\Environment` registry:
/// unit tests, sandbox roots, custom `STRANDLINE_DATA_DIR`, or any store directory outside the real
/// `%APPDATA%\Strandline`.
pub fn is_isolated(sandbox: bool, app_data: &Path) -> bool {
    if cfg!(test) || sandbox || std::env::var_os("STRANDLINE_DATA_DIR").is_some() {
        return true;
    }
    let real = dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("Strandline");
    norm_env_path(&app_data.to_string_lossy()) != norm_env_path(&real.to_string_lossy())
}

pub fn env_store_for(sandbox: bool, app_data: &Path) -> Box<dyn EnvStore> {
    if is_isolated(sandbox, app_data) {
        Box::new(FileEnvStore::new(app_data.to_path_buf()))
    } else {
        Box::new(RealRegistryEnv)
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
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        if let Ok((env_key, _)) = hkcu.create_subkey("Environment") {
            match env_key.delete_value(name) {
                Ok(()) => broadcast_env_change(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("删不掉用户环境变量 {name}：{e}")),
            }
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
pub fn preflight_env(env: &dyn EnvStore, move_id: &str, src: &Path, dst: &Path) -> Result<Option<EnvBackup>, String> {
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
        prev: cur.as_ref().map(|v| v.value.clone()),
        expand_sz: cur.as_ref().is_some_and(|v| v.expand_sz),
        set_to: dst.to_string_lossy().to_string(),
    }))
}

/// Set `OLLAMA_MODELS = dst` ( preserving `REG_SZ` for the concrete target path ) and report any
/// system-wide (`HKLM`) `OLLAMA_MODELS` value that could shadow or interact with it.
pub fn apply_env(env: &dyn EnvStore, eb: &EnvBackup) -> Result<Option<String>, String> {
    let expand_sz = eb.set_to.contains('%');
    env.set_user(&eb.name, &EnvVal { value: eb.set_to.clone(), expand_sz })?;
    Ok(env.get_system(&eb.name))
}

/// Symmetrically revert `OLLAMA_MODELS` to `eb.prev` when an interrupted switch rolls back (`PutBack`).
pub fn rollback_env(env: &dyn EnvStore, eb: &EnvBackup) -> Result<(), String> {
    match &eb.prev {
        Some(prev) => env.set_user(&eb.name, &EnvVal { value: prev.clone(), expand_sz: eb.expand_sz }),
        None => env.remove_user(&eb.name),
    }
}

/// Restore or remove `OLLAMA_MODELS` after `migrate::undo` put `src` back, without overwriting a
/// third-party path the user set in the meantime.
pub fn undo_env(env: &dyn EnvStore, eb: &EnvBackup) -> Result<EnvUndoOutcome, String> {
    if let Some(v) = env.get_user(&eb.name)? {
        let trimmed = v.value.trim();
        if !trimmed.is_empty() {
            let cur_n = norm_env_path(trimmed);
            let is_dst = cur_n == norm_env_path(&eb.set_to);
            let is_prev = eb.prev.as_deref().is_some_and(|p| !p.trim().is_empty() && cur_n == norm_env_path(p));
            if !is_dst && !is_prev {
                return Ok(EnvUndoOutcome::KeptThirdParty(v.value));
            }
        }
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
