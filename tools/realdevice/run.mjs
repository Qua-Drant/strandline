// Real-installer checks for Strandline on a GitHub-hosted Windows runner
// (.github/workflows/realdevice.yml). Installs the released setup.exe files and drives the installed
// app's own backend commands over the WebView2 DevTools protocol (the same calls its UI makes), so
// the binaries under test are exactly the released ones.
//
//   node tools/realdevice/run.mjs <old-setup.exe> <new-setup.exe>
//   env: RD_OUT (results folder), RD_ITEMS (e.g. "1,3"), RD_OLD / RD_NEW (version labels)
//
// Writes results.json and summary.md (pass / fail / not hit / cannot be tested in the cloud, per item)
// to RD_OUT. Exits 1 unless every requested item passed every check: an item or kill phase that was
// not tested this time never counts as accepted.
// Only for a disposable machine: it installs and uninstalls Strandline, creates a local user, VHDs
// and test folders, and hard-kills processes.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { randomBytes } from 'node:crypto';
import {
  App, Checks, CloudLimit, OUT, WIN32_CS, clearWebView2DebugPort, exclusions, freeLetter, fsState, gate, isJunction, itemStatus, journalOf,
  killImages, linksTo, log, makeTree, manifest, migrate, pids, pwsh, q, rm, run, saveJson, scanAndFind, setItemLog, sleep, unlink, download,
} from './lib.mjs';

if (process.env.GITHUB_ACTIONS !== 'true' && process.env.RD_DISPOSABLE !== '1') {
  console.error('拒绝运行：tools/realdevice/run.mjs 仅限一次性测试机执行（需 GITHUB_ACTIONS=true 或显式设置 RD_DISPOSABLE=1）。');
  process.exit(1);
}

const [OLD_SETUP, NEW_SETUP] = process.argv.slice(2).map((p) => path.resolve(p));
const OLD = process.env.RD_OLD ?? 'v0.1.2';
const NEW = process.env.RD_NEW ?? 'v0.1.4';
const ver = (v) => v.replace(/^v/, '');
const ITEMS = (process.env.RD_ITEMS ?? '1,2,3,4,5').split(',').map((s) => s.trim());
const HOME = os.homedir();
const APPDATA_DIR = path.join(process.env.APPDATA ?? path.join(HOME, 'AppData', 'Roaming'), 'Strandline');
const WORK = 'C:\\sl-rd-work';
fs.mkdirSync(WORK, { recursive: true });
run('icacls', [WORK, '/grant', '*S-1-5-11:(OI)(CI)F', '/Q']);

// where migrations go: another fixed drive (D: on the runner), else a VHD
let TGT;
function targetRoot() {
  if (TGT) return TGT;
  const free = Number(pwsh("$d = Get-PSDrive D -ErrorAction SilentlyContinue; if ($d) { $d.Free } else { 0 }") || 0);
  if (free > 20 * 2 ** 30) TGT = 'D:\\sl-rd';
  else {
    const l = freeLetter();
    makeVhd(path.join(WORK, 'target.vhdx'), 30 * 1024, l);
    TGT = `${l}:\\sl-rd`;
  }
  fs.mkdirSync(TGT, { recursive: true });
  run('icacls', [TGT, '/grant', '*S-1-5-11:(OI)(CI)F', '/Q']);
  log(`迁移目标根目录：${TGT}`);
  return TGT;
}

// ---------------- install / uninstall

function installedInfo(hive = 'HKCU') {
  const out = pwsh(`$k = Get-ChildItem ${hive}:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall -ErrorAction SilentlyContinue | Get-ItemProperty | Where-Object { $_.DisplayName -like 'Strandline*' } | Select-Object -First 1 DisplayName, DisplayVersion, InstallLocation, UninstallString; if ($k) { $k | ConvertTo-Json -Compress }`);
  return out ? JSON.parse(out) : null;
}
function installDir(info) {
  if (!info) return null;
  if (info.InstallLocation) return info.InstallLocation.replaceAll('"', '');
  return path.dirname(info.UninstallString.replaceAll('"', ''));
}
function appExe(info) {
  const dir = installDir(info);
  if (!dir || !fs.existsSync(dir)) return null;
  return pickExe(dir);
}
/** The app in an install folder: strandline.exe (the installer also ships uninstall.exe and other tools). */
function pickExe(dir) {
  const files = fs.readdirSync(dir).filter((f) => /\.exe$/i.test(f));
  const n = files.find((f) => f.toLowerCase() === 'strandline.exe') ?? files.find((f) => !/^(uninstall|sandbox-gen)/i.test(f));
  return n ? path.join(dir, n) : null;
}
async function install(setup) {
  log(`静默安装 ${path.basename(setup)}`);
  const r = run(setup, ['/S'], { timeout: 300_000 });
  await sleep(2000);
  await killApp2();
  const info = installedInfo();
  log('安装结果', { code: r.code, info, files: installDir(info) && fs.existsSync(installDir(info)) ? fs.readdirSync(installDir(info)) : null });
  return { code: r.code, info, exe: appExe(info) };
}
async function uninstall(info) {
  const dir = installDir(info);
  const un = path.join(dir, 'uninstall.exe');
  log(`静默卸载 ${un}`);
  const r = run(un, ['/S'], { timeout: 300_000 });
  const end = Date.now() + 180_000;
  while (Date.now() < end && (installedInfo() || appExe(info))) await sleep(1000);
  return { code: r.code, left: installedInfo(), exeLeft: appExe(info) };
}
async function killApp2() { await killImages(['strandline.exe', 'msedgewebview2.exe']); }
async function ensureNew() {
  const info = installedInfo();
  if (info?.DisplayVersion === ver(NEW) && appExe(info)) return appExe(info);
  const r = await install(NEW_SETUP);
  if (!r.exe) throw new Error(`装不上 ${NEW}`);
  return r.exe;
}
const sha = (f) => (fs.existsSync(f) ? pwsh(`(Get-FileHash -Algorithm SHA256 ${q(f)}).Hash`) : null);

async function setup(app, keep, home = HOME, extra = {}) {
  return app.invoke('save_settings', { patch: { readOnly: false, ackSafety: true, excl: exclusions(home, keep), ...extra } });
}
const moves = async (app) => (await app.invoke('list_activity')).filter((e) => e.kind === 'move');
const moveRecord = async (app, name) => (await moves(app)).find((e) => e.receipt && !e.undone && e.title.includes(`迁移 ${name} →`));

async function undoAndCheck(c, app, name, src, orig, label = '撤销（搬回原处）') {
  const rec = await moveRecord(app, name);
  if (!c.add(`活动页有可撤销的迁移记录（${name}）`, rec, rec ? `${rec.title} · ${rec.undo}` : '找不到')) return;
  try {
    await app.invoke('undo_activity', { id: rec.id });
    c.add(`${label}成功`, true);
  } catch (e) { c.add(`${label}成功`, false, e.message); return; }
  c.add('撤销后原路径是普通文件夹（联接已去掉）', !isJunction(src) && fs.existsSync(src));
  await c.same('撤销后原路径内容与迁移前哈希一致', src, orig);
}

