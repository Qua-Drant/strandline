// Helpers for the real-installer checks (.github/workflows/realdevice.yml): processes, the installed
// app driven over the WebView2 DevTools protocol, test folders, hashes and file-system state.
// Windows only. Everything it creates lives under the test folders it is given; it never touches
// other user files.
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';

export const OUT = path.resolve(process.env.RD_OUT ?? 'rd-out');
export const WIN32_CS = path.join(import.meta.dirname, 'win32.cs');
const RUN_LOG = path.join(OUT, 'run.log');
const ensureOut = () => fs.mkdirSync(OUT, { recursive: true });

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const tick = () => new Promise((r) => setImmediate(r));

let itemLog = null;
export function setItemLog(file) { itemLog = file ? path.join(OUT, file) : null; }
export function log(...a) {
  ensureOut();
  const line = `[${new Date().toISOString().slice(11, 23)}] ${a.map((x) => (typeof x === 'string' ? x : JSON.stringify(x))).join(' ')}`;
  console.log(line);
  fs.appendFileSync(RUN_LOG, line + '\n');
  if (itemLog) fs.appendFileSync(itemLog, line + '\n');
}
export function saveJson(name, v) { ensureOut(); fs.writeFileSync(path.join(OUT, name), JSON.stringify(v, null, 2)); }

/** A step that cannot be done on a GitHub-hosted runner (permissions, drivers, GUI…). */
export class CloudLimit extends Error {}

/** The only status that counts as accepted for a release. */
export const PASS = '过';

/**
 * One item's status for the release gate. Only an item whose every check ran and passed is accepted:
 * a check that was not hit this time (`ok: null`, e.g. a kill phase that finished too fast), an item
 * the cloud runner cannot test, or one that stopped part way is reported as such and never as passed.
 */
export function itemStatus(checks, error = null) {
  if (checks.some((x) => x.ok === false)) return '不过';
  if (error) return error instanceof CloudLimit ? '无法在云端测' : '未完成';
  if (!checks.length) return '未完成';
  if (checks.some((x) => x.ok === null)) return '未命中';
  return PASS;
}

/** The release gate over all requested items: every one must be present and accepted. */
export function gate(results, wanted) {
  const missing = wanted.filter((id) => !results.some((r) => r.id === id));
  const open = results.filter((r) => r.status !== PASS).map((r) => `${r.id}=${r.status}`);
  return { ok: !missing.length && !open.length, missing, open };
}

// ---------------- processes

/** Run PowerShell 7; returns trimmed stdout, throws on a non-zero exit. */
export function pwsh(script, { check = true, timeout = 600_000 } = {}) {
  const r = spawnSync('pwsh', ['-NoLogo', '-NoProfile', '-NonInteractive', '-Command', `[Console]::OutputEncoding=[Text.Encoding]::UTF8; $ErrorActionPreference='Stop'; ${script}`], { encoding: 'utf8', timeout, maxBuffer: 64 << 20 });
  const out = (r.stdout ?? '').trim();
  if (check && r.status !== 0) throw new Error(`pwsh failed (${r.status ?? r.signal ?? r.error}): ${(r.stderr || out).trim().slice(0, 2000)}`);
  return out;
}
/** Quote a value for a single-quoted PowerShell string. */
export const q = (s) => `'${String(s).replaceAll("'", "''")}'`;

export function run(exe, args, { timeout = 600_000, env } = {}) {
  const r = spawnSync(exe, args, { encoding: 'utf8', timeout, env: env ?? process.env, maxBuffer: 64 << 20 });
  return { code: r.status, out: (r.stdout ?? '').trim(), err: (r.stderr ?? '').trim(), error: r.error?.message };
}

export function pids(image) {
  const r = run('tasklist', ['/FO', 'CSV', '/NH', '/FI', `IMAGENAME eq ${image}`]);
  return r.out.split(/\r?\n/).map((l) => l.split('","')).filter((c) => c.length > 1).map((c) => Number(c[1].replaceAll('"', ''))).filter(Boolean);
}

