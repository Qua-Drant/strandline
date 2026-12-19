//! Recycle Bin operations. Nothing here deletes permanently, except `empty_bin`, which the UI only
//! calls after an explicit "不可恢复" confirmation and which is refused in a sandbox.
//!
//! Before handing a path to the Shell we check that this volume's Recycle Bin will actually keep it:
//! Windows destroys items that are larger than the bin's maximum size (or every item when the bin
//! is set to "delete immediately"), and a silent API call would not ask first. Such items are
//! refused and reported instead.

use crate::guard;
use crate::model::Skipped;
use crate::sandbox::Roots;
use std::path::{Path, PathBuf};

pub struct Outcome {
    /// (path, bytes) that are now in the Recycle Bin
    pub recycled: Vec<(PathBuf, u64)>,
    pub skipped: Vec<Skipped>,
}

fn name_of(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.display().to_string())
}

/// Bytes a path occupies (files under a folder, links not followed).
pub fn size_on_disk(p: &Path) -> u64 {
    let Ok(md) = std::fs::symlink_metadata(p) else { return 0 };
    if md.is_file() {
        return md.len();
    }
    if !md.is_dir() {
        return 0;
    }
    jwalk::WalkDir::new(p).follow_links(false).skip_hidden(false).into_iter().flatten()
        .filter(|e| e.file_type.is_file()).filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum()
}

/// (max bytes the bin keeps per item, bin set to delete immediately) for the volume holding `p`.
pub fn bin_limits(p: &Path) -> (u64, bool) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{GetVolumeNameForVolumeMountPointW, GetVolumePathNameW};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let pw = wide(&p.to_string_lossy());
        let mut mount = vec![0u16; 512];
        let mut guid = vec![0u16; 128];
        let total = crate::drives::raw_drives().into_iter()
            .find(|d| p.to_string_lossy().to_uppercase().starts_with(&format!("{}:", d.0)))
            .map(|d| d.2 * crate::drives::GB).unwrap_or(0.0) as u64;
        // Windows' default for a new volume: 5 % of its size
        let default = (total / 20).max(1);
        unsafe {
            if GetVolumePathNameW(pw.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) == 0 { return (default, false); }
            if GetVolumeNameForVolumeMountPointW(mount.as_ptr(), guid.as_mut_ptr(), guid.len() as u32) == 0 { return (default, false); }
        }
        let g = String::from_utf16_lossy(&guid[..guid.iter().position(|&c| c == 0).unwrap_or(0)]);
        let Some(braced) = g.find('{').map(|i| g[i..].trim_end_matches('\\').to_string()) else { return (default, false) };
        let hk = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let key = hk.open_subkey(format!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\BitBucket\\Volume\\{braced}"));
        match key {
            Ok(k) => {
                let max_mb: u32 = k.get_value("MaxCapacity").unwrap_or(0);
                let nuke: u32 = k.get_value("NukeOnDelete").unwrap_or(0);
                (if max_mb > 0 { max_mb as u64 * 1024 * 1024 } else { default }, nuke != 0)
            }
            Err(_) => (default, false),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = p;
        (u64::MAX, false)
    }
}

/// A path `recycle` is about to move to the Recycle Bin. Only this module can make one, so a
/// [`BinProbe`] can only be asked about the bin of the volume that holds the item being recycled.
#[derive(Clone, Copy, Debug)]
pub struct Recycled<'a>(&'a Path);

impl Recycled<'_> {
    pub fn path(&self) -> &Path {
        self.0
    }
}

/// What `recycle` needs to know about a volume's Recycle Bin. Every answer is about the volume
/// that holds `item`. Tests inject their own; [`recycle`] uses the system's.
pub trait BinProbe {
    /// The root of the volume that holds `item` (identifies whose bin the item lands in).
    fn volume(&self, item: Recycled) -> PathBuf;
    /// (max bytes the bin keeps, bin set to delete immediately) for the volume holding `item`.
    fn limits(&self, item: Recycled) -> (u64, bool);
    /// Bytes already in the Recycle Bin of the volume holding `item`.
    fn used(&self, item: Recycled) -> u64;
}

/// The real Recycle Bin of the volume that holds the item.
struct SystemBin;