function cleanup(src, dst) {
  try { unlink(src); } catch { /* not a junction */ }
  rm(src); rm(dst); rm(journalOf(dst));
  const dp = path.dirname(dst);
  if (fs.existsSync(dp)) for (const n of fs.readdirSync(dp)) if (n.toLowerCase().startsWith(`.${path.basename(dst).toLowerCase()}.strandline-parts`)) rm(path.join(dp, n));
  const sp = path.dirname(src);
  if (fs.existsSync(sp)) for (const n of fs.readdirSync(sp)) if (n.toLowerCase().startsWith(`${path.basename(src).toLowerCase()}.strandline-old`)) rm(path.join(sp, n));
}

/** After a migration says done: the old path is a junction to the new folder, both hold the original files, nothing is left over. */
async function checkMigrated(c, src, dst, orig, tag = '') {
  const s = fsState(src, dst);
  c.add(`${tag}原路径是指向新位置的目录联接`, linksTo(src, dst), s.linkTarget ?? s.srcType);
  await c.same(`${tag}经原路径读到的内容与迁移前哈希一致`, src, orig);
  await c.same(`${tag}新位置内容与迁移前哈希一致`, dst, orig);
  c.add(`${tag}没有遗留 .strandline-old 备份目录`, s.backups.length === 0, s.backups.join('、'));
  c.add(`${tag}迁移日志已清除`, !s.journal, s.journal);
  c.add(`${tag}没有遗留临时文件（*.part / .strandline-parts）`, !s.partFiles.length && !s.partsDirs.length, [...s.partFiles, ...s.partsDirs].slice(0, 5).join('、'));
  return s;
}

// ---------------- the items

const results = [];
async function item(id, title, fn) {
  if (!ITEMS.includes(id)) return;
  setItemLog(`item${id}.log`);
  log(`==== ${id}. ${title}`);
  const c = new Checks();
  const r = { id, title, status: '', checks: c.list, notes: [], method: '' };
  try {
    await fn(c, r);
    r.status = itemStatus(c.list);
  } catch (e) {
    r.status = itemStatus(c.list, e);
    r.notes.push(e instanceof CloudLimit ? e.message : `测试中断：${e.stack ?? e.message}`);
    log(`中断：${e.stack ?? e.message}`);
  } finally {
    await killApp2().catch(() => {});
  }
  log(`==== ${id} → ${r.status}`);
  results.push(r);
  setItemLog(null);
  clearWebView2DebugPort();
  write();
}

// 1. silent install of the old version → upgrade in place → uninstall
await item('1', `静默安装 ${OLD} → 覆盖升级到 ${NEW} → 卸载（设置与迁移记录保留、用户文件不被带走）`, async (c, r) => {
  r.method = `用 ${OLD} / ${NEW} 发布页的 setup.exe 加 /S 静默安装与卸载；数据在本机真实的 %APPDATA%\\Strandline。迁移经已安装应用自己的后端命令（WebView2 调试协议调用 start_migration 等，与界面点按钮同一路径）。`;
  await killApp2();
  const tgt = targetRoot();
  rm(APPDATA_DIR);
  const A = path.join(HOME, 'SLUpA'), B = path.join(HOME, 'SLUpB');
  const dA = path.join(tgt, 'up', 'SLUpA'), dB = path.join(tgt, 'up', 'SLUpB');
  cleanup(A, dA); cleanup(B, dB);
  makeTree(A, { big: 1, bigMB: 120, small: 120, smallMB: 1.5 });
  makeTree(B, { big: 2, bigMB: 200, small: 100, smallMB: 2 });
  const oA = await manifest(A), oB = await manifest(B);

  const i1 = await install(OLD_SETUP);
  c.add(`静默安装 ${OLD}（不弹窗、退出码 0）`, i1.code === 0 && i1.info?.DisplayVersion === ver(OLD) && i1.exe, { code: i1.code, version: i1.info?.DisplayVersion, exe: i1.exe });
  if (!i1.exe) throw new Error(`${OLD} 没装上`);
  let app = await App.launch(i1.exe, { label: OLD });
  c.add(`${OLD} 启动后版本号是 ${ver(OLD)}`, (await app.version()) === ver(OLD));
  const s0 = await setup(app, ['SLUpA', 'SLUpB'], HOME, { weekly: true, bin: '60' });
  const rules = await app.invoke('list_rules');
  const r1 = { ...rules[0], on: !rules[0].on };
  await app.invoke('save_rule', { rule: r1 });
  let { mv: mA } = await scanAndFind(app, 'C', (m) => m.name === 'SLUpA');
  if (!mA) throw new Error('扫描结果里没有 SLUpA 的迁移计划');
  const rA = await migrate(app, mA.id, dA);
  c.add(`${OLD} 迁移 SLUpA 完成`, rA.state === 'done', rA.message);
  await checkMigrated(c, A, dA, oA, `${OLD}：`);
  ({ mv: mA } = await scanAndFind(app, 'C', (m) => m.name === 'SLUpB'));
  const rB = await migrate(app, mA.id, dB, { trigger: (st) => st.pct >= 35 });
  c.add(`${OLD} 迁移 SLUpB 在复制约 35% 时强杀`, rB.killed, `${rB.pct?.toFixed(1)}%`);
  const sB = fsState(B, dB);
  log('强杀后 SLUpB', sB);
  c.add('强杀后 SLUpB 原文件夹没动、迁移日志在', sB.srcType === 'dir' && sB.journal && !sB.journal.damaged, sB);
  r.notes.push(`${OLD} 强杀后新位置的 .part 残片：${sB.partFiles.length} 个`);
  // a journal without its own temporary folder is the 0.1.2 kind: its run wrote `.part` files inside
  // the target, and handling them on resume is what this item has to prove — so they must be there
  const legacy = !!sB.journal && !sB.journal.damaged && sB.journal.parts == null;
  const oldParts = Object.fromEntries(sB.partFiles.map((f) => [f, sha(path.join(dB, f))]));
  if (legacy) c.add(`前提：${OLD} 强杀后新位置确实留下内联 .part 残片`, sB.partFiles.length > 0, sB.partFiles.slice(0, 5).join('、'));
  app = await App.launch(i1.exe, { label: OLD });
  const before = { settings: await app.invoke('get_settings'), rules: await app.invoke('list_rules'), moves: await moves(app) };
  saveJson('item1-before-upgrade.json', before);
  await app.shot('item1-old.png');
  await app.kill();
  const jsonBefore = sha(path.join(APPDATA_DIR, 'strandline.json'));

  // upgrade in place
  const i2 = await install(NEW_SETUP);
  c.add(`不卸载直接静默安装 ${NEW}（覆盖升级）`, i2.code === 0 && i2.info?.DisplayVersion === ver(NEW) && i2.exe, { code: i2.code, version: i2.info?.DisplayVersion, exe: i2.exe });
  if (!i2.exe) throw new Error(`${NEW} 没装上`);
  c.add('升级没有改动设置文件（升级前后 strandline.json 哈希相同）', sha(path.join(APPDATA_DIR, 'strandline.json')) === jsonBefore);
  app = await App.launch(i2.exe, { label: NEW });
  c.add(`升级后版本号是 ${ver(NEW)}`, (await app.version()) === ver(NEW));
  const st = await app.invoke('get_settings');
  c.add('升级后设置都在（只读关、每周报告开、回收站 60 天、排除列表）', st.readOnly === false && st.weekly === true && st.bin === '60' && st.excl.length === s0.excl.length, { readOnly: st.readOnly, weekly: st.weekly, bin: st.bin, excl: st.excl.length });
  const rl = (await app.invoke('list_rules')).find((x) => x.id === r1.id);
  c.add('升级后规则改动还在', rl?.on === r1.on, rl);
  const recA = await moveRecord(app, 'SLUpA');
  c.add(`升级后 ${OLD} 的迁移记录与撤销入口还在`, recA && before.moves.some((m) => m.id === recA.id), recA?.title);
  await app.shot('item1-upgraded.png');
  await app.kill();

  // uninstall
  const jsonPre = sha(path.join(APPDATA_DIR, 'strandline.json'));
  const jB = journalOf(dB), jBsha = sha(jB);
  const u = await uninstall(i2.info);
  c.add('静默卸载完成（卸载项和程序文件都没了）', !u.left && !u.exeLeft, u);
  c.add('卸载后设置文件 %APPDATA%\\Strandline\\strandline.json 保留且未改动', jsonPre && sha(path.join(APPDATA_DIR, 'strandline.json')) === jsonPre);
  c.add('卸载后被打断迁移的迁移日志保留且未改动', jBsha && sha(jB) === jBsha, jB);
  c.add('卸载后已迁移的 SLUpA 联接仍指向新位置', linksTo(A, dA));
  await c.same('卸载后经原路径读 SLUpA 内容哈希一致（用户文件没被带走）', A, oA);
  await c.same('卸载后 SLUpB 原文件夹内容哈希一致', B, oB);
  const run1 = pwsh("(Get-ItemProperty HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Run -ErrorAction SilentlyContinue).Strandline");
  c.add('卸载后没有残留开机自启动项', !run1, run1);

  // reinstall: settings still there; undo the old version's migration; resume the old version's interrupted one
  const i3 = await install(NEW_SETUP);
  app = await App.launch(i3.exe, { label: `${NEW}（重装）` });
  const st2 = await app.invoke('get_settings');
  c.add('卸载后重装：设置都还在', st2.readOnly === false && st2.weekly === true && st2.bin === '60');
  await undoAndCheck(c, app, 'SLUpA', A, oA, `${NEW} 撤销 ${OLD} 做的迁移`);
  const { mv: mB } = await scanAndFind(app, 'C', (m) => m.name === 'SLUpB');
  if (!c.add('重装后扫描到 SLUpB 的迁移计划', mB)) return;
  const rB2 = await migrate(app, mB.id, dB);
  const first = rB2.events.find((e) => e.state === 'running' && e.pct > 0);
  c.add(`${NEW} 续传 ${OLD} 被打断的迁移并完成`, rB2.state === 'done', rB2.message);
  r.notes.push(`续传后第一个进度 ${first?.pct?.toFixed(1)}%（${OLD} 强杀时 ${rB.pct?.toFixed(1)}%）`);
  await checkMigrated(c, B, dB, oB, '续传后：');
  if (legacy) {
    // 归属不明的旧残片原样移到目标旁的文件夹（不删除、不进回收站），迁移记录写明位置
    const aside = path.join(path.dirname(dB), `.${path.basename(dB)}.strandline-legacy-parts`);
    const moved = Object.entries(oldParts).filter(([f, h]) => !fs.existsSync(path.join(dB, f)) && sha(path.join(aside, f)) === h);
    c.add(`续传后 ${OLD} 留下的 .part 残片已原样移到 ${aside}（哈希一致）`, moved.length === sB.partFiles.length && moved.length > 0, `${moved.length}/${sB.partFiles.length}`);
    const recB = await moveRecord(app, 'SLUpB');
    c.add('迁移记录写明了残片的存放位置', recB?.detail?.includes('strandline-legacy-parts'), recB?.detail);
    rm(aside);
  }
  await undoAndCheck(c, app, 'SLUpB', B, oB);
  await app.kill();
  cleanup(A, dA); cleanup(B, dB);
});

