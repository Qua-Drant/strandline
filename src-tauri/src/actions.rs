//! Write commands: Recycle-Bin cleaning with receipts and undo, verified migration, rules, and the
//! rule scheduler. Each action records an undo record and an activity entry.

use crate::catalog::How;
use crate::commands::{blocking, current, lock, target, CmdResult};
use crate::finder;
use crate::migrate::{self, Control, Event, Job, Probes, Recovery};
use crate::model::*;
use crate::recycle;
use crate::rules;
use crate::sandbox::Roots;
use crate::store::{note, now_ms, PendingMigration, Store, UndoRecord};
use crate::AppState;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

fn gb(b: u64) -> f64 { b as f64 / GB }
fn fmt_gb(g: f64) -> String { if g >= 1.0 { format!("{g:.1} GB") } else { format!("{:.0} MB", g * 1024.0) } }

/// Every write command starts here: in read-only mode nothing on disk is changed.
fn writable(state: &AppState) -> CmdResult<()> {
    if lock(&state.store).data.settings.read_only {
        return Err("只读模式：Strandline 现在只扫描，不移动、不删除任何文件。要清理或迁移，请在 设置 › 清理与安全 里关闭只读模式".into());
    }
    Ok(())
}

fn app_data(state: &AppState) -> PathBuf {
    lock(&state.store).dir().to_path_buf()
}

fn roots_for(state: &AppState, drive: &str) -> CmdResult<Roots> {
    Ok(target(state, drive)?.1)
}

/// Save the undo record, write the activity entry, return the receipt.
fn finish(state: &AppState, mut rc: Receipt, rec: UndoRecord, kind: &str, title: String, detail: String) -> Receipt {
    let mut st = lock(&state.store);
    rc.id = st.next_id("r");
    let undoable = rc.items.iter().any(|i| i.undoable);
    let total = rc.freed + rc.bin;
    if !rc.items.is_empty() {
        st.log(ActivityEvent {
            id: String::new(), day: String::new(), time: String::new(), kind: kind.into(), title, detail,
            amount: fmt_gb(total), undo: if undoable { "撤销".into() } else { String::new() },
            items: rc.items.iter().map(|i| (i.level.clone(), i.name.clone(), fmt_gb(i.gb))).collect(),
            undone: false, at: 0, receipt: Some(rc.id.clone()),
        });
    }
    st.data.undo.insert(rc.id.clone(), UndoRecord { receipt: rc.clone(), at: now_ms(), ..rec });
    st.save();
    rc
}

fn forget_in_scan(state: &AppState, paths: &[PathBuf]) {
    if let Some(sc) = lock(&state.scan).as_mut() {
        for p in paths { sc.result.forget(p); }
        sc.dupes = None;
    }
}

fn add_back_to_scan(state: &AppState, paths: &[PathBuf]) {
    if let Some(sc) = lock(&state.scan).as_mut() {
        for p in paths { sc.result.add_tree(p); }
        sc.dupes = None;
    }
}

// ---------------- cleaning

#[tauri::command]
pub async fn clean_items(app: AppHandle, drive: String, ids: Vec<String>) -> CmdResult<Receipt> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        writable(&state)?;
        if !current(&state, &drive) { return Err("请先重新扫描".into()); }
        let (check_running, roots) = {
            let check = lock(&state.store).data.settings.check_running;
            (check, roots_for(&state, &drive)?)
        };
        let app_dir = app_data(&state);
        let plans = lock(&state.scan).as_ref().map(|s| s.built.plans.clone()).unwrap_or_default();
        let mut rc = Receipt::default();
        let mut rec = UndoRecord::default();
        let mut gone = Vec::new();
        for id in ids {
            let Some(plan) = plans.get(&id) else { continue };
            let o = match &plan.how {
                How::Recycle if id == "browser" && check_running => {
                    let edge_on = migrate::running(&["msedge.exe".into()]);
                    let chrome_on = migrate::running(&["chrome.exe".into()]);
                    let mut allowed = Vec::new();
                    let mut skipped = Vec::new();
                    let mut noted_edge = false;
                    let mut noted_chrome = false;
                    for p in &plan.paths {
                        let s = p.to_string_lossy().to_lowercase();
                        if edge_on && s.contains("\\microsoft\\edge\\") {
                            if !noted_edge {
                                skipped.push(Skipped { name: "Edge 浏览器缓存".into(), reason: "Microsoft Edge 正在运行，已跳过（关闭浏览器后再清理，或在设置中关闭运行检查）".into() });
                                noted_edge = true;
                            }
                        } else if chrome_on && s.contains("\\google\\chrome\\") {
                            if !noted_chrome {
                                skipped.push(Skipped { name: "Chrome 浏览器缓存".into(), reason: "Google Chrome 正在运行，已跳过（关闭浏览器后再清理，或在设置中关闭运行检查）".into() });
                                noted_chrome = true;
                            }
                        } else {
                            allowed.push(p.clone());
                        }
                    }
                    let mut r = recycle::recycle(&allowed, &roots, &app_dir);
                    r.skipped.extend(skipped);
                    r
                }
                How::Recycle => recycle::recycle(&plan.paths, &roots, &app_dir),
                How::RecycleContents => plan.paths.first().map(|d| recycle::recycle_contents(d, &roots, &app_dir)).unwrap_or(recycle::Outcome { recycled: vec![], skipped: vec![] }),
                How::EmptyBin => {
                    let before = crate::catalog::recycle_bin_bytes(&roots.drive).unwrap_or(0);
                    match recycle::empty_bin(&roots) {
                        Ok(()) => {
                            rc.freed += gb(before);
                            rc.items.push(ReceiptItem { id: id.clone(), name: plan.name.clone(), act: "empty".into(), level: plan.level.clone(), gb: gb(before), undoable: false });
                            if let Some(sc) = lock(&state.scan).as_mut() { sc.cleaned.insert(id.clone()); }
                        }
                        Err(e) => rc.skipped.push(Skipped { name: plan.name.clone(), reason: e }),
                    }
                    continue;
                }
                How::Manual(reason) => { rc.skipped.push(Skipped { name: plan.name.clone(), reason: reason.clone() }); continue; }
                How::Keep => continue,
            };
            let bytes: u64 = o.recycled.iter().map(|x| x.1).sum();
            if !o.recycled.is_empty() {
                rc.bin += gb(bytes);
                rc.items.push(ReceiptItem { id: id.clone(), name: plan.name.clone(), act: "recycle".into(), level: plan.level.clone(), gb: gb(bytes), undoable: true });
                rec.recycled.insert(id.clone(), o.recycled.iter().map(|x| x.0.to_string_lossy().to_string()).collect());
                rec.blocks.push(id.clone());
                gone.extend(o.recycled.iter().map(|x| x.0.clone()));
                if let Some(sc) = lock(&state.scan).as_mut() { sc.cleaned.insert(id.clone()); }
            }
            rc.skipped.extend(o.skipped);
        }
        forget_in_scan(&state, &gone);
        let n = rc.items.len();
        let detail = if rc.bin > 0.0 { format!("{} 移入回收站，30 天内可撤销", fmt_gb(rc.bin)) } else { "回收站已清空".into() };
        Ok(finish(&state, rc, rec, "clean", format!("清理 {n} 项"), detail))
    }).await
}