impl BinProbe for SystemBin {
    fn volume(&self, item: Recycled) -> PathBuf {
        volume_root(item.path())
    }
    fn limits(&self, item: Recycled) -> (u64, bool) {
        bin_limits(item.path())
    }
    fn used(&self, item: Recycled) -> u64 {
        crate::catalog::recycle_bin_bytes(&volume_root(item.path())).unwrap_or(0)
    }
}

/// A sandbox target: real limits, but the bin's current contents are not counted.
struct SandboxBin;

impl BinProbe for SandboxBin {
    fn volume(&self, item: Recycled) -> PathBuf {
        volume_root(item.path())
    }
    fn limits(&self, item: Recycled) -> (u64, bool) {
        bin_limits(item.path())
    }
    fn used(&self, _: Recycled) -> u64 {
        0
    }
}

/// Mount root of the volume holding `p` (`D:\`, or a folder a volume is mounted on).
fn volume_root(p: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
        let pw: Vec<u16> = p.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        let mut mount = vec![0u16; 512];
        if unsafe { GetVolumePathNameW(pw.as_ptr(), mount.as_mut_ptr(), mount.len() as u32) } != 0 {
            let n = mount.iter().position(|&c| c == 0).unwrap_or(0);
            if n > 0 {
                return PathBuf::from(String::from_utf16_lossy(&mount[..n]));
            }
        }
    }
    p.ancestors().last().unwrap_or(p).to_path_buf()
}

/// Move paths to the Recycle Bin, each one guarded and capacity-checked. Never deletes permanently.
pub fn recycle(paths: &[PathBuf], target: &Roots, app_data: &Path) -> Outcome {
    if target.sandbox { recycle_with(paths, target, app_data, &SandboxBin) } else { recycle_with(paths, target, app_data, &SystemBin) }
}

/// [`recycle`] with the Recycle Bin facts coming from `bin`.
pub fn recycle_with(paths: &[PathBuf], target: &Roots, app_data: &Path, bin: &dyn BinProbe) -> Outcome {
    let mut out = Outcome { recycled: Vec::new(), skipped: Vec::new() };
    // per volume: bytes its bin held before this batch + bytes this batch moved into it. Limit and
    // usage both come from the volume that holds the item, which may not be the target drive (a
    // migration recycles old copies on the destination drive).
    let mut bins: std::collections::HashMap<PathBuf, (u64, u64)> = std::collections::HashMap::new();
    for p in paths {
        if !p.exists() && std::fs::symlink_metadata(p).is_err() {
            continue;
        }
        if let Err(b) = guard::check_write(p, target, app_data) {
            out.skipped.push(Skipped { name: name_of(p), reason: b.0 });
            continue;
        }
        let size = size_on_disk(p);
        let item = Recycled(p);
        let (max, nuke) = bin.limits(item);
        if nuke {
            out.skipped.push(Skipped { name: name_of(p), reason: "这块磁盘的回收站设成了「不移入回收站，直接删除」，为防止找不回，没有处理".into() });
            continue;
        }
        if size > max {
            out.skipped.push(Skipped { name: name_of(p), reason: format!("有 {:.1} GB，超过回收站上限 {:.1} GB，Windows 会直接永久删除，所以没有处理", size as f64 / 1073741824.0, max as f64 / 1073741824.0) });
            continue;
        }
        let vol = bin.volume(item);
        let (initial_bin, batch_bytes) = *bins.entry(vol.clone()).or_insert_with(|| (bin.used(item), 0));
        if initial_bin.saturating_add(batch_bytes).saturating_add(size) > max {
            out.skipped.push(Skipped {
                name: name_of(p),
                reason: format!(
                    "有 {:.1} GB，加上回收站现有的 {:.1} GB 会超过上限 {:.1} GB（Windows 会自动挤掉回收站里更早的文件），请先检查回收站",
                    size as f64 / 1073741824.0,
                    (initial_bin + batch_bytes) as f64 / 1073741824.0,
                    max as f64 / 1073741824.0
                ),
            });
            continue;
        }
        let deleted = {
            #[cfg(test)]
            let _bin = crate::testutil::recycle_bin_lock();
            trash::delete(p)
        };
        match deleted {
            Ok(()) if !p.exists() => {
                #[cfg(test)]
                crate::testutil::note_recycled(p);
                if let Some(b) = bins.get_mut(&vol) {
                    b.1 = b.1.saturating_add(size);
                }
                out.recycled.push((p.clone(), size));
            }
            Ok(()) => out.skipped.push(Skipped { name: name_of(p), reason: "有文件正在使用，没有移入回收站".into() }),
            Err(e) => out.skipped.push(Skipped { name: name_of(p), reason: friendly(&e.to_string()) }),
        }
    }
    out
}