// 2. a real program: Ollama's model folder
const OLLAMA_URL = 'https://github.com/ollama/ollama/releases/download/v0.40.21/OllamaSetup.exe';
const OLLAMA_SHA256 = '613c3d713a2b2e40a24782a96a36748260e147c847d7be2d38a1666752db5cd2';

await item('2', '装真软件 Ollama 并迁移它的模型目录，迁移后再启动确认可用', async (c, r) => {
  r.method = '从官方 GitHub Release 下载固定版本 Ollama v0.40.21 安装包并校验 SHA-256 后静默安装，ollama pull 小模型（smollm:135m），用已安装的 Strandline 迁移 %USERPROFILE%\\.ollama\\models（直接移动普通目录并写 HKCU\\Environment\\OLLAMA_MODELS），迁移后与撤销后各按实时用户环境变量重启 ollama 列模型并推理。';
  const exe = await ensureNew();
  const tgt = targetRoot();
  const dst = path.join(tgt, 'Ollama', 'models');
  const src = path.join(HOME, '.ollama', 'models');
  const readUserOllamaEnv = () => pwsh("(Get-ItemProperty -Path 'HKCU:\\Environment' -Name 'OLLAMA_MODELS' -ErrorAction SilentlyContinue).OLLAMA_MODELS");
  const prevOllamaEnv = readUserOllamaEnv();
  if (prevOllamaEnv) pwsh("Remove-ItemProperty -Path 'HKCU:\\Environment' -Name 'OLLAMA_MODELS' -ErrorAction SilentlyContinue", { check: false });
  const ollamaEnv = () => {
    const env = { ...process.env };
    const regVal = readUserOllamaEnv();
    if (regVal) env.OLLAMA_MODELS = regVal;
    else delete env.OLLAMA_MODELS;
    return env;
  };
  const normPath = (p) => String(p ?? '').replace(/^\\\\\?\\|^\\\?\?\\/, '').replace(/[\\/]+$/, '').toLowerCase();
  const stopOllama = () => killImages(['ollama app.exe', 'ollama.exe', 'ollama_llama_server.exe']);

  try {
    const setupFile = await download(OLLAMA_URL, path.join(WORK, 'OllamaSetup-v0.40.21.exe'));
    const gotSha = (sha(setupFile) ?? '').toLowerCase();
    if (!c.add('Ollama v0.40.21 安装包 SHA-256 校验通过', gotSha === OLLAMA_SHA256, gotSha)) {
      throw new Error(`OllamaSetup.exe SHA-256 不一致：期望 ${OLLAMA_SHA256}，实际 ${gotSha}`);
    }
    const ri = run(setupFile, ['/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-'], { timeout: 900_000 });
    await sleep(3000);
    const ollama = path.join(process.env.LOCALAPPDATA, 'Programs', 'Ollama', 'ollama.exe');
    if (!c.add('Ollama 静默安装', fs.existsSync(ollama), { code: ri.code, ollama })) return;
    const serve = async () => {
      await stopOllama();
      const { spawn } = await import('node:child_process');
      fs.mkdirSync(OUT, { recursive: true });
      const logf = fs.openSync(path.join(OUT, 'ollama-serve.log'), 'a');
      spawn(ollama, ['serve'], { detached: true, stdio: ['ignore', logf, logf], env: ollamaEnv() }).unref();
      for (let i = 0; i < 60; i++) { try { if ((await fetch('http://127.0.0.1:11434/api/version')).ok) return; } catch { /* starting */ } await sleep(500); }
      throw new Error('ollama serve 没起来');
    };
    const tags = async () => (await (await fetch('http://127.0.0.1:11434/api/tags')).json()).models.map((m) => `${m.name}@${m.digest}`).sort();
    const gen = async () => {
      const resp = await fetch('http://127.0.0.1:11434/api/generate', { method: 'POST', body: JSON.stringify({ model: 'smollm:135m', prompt: 'Say hello.', stream: false, options: { num_predict: 12 } }) });
      const res = await resp.json();
      return { ok: resp.ok && !res.error && !!res.response?.length, text: res.response ?? res.error ?? `HTTP ${resp.status}` };
    };
    await serve();
    const pull = run(ollama, ['pull', 'smollm:135m'], { timeout: 900_000, env: ollamaEnv() });
    log('ollama pull', pull.code, pull.err.slice(-300));
    const t0 = await tags();
    if (!c.add('ollama pull smollm:135m 成功', t0.length > 0, t0)) return;
    const g0 = await gen();
    c.add('迁移前 ollama 能推理', g0.ok, g0.text);
    rm(dst); rm(journalOf(dst));
    const orig = await manifest(src);

    let app = await App.launch(exe, { label: NEW });
    await setup(app, ['.ollama']);
    const { mv } = await scanAndFind(app, 'C', (m) => m.id === 'm_ollama');
    if (!c.add('扫描出「Ollama 模型」迁移计划', mv, mv?.frm)) return;
    c.add('「Ollama 模型」计划不创建目录联接（link=false）', mv.link === false, { link: mv.link, tgt: mv.tgt });
    // started while Ollama runs: the app must pause, then go on once it is closed and 重试 is pressed
    let pausedMsg = null;
    const res = await migrate(app, mv, dst, {
      link: mv.link,
      onPaused: async (st) => {
        if (pausedMsg) return false;
        pausedMsg = st.message;
        await stopOllama();
        await app.invoke('resume_migration', { moveId: mv.id });
        return true;
      },
    });
    c.add('Ollama 在运行时迁移会暂停并提示', pausedMsg && pausedMsg.includes('Ollama'), pausedMsg ?? '没有暂停');
    c.add('退出 Ollama、点重试后迁移完成', res.state === 'done', res.message);
    const s = fsState(src, dst);
    c.add('迁移后原路径已移走（不再保留目录联接）', s.srcType === 'missing' && !isJunction(src), s);
    await c.same('迁移后新位置内容与迁移前哈希一致', dst, orig);
    c.add('没有遗留 .strandline-old 备份目录', s.backups.length === 0, s.backups.join('、'));
    c.add('迁移日志已清除', !s.journal, s.journal);
    c.add('没有遗留临时文件（*.part / .strandline-parts）', !s.partFiles.length && !s.partsDirs.length, [...s.partFiles, ...s.partsDirs].slice(0, 5).join('、'));
    const envAfterMove = readUserOllamaEnv();
    c.add('已写入 HKCU\\Environment\\OLLAMA_MODELS 指向新目录', normPath(envAfterMove) === normPath(dst), envAfterMove || '（未设置）');
    await app.shot('item2-migrated.png');
    await app.kill();

    await serve();
    const t1 = await tags();
    c.add('迁移后重启 Ollama：模型列表与迁移前一致（名称与摘要）', JSON.stringify(t1) === JSON.stringify(t0), t1);
    const g1 = await gen();
    c.add('迁移后 ollama 能推理', g1.ok, g1.text);
    if (!g1.ok) {
      const srvLog = fs.existsSync(path.join(OUT, 'ollama-serve.log')) ? fs.readFileSync(path.join(OUT, 'ollama-serve.log'), 'utf8') : '';
      const warnLine = srvLog.split(/\r?\n/).reverse().find((l) => /bad manifest|corrupt manifests|untrusted/i.test(l));
      if (warnLine) r.notes.push(`Ollama 服务日志告警：${warnLine}`);
    }
    const cli = run(ollama, ['list'], { env: ollamaEnv() });
    log('ollama list（迁移后）\n' + cli.out);
    await stopOllama();

    app = await App.launch(exe, { label: NEW });
    await undoAndCheck(c, app, 'models', src, orig);
    const envAfterUndo = readUserOllamaEnv();
    c.add('撤销后 HKCU\\Environment\\OLLAMA_MODELS 已清除还原', !envAfterUndo, envAfterUndo || '（已清除）');
    await app.kill();
    await serve();
    c.add('撤销后重启 Ollama：模型列表一致', JSON.stringify(await tags()) === JSON.stringify(t0));
    const g2 = await gen();
    c.add('撤销后 ollama 能推理', g2.ok, g2.text);
  } finally {
    await stopOllama().catch(() => {});
    if (prevOllamaEnv) pwsh(`Set-ItemProperty -Path 'HKCU:\\Environment' -Name 'OLLAMA_MODELS' -Value ${q(prevOllamaEnv)}`, { check: false });
    else pwsh("Remove-ItemProperty -Path 'HKCU:\\Environment' -Name 'OLLAMA_MODELS' -ErrorAction SilentlyContinue", { check: false });
    rm(dst);
  }
});