export async function killImages(images, timeout = 30_000) {
  for (const im of images) run('taskkill', ['/F', '/T', '/IM', im]);
  const end = Date.now() + timeout;
  while (Date.now() < end && images.some((im) => pids(im).length)) await sleep(250);
}

/** Hard-kill the app (TerminateProcess, like Task Manager's "End task") and its WebView2. */
export async function killApp() {
  for (const pid of pids('strandline.exe')) { try { process.kill(pid); } catch { /* gone */ } }
  await killImages(['strandline.exe', 'msedgewebview2.exe']);
}

// ---------------- the installed app, over the WebView2 DevTools protocol
// On GitHub-hosted Windows runners processes run elevated (High Integrity), where WebView2 ignores
// WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS and HKCU overrides. Machine-wide HKLM policy is honored by
// both elevated and non-elevated processes; if a WebView2 runtime build still blocks remote debugging
// on elevated hosts, App.launch automatically falls back to launching at Medium Integrity.

const WV2_EDGE_KEY = 'HKLM\\SOFTWARE\\Policies\\Microsoft\\Edge';
const WV2_ARGS_KEY = `${WV2_EDGE_KEY}\\WebView2\\AdditionalBrowserArguments`;
const WV2_WOW_ARGS_KEY = 'HKLM\\SOFTWARE\\WOW6432Node\\Policies\\Microsoft\\Edge\\WebView2\\AdditionalBrowserArguments';

let wv2PolicySet = false;

export function setWebView2DebugPort(port) {
  wv2PolicySet = true;
  const args = `--remote-debugging-port=${port} --remote-allow-origins=*`;
  run('reg', ['add', WV2_EDGE_KEY, '/v', 'RemoteDebuggingAllowed', '/t', 'REG_DWORD', '/d', '1', '/f']);
  for (const key of [WV2_ARGS_KEY, WV2_WOW_ARGS_KEY]) {
    run('reg', ['add', key, '/v', '*', '/t', 'REG_SZ', '/d', args, '/f']);
    run('reg', ['add', key, '/v', 'strandline.exe', '/t', 'REG_SZ', '/d', args, '/f']);
  }
  return args;
}

export function clearWebView2DebugPort() {
  if (!wv2PolicySet) return;
  wv2PolicySet = false;
  for (const key of [WV2_ARGS_KEY, WV2_WOW_ARGS_KEY]) run('reg', ['delete', key, '/f']);
  run('reg', ['delete', WV2_EDGE_KEY, '/v', 'RemoteDebuggingAllowed', '/f']);
}
process.on('exit', clearWebView2DebugPort);
for (const sig of ['SIGINT', 'SIGTERM']) {
  process.on(sig, () => { clearWebView2DebugPort(); process.exit(130); });
}

export function diagWebView2(port) {
  return pwsh(`
    $sl = @(Get-Process strandline -IncludeUserName -ErrorAction SilentlyContinue | Select-Object Id, SessionId, UserName)
    $wv = @(Get-CimInstance Win32_Process -Filter "Name='msedgewebview2.exe'" -ErrorAction SilentlyContinue | Select-Object ProcessId, @{N='Cmd';E={($_.CommandLine ?? '').Substring(0, [Math]::Min(240, ($_.CommandLine ?? '').Length))}})
    $ver = (Get-ItemProperty 'HKLM:\\SOFTWARE\\WOW6432Node\\Microsoft\\EdgeUpdate\\Clients\\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue).pv
    $allPids = @($sl.Id) + @($wv.ProcessId) | Where-Object { $_ }
    $ports = if ($allPids) { @(Get-NetTCPConnection -State Listen -OwningProcess $allPids -ErrorAction SilentlyContinue | Select-Object LocalAddress, LocalPort, OwningProcess) } else { @() }
    @{ targetPort = ${port}; runnerSession = (Get-Process -Id $PID).SessionId; wv2Ver = $ver; strandline = $sl; webview2 = $wv; listening = $ports } | ConvertTo-Json -Compress -Depth 4
  `, { check: false });
}