/// Recycle each child of `dir` separately (for %TEMP%: in-use files are skipped, the folder stays).
pub fn recycle_contents(dir: &Path, target: &Roots, app_data: &Path) -> Outcome {
    let kids: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect();
    let mut o = recycle(&kids, target, app_data);
    let in_use = o.skipped.iter().filter(|s| s.reason.contains("正在使用") || s.reason.contains("另一个程序")).count();
    if in_use > 0 {
        o.skipped.retain(|s| !(s.reason.contains("正在使用") || s.reason.contains("另一个程序")));
        log::info!("{in_use} item(s) in {} are in use and were skipped", dir.display());
    }
    o
}

fn friendly(e: &str) -> String {
    let l = e.to_lowercase();
    if l.contains("being used") || l.contains("another process") || l.contains("0x80070020") {
        "有文件正在使用，没有移入回收站".into()
    } else if l.contains("access") || l.contains("0x80070005") {
        "没有权限移动它".into()
    } else {
        format!("没有移入回收站：{e}")
    }
}

/// Where the item most recently recycled from `original` now lies inside the Recycle Bin.
pub fn in_bin(original: &Path) -> Result<PathBuf, String> {
    #[cfg(test)]
    let _bin = crate::testutil::recycle_bin_lock();
    let want = original.to_string_lossy().to_lowercase();
    trash::os_limited::list().map_err(|e| format!("读不了回收站：{e}"))?
        .into_iter()
        .filter(|it| it.original_path().to_string_lossy().to_lowercase() == want)
        .max_by_key(|it| it.time_deleted)
        .map(|it| PathBuf::from(it.id))
        .ok_or_else(|| format!("回收站里找不到 {}", original.display()))
}

/// The original path of the item most recently recycled from the folder `dir` whose name passes `keep`.
pub fn newest_recycled_from(dir: &Path, keep: impl Fn(&str) -> bool) -> Result<Option<PathBuf>, String> {
    #[cfg(test)]
    let _bin = crate::testutil::recycle_bin_lock();
    let want = dir.to_string_lossy().to_lowercase();
    Ok(trash::os_limited::list().map_err(|e| format!("读不了回收站：{e}"))?
        .into_iter()
        .filter(|it| it.original_parent.to_string_lossy().to_lowercase() == want && keep(&it.name.to_string_lossy()))
        .max_by_key(|it| it.time_deleted)
        .map(|it| it.original_path()))
}

/// Put recycled items back where they were. Returns paths that could not be restored.
pub fn restore(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    #[cfg(test)]
    let _bin = crate::testutil::recycle_bin_lock();
    let items = trash::os_limited::list().map_err(|e| format!("读不了回收站：{e}"))?;
    let want: Vec<String> = paths.iter().map(|p| p.to_string_lossy().to_lowercase()).collect();
    // newest deletion first, one item per original path
    let mut picked = Vec::new();
    let mut found = vec![false; want.len()];
    let mut sorted: Vec<_> = items.into_iter().collect();
    sorted.sort_by_key(|it| std::cmp::Reverse(it.time_deleted));
    for it in sorted {
        let orig = it.original_path().to_string_lossy().to_lowercase();
        if let Some(i) = want.iter().position(|w| *w == orig)
            && !found[i] {
                found[i] = true;
                picked.push(it);
            }
    }
    let mut missing: Vec<PathBuf> = paths.iter().zip(&found).filter(|(_, f)| !**f).map(|(p, _)| p.clone()).collect();
    if !picked.is_empty()
        && let Err(e) = trash::os_limited::restore_all(picked) {
            return Err(match e {
                trash::Error::RestoreCollision { path, .. } => format!("{} 已经有同名文件，没有覆盖", path.display()),
                other => format!("没能从回收站恢复：{other}"),
            });
        }
    missing.retain(|p| !p.exists());
    #[cfg(test)]
    for p in paths {
        if !missing.contains(p) {
            crate::testutil::forget_recycled(p);
        }
    }
    Ok(missing)
}