fn env_store_for_store(st: &Store) -> Box<dyn crate::user_env::EnvStore> {
    let sandbox = !st.data.settings.scan_root.trim().is_empty();
    crate::user_env::env_store_for(sandbox, st.dir())
}

fn env_store_for_state(state: &AppState) -> Box<dyn crate::user_env::EnvStore> {
    let st = lock(&state.store);
    env_store_for_store(&st)
}

fn undo_paths_with(state: &AppState, rec: &UndoRecord, item: Option<&str>, env: &dyn crate::user_env::EnvStore) -> CmdResult<Option<String>> {
    let mut paths: Vec<PathBuf> = Vec::new();
    for (id, ps) in &rec.recycled {
        if item.map(|i| i == id).unwrap_or(true) { paths.extend(ps.iter().map(PathBuf::from)); }
    }
    let missing = recycle::restore(&paths)?;
    let mut failed: Vec<String> = missing.iter().map(|p| p.display().to_string()).collect();
    for (id, mv) in &rec.moved {
        if item.map(|i| i == id).unwrap_or(true) { failed.extend(rules::undo_moves(mv)); }
    }
    let mut undo_note = None;
    if let Some((src, backup, from_bin)) = &rec.migration
        && item.is_none() {
            migrate::undo(Path::new(src), Path::new(backup), *from_bin)?;
            paths.push(PathBuf::from(src));
            if let Some(eb) = &rec.env_undo {
                undo_note = Some(match crate::user_env::undo_env(env, eb)? {
                    crate::user_env::EnvUndoOutcome::Removed => format!("已搬回原处并清除环境变量 {}，重启 Ollama 后生效；新位置副本保留", eb.name),
                    crate::user_env::EnvUndoOutcome::Restored(_) => format!("已搬回原处并还原环境变量 {}，重启 Ollama 后生效；新位置副本保留", eb.name),
                    crate::user_env::EnvUndoOutcome::KeptThirdParty(v) => format!("已搬回原处；环境变量 {} 当前指向其他位置（{v}），未覆盖，重启 Ollama 后生效；新位置副本保留", eb.name),
                });
            }
        }
    add_back_to_scan(state, &paths);
    {
        if let Some(sc) = lock(&state.scan).as_mut() {
            for b in &rec.blocks { if item.map(|i| i == b).unwrap_or(true) { sc.cleaned.remove(b); } }
        }
    }
    if failed.is_empty() { Ok(undo_note) } else { Err(format!("{} 项没能恢复（原位置已有同名文件或回收站里找不到）：{}", failed.len(), failed.join("、"))) }
}

#[tauri::command]
pub async fn undo_item(app: AppHandle, receipt_id: String, item_id: String) -> CmdResult<()> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        let rec = lock(&state.store).data.undo.get(&receipt_id).cloned().ok_or("这条记录已经不能撤销")?;
        let env = env_store_for_state(&state);
        undo_paths_with(&state, &rec, Some(&item_id), &*env)?;
        let mut st = lock(&state.store);
        if let Some(r) = st.data.undo.get_mut(&receipt_id) {
            r.recycled.remove(&item_id);
            r.moved.remove(&item_id);
            if r.recycled.is_empty() && r.moved.is_empty() && r.migration.is_none() {
                for e in st.data.activity.iter_mut().filter(|e| e.receipt.as_deref() == Some(&receipt_id)) { e.undone = true; }
            }
        }
        st.save();
        Ok(())
    }).await
}

fn undo_whole(state: &AppState, receipt_id: &str) -> CmdResult<()> {
    let rec = lock(&state.store).data.undo.get(receipt_id).cloned().ok_or("这条记录已经不能撤销")?;
    let env = env_store_for_state(state);
    let undo_note = undo_paths_with(state, &rec, None, &*env)?;
    let mut st = lock(&state.store);
    st.data.undo.remove(receipt_id);
    for e in st.data.activity.iter_mut().filter(|e| e.receipt.as_deref() == Some(receipt_id)) {
        e.undone = true;
        if let Some(msg) = &undo_note {
            e.detail = msg.clone();
        }
    }
    st.save();
    Ok(())
}

#[tauri::command]
pub async fn undo_receipt(app: AppHandle, receipt_id: String) -> CmdResult<()> {
    let a = app.clone();
    blocking(move || undo_whole(&a.state::<AppState>(), &receipt_id)).await
}

#[tauri::command]
pub async fn undo_activity(app: AppHandle, id: String) -> CmdResult<()> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        let receipt = lock(&state.store).data.activity.iter().find(|e| e.id == id).and_then(|e| e.receipt.clone()).ok_or("这条记录不能撤销")?;
        undo_whole(&state, &receipt)
    }).await
}

// ---------------- large files & duplicates