function launchMedium(exe, args) {
  pwsh(`
    Add-Type -Path ${q(WIN32_CS)}
    $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = ${q(args)}
    [SlWin32]::LaunchMedium('"' + ${q(exe)} + '"', ${q(path.dirname(exe))}) | Out-Null
  `);
}

async function waitPage(port, timeoutMs) {
  const end = Date.now() + timeoutMs;
  while (Date.now() < end) {
    try {
      const t = await (await fetch(`http://127.0.0.1:${port}/json`)).json();
      const page = t.find((x) => x.type === 'page' && !x.url.startsWith('devtools') && !x.url.startsWith('chrome-extension') && !x.url.startsWith('edge://'));
      if (page) return page;
    } catch { /* not up yet */ }
    await sleep(400);
  }
  return null;
}

let nextPort = 9300;
let preferMedium = false;

export class App {
  static async launch(exe, { launcher, label = 'app' } = {}) {
    await killApp();
    let port = nextPort++;
    let args = setWebView2DebugPort(port);
    let page = null;
    if (launcher) {
      await launcher(port, args);
      page = await waitPage(port, 45_000);
    } else {
      if (!preferMedium) {
        const child = spawn(exe, [], { env: { ...process.env, WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: args }, detached: true, stdio: 'ignore' });
        child.unref();
        page = await waitPage(port, 35_000);
        if (!page) {
          log(`${label}: 提权进程 + HKLM 策略在 35 秒内未连上调试端口 ${port}，切换为中完整性降权启动；诊断：${diagWebView2(port)}`);
          await killApp();
          preferMedium = true;
          port = nextPort++;
          args = setWebView2DebugPort(port);
        }
      }
      if (!page && preferMedium) {
        launchMedium(exe, args);
        page = await waitPage(port, 60_000);
      }
    }
    if (!page) throw new Error(`${label}: 没连上 WebView2 调试端口 ${port}；诊断：${diagWebView2(port)}`);
    const app = new App(page.webSocketDebuggerUrl, label);
    await app.open();
    // wait for the Tauri bridge, then listen to migration events
    let ready = false;
    for (let i = 0; i < 120; i++) {
      if (await app.eval("typeof window.__TAURI_INTERNALS__?.invoke === 'function'").catch(() => false)) { ready = true; break; }
      await sleep(500);
    }
    if (!ready) throw new Error(`${label}: Tauri IPC 桥未就绪（URL: ${await app.eval('location.href').catch(() => 'unknown')}）`);
    await app.eval(`(async () => {
      window.__rd = [];
      const T = window.__TAURI_INTERNALS__;
      const cb = T.transformCallback((e) => window.__rd.push(e.payload));
      await T.invoke('plugin:event|listen', { event: 'migration-progress', target: { kind: 'Any' }, handler: cb });
      return true;
    })()`);
    app.pid = pids('strandline.exe')[0];
    log(`${label}: 已启动，pid ${app.pid}，调试端口 ${port}${preferMedium && !launcher ? '（中完整性）' : ''}`);
    return app;
  }

  constructor(url, label) { this.url = url; this.label = label; this.seq = 0; this.pending = new Map(); }

  open() {
    this.ws = new WebSocket(this.url);
    this.ws.onmessage = (m) => { const d = JSON.parse(m.data); this.pending.get(d.id)?.(d); this.pending.delete(d.id); };
    this.ws.onclose = () => { for (const r of this.pending.values()) r({ error: { message: 'connection closed' } }); this.pending.clear(); this.closed = true; };
    return new Promise((r, j) => { this.ws.onopen = r; this.ws.onerror = () => j(new Error('ws error')); });
  }