/// Empty this drive's Recycle Bin (irreversible). Refused for a sandbox target.
pub fn empty_bin(target: &Roots) -> Result<(), String> {
    if target.sandbox {
        return Err("沙盒模式下不会清空真实的回收站".into());
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND};
        let w: Vec<u16> = target.drive.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), w.as_ptr(), SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND) };
        if hr != 0 && hr as u32 != 0x8000FFFF {
            return Err(format!("没能清空回收站（{hr:#x}）"));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("只支持 Windows".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox;

    /// Two fake volumes inside one sandbox: `src` stands for the source drive (and is where
    /// `target.drive` points, as during a migration), `dst` for the drive the item lies on.
    struct TwoVolumes {
        dst: PathBuf,
        src_used: u64,
        src_max: u64,
        dst_used: u64,
        dst_max: u64,
        asked: std::cell::RefCell<Vec<PathBuf>>,
    }

    impl TwoVolumes {
        fn on_dst(&self, item: Recycled) -> bool {
            item.path().starts_with(&self.dst)
        }
    }

    impl BinProbe for TwoVolumes {
        fn volume(&self, item: Recycled) -> PathBuf {
            if self.on_dst(item) { PathBuf::from("T:\\") } else { PathBuf::from("S:\\") }
        }
        fn limits(&self, item: Recycled) -> (u64, bool) {
            (if self.on_dst(item) { self.dst_max } else { self.src_max }, false)
        }
        fn used(&self, item: Recycled) -> u64 {
            self.asked.borrow_mut().push(item.path().to_path_buf());
            if self.on_dst(item) { self.dst_used } else { self.src_used }
        }
    }

    /// sandbox root with an old copy (`n` files of `len` bytes) on the "target volume"
    fn old_copies(n: usize, len: usize) -> (crate::testutil::TestDir, Roots, PathBuf, Vec<PathBuf>) {
        let dir = crate::testutil::tmp();
        let root = dir.path().join("sb");
        let dst = root.join("dst");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let files: Vec<PathBuf> = (0..n).map(|i| {
            let f = dst.join(format!("old{i}.bin"));
            std::fs::write(&f, vec![7u8; len]).unwrap();
            f
        }).collect();
        (dir, Roots::for_sandbox(&root), dst, files)
    }

    fn put_back(o: &Outcome) {
        let back: Vec<PathBuf> = o.recycled.iter().map(|x| x.0.clone()).collect();
        if !back.is_empty() {
            restore(&back).unwrap();
        }
    }

    #[test]
    fn usage_comes_from_the_items_volume_when_the_source_bin_is_full() {
        // source bin holds far more than the target bin's limit; the target bin has room for one
        let (dir, r, dst, files) = old_copies(2, 15);
        let bin = TwoVolumes { dst: dst.clone(), src_used: 1_000_000, src_max: u64::MAX / 2, dst_used: 980, dst_max: 1000, asked: Default::default() };
        let o = recycle_with(&files, &r, &dir.path().join("appdata"), &bin);
        put_back(&o);
        assert_eq!(o.recycled.len(), 1, "980 + 15 fits the target bin: {:?}", o.skipped.iter().map(|s| &s.reason).collect::<Vec<_>>());
        assert_eq!(o.recycled[0].0, files[0]);
        assert_eq!(o.skipped.len(), 1, "980 + 15 + 15 does not fit");
        assert!(o.skipped[0].reason.contains("回收站现有"), "{}", o.skipped[0].reason);
        assert!(bin.asked.borrow().iter().all(|p| p.starts_with(&dst)), "bin usage asked for {:?}, not for the item's volume", bin.asked.borrow());
    }

    #[test]
    fn usage_comes_from_the_items_volume_when_the_target_bin_is_full() {
        // source bin is empty, the target bin is almost at its limit
        let (dir, r, dst, files) = old_copies(1, 10);
        let bin = TwoVolumes { dst: dst.clone(), src_used: 0, src_max: u64::MAX / 2, dst_used: 995, dst_max: 1000, asked: Default::default() };
        let o = recycle_with(&files, &r, &dir.path().join("appdata"), &bin);
        put_back(&o);
        assert!(o.recycled.is_empty(), "995 + 10 is over the target bin's 1000");
        assert_eq!(o.skipped.len(), 1);
        assert!(o.skipped[0].reason.contains("回收站现有"), "{}", o.skipped[0].reason);
        assert!(files[0].exists());
        assert!(bin.asked.borrow().iter().all(|p| p.starts_with(&dst)), "bin usage asked for {:?}, not for the item's volume", bin.asked.borrow());
    }

    #[test]
    fn each_volume_is_charged_only_for_its_own_items() {
        // one batch over two volumes: the source item fits the source bin, the target items fill
        // the target bin; neither volume's usage or batch bytes leak into the other's check
        let (dir, r, dst, mut files) = old_copies(2, 15);
        let on_src = r.drive.join("src").join("left.bin");
        std::fs::write(&on_src, vec![7u8; 15]).unwrap();
        files.insert(0, on_src.clone());
        let bin = TwoVolumes { dst: dst.clone(), src_used: 0, src_max: 20, dst_used: 970, dst_max: 1000, asked: Default::default() };
        let o = recycle_with(&files, &r, &dir.path().join("appdata"), &bin);
        put_back(&o);
        let got: Vec<&PathBuf> = o.recycled.iter().map(|x| &x.0).collect();
        assert_eq!(got, vec![&files[0], &files[1], &files[2]], "{:?}", o.skipped.iter().map(|s| &s.reason).collect::<Vec<_>>());
        let asked = bin.asked.borrow();
        assert_eq!(asked.len(), 2, "usage read once per volume: {asked:?}");
        assert!(asked[0] == on_src && asked[1].starts_with(&dst), "{asked:?}");
    }

    /// Deterministic guard against the regression: `recycle_with` must take bin usage and limits only
    /// from the probe, about the item (`Recycled(p)`), never from `target.drive` or a direct query.
    #[test]
    fn recycle_with_reads_the_bin_of_the_item_only() {
        let src = include_str!("recycle.rs");
        let start = src.find("pub fn recycle_with(").expect("recycle_with");
        let body = &src[start..start + src[start..].find("\n}\n").expect("end of recycle_with")];
        for banned in ["target.drive", "recycle_bin_bytes", "bin_limits", "SHQueryRecycleBin", "volume_root"] {
            assert!(!body.contains(banned), "recycle_with must not use `{banned}`: ask the BinProbe about the item instead");
        }
        let made: Vec<&str> = body.match_indices("Recycled(").map(|(i, _)| &body[i..i + body[i..].find(')').unwrap() + 1]).collect();
        assert_eq!(made, vec!["Recycled(p)"], "a Recycled may only wrap the path being recycled");
    }

    #[test]
    fn recycle_then_restore_in_the_sandbox() {
        let dir = crate::testutil::tmp();
        let root = dir.path().join("sb");
        sandbox::generate(&root).unwrap();
        let r = Roots::for_sandbox(&root);
        let app = dir.path().join("appdata");
        let pip = r.local.join("pip").join("Cache");
        let zoom = r.user.join("Downloads").join("Zoom_6.2.4.exe");
        let sys32 = r.windows.join("System32");

        let o = recycle(&[pip.clone(), zoom.clone(), sys32.clone()], &r, &app);
        assert_eq!(o.recycled.len(), 2, "skipped: {:?}", o.skipped.iter().map(|s| &s.reason).collect::<Vec<_>>());
        assert!(!pip.exists() && !zoom.exists());
        assert!(sys32.exists(), "protected path untouched");
        assert_eq!(o.skipped.len(), 1);
        assert_eq!(o.recycled.iter().find(|x| x.0 == pip).unwrap().1, 6 * 60 * 1024 * 1024);

        let missing = restore(&[pip.clone(), zoom.clone()]).unwrap();
        assert!(missing.is_empty(), "{missing:?}");
        assert!(pip.join("http").join("w0.whl").exists() && zoom.exists());
        assert_eq!(std::fs::metadata(pip.join("http").join("w0.whl")).unwrap().len(), 60 * 1024 * 1024);
    }

    #[test]
    fn contents_keep_the_folder_and_bin_is_never_emptied_in_a_sandbox() {
        let dir = crate::testutil::tmp();
        let root = dir.path().join("sb");
        sandbox::generate(&root).unwrap();
        let r = Roots::for_sandbox(&root);
        let o = recycle_contents(&r.temp, &r, &dir.path().join("appdata"));
        assert_eq!(o.recycled.len(), 5);
        assert!(r.temp.exists() && std::fs::read_dir(&r.temp).unwrap().next().is_none());
        restore(&o.recycled.iter().map(|x| x.0.clone()).collect::<Vec<_>>()).unwrap();
        assert!(empty_bin(&r).is_err());
    }
}