#[tauri::command]
pub async fn recycle_files(app: AppHandle, ids: Vec<String>) -> CmdResult<Receipt> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        writable(&state)?;
        let (paths, roots) = {
            let g = lock(&state.scan);
            let sc = g.as_ref().ok_or("请先扫描")?;
            (ids.iter().filter_map(|i| sc.large_ids.get(i).map(|p| (i.clone(), p.clone()))).collect::<Vec<_>>(), sc.result.roots.clone())
        };
        let app_dir = app_data(&state);
        let mut rc = Receipt::default();
        let mut rec = UndoRecord::default();
        let mut gone = Vec::new();
        for (id, p) in paths {
            let o = recycle::recycle(std::slice::from_ref(&p), &roots, &app_dir);
            rc.skipped.extend(o.skipped);
            for (q, b) in o.recycled {
                rc.bin += gb(b);
                rc.items.push(ReceiptItem { id: id.clone(), name: q.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), act: "recycle".into(), level: "L2".into(), gb: gb(b), undoable: true });
                rec.recycled.insert(id.clone(), vec![q.to_string_lossy().to_string()]);
                gone.push(q);
            }
        }
        forget_in_scan(&state, &gone);
        let n = rc.items.len();
        Ok(finish(&state, rc, rec, "clean", format!("大文件 {n} 个移入回收站"), "30 天内可撤销".into()))
    }).await
}

#[tauri::command]
pub async fn recycle_duplicates(app: AppHandle, sel: Vec<DupSelection>) -> CmdResult<Receipt> {
    let a = app.clone();
    blocking(move || {
        let state = a.state::<AppState>();
        writable(&state)?;
        let (groups, roots) = {
            let g = lock(&state.scan);
            let sc = g.as_ref().ok_or("请先扫描")?;
            (sc.dupes.as_ref().map(|d| d.1.clone()).ok_or("请先打开重复文件页面")?, sc.result.roots.clone())
        };
        let app_dir = app_data(&state);
        let mut rc = Receipt::default();
        let mut rec = UndoRecord::default();
        let mut gone = Vec::new();
        for s in sel {
            let Some(paths) = groups.get(&s.group_id) else { continue };
            let Some(keep) = paths.get(s.keep) else { continue };
            // re-check right now that every copy is still byte-identical to the one we keep
            let Some(kh) = finder::full_hash(keep) else {
                rc.skipped.push(Skipped { name: keep.display().to_string(), reason: "要保留的原件读不到了，这一组没有处理".into() });
                continue;
            };
            for (i, p) in paths.iter().enumerate() {
                if i == s.keep { continue; }
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                if finder::full_hash(p) != Some(kh) {
                    rc.skipped.push(Skipped { name, reason: "扫描后内容变了，不再和原件相同".into() });
                    continue;
                }
                let o = recycle::recycle(std::slice::from_ref(p), &roots, &app_dir);
                rc.skipped.extend(o.skipped);
                for (q, b) in o.recycled {
                    let id = format!("{}:{i}", s.group_id);
                    rc.bin += gb(b);
                    rc.items.push(ReceiptItem { id: id.clone(), name: format!("{name} · {}", crate::paths::display(q.parent().unwrap_or(&q))), act: "recycle".into(), level: "L2".into(), gb: gb(b), undoable: true });
                    rec.recycled.insert(id, vec![q.to_string_lossy().to_string()]);
                    gone.push(q);
                }
            }
        }
        forget_in_scan(&state, &gone);
        let n = rc.items.len();
        Ok(finish(&state, rc, rec, "clean", format!("重复文件 {n} 份副本移入回收站"), "每组保留一份原件，30 天内可撤销".into()))
    }).await
}

// ---------------- migration

pub struct Migration {
    pub move_id: String,
    pub ctl: Arc<Control>,
    pub last: MigrationProgress,
}

fn apps_for(move_id: &str) -> (Vec<String>, String) {
    let (names, label): (&[&str], &str) = match move_id {
        "m_ollama" => (&["ollama.exe", "ollama app.exe"], "Ollama"),
        "m_lmstudio" => (&["lm studio.exe"], "LM Studio"),
        "m_wx" => (&["wechat.exe", "weixin.exe"], "微信"),
        "m_qq" => (&["qq.exe", "tim.exe"], "QQ"),
        "m_jianying" => (&["jianyingpro.exe", "veditor.exe"], "剪映"),
        "m_docker" => (&["docker desktop.exe", "com.docker.backend.exe"], "Docker Desktop"),
        "m_wsl" => (&["wsl.exe", "wslhost.exe"], "WSL"),
        _ => (&[], ""),
    };
    (names.iter().map(|s| s.to_string()).collect(), label.to_string())
}

/// Record a finished migration: the activity entry and the undo record that puts the original back
/// (from `backup`, in the Recycle Bin when `in_bin`). Returns the note shown with it.
#[allow(clippy::too_many_arguments)]
fn record_migration(
    st: &mut Store,
    move_id: &str,
    src: &Path,
    dst: &Path,
    backup: &Path,
    in_bin: bool,
    bytes: u64,
    linked: bool,
    env_undo: Option<crate::store::EnvBackup>,
    sys_env_warn: Option<&str>,
    extra: Option<&str>,
) -> String {
    let mut base_note = if let Some(eb) = &env_undo {
        let mut s = format!("已写入用户环境变量 {}，重启 Ollama 后生效；新下载的模型留在新目录", eb.name);
        if let Some(sys_v) = sys_env_warn {
            s.push_str(&format!("（注意：系统级环境变量中也设有 {}={sys_v}，若未生效请检查系统环境变量）", eb.name));
        }
        s
    } else if linked {
        "原处留了目录联接，原路径照常可用".to_string()
    } else {
        "原路径没有保留联接".to_string()
    };
    if let Some(x) = extra {
        base_note = format!("{x}；{base_note}");
    }
    let rec = UndoRecord {
        migration: Some((src.to_string_lossy().to_string(), backup.to_string_lossy().to_string(), in_bin)),
        env_undo,
        ..Default::default()
    };
    let g = gb(bytes);
    let rc = Receipt { items: vec![ReceiptItem { id: move_id.to_string(), name: src.display().to_string(), act: "keep".into(), level: "L4".into(), gb: g, undoable: true }], ..Default::default() };
    let id = st.next_id("r");
    st.log(ActivityEvent { id: String::new(), day: String::new(), time: String::new(), kind: "move".into(),
        title: format!("迁移 {} → {}", src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), dst.display()),
        detail: base_note.clone(), amount: format!("{g:.1} GB"), undo: format!("搬回 {}:", src.to_string_lossy().chars().next().unwrap_or('C')),
        items: vec![], undone: false, at: 0, receipt: Some(id.clone()) });
    st.data.undo.insert(id, UndoRecord { receipt: rc, at: now_ms(), ..rec });
    base_note
}