// 3. hard kill at every stage of a migration, restart, check recovery / resume and hashes
const PHASES = {
  copy: { label: '复制中（约 40%）', when: (st) => st.pct >= 40 && st.pct < 85 },
  verify: { label: '复查新位置副本（90–96%）', when: (st) => st.pct > 90.05 && st.pct < 96 },
  switch: { label: '切换核对（原文件夹已改名为 .strandline-old，联接未建）', when: (st, x) => fs.existsSync(x.backup) && !isJunction(x.src) },
  linked: { label: '联接已建好、旧文件夹还没进回收站', when: (st, x) => isJunction(x.src) && fs.existsSync(x.backup) },
  final: { label: '旧文件夹已进回收站、最后核对中（写撤销记录前）', when: (st, x) => isJunction(x.src) && !fs.existsSync(x.backup) && fs.existsSync(x.journal) },
};

async function killCase(c, { launch, home, name, dst, phase, sizes, owner }) {
  const P = PHASES[phase];
  const tag = `[${P.label}] `;
  const src = path.join(home, name);
  cleanup(src, dst);
  makeTree(src, sizes);
  if (owner) {
    pwsh(`icacls ${q(src)} /grant ${q(owner + ':(OI)(CI)F')} /T /C /Q | Out-Null`);
    pwsh(`icacls ${q(src)} /setowner ${q(owner)} /T /C /Q | Out-Null`);
  }
  const orig = await manifest(src);
  let app = await launch();
  await setup(app, [name], home);
  const { mv } = await scanAndFind(app, 'C', (m) => m.name === name);
  if (!c.add(`${tag}扫描出迁移计划`, mv)) return;
  const x = { src, backup: `${src}.strandline-old`, journal: journalOf(dst) };
  const r1 = await migrate(app, mv.id, dst, { trigger: (st) => P.when(st, x) });
  if (!r1.killed) {
    c.add(`${tag}在该阶段强杀`, r1.state === 'done' ? null : false, `迁移在打中该阶段前已${r1.state === 'done' ? '完成（这一段太快，没打中）' : '结束：' + r1.message}`);
    await app.kill();
    cleanup(src, dst);
    return 'missed';
  }
  const s1 = fsState(src, dst);
  log(`${tag}强杀后`, s1);
  app = await launch();
  const s2 = fsState(src, dst);
  const notes = (await moves(app)).slice(0, 3).map((e) => `${e.title}：${e.detail}`);
  log(`${tag}重启后`, s2, notes);
  c.add(`${tag}重启后原路径可用（普通文件夹或指向新位置的联接）`, s2.srcType === 'dir' || linksTo(src, dst), s2);
  await c.same(`${tag}重启后经原路径读到的内容哈希一致`, src, orig);
  c.add(`${tag}重启后没有留着 .strandline-old 备份目录`, s2.backups.length === 0, s2.backups.join('、'));
  if (s2.srcType === 'junction') {
    c.add(`${tag}收尾时被打断：重启后补上了可撤销的迁移记录`, await moveRecord(app, name), notes[0]);
  } else {
    const { mv: mv2 } = await scanAndFind(app, 'C', (m) => m.name === name);
    if (!c.add(`${tag}重启后能再次迁移`, mv2)) return;
    const r2 = await migrate(app, mv2.id, dst);
    const first = r2.events.find((e) => e.state === 'running' && e.pct > 0);
    c.add(`${tag}重试迁移完成${phase === 'copy' ? '（续传）' : ''}`, r2.state === 'done', `${r2.message ?? ''} · 首个进度 ${first?.pct?.toFixed(1)}%`);
  }
  await checkMigrated(c, src, dst, orig, tag);
  await undoAndCheck(c, app, name, src, orig, `${tag}撤销`);
  await app.kill();
  cleanup(src, dst);
  return { s1, s2 };
}