  send(method, params = {}) {
    if (this.closed) return Promise.reject(new Error('app connection closed'));
    return new Promise((resolve, reject) => {
      const id = ++this.seq;
      this.pending.set(id, (d) => (d.error ? reject(new Error(d.error.message)) : resolve(d.result)));
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  async eval(expression) {
    const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
    return r.result?.value;
  }

  /** Call one of the app's backend commands, exactly as its own UI does. Errors are the app's text. */
  async invoke(cmd, args = {}) {
    const r = await this.eval(`(async () => { try { return { ok: true, v: await window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}) }; }
      catch (e) { return { ok: false, e: typeof e === 'string' ? e : (e?.message ?? JSON.stringify(e)) }; } })()`);
    if (!r?.ok) throw new Error(`${cmd}: ${r?.e}`);
    return r.v;
  }

  events() { return this.eval('window.__rd.splice(0)'); }

  async shot(name) {
    try {
      ensureOut();
      const r = await this.send('Page.captureScreenshot', { format: 'png' });
      fs.writeFileSync(path.join(OUT, name), Buffer.from(r.data, 'base64'));
    } catch (e) { log(`截图 ${name} 失败：${e.message}`); }
  }

  /** Hard kill now (TerminateProcess), then wait for it and its WebView2 to be gone. */
  async kill() {
    if (this.pid) { try { process.kill(this.pid); } catch { run('taskkill', ['/F', '/PID', String(this.pid)]); } }
    this.closed = true;
    try { this.ws.close(); } catch { /* closed */ }
    await killApp();
  }

  async version() { return this.invoke('plugin:app|version'); }
}

/**
 * Start a migration and follow it. `trigger(st)` is polled as fast as the event loop allows with
 * `{ pct, state }`; when it returns true the app is hard-killed on the spot (a forced exit at that
 * point of the migration) and `{ killed: true }` comes back.
 */
export async function migrate(app, mvOrId, to, { link, trigger, onPaused, timeout = 1_200_000 } = {}) {
  const moveId = typeof mvOrId === 'object' && mvOrId !== null ? mvOrId.id : mvOrId;
  const useLink = link !== undefined ? Boolean(link) : (typeof mvOrId === 'object' && mvOrId !== null && 'link' in mvOrId ? Boolean(mvOrId.link) : true);
  await app.events();
  await app.invoke('start_migration', { moveId, to, opts: { link: useLink, verify: true } });
  const st = { pct: 0, state: 'running', maxPct: 0, message: null, events: [] };
  let finished = null;
  let polling = true;
  const poll = (async () => {
    while (polling && !finished) {
      try {
        const evs = await app.events();
        for (const e of evs ?? []) {
          st.events.push(e);
          st.pct = e.pct; st.state = e.state; st.message = e.message ?? st.message;
          st.maxPct = Math.max(st.maxPct, e.pct);
          if (['done', 'error', 'cancelled'].includes(e.state)) finished = e;
        }
      } catch { if (app.closed) return; }
      await sleep(40);
    }
  })();
  const end = Date.now() + timeout;
  let pausedAt = 0;
  try {
    while (!finished && Date.now() < end) {
      if (trigger?.(st)) {
        await app.kill();
        polling = false;
        log(`强杀：进度 ${st.pct.toFixed(1)}%（状态 ${st.state}）`);
        return { killed: true, ...st };
      }
      if (st.state === 'paused') {
        pausedAt ||= Date.now();
        if (onPaused) { const again = await onPaused(st); if (again) { pausedAt = 0; st.state = 'running'; } }
        else if (Date.now() - pausedAt > 60_000) throw new Error(`迁移暂停超过 60 秒：${st.message}`);
      }
      await (trigger ? tick() : sleep(100));
    }
  } finally { polling = false; await poll; }
  if (!finished) throw new Error(`迁移 ${timeout / 1000} 秒内没有结束（最后 ${st.pct}% ${st.state}）`);
  log(`迁移结束：${finished.state}${finished.message ? ' · ' + finished.message : ''}`);
  return { killed: false, ...st, state: finished.state, message: finished.message };
}

export async function scanAndFind(app, drive, pick) {
  const model = await app.invoke('scan_drive', { drive });
  const mv = model.moves.find(pick);
  return { model, mv };
}

/**
 * Folders to leave out of a whole-drive scan so it covers only `home`'s `keep` folders: everything
 * else at the root of C:, the other profiles, and the rest of `home`. Keeps the scan short on a
 * runner whose C: holds a large tool cache; the scanning and migration code paths are the real ones.
 */
export function exclusions(home, keep) {
  const ex = [];
  const add = (dir, skip) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
      if (e.isFile()) continue;
      const p = path.join(dir, e.name);
      if (!skip(p, e.name)) ex.push(p);
    }
  };
  add('C:\\', (_, n) => n.toLowerCase() === 'users');
  add('C:\\Users', (p) => p.toLowerCase() === home.toLowerCase());
  add(home, (_, n) => keep.map((k) => k.toLowerCase()).includes(n.toLowerCase()));
  return ex;
}

// ---------------- test data and checks

/** Fill `dir` with random-content files: `big` files of `bigMB`, `small` files of `smallMB`, nested folders, an empty folder and a Chinese name. */
export function makeTree(dir, { big = 0, bigMB = 100, small = 50, smallMB = 1 } = {}) {
  fs.mkdirSync(dir, { recursive: true });
  run('icacls', [dir, '/grant', '*S-1-5-11:(OI)(CI)F', '/Q']);
  const chunk = randomBytes(4 << 20);
  const write = (p, mb) => {
    fs.mkdirSync(path.dirname(p), { recursive: true });
    const fd = fs.openSync(p, 'w');
    let left = Math.round(mb * (1 << 20));
    while (left > 0) {
      const n = Math.min(left, chunk.length);
      randomBytes(64).copy(chunk, 0);
      fs.writeSync(fd, chunk, 0, n);
      left -= n;
    }
    fs.closeSync(fd);
  };
  for (let i = 0; i < big; i++) write(path.join(dir, 'blobs', `big-${i}.bin`), bigMB);
  for (let i = 0; i < small; i++) write(path.join(dir, 'data', `d${i % 7}`, `s${i}.dat`), smallMB);
  write(path.join(dir, '中文 文件名.txt'), 0.01);
  fs.mkdirSync(path.join(dir, 'empty', 'nested'), { recursive: true });
  fs.writeFileSync(path.join(dir, 'readme.txt'), `strandline real-installer test data ${new Date().toISOString()}\n`);
}

async function sha256(p) {
  const h = createHash('sha256');
  for await (const c of fs.createReadStream(p, { highWaterMark: 4 << 20 })) h.update(c);
  return h.digest('hex');
}

/** rel path → "size:sha256" for every file under `dir` (read through `dir`, so through a junction too), plus empty folders. */
export async function manifest(dir) {
  const m = {};
  const walk = async (d, rel) => {
    const ents = fs.readdirSync(d, { withFileTypes: true });
    if (!ents.length && rel) m[rel + '\\'] = 'dir';
    for (const e of ents) {
      const p = path.join(d, e.name);
      const r = rel ? `${rel}\\${e.name}` : e.name;
      if (e.isDirectory()) await walk(p, r);
      else if (e.isFile()) m[r] = `${fs.statSync(p).size}:${await sha256(p)}`;
      else m[r] = 'link';
    }
  };
  await walk(dir, '');
  return m;
}

export function diff(a, b) {
  const out = [];
  for (const k of new Set([...Object.keys(a), ...Object.keys(b)])) {
    if (a[k] !== b[k]) out.push(`${k}: ${a[k] ?? '（无）'} → ${b[k] ?? '（无）'}`);
  }
  return out;
}

export function isJunction(p) { try { return fs.lstatSync(p).isSymbolicLink(); } catch { return false; } }
const norm = (p) => String(p).replace(/^\\\\\?\\|^\\\?\?\\/, '').replace(/\\+$/, '').toLowerCase();
export function linkTarget(p) { try { return fs.readlinkSync(p); } catch { return null; } }
export function linksTo(p, target) { return isJunction(p) && norm(linkTarget(p)) === norm(target); }
export const journalOf = (dst) => path.join(path.dirname(dst), `.${path.basename(dst)}.strandline-migrate.json`);

/** Everything the migration of src → dst may leave on disk. */
export function fsState(src, dst) {
  const parent = path.dirname(src);
  const name = path.basename(src).toLowerCase();
  let srcType = 'missing';
  try { srcType = fs.lstatSync(src).isSymbolicLink() ? 'junction' : fs.statSync(src).isDirectory() ? 'dir' : 'file'; } catch { /* missing */ }
  const backups = fs.existsSync(parent) ? fs.readdirSync(parent).filter((n) => n.toLowerCase().startsWith(`${name}.strandline-old`)) : [];
  const jp = journalOf(dst);
  let journal = null;
  if (fs.existsSync(jp)) {
    try { const j = JSON.parse(fs.readFileSync(jp, 'utf8')); journal = { files: Object.keys(j.done ?? {}).length, switch: j.switch ?? null, parts: j.parts ?? null }; }
    catch (e) { journal = { damaged: e.message }; }
  }
  const dparent = path.dirname(dst);
  const dname = path.basename(dst).toLowerCase();
  const partsDirs = fs.existsSync(dparent) ? fs.readdirSync(dparent).filter((n) => n.toLowerCase().startsWith(`.${dname}.strandline-parts`)) : [];
  const partFiles = [];
  const walk = (d) => {
    let ents = [];
    try { ents = fs.readdirSync(d, { withFileTypes: true }); } catch { return; }
    for (const e of ents) {
      if (e.isDirectory()) walk(path.join(d, e.name));
      else if (/\.part$/i.test(e.name)) partFiles.push(path.relative(dst, path.join(d, e.name)));
    }
  };
  if (fs.existsSync(dst)) walk(dst);
  return { srcType, linkTarget: srcType === 'junction' ? linkTarget(src) : null, backups, journal, partsDirs, partFiles, dstExists: fs.existsSync(dst) };
}

/** A list of named pass/fail checks for one item. */
export class Checks {
  constructor() { this.list = []; }
  /** `ok` null = not tested this time (neither pass nor fail). */
  add(name, ok, detail = '') {
    const v = ok === null ? null : !!ok;
    const d = typeof detail === 'string' ? detail : JSON.stringify(detail) ?? '';
    this.list.push({ name, ok: v, detail: d });
    log(`${v === null ? '  –' : v ? '  ✔' : '  ✘'} ${name}${d ? ' — ' + d : ''}`);
    return !!v;
  }
  async same(name, dir, orig) {
    try {
      const d = diff(orig, await manifest(dir));
      return this.add(name, d.length === 0, d.length ? `${d.length} 处不同：${d.slice(0, 5).join('；')}` : `${Object.keys(orig).length} 项哈希一致`);
    } catch (e) { return this.add(name, false, `读不了：${e.message}`); }
  }
}

export function rm(p) { try { fs.rmSync(p, { recursive: true, force: true }); } catch (e) { log(`删不掉 ${p}：${e.message}`); } }

/** Remove a junction (not what it points to). */
export function unlink(p) { if (isJunction(p)) fs.rmdirSync(p); }

export async function download(url, file) {
  if (fs.existsSync(file)) return file;
  const r = await fetch(url);
  if (!r.ok) throw new Error(`下载 ${url} 失败：HTTP ${r.status}`);
  fs.writeFileSync(file, Buffer.from(await r.arrayBuffer()));
  return file;
}

export function freeLetter(exclude = []) {
  const used = new Set(pwsh('(Get-PSDrive -PSProvider FileSystem).Name -join ","').split(',').map((s) => s.toUpperCase()));
  for (const l of 'TUVWXYRSPQ') if (!used.has(l) && !exclude.includes(l)) return l;
  throw new Error('没有空闲盘符');
}