/// Tell the user what `migrate::recover` did for a migration a hard kill or power cut stopped:
/// a switch cut short got its original back (and rolls back any user env var it wrote); a finished
/// migration missing its record gets one (with its env var ensured), so it can be undone.
fn note_recovery_with(st: &mut Store, p: &PendingMigration, res: Result<Recovery, String>, env: &dyn crate::user_env::EnvStore) {
    let (src, dst) = (Path::new(&p.src), Path::new(&p.dst));
    let name = src.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| p.src.clone());
    match res {
        Ok(Recovery::Nothing) => {}
        Ok(Recovery::PutBack(b)) => {
            if let Some(eb) = &p.prev_env
                && let Err(e) = crate::user_env::rollback_env(env, eb) {
                    log::warn!("could not roll back {}: {e}", eb.name);
                }
            let mut e = note(format!("迁移被打断：{name} 已放回原处"),
                format!("上次迁移在切换时被打断（强退或断电），原文件夹已从 {} 改回 {}。新位置 {} 的副本保留，重试会接着迁移", b.display(), src.display(), dst.display()));
            e.kind = "move".into();
            st.log(e);
        }
        Ok(Recovery::Finished(b)) => {
            let linked = p.link.unwrap_or(true);
            let sys_warn = p.prev_env.as_ref().and_then(|eb| crate::user_env::apply_env(env, eb).ok().flatten());
            record_migration(st, &p.move_id, src, dst, &b, true, recycle::size_on_disk(dst), linked, p.prev_env.clone(), sys_warn.as_deref(), Some("上次迁移在收尾时被打断，已补上记录"));
        }
        Err(e) => { st.log(note(format!("迁移被打断：{name} 没能自动恢复"), e)); }
    }
}

/// At start-up, before anything else: put right the migrations that were under way when the app
/// last stopped (recorded in `migrating` before they started; a clean end removes them).
pub fn recover_migrations(st: &mut Store) {
    let pending = std::mem::take(&mut st.data.migrating);
    if pending.is_empty() { return; }
    let env = env_store_for_store(st);
    for p in &pending {
        let res = migrate::recover_for(Path::new(&p.src), Path::new(&p.dst), p.link.unwrap_or(true));
        if let Err(e) = &res { log::error!("could not recover the migration of {}: {e}", p.src); }
        note_recovery_with(st, p, res, &*env);
    }
    st.save();
}

fn prepare_migration_with(
    state: &AppState,
    move_id: &str,
    to: &str,
    opts: MigrateOptions,
    free_bytes: &(dyn Fn(&Path) -> u64 + Sync),
    env: &dyn crate::user_env::EnvStore,
) -> CmdResult<(Job, Roots, PathBuf, PendingMigration, u64)> {
    writable(state)?;
    if lock(&state.migration).is_some() { return Err("已经有一个迁移在进行".into()); }
    let (src, plan_link, roots) = {
        let g = lock(&state.scan);
        let sc = g.as_ref().ok_or("请先扫描")?;
        let mv = sc.built.model.moves.iter().find(|m| m.id == move_id).ok_or("找不到这个迁移计划")?;
        let cell = mv.cells.first().ok_or("迁移计划是空的")?;
        let src = sc.built.plans.get(cell).and_then(|p| p.paths.first().cloned()).ok_or("找不到源文件夹")?;
        (src, mv.link, sc.result.roots.clone())
    };
    let link = plan_link && opts.link;
    let dst = PathBuf::from(crate::paths::expand_env(to.trim()));
    let (apps, label) = apps_for(move_id);
    let job = Job { src: src.clone(), dst: dst.clone(), link, verify: opts.verify, apps, app_label: label };
    let app_dir = app_data(state);
    // an earlier run of this job cut short during the switch: put the original back first
    if let r @ Recovery::PutBack(_) = migrate::recover_for(&src, &dst, link)? {
        let mut st = lock(&state.store);
        let src_s = src.to_string_lossy().to_string();
        let dst_s = dst.to_string_lossy().to_string();
        let prior = st.data.migrating.iter().find(|p| p.move_id == move_id && p.src == src_s && p.dst == dst_s).cloned()
            .unwrap_or_else(|| PendingMigration { move_id: move_id.to_string(), src: src_s.clone(), dst: dst_s.clone(), link: Some(link), prev_env: None });
        st.data.migrating.retain(|p| !(p.move_id == move_id && p.src == src_s && p.dst == dst_s));
        note_recovery_with(&mut st, &prior, Ok(r), env);
        st.save();
    }
    // refuse obviously bad jobs right away (including overwriting a third-party OLLAMA_MODELS)
    let total_bytes = migrate::preflight(&job, &roots, &app_dir, &Probes { free_bytes, running: &|_| false })?;
    let prev_env = crate::user_env::preflight_env(env, move_id, &src, &dst)?;
    let pending = PendingMigration {
        move_id: move_id.to_string(),
        src: src.to_string_lossy().to_string(),
        dst: dst.to_string_lossy().to_string(),
        link: Some(link),
        prev_env,
    };
    {
        let mut st = lock(&state.store);
        st.data.migrating.retain(|p| !(p.move_id == pending.move_id && p.src == pending.src && p.dst == pending.dst));
        st.data.migrating.push(pending.clone());
        st.save();
    }
    Ok((job, roots, app_dir, pending, total_bytes))
}