await item('3', '迁移各阶段强杀进程再启动：续传或恢复，源与目标哈希一致', async (c, r) => {
  r.method = '已安装的 Strandline 迁移 %USERPROFILE% 下 1.4 GB 随机内容测试文件夹（含中文名、空文件夹、嵌套）到另一块盘；在各阶段用 TerminateProcess 强杀（等同任务管理器结束进程），再启动应用（启动时自动恢复），重试迁移，核对 SHA-256，最后撤销再核对。阶段由进度百分比和磁盘上的状态（.strandline-old、联接、迁移日志）判断。';
  const exe = await ensureNew();
  const tgt = targetRoot();
  for (const phase of Object.keys(PHASES)) {
    const res = await killCase(c, { launch: () => App.launch(exe, { label: NEW }), home: HOME, name: 'SLKill', dst: path.join(tgt, `kill-${phase}`, 'SLKill'), phase, sizes: { big: 4, bigMB: 200, small: 300, smallMB: 2 } });
    if (res === 'missed') r.notes.push(`「${PHASES[phase].label}」这一段太快，这次没打中`);
    else if (res) r.notes.push(`「${PHASES[phase].label}」强杀后磁盘状态：原路径 ${res.s1.srcType}，备份 ${res.s1.backups.join('、') || '无'}，迁移日志 ${res.s1.journal ? JSON.stringify(res.s1.journal) : '无'}；重启后原路径 ${res.s2.srcType}`);
  }
});

// 4. VHD as the target: fills up mid-copy, disappears mid-copy
function diskpart(lines) {
  const f = path.join(WORK, `dp-${Date.now()}.txt`);
  fs.writeFileSync(f, lines.join('\r\n') + '\r\n');
  const r = run('diskpart', ['/s', f], { timeout: 300_000 });
  log('diskpart', lines.join(' | '), '→', r.code, r.out.split(/\r?\n/).slice(-4).join(' / '));
  return r;
}
function makeVhd(file, mb, letter) {
  rm(file);
  const r = diskpart([`create vdisk file="${file}" maximum=${mb} type=expandable`, `select vdisk file="${file}"`, 'attach vdisk', 'create partition primary', `format fs=ntfs quick label=SLRD${letter}`, `assign letter=${letter}`]);
  if (!fs.existsSync(`${letter}:\\`)) throw new CloudLimit(`diskpart 建不了或挂不上 VHD（退出码 ${r.code}）：${r.out.slice(-400)}`);
  run('icacls', [`${letter}:\\`, '/grant', '*S-1-5-11:(OI)(CI)F', '/Q']);
}
function detachVhd(file) { return diskpart([`select vdisk file="${file}"`, 'detach vdisk']); }
function attachVhd(file, letter) {
  diskpart([`select vdisk file="${file}"`, 'attach vdisk']);
  for (let i = 0; i < 20 && !fs.existsSync(`${letter}:\\`); i++) {
    if (i === 3) pwsh(`Get-Volume -FileSystemLabel ${q('SLRD' + letter)} | Get-Partition | Set-Partition -NewDriveLetter ${letter}`, { check: false });
    spawnWait(500);
  }
  return fs.existsSync(`${letter}:\\`);
}
function spawnWait(ms) { Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); }

/**
 * Fill a drive while a migration is actively writing to it: statfsSync is sub-millisecond (unlike
 * spawning pwsh, which raced with concurrent 10 MB writes), and staged allocations first reserve a
 * 64 MB cushion so the large filler always succeeds, then top up until < 4 MB remains free.
 */
function fillDrive(letter) {
  const root = `${letter}:\\`;
  const freeNow = () => { const s = fs.statfsSync(root); return s.bavail * s.bsize; };
  const freeBefore = freeNow();
  const files = [];
  let allocated = 0;
  for (const [idx, reserveMB] of [[0, 64], [1, 16], [2, 4], [3, 1], [4, 1]]) {
    const sz = freeNow() - reserveMB * (1 << 20);
    if (sz <= 0) continue;
    const f = `${root}filler-${idx}.bin`;
    const r = run('fsutil', ['file', 'createnew', f, String(sz)]);
    if (r.code === 0) { files.push(f); allocated += sz; }
  }
  const freeAfter = freeNow();
  return { count: files.length, files, freeBeforeMB: Math.round(freeBefore / (1 << 20)), allocatedMB: Math.round(allocated / (1 << 20)), freeAfterKB: Math.round(freeAfter / 1024) };
}

await item('4', '用 VHD 模拟目标盘：迁移中写满、迁移中途消失', async (c, r) => {
  r.method = 'diskpart 建可扩展 VHD 并挂成盘符作为迁移目标。写满：复制到约 8% 时用 statfsSync + 分级 fsutil 建占位文件占满剩余空间；消失：复制到约 10% 时 diskpart detach vdisk 把盘拔掉。之后清掉占位文件 / 重新挂上（盘符不变），重试迁移并核对哈希。';
  const exe = await ensureNew();
  // 4a: target fills up
  const l1 = freeLetter();
  const v1 = path.join(WORK, 'full.vhdx');
  makeVhd(v1, 1100, l1);
  const src = path.join(HOME, 'SLFull'), dst = `${l1}:\\SLFull`;
  try {
    cleanup(src, dst);
    makeTree(src, { small: 65, smallMB: 10 });
    const orig = await manifest(src);
    const app = await App.launch(exe, { label: NEW });
    await setup(app, ['SLFull']);
    let { mv } = await scanAndFind(app, 'C', (m) => m.name === 'SLFull');
    if (c.add('写满：扫描出迁移计划', mv)) {
      let filled = null;
      const res = await migrate(app, mv.id, dst, {
        trigger: (st) => {
          if (!filled && st.pct >= 8) {
            filled = { pct: Number(st.pct.toFixed(1)), ...fillDrive(l1) };
            log('占满目标盘', { pct: filled.pct, count: filled.count, allocatedMB: filled.allocatedMB, freeAfterKB: filled.freeAfterKB });
          }
          return false;
        },
      });
      c.add('写满：在复制中途把目标盘占满', filled && filled.count > 0 && filled.freeAfterKB < 8192, filled ? { pct: filled.pct, allocatedMB: filled.allocatedMB, freeAfterKB: filled.freeAfterKB } : '未触发');
      c.add('写满：迁移报错停止（不是假装成功）', res.state === 'error', res.message);
      r.notes.push(`写满时应用的提示：${res.message}`);
      const s = fsState(src, dst);
      c.add('写满：原文件夹没动（普通文件夹）', s.srcType === 'dir' && s.backups.length === 0, s);
      await c.same('写满：原文件夹内容哈希一致', src, orig);
      c.add('写满：应用没崩溃', pids('strandline.exe').length > 0);
      for (const f of filled?.files ?? []) rm(f);
      ({ mv } = await scanAndFind(app, 'C', (m) => m.name === 'SLFull'));
      if (c.add('写满：腾出空间后重新扫描出迁移计划', mv)) {
        const res2 = await migrate(app, mv.id, dst);
        c.add('写满：腾出空间后重试，迁移完成', res2.state === 'done', res2.message);
        if (res2.state === 'done') { await checkMigrated(c, src, dst, orig, '写满后重试：'); await undoAndCheck(c, app, 'SLFull', src, orig); }
      }
    }
    await app.kill();
  } finally {
    cleanup(src, dst);
    detachVhd(v1);
  }

  // 4b: target disappears
  const l2 = freeLetter();
  const v2 = path.join(WORK, 'gone.vhdx');
  makeVhd(v2, 2560, l2);
  const src2 = path.join(HOME, 'SLGone'), dst2 = `${l2}:\\SLGone`;
  try {
    cleanup(src2, dst2);
    makeTree(src2, { small: 140, smallMB: 10 });
    const orig2 = await manifest(src2);
    const app = await App.launch(exe, { label: NEW });
    await setup(app, ['SLGone']);
    let { mv } = await scanAndFind(app, 'C', (m) => m.name === 'SLGone');
    if (c.add('消失：扫描出迁移计划', mv)) {
      let gone = null;
      const res3 = await migrate(app, mv.id, dst2, {
        trigger: (st) => {
          if (!gone && st.pct >= 10) { const d = detachVhd(v2); gone = { pct: Number(st.pct.toFixed(1)), code: d.code, stillThere: fs.existsSync(`${l2}:\\`) }; log('拔盘', gone); }
          return false;
        },
      });
      c.add('消失：复制中途把目标盘拔掉', gone && !gone.stillThere, gone);
      c.add('消失：迁移报错停止', res3.state === 'error', res3.message);
      r.notes.push(`拔盘时应用的提示：${res3.message}`);
      const s = fsState(src2, dst2);
      c.add('消失：原文件夹没动（普通文件夹）', s.srcType === 'dir' && s.backups.length === 0, s);
      await c.same('消失：原文件夹内容哈希一致', src2, orig2);
      c.add('消失：应用没崩溃', pids('strandline.exe').length > 0);
      c.add('消失：重新挂上后盘符不变', attachVhd(v2, l2));
      ({ mv } = await scanAndFind(app, 'C', (m) => m.name === 'SLGone'));
      if (c.add('消失：插回后重新扫描出迁移计划', mv)) {
        const res4 = await migrate(app, mv.id, dst2);
        const first = res4.events.find((e) => e.state === 'running' && e.pct > 0);
        c.add('消失：插回后重试，迁移完成', res4.state === 'done', `${res4.message ?? ''} · 首个进度 ${first?.pct?.toFixed(1)}%`);
        if (res4.state === 'done') { await checkMigrated(c, src2, dst2, orig2, '插回后重试：'); await undoAndCheck(c, app, 'SLGone', src2, orig2); }
      }
    }
    await app.kill();
  } finally {
    cleanup(src2, dst2);
    detachVhd(v2);
  }
});