#[allow(clippy::too_many_arguments)]
fn execute_migration_with(
    state: &AppState,
    job: &Job,
    roots: &Roots,
    app_dir: &Path,
    pending: &PendingMigration,
    ctl: &Control,
    probes: &Probes,
    env: &dyn crate::user_env::EnvStore,
    on_event: impl FnMut(Event),
) -> Result<(migrate::Finish, String), String> {
    let sys_warn_cell = std::sync::Mutex::new(None::<String>);
    let commit_hook = || -> Result<(), String> {
        if let Some(eb) = &pending.prev_env {
            let warn = crate::user_env::apply_env(env, eb)?;
            *lock(&sys_warn_cell) = warn;
        }
        Ok(())
    };
    let after_verify: Option<&dyn Fn() -> Result<(), String>> = pending.prev_env.as_ref().map(|_| &commit_hook as &dyn Fn() -> Result<(), String>);
    let res = migrate::run_with_commit(job, roots, app_dir, ctl, probes, on_event, after_verify);
    if res.is_ok() {
        forget_in_scan(state, std::slice::from_ref(&job.src));
    }
    let sys_warn = lock(&sys_warn_cell).take();
    let recorded = {
        let mut st = lock(&state.store);
        st.data.migrating.retain(|p| p != pending);
        let note = res.as_ref().ok().map(|fin| {
            let backup = fin.recycled_backup.clone().or(fin.kept_backup.clone()).unwrap_or_default();
            record_migration(
                &mut st,
                &pending.move_id,
                &job.src,
                &job.dst,
                &backup,
                fin.recycled_backup.is_some(),
                fin.bytes,
                fin.linked,
                pending.prev_env.clone(),
                sys_warn.as_deref(),
                None,
            )
        });
        st.save();
        note
    };
    res.map(|fin| (fin, recorded.unwrap_or_default()))
}

#[tauri::command]
pub fn start_migration(app: AppHandle, state: State<AppState>, move_id: String, to: String, opts: MigrateOptions) -> CmdResult<()> {
    let env = env_store_for_state(&state);
    let (job, roots, app_dir, pending, total_bytes) = prepare_migration_with(&state, &move_id, &to, opts, &migrate::free_bytes, &*env)?;
    let dst_drive = job.dst.to_string_lossy().chars().next().map(|c| c.to_ascii_uppercase().to_string()).unwrap_or_default();
    let total_gb = gb(total_bytes);
    let ctl = Arc::new(Control::default());
    let init_prog = MigrationProgress { move_id: move_id.clone(), pct: 0.0, state: "running", drive: dst_drive.clone(), gb: total_gb, freed: Some(false), message: None };
    *lock(&state.migration) = Some(Migration { move_id: move_id.clone(), ctl: ctl.clone(), last: init_prog });
    std::thread::spawn(move || {
        let state = app.state::<AppState>();
        let send = |pct: f64, st: &'static str, gbv: f64, msg: Option<String>| {
            let p = MigrationProgress { move_id: move_id.clone(), pct, state: st, drive: dst_drive.clone(), gb: gbv, freed: Some(false), message: msg };
            if let Some(m) = lock(&state.migration).as_mut()
                && m.move_id == move_id {
                    m.last = p.clone();
                }
            let _ = app.emit("migration-progress", p);
        };
        let probes = Probes { free_bytes: &migrate::free_bytes, running: &migrate::running };
        let res = execute_migration_with(&state, &job, &roots, &app_dir, &pending, &ctl, &probes, &*env, |e| match e {
            Event::Progress(p) => send(p, "running", total_gb, None),
            Event::Paused(p, m) => send(p, "paused", total_gb, Some(m)),
            Event::Done(_) => {}
        });
        let cancelled = ctl.cancel.load(Ordering::Relaxed);
        *lock(&state.migration) = None;
        match res {
            Ok((fin, note)) => {
                let g = gb(fin.bytes);
                let _ = app.emit("migration-progress", MigrationProgress { move_id: move_id.clone(), pct: 100.0, state: "done", drive: dst_drive.clone(), gb: g, freed: Some(false), message: Some(note) });
            }
            Err(e) if cancelled || e.starts_with("已停止") => {
                let _ = app.emit("migration-progress", MigrationProgress { move_id: move_id.clone(), pct: 0.0, state: "cancelled", drive: dst_drive.clone(), gb: 0.0, freed: Some(false), message: Some(e) });
            }
            Err(e) => send(0.0, "error", 0.0, Some(e)),
        }
    });
    Ok(())
}