// 5. the key items again under a standard (non-admin) account
await item('5', '建非管理员账户再跑一遍关键项（安装不提权、迁移、强杀恢复、撤销）', async (c, r) => {
  const user = 'slrdstd';
  // net user asks a Y/N question for passwords longer than 14 characters
  const pass = `Rd7!${randomBytes(6).toString('base64url')}a`;
  const JOBS = 'C:\\sl-rd-std';
  r.method = `新建本地标准账户 ${user}（仅属 Users 组），用 CreateProfile 初始化用户配置文件、secedit 授予本地交互与批处理登录权限并向当前桌面（WinSta0\\Default）授权，以该账户受限令牌运行 setup.exe /S 与已安装应用（经 HKLM WebView2 调试策略驱动），测试非提权安装、迁移、强杀恢复与撤销。`;
  rm(JOBS);
  fs.mkdirSync(path.join(JOBS, 'out'), { recursive: true });
  run('net', ['user', user, '/delete']);
  const nu = run('net', ['user', user, pass, '/add']);
  if (nu.code !== 0) throw new CloudLimit(`建不了本地账户：${nu.out} ${nu.err}`);
  run('icacls', [JOBS, '/grant', `${user}:(OI)(CI)F`, '/Q']);
  fs.copyFileSync(NEW_SETUP, path.join(JOBS, 'setup.exe'));
  const secOrig = path.join(JOBS, 'sec-orig.inf');
  const secNew = path.join(JOBS, 'sec-new.inf');
  const secDb = path.join(JOBS, 'sec.sdb');
  let seq = 0;

  try {
    const sid = pwsh(`
      Add-Type -Path ${q(WIN32_CS)}
      $sid = [SlWin32]::SetupStandardUser(${q(user)})
      secedit /export /cfg ${q(secOrig)} /areas USER_RIGHTS | Out-Null
      $c = Get-Content ${q(secOrig)} -Raw
      foreach ($right in 'SeBatchLogonRight', 'SeInteractiveLogonRight') {
        if ($c -match "(?m)^$right\\s*=(.*)$") {
          if ($Matches[1] -notmatch [regex]::Escape($sid)) {
            $c = $c -replace "(?m)^($right\\s*=.*)$", ('$1,*' + $sid)
          }
        } else {
          $c = $c -replace '\\[Privilege Rights\\]', ('[Privilege Rights]' + [Environment]::NewLine + $right + ' = *' + $sid)
        }
      }
      Set-Content ${q(secNew)} -Value $c -Encoding unicode
      secedit /configure /db ${q(secDb)} /cfg ${q(secNew)} /areas USER_RIGHTS | Out-Null
      Set-Service seclogon -StartupType Manual -ErrorAction SilentlyContinue
      Start-Service seclogon -ErrorAction SilentlyContinue
      $sid
    `);
    log(`标准账户 ${user} 已就绪，SID=${sid}`);

    /** Run a PowerShell script as the standard user (LogonUser + CreateProcessWithTokenW, falling back to ScheduledTask). */
    const asUser = async (body, { wait = true, timeout = 600_000 } = {}) => {
      const n = `job${++seq}`;
      const ps1 = path.join(JOBS, `${n}.ps1`), outf = path.join(JOBS, 'out', `${n}.log`);
      const envInit = [
        "$ErrorActionPreference='Stop'",
        "$env:USERPROFILE = [Environment]::GetFolderPath('UserProfile')",
        "$env:APPDATA = [Environment]::GetFolderPath('ApplicationData')",
        "$env:LOCALAPPDATA = [Environment]::GetFolderPath('LocalApplicationData')",
        "if ($env:LOCALAPPDATA) { $env:TEMP = Join-Path $env:LOCALAPPDATA 'Temp'; $env:TMP = $env:TEMP; New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null }",
        `Start-Transcript -Path '${outf}' -Force | Out-Null`,
        'try {',
        body,
        '} catch { "ERROR: $_" } finally { Stop-Transcript | Out-Null }',
      ].join('\n');
      fs.writeFileSync(ps1, `\ufeff${envInit}\n`);
      const cmdLine = `pwsh.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${ps1}"`;
      try {
        pwsh(`Add-Type -Path ${q(WIN32_CS)}; [SlWin32]::RunAsUser(${q(user)}, ${q(pass)}, ${q(cmdLine)}, ${q(JOBS)}, ${wait ? timeout : 0}) | Out-Null`, { timeout: timeout + 30_000 });
      } catch (e) {
        log(`RunAsUser 方式运行 ${n} 失败（${e.message}），改试计划任务`);
        pwsh(`$a = New-ScheduledTaskAction -Execute 'pwsh.exe' -Argument ${q(`-NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${ps1}"`)} -WorkingDirectory ${q(JOBS)}
          $s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit (New-TimeSpan -Hours 2) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries
          Register-ScheduledTask -TaskName ${q('slrd-' + n)} -Action $a -Settings $s -User ${q(user)} -Password ${q(pass)} -RunLevel Limited -Force | Out-Null
          Start-ScheduledTask -TaskName ${q('slrd-' + n)}`);
        if (!wait) return n;
        const end = Date.now() + timeout;
        await sleep(1500);
        while (Date.now() < end && pwsh(`(Get-ScheduledTask -TaskName ${q('slrd-' + n)}).State`) === 'Running') await sleep(1000);
        const lastRes = pwsh(`(Get-ScheduledTaskInfo -TaskName ${q('slrd-' + n)}).LastTaskResult`, { check: false });
        log(`计划任务 slrd-${n} LastTaskResult=${lastRes}`);
      }
      if (!wait) return n;
      const text = fs.existsSync(outf) ? fs.readFileSync(outf, 'utf8') : '';
      fs.writeFileSync(path.join(OUT, `item5-${n}.log`), text);
      return text;
    };

    const who = await asUser(`"ADMIN=" + ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
      "USER=" + [Security.Principal.WindowsIdentity]::GetCurrent().Name
      "HOME=" + [Environment]::GetFolderPath('UserProfile')
      whoami /groups | Select-String -Pattern 'Mandatory Label|BUILTIN'`);
    const home = /HOME=(.+)/.exec(who)?.[1]?.trim();
    if (!home) throw new CloudLimit(`没能以标准账户运行脚本或加载用户配置文件。输出：${who.slice(0, 600)}`);
    run('icacls', [home, '/grant', `${user}:(OI)(CI)F`, '/Q']);
    c.add('以非管理员身份运行（受限令牌、不在 Administrators 组）', /ADMIN=False/.test(who), who.match(/USER=.+/)?.[0]);

    const inst = await asUser(`$p = Start-Process -FilePath '${JOBS}\\setup.exe' -ArgumentList '/S' -Wait -PassThru
      "EXIT=" + $p.ExitCode
      Start-Sleep 2
      Get-Process strandline -ErrorAction SilentlyContinue | Stop-Process -Force
      $k = Get-ChildItem HKCU:\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall -ErrorAction SilentlyContinue | Get-ItemProperty | Where-Object { $_.DisplayName -like 'Strandline*' } | Select-Object -First 1
      "VER=" + $k.DisplayVersion
      "LOC=" + $(if ($k.InstallLocation) { $k.InstallLocation } elseif ($k.UninstallString) { Split-Path ($k.UninstallString -replace '"','') } else { Join-Path $env:LOCALAPPDATA 'Strandline' })`);
    const loc = /LOC=(.+)/.exec(inst)?.[1]?.trim()?.replaceAll('"', '');
    const exe = loc && fs.existsSync(loc) ? pickExe(loc) : null;
    c.add(`标准账户静默安装 ${NEW}（无需管理员、装在该账户自己的目录）`, /EXIT=0/.test(inst) && new RegExp(`VER=${ver(NEW).replaceAll('.', '\\.')}`).test(inst) && exe && exe.toLowerCase().startsWith(home.toLowerCase()), { exe, out: inst.match(/(EXIT|VER)=.*/g) });
    if (!exe) return;

    const writeLaunchScript = (port, args) => {
      const ps1 = path.join(JOBS, `launch-${port}.ps1`);
      fs.writeFileSync(ps1, [
        `$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = '${args}'`,
        "$env:USERPROFILE = [Environment]::GetFolderPath('UserProfile')",
        "$env:APPDATA = [Environment]::GetFolderPath('ApplicationData')",
        "$env:LOCALAPPDATA = [Environment]::GetFolderPath('LocalApplicationData')",
        "$env:TEMP = Join-Path $env:LOCALAPPDATA 'Temp'; $env:TMP = $env:TEMP",
        "New-Item -ItemType Directory -Force -Path $env:TEMP | Out-Null",
        `Start-Process -FilePath '${exe}' -WorkingDirectory '${path.dirname(exe)}' -Wait`,
      ].join('\n') + '\n');
      return ps1;
    };

    const launchers = [
      {
        name: 'Start-Process -Credential（Secondary Logon 加载配置文件）',
        fn: async (port, args) => {
          const ps1 = writeLaunchScript(port, args);
          pwsh(`$c = New-Object System.Management.Automation.PSCredential(${q(user)}, (ConvertTo-SecureString ${q(pass)} -AsPlainText -Force))
            Start-Process pwsh.exe -Credential $c -LoadUserProfile -WorkingDirectory ${q(JOBS)} -ArgumentList '-NoLogo','-NoProfile','-ExecutionPolicy','Bypass','-File',${q(ps1)}`);
        },
      },
      {
        name: 'CreateProcessWithTokenW（加载用户配置文件并授权桌面会话 WinSta0\\Default）',
        fn: async (port, args) => {
          const ps1 = writeLaunchScript(port, args);
          const cmd = `pwsh.exe -NoLogo -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${ps1}"`;
          pwsh(`Add-Type -Path ${q(WIN32_CS)}; [SlWin32]::RunAsUser(${q(user)}, ${q(pass)}, ${q(cmd)}, ${q(JOBS)}, 0) | Out-Null`);
        },
      },
      {
        name: '计划任务（SeBatchLogonRight 受限令牌）',
        fn: async (port, args) => {
          await asUser(`$env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = '${args}'
            $p = Start-Process -FilePath '${exe}' -WorkingDirectory '${path.dirname(exe)}' -PassThru
            "PID=" + $p.Id
            $p.WaitForExit()`, { wait: false });
        },
      },
    ];

    let chosen = null;
    const launch = async () => {
      if (chosen) return App.launch(exe, { launcher: chosen.fn, label: `${NEW}（标准账户）` });
      const errs = [];
      for (const cand of launchers) {
        try {
          const a = await App.launch(exe, { launcher: cand.fn, label: `${NEW}（标准账户·${cand.name.split('（')[0]}）` });
          chosen = cand;
          return a;
        } catch (e) {
          log(`标准账户启动方式「${cand.name}」失败：${e.message}`);
          errs.push(`${cand.name}：${e.message}`);
          await killApp2();
        }
      }
      throw new CloudLimit(`标准账户静默安装已验证通过，但云端托管 runner 的桌面会话限制其他本地账户创建 WebView2 窗口（三种跨账户启动方式均未打开调试端口）：${errs.join(' ｜ ')}`);
    };

    const app = await launch();
    const owner = pwsh("(Get-Process strandline -IncludeUserName -ErrorAction SilentlyContinue | Select-Object -First 1).UserName");
    c.add('应用以标准账户身份运行', owner.toLowerCase().endsWith(`\\${user}`), owner);
    c.add(`版本号 ${ver(NEW)}`, (await app.version()) === ver(NEW));
    await app.shot('item5-std.png');
    await app.kill();

    const tgt = path.join(targetRoot(), 'std');
    fs.mkdirSync(tgt, { recursive: true });
    run('icacls', [tgt, '/grant', `${user}:(OI)(CI)F`, '/Q']);
    for (const phase of ['copy', 'switch']) {
      const res = await killCase(c, { launch, home, name: 'SLStd', dst: path.join(tgt, phase, 'SLStd'), phase, owner: user, sizes: { big: 2, bigMB: 150, small: 150, smallMB: 2 } });
      if (res === 'missed') r.notes.push(`「${PHASES[phase].label}」这次没打中`);
    }
    r.method = `本地标准账户 ${user}（Users 组）。用 CreateProfile 与 LogonUser 受限令牌静默运行 setup.exe /S；应用启动方式：${chosen.name}；迁移、强杀恢复与撤销同第 3 项（复制中、切换核对两个阶段）。`;
  } finally {
    await killApp2().catch(() => {});
    pwsh("Get-ScheduledTask -TaskName 'slrd-*' -ErrorAction SilentlyContinue | Unregister-ScheduledTask -Confirm:$false -ErrorAction SilentlyContinue", { check: false });
    if (fs.existsSync(secOrig)) pwsh(`secedit /configure /db ${q(secDb)} /cfg ${q(secOrig)} /areas USER_RIGHTS | Out-Null`, { check: false });
    run('net', ['user', user, '/delete']);
    rm(JOBS);
  }
});