#[tauri::command]
pub fn resume_migration(state: State<AppState>, move_id: String) -> CmdResult<()> {
    let g = lock(&state.migration);
    let m = g.as_ref().filter(|m| m.move_id == move_id).ok_or("没有暂停中的迁移")?;
    m.ctl.paused.store(false, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
pub fn cancel_migration(state: State<AppState>, move_id: String) -> CmdResult<()> {
    let g = lock(&state.migration);
    let m = g.as_ref().filter(|m| m.move_id == move_id).ok_or("没有正在进行的迁移")?;
    m.ctl.cancel.store(true, Ordering::Relaxed);
    m.ctl.paused.store(false, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
pub fn get_migration_status(state: State<AppState>) -> Option<MigrationProgress> {
    lock(&state.migration).as_ref().map(|m| m.last.clone())
}

// ---------------- rules

fn rule_roots(state: &AppState) -> CmdResult<Roots> {
    roots_for(state, &crate::drives::system_drive())
}

fn rule_item_label(p: &Path, all: &[&Path]) -> String {
    let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let clash = all.iter().filter(|q| q.file_name() == p.file_name()).count() > 1;
    if clash {
        format!("{name} · {}", crate::paths::display(p.parent().unwrap_or(p)))
    } else {
        name
    }
}

#[tauri::command]
pub fn dry_run_rule(state: State<AppState>, id: String) -> CmdResult<RuleRun> {
    let rule = lock(&state.store).data.rules.iter().find(|r| r.id == id).cloned().ok_or("找不到这条规则")?;
    let roots = rule_roots(&state)?;
    let Ok(spec) = rules::parse(&rule, &roots) else { return Ok(RuleRun::default()) };
    let m = rules::matches(&spec);
    let refs: Vec<&Path> = m.iter().map(|(p, _)| p.as_path()).collect();
    Ok(RuleRun { n: m.len(), gb: gb(m.iter().map(|x| x.1).sum()), files: m.iter().take(50).map(|(p, b)| (rule_item_label(p, &refs), gb(*b))).collect() })
}

fn execute_rule(state: &AppState, id: &str) -> CmdResult<(RuleRun, String)> {
    writable(state)?;
    let rule = lock(&state.store).data.rules.iter().find(|r| r.id == id).cloned().ok_or("找不到这条规则")?;
    let roots = rule_roots(state)?;
    let spec = rules::parse(&rule, &roots)?;
    let files = rules::matches(&spec);
    let o = rules::run(&spec, &files, &roots, &app_data(state));
    let mut rc = Receipt::default();
    let mut rec = UndoRecord::default();
    let mut done: Vec<(String, f64)> = Vec::new();
    let all_src: Vec<&Path> = o.recycled.iter().map(|(p, _)| p.as_path()).chain(o.moved.iter().map(|(f, _, _)| f.as_path())).collect();
    let mut seq = 0usize;
    for (p, b) in &o.recycled {
        let item_id = format!("ri_{seq}");
        seq += 1;
        let label = rule_item_label(p, &all_src);
        rc.bin += gb(*b);
        rc.items.push(ReceiptItem { id: item_id.clone(), name: label.clone(), act: "recycle".into(), level: rule.lv.clone(), gb: gb(*b), undoable: true });
        rec.recycled.insert(item_id, vec![p.to_string_lossy().to_string()]);
        done.push((label, gb(*b)));
    }
    for (f, t, b) in &o.moved {
        let item_id = format!("mv_{seq}");
        seq += 1;
        let label = rule_item_label(f, &all_src);
        rc.items.push(ReceiptItem { id: item_id.clone(), name: label.clone(), act: "keep".into(), level: rule.lv.clone(), gb: gb(*b), undoable: true });
        rec.moved.insert(item_id, vec![(f.to_string_lossy().to_string(), t.to_string_lossy().to_string())]);
        done.push((label, gb(*b)));
    }
    rc.skipped = o.skipped;
    let total: f64 = done.iter().map(|d| d.1).sum();
    let run = RuleRun { n: done.len(), gb: total, files: done };
    let rc = finish(state, rc, rec, "rule", format!("规则「{}」", rule.name), format!("{} 个文件", run.n));
    let mut st = lock(&state.store);
    if let Some(r) = st.data.rules.iter_mut().find(|r| r.id == id) {
        r.last = format!("{} · {} 个文件{}", crate::timefmt::hhmm(now_ms()), run.n, if total >= 0.5 { format!(" · {}", fmt_gb(total)) } else { String::new() });
        r.last_run = now_ms();
    }
    st.save();
    Ok((run, rc.id))
}

#[tauri::command]
pub async fn run_rule(app: AppHandle, id: String) -> CmdResult<serde_json::Value> {
    let a = app.clone();
    blocking(move || {
        let (run, receipt_id) = execute_rule(&a.state::<AppState>(), &id)?;
        Ok(serde_json::json!({ "run": run, "receiptId": receipt_id }))
    }).await
}

/// Background scheduler: runs enabled rules when they are due (checked every 10 minutes).
pub fn start_scheduler(app: AppHandle) {
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
        let state = app.state::<AppState>();
        let due: Vec<String> = {
            let st = lock(&state.store);
            if st.data.settings.read_only { Vec::new() } else {
            let now = now_ms();
            st.data.rules.iter().filter(|r| r.on).filter(|r| {
                let every = match r.sched.as_str() { "new" => 10 * 60_000, "day" => 86_400_000, "week" => 7 * 86_400_000, "month" => 30 * 86_400_000, _ => i64::MAX };
                now - r.last_run >= every
            }).map(|r| r.id.clone()).collect()
            }
        };
        for id in due {
            match execute_rule(&state, &id) {
                Ok((run, _)) => log::info!("rule {id}: {} file(s)", run.n),
                Err(e) => {
                    log::warn!("rule {id} not run: {e}");
                    // don't retry a broken rule every minute
                    let mut st = lock(&state.store);
                    if let Some(r) = st.data.rules.iter_mut().find(|r| r.id == id) { r.last_run = now_ms(); r.last = format!("没有运行：{e}"); }
                    st.save();
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(9 * 60));
    });
}

#[cfg(test)]
fn run_migration_sync_for_test(
    state: &AppState,
    move_id: &str,
    to: &str,
    opts: MigrateOptions,
    env: &dyn crate::user_env::EnvStore,
) -> CmdResult<(String, String)> {
    let (job, roots, app_dir, pending, _) = prepare_migration_with(state, move_id, to, opts, &|_| u64::MAX, env)?;
    let probes = Probes { free_bytes: &|_| u64::MAX, running: &|_| false };
    let (_, note) = execute_migration_with(state, &job, &roots, &app_dir, &pending, &Control::default(), &probes, env, |_| {})?;
    let receipt_id = lock(&state.store).data.activity.first().and_then(|e| e.receipt.clone()).unwrap_or_default();
    Ok((receipt_id, note))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{sandbox, store::Store};
    use std::collections::HashSet;

    fn scanned_state(dir: &tempfile::TempDir) -> (Roots, PathBuf, AppState) {
        let root = dir.path().join("sb");
        sandbox::generate(&root).unwrap();
        let r = Roots::for_sandbox(&root);
        let app_dir = dir.path().join("appdata");
        let mut store = Store::open(app_dir.clone());
        store.data.settings.read_only = false;
        store.data.settings.scan_root = root.to_string_lossy().to_string();
        store.save();
        let res = crate::scan::scan(&root, &r, &[], &std::sync::atomic::AtomicBool::new(false), |_| {}).unwrap();
        let d = DriveInfo { id: "D".into(), name: "测试盘".into(), total: 200.0, free: 100.0, free30: 100.0 };
        let built = crate::catalog::build(&res, &d, std::slice::from_ref(&d), &HashSet::new(), vec![], "12:00".into());
        let (_, large_ids) = finder::large(&res.files, &res.roots);
        let state = AppState::new(store);
        lock(&state.scan).insert(crate::commands::Scanned {
            result: res, built, drive: "D".into(), scan_root: root.to_string_lossy().to_string(),
            large_ids, dupes: None, cleaned: HashSet::new(),
        });
        (r, app_dir, state)
    }

    #[test]
    fn ollama_migration_clamps_link_manages_env_and_undoes_cleanly() {
        use crate::user_env::{EnvStore, EnvVal, FileEnvStore, OLLAMA_MODELS_VAR};
        // Case A: OLLAMA_MODELS initially unset, HKLM system OLLAMA_MODELS set (warns in note),
        // caller passes `opts.link: true` (must be clamped to `false` by backend)
        let dir = crate::testutil::tmp();
        let (r, app_dir, state) = scanned_state(&dir);
        let env = FileEnvStore::new(app_dir.clone());
        env.set_system_mock(OLLAMA_MODELS_VAR, Some(r"X:\SystemOllama")).unwrap();
        let src = r.user.join(".ollama").join("models");
        let dst = r.drive.join("_moved").join("Ollama").join("models");

        let (rid, note) = run_migration_sync_for_test(&state, "m_ollama", &dst.to_string_lossy(), MigrateOptions { link: true, verify: true }, &env).unwrap();
        assert!(!src.exists(), "m_ollama must move the folder without creating a junction even if opts.link=true");
        assert!(dst.is_dir());
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(EnvVal { value: dst.to_string_lossy().to_string(), expand_sz: false }));
        assert!(note.contains("OLLAMA_MODELS") && note.contains("重启 Ollama") && note.contains(r"X:\SystemOllama"), "note={note}");

        undo_whole(&state, &rid).unwrap();
        assert!(src.is_dir() && std::fs::symlink_metadata(&src).is_ok_and(|m| !m.file_type().is_symlink()));
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), None, "unset before -> deleted on undo");
        let act_detail = lock(&state.store).data.activity.iter().find(|e| e.receipt.as_deref() == Some(rid.as_str())).unwrap().detail.clone();
        assert!(act_detail.contains("重启 Ollama") && act_detail.contains("新位置副本保留"), "detail={act_detail}");

        // Case B: OLLAMA_MODELS initially set to `src` as REG_EXPAND_SZ -> restored with expand_sz=true on undo
        let dir2 = crate::testutil::tmp();
        let (r2, app_dir2, state2) = scanned_state(&dir2);
        let env2 = FileEnvStore::new(app_dir2);
        let src2 = r2.user.join(".ollama").join("models");
        let dst2 = r2.drive.join("_moved").join("Ollama").join("models");
        let orig_val = EnvVal { value: src2.to_string_lossy().to_string(), expand_sz: true };
        env2.set_user(OLLAMA_MODELS_VAR, &orig_val).unwrap();
        let (rid2, _) = run_migration_sync_for_test(&state2, "m_ollama", &dst2.to_string_lossy(), MigrateOptions { link: false, verify: false }, &env2).unwrap();
        assert_eq!(env2.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(EnvVal { value: dst2.to_string_lossy().to_string(), expand_sz: false }));
        undo_whole(&state2, &rid2).unwrap();
        assert_eq!(env2.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(orig_val), "REG_EXPAND_SZ preserved on undo");

        // Case C: After migrating, user points OLLAMA_MODELS to a third path -> undo restores `src` files without overwriting third path
        let dir3 = crate::testutil::tmp();
        let (r3, app_dir3, state3) = scanned_state(&dir3);
        let env3 = FileEnvStore::new(app_dir3);
        let src3 = r3.user.join(".ollama").join("models");
        let dst3 = r3.drive.join("_moved").join("Ollama").join("models");
        let (rid3, _) = run_migration_sync_for_test(&state3, "m_ollama", &dst3.to_string_lossy(), MigrateOptions { link: false, verify: false }, &env3).unwrap();
        let third = EnvVal { value: r"E:\CustomModels".into(), expand_sz: false };
        env3.set_user(OLLAMA_MODELS_VAR, &third).unwrap();
        undo_whole(&state3, &rid3).unwrap();
        assert!(src3.is_dir(), "src folder still restored");
        assert_eq!(env3.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(third), "third-party OLLAMA_MODELS preserved");
        let d3 = lock(&state3.store).data.activity.iter().find(|e| e.receipt.as_deref() == Some(rid3.as_str())).unwrap().detail.clone();
        assert!(d3.contains(r"E:\CustomModels"), "detail mentions preserved third-party path: {d3}");
    }

    #[test]
    fn ollama_preflight_refuses_third_party_env_and_crash_recovery_handles_env() {
        use crate::store::EnvBackup;
        use crate::user_env::{EnvStore, EnvVal, FileEnvStore, OLLAMA_MODELS_VAR};
        let dir = crate::testutil::tmp();
        let (r, app_dir, state) = scanned_state(&dir);
        let env = FileEnvStore::new(app_dir.clone());
        let src = r.user.join(".ollama").join("models");
        let dst = r.drive.join("_moved").join("Ollama").join("models");

        // 1. Preflight blocks overwriting an existing third-party OLLAMA_MODELS
        env.set_user(OLLAMA_MODELS_VAR, &EnvVal { value: r"Z:\Elsewhere\models".into(), expand_sz: false }).unwrap();
        let err = run_migration_sync_for_test(&state, "m_ollama", &dst.to_string_lossy(), MigrateOptions { link: false, verify: false }, &env)
            .expect_err("must refuse third-party OLLAMA_MODELS");
        assert!(err.contains("OLLAMA_MODELS") && err.contains(r"Z:\Elsewhere\models"), "{err}");
        assert!(src.is_dir() && !dst.exists());

        // 2. Crash after 99.9% env write but before journal removal (`PutBack` on startup): rolls OLLAMA_MODELS back to prev_env
        let backup = src.with_file_name("models.strandline-old");
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::rename(&src, &backup).unwrap();
        let jpath = dst.with_file_name(".models.strandline-migrate.json");
        std::fs::write(&jpath, serde_json::to_vec(&serde_json::json!({
            "src": src.to_string_lossy(),
            "dst": dst.to_string_lossy(),
            "done": {},
            "switch": 1,
            "parts": 1
        })).unwrap()).unwrap();
        env.set_user(OLLAMA_MODELS_VAR, &EnvVal { value: dst.to_string_lossy().to_string(), expand_sz: false }).unwrap();
        {
            let mut st = lock(&state.store);
            st.data.migrating.push(PendingMigration {
                move_id: "m_ollama".into(),
                src: src.to_string_lossy().to_string(),
                dst: dst.to_string_lossy().to_string(),
                link: Some(false),
                prev_env: Some(EnvBackup { name: OLLAMA_MODELS_VAR.into(), prev: None, expand_sz: false, set_to: dst.to_string_lossy().to_string() }),
            });
            recover_migrations(&mut st);
        }
        assert!(src.is_dir(), "PutBack restored src");
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), None, "PutBack rolled back OLLAMA_MODELS");

        // 3. Scenario F (journal deleted, backup in Recycle Bin): startup recovery ensures OLLAMA_MODELS=dst and writes UndoRecord.env_undo
        let _ = std::fs::remove_file(&jpath);
        let probes = Probes { free_bytes: &|_| u64::MAX, running: &|_| false };
        let fin = migrate::run(&Job { src: src.clone(), dst: dst.clone(), link: false, verify: false, apps: vec![], app_label: String::new() }, &r, &app_dir, &Control::default(), &probes, |_| {}).unwrap();
        assert!(fin.recycled_backup.is_some() && !src.exists());
        env.remove_user(OLLAMA_MODELS_VAR).unwrap(); // simulate env needing idempotent ensure
        {
            let mut st = lock(&state.store);
            st.data.migrating.push(PendingMigration {
                move_id: "m_ollama".into(),
                src: src.to_string_lossy().to_string(),
                dst: dst.to_string_lossy().to_string(),
                link: Some(false),
                prev_env: Some(EnvBackup { name: OLLAMA_MODELS_VAR.into(), prev: None, expand_sz: false, set_to: dst.to_string_lossy().to_string() }),
            });
            recover_migrations(&mut st);
        }
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(EnvVal { value: dst.to_string_lossy().to_string(), expand_sz: false }));
        let rid_f = lock(&state.store).data.undo.iter().find(|(_, u)| u.env_undo.is_some()).map(|(k, _)| k.clone()).expect("Scenario F populated env_undo");
        undo_whole(&state, &rid_f).unwrap();
        assert!(src.is_dir() && env.get_user(OLLAMA_MODELS_VAR).unwrap().is_none());

        // 4. Legacy 0.1.3 junction record (`env_undo: None`) undoes junction cleanly without touching OLLAMA_MODELS
        let custom = EnvVal { value: r"G:\KeepUntouched".into(), expand_sz: false };
        env.set_user(OLLAMA_MODELS_VAR, &custom).unwrap();
        let legacy_dst = r.drive.join("_moved").join("legacy_models");
        let fin_leg = migrate::run(&Job { src: src.clone(), dst: legacy_dst.clone(), link: true, verify: false, apps: vec![], app_label: String::new() }, &r, &app_dir, &Control::default(), &probes, |_| {}).unwrap();
        let rid_leg = {
            let mut st = lock(&state.store);
            record_migration(&mut st, "m_ollama", &src, &legacy_dst, fin_leg.recycled_backup.as_ref().unwrap(), true, fin_leg.bytes, true, None, None, None);
            st.save();
            st.data.activity.first().unwrap().receipt.clone().unwrap()
        };
        undo_whole(&state, &rid_leg).unwrap();
        assert!(src.is_dir() && std::fs::symlink_metadata(&src).is_ok_and(|m| !m.file_type().is_symlink()));
        assert_eq!(env.get_user(OLLAMA_MODELS_VAR).unwrap(), Some(custom), "legacy env_undo=None record never touches OLLAMA_MODELS");
    }
    #[test]
    fn same_named_files_across_folders_undo_cleanly() {
        let dir = crate::testutil::tmp();
        let root = dir.path().join("sb");
        sandbox::generate(&root).unwrap();
        let r = Roots::for_sandbox(&root);
        let app_dir = dir.path().join("appdata");

        // Place two identically-named screenshots in Desktop and Pictures
        let d_shot = r.user.join("Desktop").join("截图_同名测试.png");
        let p_shot = r.user.join("Pictures").join("截图_同名测试.png");
        std::fs::write(&d_shot, vec![1u8; 4096]).unwrap();
        std::fs::write(&p_shot, vec![2u8; 8192]).unwrap();

        let mut store = Store::open(app_dir);
        store.data.settings.read_only = false;
        store.data.settings.scan_root = root.to_string_lossy().to_string();
        store.save();
        let state = AppState::new(store);

        let (run, receipt_id) = execute_rule(&state, "r2").unwrap();
        assert!(run.n >= 4, "both existing and both identically-named screenshots matched: {}", run.n);
        assert!(!d_shot.exists() && !p_shot.exists(), "both identically-named files moved");
        // Labels for colliding file names are disambiguated
        let clash_labels: Vec<_> = run.files.iter().filter(|(n, _)| n.starts_with("截图_同名测试.png · ")).collect();
        assert_eq!(clash_labels.len(), 2, "expected disambiguated labels, got {:?}", run.files);

        // Undo restores BOTH identically-named files (no BTreeMap key overwrite)
        undo_whole(&state, &receipt_id).unwrap();
        assert!(d_shot.exists() && p_shot.exists(), "both identically-named files restored");
        assert_eq!(std::fs::metadata(&d_shot).unwrap().len(), 4096);
        assert_eq!(std::fs::metadata(&p_shot).unwrap().len(), 8192);
    }
}