// ---------------- report

function write() {
  const g = gate(results, ITEMS);
  saveJson('results.json', { old: OLD, new: NEW, runner: os.release(), gate: g, results });
  const esc = (s) => String(s ?? '').replaceAll('|', '\\|').replaceAll('\n', ' ');
  const L = [`# Strandline 正式安装包实测（${OLD} → ${NEW}）`, '', `runner：Windows ${os.release()}（GitHub 托管 windows-latest）。驱动方式：静默安装发布页的 setup.exe，经 HKLM WebView2 附加启动参数策略（必要时降权至中完整性）开放本地 DevTools 调试端口，调用已安装应用自己的后端命令（与界面点按钮同一路径），不用自编译的二进制。`, '',
    `发版门禁：**${g.ok ? '通过' : '未通过'}**（只有每项每个检查都实际运行并通过才算验收；未命中、无法在云端测、未完成都不算）${g.ok ? '' : `。未验收：${[...g.open, ...g.missing.map((id) => `${id}=没有结果`)].join('、')}`}`, '',
    '| # | 项目 | 结论 | 检查 | 说明 |', '|---|---|---|---|---|'];
  for (const r of results) {
    const failed = r.checks.filter((x) => x.ok === false);
    const ok = r.checks.filter((x) => x.ok).length;
    const tested = r.checks.filter((x) => x.ok !== null).length;
    L.push(`| ${r.id} | ${esc(r.title)} | **${r.status}** | ${ok}/${tested} 过 | ${esc([...failed.map((f) => '✘ ' + f.name), ...r.notes].join('；').slice(0, 400))} |`);
  }
  for (const r of results) {
    L.push('', `## ${r.id}. ${r.title} — ${r.status}`, '', `做法：${r.method}`, '');
    for (const x of r.checks) L.push(`- ${x.ok === null ? '–（未打中）' : x.ok ? '✔' : '✘'} ${x.name}${x.detail ? `（${x.detail.slice(0, 300)}）` : ''}`);
    for (const n of r.notes) L.push(`- 备注：${n.slice(0, 1500)}`);
  }
  fs.writeFileSync(path.join(OUT, 'summary.md'), L.join('\n') + '\n');
}
clearWebView2DebugPort();
write();
try { fs.copyFileSync(path.join(APPDATA_DIR, 'strandline.json'), path.join(OUT, 'strandline.json')); } catch { /* none */ }
const g = gate(results, ITEMS);
log(`完成：${results.map((r) => `${r.id}=${r.status}`).join(' ')}；发版门禁${g.ok ? '通过' : `未通过（未验收：${[...g.open, ...g.missing.map((id) => `${id}=没有结果`)].join('、')}）`}`);
process.exitCode = g.ok ? 0 : 1;
