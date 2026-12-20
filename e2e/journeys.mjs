#!/usr/bin/env node
// End-to-end performance journeys with a ratchet (P4-20).
//
// Drives the real app through WebView2's DevTools protocol (the same protocol Playwright uses;
// no packages needed: Node 22+ has fetch and WebSocket). Each journey records timings from the
// app's own perf log (ECHO_PERF=1, `perf.*` spans) or from the page, plus deterministic counters
// (row counts, result counts, IPC calls), then compares them with e2e/journey-baselines.json and
// the budgets in Audit section 2.6.
//
// Needs a `perf-fixtures` build, which never touches the Credential Manager: its database key and
// every secret live only in the run's throwaway profile.
//
//   npm run build
//   cargo build --profile bench --features perf-fixtures,tauri/custom-protocol --manifest-path src-tauri/Cargo.toml
//   cargo run --profile bench --features perf-fixtures --manifest-path src-tauri/Cargo.toml --example gen_fixtures -- M e2e/.fixtures
//   node e2e/journeys.mjs
//
// Options: --exe <path> (default src-tauri/target/release/echostream-tv.exe), --fixtures <dir>
// (default e2e/.fixtures), --size S|M (default M), --only launch,group-open,... ,
// --update-baseline (record this machine's values; they only tighten unless --reset, which
// records this run's values afresh),
// --keep-profile, --cdp-port <n> (default 0: the WebView picks a free port and names it in its
// DevToolsActivePort file; a fixed port can be refused, as 9340 was on a GitHub runner),
// --cdp-from-policy (the DevTools flag comes from the machine's WebView2 policy, not from
// WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS, which WebView2 ignores when the app runs elevated, as
// it does on a GitHub runner; the journeys workflow sets that policy),
// --timings-warn (time budgets and timing regressions are reported as warnings, not failures: for
// a machine the budgets weren't set for, such as GitHub's runner, which the journeys workflow
// passes it on; broken journeys, counters and the empty-guide check still fail),
// --fixture-port <n> (default 8791),
// --connect-timeout <s> (default 90), --baseline <file> (default e2e/journey-baselines.json).
//
// The app's console output goes to e2e/.results/app-output.log. When its WebView never offers a
// DevTools target, e2e/.results/launch-diagnostics.txt and launch-failure.png say why: whether the
// app was still running, its window title, the DevTools endpoint's answer, the tails of its logs
// and, on CI or with --screenshot, a screenshot of the desktop (a runner has no other way to show it).
//
// Exit code 1 when a journey fails, a budget is exceeded or a metric regresses beyond its
// tolerance against this machine's baseline. A metric listed under "knownBudgetBreaches" in
// e2e/journey-baselines.json (an open defect, with its reference) is reported, not failed, both
// over its budget and against its baseline; with --timings-warn, so is every time budget and
// timing regression. On GitHub Actions the warnings are also annotations on the run. Results go to
// e2e/.results/latest.json.

import { spawn, spawnSync } from "node:child_process";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";

const repo = path.resolve(import.meta.dirname, "..");
const argv = process.argv.slice(2);
const opt = (name, dflt) => {
  const i = argv.indexOf(`--${name}`);
  return i >= 0 && argv[i + 1] && !argv[i + 1].startsWith("--") ? argv[i + 1] : dflt;
};
const flag = (name) => argv.includes(`--${name}`);

const EXE = path.resolve(opt("exe", path.join(repo, "src-tauri", "target", "release", "echostream-tv.exe")));
const FIXTURES = path.resolve(opt("fixtures", path.join(repo, "e2e", ".fixtures")));
const SIZE = opt("size", "M");
const ONLY = opt("only", "") ? new Set(opt("only", "").split(",")) : null;
const CDP_PORT = Number(opt("cdp-port", "0"));
const CDP_FROM_POLICY = flag("cdp-from-policy");
const TIMINGS_WARN = flag("timings-warn");
const FIXTURE_PORT = Number(opt("fixture-port", "8791"));
const BASELINE_PATH = path.resolve(opt("baseline", path.join(repo, "e2e", "journey-baselines.json")));
const RESULTS_DIR = path.join(repo, "e2e", ".results");
const APP_OUTPUT = path.join(RESULTS_DIR, "app-output.log");
const CONNECT_TIMEOUT_MS = Number(opt("connect-timeout", "90")) * 1000;
const SIZES = { S: { channels: 5_000, vod: 10_000 }, M: { channels: 50_000, vod: 100_000 } };
if (!SIZES[SIZE]) throw new Error(`--size must be one of ${Object.keys(SIZES).join(", ")}`);

// Budgets (Audit 2.6). The search and VOD budgets there are for fixture L / M respectively; here
// both run on --size. `max` is a hard limit, checked on every run whatever the baseline says.
const BUDGETS = {
  "launch.ready_p95_ms": 1200,
  "group-open.paint_p95_ms": 100,
  "group-open.long_tasks_over_50ms": 0,
  "zap.db_p95_ms": 5,
  "zap.db_p99_ms": 10,
  "unified_search.backend_p95_ms": 60,
  "vod-open.page_p95_ms": 20,
  "epg-refresh.import_ms": SIZE === "M" ? 25_000 : 10_000,
  "epg-refresh.write_p99_ms": 50,
  "epg-refresh.zap_db_p95_ms": 5,
  "epg-refresh.empty_guide_samples": 0,
};
// Against the baseline: counters, medians and the one-shot import time. Tail percentiles come
// from 20-60 samples a run, so they are the slowest one or two: they are checked against their
// budgets only. Timings drift with the machine (15-25% between runs on the reference rig), so a
// median regresses only when it is 30% slower and also slower by more than its journey's floor
// (a sub-millisecond VOD page that doubles has not regressed). Counters are exact, except the
// guide's row count, which moves by a few rows with where "now" falls in its 30-minute slot.
const TIME_TOLERANCE = 0.3;
// Zaps take ~1 ms and their p99 over 40 zaps is the slowest one, which swings by 2-3 ms alone.
const FLOOR_MS = { launch: 100, "group-open": 10, zap: 3, unified_search: 6, "vod-open": 3, "epg-refresh.import": 2500, "epg-refresh.write": 10, "epg-refresh.zap": 3 };
const floorMs = (name) => FLOOR_MS[Object.keys(FLOOR_MS).filter((k) => name.startsWith(k)).sort((a, b) => b.length - a.length)[0]] ?? 1;

const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const pct = (xs, p) => {
  if (!xs.length) return NaN;
  const s = [...xs].sort((a, b) => a - b);
  return s[Math.min(s.length - 1, Math.max(0, Math.ceil(p * s.length) - 1))];
};
const round = (x) => (Number.isFinite(x) ? Math.round(x * 100) / 100 : x);

// ---- fixtures ---------------------------------------------------------------------------------

// The generator places every programme relative to 2026-01-01 00:00 UTC (T0_MS in
// src-tauri/tests/fixtures/gen.rs) so that the benches are reproducible. The app keeps only a
// guide around the current time, so the journeys serve a copy moved forward by whole 30-minute
// slots to the current slot: the same programmes, around now.
const T0_MS = Date.UTC(2026, 0, 1);
const SLOT_MS = 30 * 60_000;
const xmltvTime = (s) => Date.UTC(+s.slice(0, 4), +s.slice(4, 6) - 1, +s.slice(6, 8), +s.slice(8, 10), +s.slice(10, 12), +s.slice(12, 14));
const fmtXmltv = (ms) => new Date(ms).toISOString().replace(/[-:T]/g, "").slice(0, 14);

async function guideAroundNow() {
  const src = path.join(FIXTURES, `${SIZE}.xml`);
  const dst = path.join(FIXTURES, `${SIZE}.now.xml`);
  const shift = Math.floor((Date.now() - T0_MS) / SLOT_MS) * SLOT_MS;
  const out = fs.createWriteStream(dst);
  const lines = readline.createInterface({ input: fs.createReadStream(src, "utf8"), crlfDelay: Infinity });
  let n = 0;
  for await (const line of lines) {
    const moved = line.startsWith("<programme ")
      ? line.replace(/(start|stop)="(\d{14}) \+0000"/g, (_, k, t) => `${k}="${fmtXmltv(xmltvTime(t) + shift)} +0000"`)
      : line;
    if (moved !== line) n++;
    if (!out.write(moved + "\n")) await new Promise((r) => out.once("drain", r));
  }
  await new Promise((r) => out.end(r));
  log(`guide: ${n} programmes moved forward ${(shift / 86_400_000).toFixed(2)} days to ${path.basename(dst)}`);
  return path.basename(dst);
}

// ---- processes --------------------------------------------------------------------------------

function startFixtureServer() {
  for (const f of [`${SIZE}.m3u`, `${SIZE}.xml`]) {
    if (!fs.existsSync(path.join(FIXTURES, f))) {
      throw new Error(`${path.join(FIXTURES, f)} is missing. Generate it with:\n  cargo run --profile bench --features perf-fixtures --manifest-path src-tauri/Cargo.toml --example gen_fixtures -- ${SIZE} ${FIXTURES}`);
    }
  }
  const child = spawn(process.execPath, [path.join(repo, "scripts", "fixture-server.mjs"), FIXTURES, String(FIXTURE_PORT)], { stdio: "ignore" });
  return child;
}

async function waitHttp(url, timeoutMs) {
  const until = Date.now() + timeoutMs;
  while (Date.now() < until) {
    try {
      const r = await fetch(url, { method: "HEAD" });
      if (r.ok) return;
    } catch {}
    await sleep(200);
  }
  throw new Error(`${url} did not answer within ${timeoutMs} ms`);
}

class App {
  constructor(profile, key) {
    this.profile = profile;
    this.key = key;
  }
  async launch() {
    const env = {
      ...process.env,
      LOCALAPPDATA: this.profile,
      WEBVIEW2_USER_DATA_FOLDER: path.join(this.profile, "EBWebView"),
      ...(CDP_FROM_POLICY ? {} : { WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${CDP_PORT}` }),
      ECHO_PERF: "1",
      ECHOSTREAM_EPHEMERAL_DB_KEY: this.key,
    };
    this.t0 = Date.now();
    fs.mkdirSync(RESULTS_DIR, { recursive: true });
    const out = fs.openSync(APP_OUTPUT, "a");
    fs.writeSync(out, `--- ${new Date().toISOString()} ${EXE}\n`);
    this.proc = spawn(EXE, [], { env, stdio: ["ignore", out, out] });
    fs.closeSync(out);
    this.exitCode = undefined;
    this.exited = new Promise((r) => this.proc.once("exit", (code, signal) => { this.exitCode = code ?? signal; r(code); }));
    this.proc.once("error", (e) => { this.startError = e.message; log("app failed to start:", e.message); });
    try {
      await this.connect(CONNECT_TIMEOUT_MS);
    } catch (e) {
      const report = await this.diagnose(e.message);
      throw new Error(`${e.message} (${report})`);
    }
  }
  /** The DevTools port: the fixed one, or the one the WebView wrote to DevToolsActivePort. */
  activePort() {
    if (CDP_PORT) return CDP_PORT;
    for (const dir of [path.join(this.profile, "EBWebView"), path.join(this.profile, "EBWebView", "EBWebView")]) {
      try {
        const port = Number(fs.readFileSync(path.join(dir, "DevToolsActivePort"), "utf8").split(/\r?\n/)[0]);
        if (port > 0) return port;
      } catch {}
    }
    return 0;
  }
  async connect(timeoutMs) {
    const until = Date.now() + timeoutMs;
    let target;
    while (Date.now() < until && !target && this.exitCode === undefined && !this.startError) {
      this.port = this.activePort();
      try {
        if (this.port) {
          const list = await (await fetch(`http://127.0.0.1:${this.port}/json/list`)).json();
          target = list.find((t) => t.type === "page");
        }
      } catch {}
      if (!target) await sleep(200);
    }
    if (!target) throw new Error("the app's WebView never offered a DevTools target");
    this.ws = new WebSocket(target.webSocketDebuggerUrl);
    this.nextId = 1;
    this.pending = new Map();
    this.ws.onmessage = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.id && this.pending.has(m.id)) {
        const { resolve, reject } = this.pending.get(m.id);
        this.pending.delete(m.id);
        m.error ? reject(new Error(m.error.message)) : resolve(m.result);
      }
    };
    await new Promise((resolve, reject) => {
      this.ws.onopen = resolve;
      this.ws.onerror = () => reject(new Error("DevTools connection failed"));
    });
    const ready = Date.now() + 30_000;
    while (Date.now() < ready) {
      if (await this.eval("!!(window.__TAURI_INTERNALS__ && document.readyState === 'complete')").catch(() => false)) return;
      await sleep(100);
    }
    throw new Error("the page never became ready");
  }
  /** Why the app offered no DevTools target, written to launch-diagnostics.txt; returns a summary. */
  async diagnose(what) {
    const secs = ((Date.now() - this.t0) / 1000).toFixed(1);
    const lines = [`${new Date().toISOString()} ${what}`, `exe: ${EXE}`, `profile: ${this.profile}`];
    let summary;
    if (this.startError) summary = `the app did not start: ${this.startError}`;
    else if (this.exitCode !== undefined) summary = `the app exited with code ${this.exitCode} after ${secs} s`;
    else summary = `the app was still running after ${secs} s`;
    lines.push(summary);
    if (this.exitCode === undefined && this.proc?.pid) {
      // The WebView2 browser process is the app's child: its command line shows whether the
      // remote-debugging flag reached it.
      const ps = spawnSync("powershell", ["-NoProfile", "-Command",
        `Get-Process -Id ${this.proc.pid} -ErrorAction SilentlyContinue | ForEach-Object { "window title: '$($_.MainWindowTitle)', responding: $($_.Responding), memory: $([int]($_.WorkingSet64/1MB)) MB" }; ` +
        `Get-CimInstance Win32_Process -Filter "ParentProcessId = ${this.proc.pid}" | ForEach-Object { "child: $($_.Name) $($_.ProcessId)"; "  command line: $($_.CommandLine)" }`], { encoding: "utf8" });
      const details = (ps.stdout || "").trim();
      lines.push((details || "(no process details)").replace(/(command line: .{0,1500}).*/g, "$1"));
      if (/msedgewebview2/i.test(details) && !details.includes("--remote-debugging-port"))
        lines.push("the WebView's command line has no --remote-debugging-port. WebView2 ignores WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS " +
          "when the app runs elevated, and --cdp-from-policy leaves it out; the flag then has to come from the HKLM WebView2 " +
          "AdditionalBrowserArguments policy, which the journeys workflow sets");
    }
    lines.push(CDP_PORT ? `DevTools port: ${CDP_PORT} (fixed)` : `DevTools port: ${this.port || "none: no DevToolsActivePort file in the profile"}`);
    for (const p of ["json/version", "json/list"]) {
      if (!this.port) break;
      try {
        const r = await fetch(`http://127.0.0.1:${this.port}/${p}`, { signal: AbortSignal.timeout(3000) });
        lines.push(`DevTools /${p}: HTTP ${r.status} ${(await r.text()).replace(/\s+/g, " ").slice(0, 400)}`);
      } catch (e) {
        lines.push(`DevTools /${p}: no answer (${e.cause?.code || e.name})`);
      }
    }
    const tail = (file, n = 25) => {
      try {
        const label = file.startsWith(this.profile) ? path.relative(this.profile, file) : path.relative(repo, file);
        lines.push(`--- ${label} (last ${n} lines)`, ...fs.readFileSync(file, "utf8").split(/\r?\n/).filter(Boolean).slice(-n));
      } catch {}
    };
    tail(APP_OUTPUT, 40);
    const walk = (dir, depth) => {
      let names = [];
      try { names = fs.readdirSync(dir, { withFileTypes: true }); } catch { return []; }
      return names.flatMap((d) => {
        const p = path.join(dir, d.name);
        return d.isDirectory() ? (depth > 0 && d.name !== "EBWebView" ? walk(p, depth - 1) : [p + path.sep]) : [p];
      });
    };
    const files = walk(this.profile, 3);
    lines.push(`--- profile: ${files.length} entries`, ...files.slice(0, 60).map((f) => "  " + path.relative(this.profile, f)));
    for (const f of files.filter((f) => /\.(log|txt|jsonl)$/i.test(f) && !/perf-/.test(f))) tail(f);
    // The desktop only on CI (or with --screenshot): locally it would capture the user's screen.
    const png = path.join(RESULTS_DIR, "launch-failure.png");
    const shot = !(process.env.CI || flag("screenshot")) ? { stdout: "screenshot: skipped (not on CI; pass --screenshot)" } : spawnSync("powershell", ["-NoProfile", "-Command",
      "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; $b = [System.Windows.Forms.SystemInformation]::VirtualScreen; " +
      "$bmp = New-Object System.Drawing.Bitmap $b.Width, $b.Height; $g = [System.Drawing.Graphics]::FromImage($bmp); " +
      `$g.CopyFromScreen($b.Left, $b.Top, 0, 0, $bmp.Size); $bmp.Save('${png.replace(/'/g, "''")}'); "screenshot: $($b.Width)x$($b.Height)"`], { encoding: "utf8" });
    lines.push((shot.stdout || "").trim() || `screenshot failed: ${(shot.stderr || "").trim().slice(0, 200)}`);
    fs.mkdirSync(RESULTS_DIR, { recursive: true });
    fs.writeFileSync(path.join(RESULTS_DIR, "launch-diagnostics.txt"), lines.join("\n") + "\n");
    // All of it in the log too: the artifact is a second copy.
    for (const l of lines.slice(3)) log("  " + l);
    return `${summary}; details in e2e/.results/launch-diagnostics.txt`;
  }
  send(method, params = {}) {
    const id = this.nextId++;
    this.ws.send(JSON.stringify({ id, method, params }));
    return new Promise((resolve, reject) => this.pending.set(id, { resolve, reject }));
  }
  async eval(expr) {
    const r = await this.send("Runtime.evaluate", { expression: expr, awaitPromise: true, returnByValue: true });
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text);
    return r.result.value;
  }
  /** One IPC call; returns { ok, value | error, ms } with the round trip timed in the page. */
  invoke(cmd, args = {}) {
    return this.eval(`(async () => { const t = performance.now();
      try { const value = await window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}); return { ok: true, value, ms: performance.now() - t }; }
      catch (e) { return { ok: false, error: String(e), ms: performance.now() - t }; } })()`);
  }
  async mustInvoke(cmd, args = {}) {
    const r = await this.invoke(cmd, args);
    if (!r.ok) throw new Error(`${cmd}: ${r.error}`);
    return r.value;
  }
  async close() {
    try { this.ws?.close(); } catch {}
    if (!this.proc || this.proc.exitCode !== null) return;
    spawnSync("taskkill", ["/PID", String(this.proc.pid)], { stdio: "ignore" });
    const done = await Promise.race([this.exited, sleep(10_000).then(() => "timeout")]);
    if (done === "timeout") {
      spawnSync("taskkill", ["/F", "/T", "/PID", String(this.proc.pid)], { stdio: "ignore" });
      await this.exited;
    }
  }
  /** `perf.*` lines written since `sinceMs` (wall clock). */
  perf(span, sinceMs) {
    const dir = path.join(this.profile, "EchoStreamTV", "logs");
    if (!fs.existsSync(dir)) return [];
    const out = [];
    for (const f of fs.readdirSync(dir).filter((n) => n.startsWith("perf-") && n.endsWith(".jsonl"))) {
      for (const line of fs.readFileSync(path.join(dir, f), "utf8").split("\n")) {
        if (!line) continue;
        let j;
        try { j = JSON.parse(line); } catch { continue; }
        if (j.span === span && Date.parse(j.ts) >= sinceMs) out.push(j);
      }
    }
    return out;
  }
}

// ---- journeys ---------------------------------------------------------------------------------

const results = {};
const record = (name, value) => { results[name] = round(value); };

async function waitImport(app, expectChannels, timeoutMs) {
  const until = Date.now() + timeoutMs;
  let stats, idleSince = 0;
  while (Date.now() < until) {
    stats = await app.mustInvoke("get_catalog_stats");
    const running = await app.eval("(window.__e2eJobs || []).filter((j) => j.state === 'running').length");
    if (stats.channelCount >= expectChannels && stats.epgProgramCount > 0 && running === 0) return stats;
    // Everything finished but the guide is empty: the app kept none of the programmes.
    if (stats.channelCount >= expectChannels && running === 0) {
      idleSince ||= Date.now();
      if (Date.now() - idleSince > 30_000) throw new Error(`the import finished without a guide: ${JSON.stringify(stats)}`);
    } else idleSince = 0;
    await sleep(1000);
  }
  throw new Error(`the import did not finish within ${timeoutMs / 1000} s: ${JSON.stringify(stats)}`);
}

async function followJobs(app) {
  await app.eval(`(async () => {
    const T = window.__TAURI_INTERNALS__;
    const byId = new Map();
    window.__e2eJobs = [];
    const id = T.transformCallback((m) => {
      const ev = m && m.message !== undefined && m.index !== undefined ? m.message : m;
      byId.set(ev.jobId ?? ev.id, ev);
      window.__e2eJobs = [...byId.values()];
    });
    for (const ev of await T.invoke('subscribe_jobs', { onEvent: '__CHANNEL__:' + id })) byId.set(ev.jobId ?? ev.id, ev);
    window.__e2eJobs = [...byId.values()];
  })()`);
}

async function setup(app, guideFile) {
  const base = `http://127.0.0.1:${FIXTURE_PORT}`;
  await followJobs(app);
  const t0 = Date.now();
  const src = await app.mustInvoke("add_m3u_source", { name: `E2E ${SIZE}`, playlistUrl: `${base}/${SIZE}.m3u`, epgUrl: `${base}/${guideFile}`, makePrimary: true });
  const stats = await waitImport(app, SIZES[SIZE].channels, 15 * 60_000);
  log(`setup: ${stats.channelCount} channels, ${stats.vodMovieCount + stats.vodSeriesCount} VOD, ${stats.epgProgramCount} guide rows in ${((Date.now() - t0) / 1000).toFixed(1)} s`);
  record("setup.channels", stats.channelCount);
  record("setup.vod", stats.vodMovieCount + stats.vodSeriesCount);
  record("setup.epg_programs", stats.epgProgramCount);
  return src;
}

async function journeyLaunch(app) {
  // One warm-up launch after the import, then five measured ones.
  const ready = [];
  for (let i = 0; i < 6; i++) {
    await app.close();
    const since = Date.now();
    await app.launch();
    const until = Date.now() + 20_000;
    let line;
    while (Date.now() < until && !line) {
      line = app.perf("perf.launch", since).find((l) => l.phase === "ready");
      if (!line) await sleep(200);
    }
    if (!line) throw new Error("no perf.launch ready line within 20 s of a launch");
    if (i > 0) ready.push(line.ms);
  }
  log(`launch: ready ${ready.map((x) => x.toFixed(0)).join(", ")} ms`);
  record("launch.ready_p50_ms", pct(ready, 0.5));
  record("launch.ready_p95_ms", pct(ready, 0.95));
}

async function journeyGroupOpen(app) {
  await app.eval(`new Promise((r) => { const t = Date.now(); (function w() { if (document.querySelectorAll('.qg-group-btn').length > 1 || Date.now() - t > 20000) r(); else setTimeout(w, 100); })(); })`);
  const r = await app.eval(`(async () => {
    const raf2 = () => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
    const T = window.__TAURI_INTERNALS__;
    const real = T.invoke;
    let calls = 0;
    T.invoke = (...a) => { calls++; return real.apply(T, a); };
    const long = [];
    const obs = new PerformanceObserver((l) => { for (const e of l.getEntries()) long.push(e.duration); });
    obs.observe({ type: 'longtask', buffered: false });
    const btns = [...document.querySelectorAll('.qg-group-btn')];
    const picks = [1, 5, 50, 150, 300, 450, 600, 750, 900, 2, 10, 100, 200, 400, 500, 700, 800, 950, 3, 20].map((i) => i % btns.length);
    const ms = [], rows = [];
    for (const i of picks) {
      const t = performance.now();
      btns[i].click();
      await raf2();
      ms.push(performance.now() - t);
      rows.push(document.querySelectorAll('.channel-row').length);
      await new Promise((r) => setTimeout(r, 150));
    }
    await new Promise((r) => setTimeout(r, 300));
    obs.disconnect();
    T.invoke = real;
    return { ms, rows, calls, long, groups: btns.length };
  })()`);
  log(`group-open: ${r.groups} groups; paint ${r.ms.map((x) => x.toFixed(0)).join(", ")} ms; ${r.calls} IPC calls for ${r.ms.length} opens`);
  record("group-open.paint_p50_ms", pct(r.ms, 0.5));
  record("group-open.paint_p95_ms", pct(r.ms, 0.95));
  record("group-open.long_tasks_over_50ms", r.long.filter((d) => d > 50).length);
  record("group-open.ipc_calls_per_open", r.calls / r.ms.length);
  record("group-open.rows_painted_max", Math.max(...r.rows));
}

async function channelIds(app, n) {
  const groups = await app.mustInvoke("list_groups", { sourceId: null });
  const ids = [];
  for (const g of groups) {
    const chans = await app.mustInvoke("list_channels_window", { groupId: g.id, limit: 5 });
    for (const c of chans) ids.push(c.id);
    if (ids.length >= n) break;
  }
  return ids.slice(0, n);
}

async function zaps(app, ids) {
  const since = Date.now();
  for (const id of ids) {
    await app.invoke("play_channel", { channelId: id });
    await sleep(100);
  }
  await app.invoke("stop_playback");
  await sleep(300);
  return app.perf("perf.zap", since).map((l) => l.ms);
}

async function journeyZap(app) {
  // The fixture's stream URLs do not resolve (fixture.test): this times the database part of a
  // zap, from the command's entry to the player call (Audit 2.6 "zap (DB part)").
  const ms = await zaps(app, await channelIds(app, 40));
  if (ms.length < 30) throw new Error(`only ${ms.length} perf.zap lines for 40 zaps`);
  log(`zap (DB part): p50 ${pct(ms, 0.5).toFixed(2)} p95 ${pct(ms, 0.95).toFixed(2)} p99 ${pct(ms, 0.99).toFixed(2)} ms over ${ms.length}`);
  record("zap.db_p50_ms", pct(ms, 0.5));
  record("zap.db_p95_ms", pct(ms, 0.95));
  record("zap.db_p99_ms", pct(ms, 0.99));
}

// Lower-case Cyrillic against "Кино" in the fixture names: case folding beyond ASCII.
const QUERIES = { word: "news", one_char: "a", two_char: "sp", multibyte: "кино", no_hit: "zzqxv" };

async function journeySearch(app) {
  const since = Date.now();
  const hits = {};
  for (let round = 0; round < 5; round++) {
    for (const [shape, q] of Object.entries(QUERIES)) {
      const v = await app.mustInvoke("unified_search", { query: q, vodLanguages: null, limitPerKind: 40, requestId: null });
      hits[shape] = (v.channels?.length ?? 0) + (v.movies?.length ?? 0) + (v.series?.length ?? 0) + (v.programs?.length ?? 0);
    }
  }
  const ms = app.perf("perf.search", since).map((l) => l.ms);
  log(`unified_search: p50 ${pct(ms, 0.5).toFixed(1)} p95 ${pct(ms, 0.95).toFixed(1)} ms over ${ms.length}; hits ${JSON.stringify(hits)}`);
  record("unified_search.backend_p50_ms", pct(ms, 0.5));
  record("unified_search.backend_p95_ms", pct(ms, 0.95));
  for (const [shape, n] of Object.entries(hits)) record(`unified_search.hits_${shape}`, n);
}

async function journeyVodOpen(app, src) {
  const cats = await app.mustInvoke("fetch_vod_categories_cmd", { sourceId: src.id, isSeries: false });
  if (!cats.length) throw new Error("no VOD categories");
  // The stored order and A-Z are different query plans (about 1 ms and several ms): timed apart.
  const firstPage = [];
  const all = [];
  record("vod-open.categories", cats.length);
  for (const [label, sortBy] of [["default", null], ["az", "az"]]) {
    const since = Date.now();
    for (const c of cats.slice(0, 10)) {
      for (let k = 0; k < 2; k++) {
        const page = await app.mustInvoke("fetch_vod_titles_filtered_cmd", { sourceId: src.id, categoryId: c.id, isSeries: false, languages: null, sortBy, limit: 50, offset: 0, query: null });
        if (k === 0) firstPage.push(page.items.length);
      }
    }
    await sleep(200);
    const ms = app.perf("perf.vod_page", since).map((l) => l.ms);
    all.push(...ms);
    log(`vod-open (${label} order): page p50 ${pct(ms, 0.5).toFixed(1)} p95 ${pct(ms, 0.95).toFixed(1)} ms over ${ms.length}`);
    record(`vod-open.page_${label}_p50_ms`, pct(ms, 0.5));
  }
  record("vod-open.page_p95_ms", pct(all, 0.95));
  record("vod-open.first_page_items", firstPage.reduce((a, b) => a + b, 0));
}

async function journeyEpgRefresh(app, src) {
  // A guide refresh while the user keeps working: watchlist taps every 100 ms, a zap every
  // second, and a guide window query every second that must never come back empty.
  const ids = await channelIds(app, 30);
  const tvg = (await app.mustInvoke("list_channels_window", { groupId: (await app.mustInvoke("list_groups", { sourceId: null }))[0].id, limit: 20 })).map((c) => c.tvgId).filter(Boolean);
  const since = Date.now();
  const entry = { itemKey: "e2e-toggle", sourceId: src.id, kind: "movie", title: "E2E toggle", posterUrl: "", year: "", rating: "", addedAtMs: 0 };
  const refresh = app.invoke("refresh_source_catalog", { sourceId: src.id });
  const writes = [];
  let empty = 0, guideSamples = 0, zapIdx = 0;
  const started = Date.now();
  // Wait for the guide job to show up, then interact until every job has finished.
  while (Date.now() - started < 10 * 60_000) {
    const t = await app.invoke("toggle_watchlist", { entry });
    if (t.ok) writes.push(t.ms);
    if (writes.length % 3 === 0) await app.invoke("play_channel", { channelId: ids[zapIdx++ % ids.length] });
    if (writes.length % 10 === 0) {
      const now = Date.now();
      const progs = await app.invoke("query_epg_window", { tvgIds: tvg, fromMs: now - 3_600_000, toMs: now + 3 * 3_600_000, marginMs: 0 });
      guideSamples++;
      if (progs.ok && progs.value.length === 0) empty++;
    }
    const running = await app.eval("(window.__e2eJobs || []).filter((j) => j.state === 'running').length");
    if (running === 0 && Date.now() - started > 3000) break;
    await sleep(100);
  }
  const r = await refresh;
  if (!r.ok) throw new Error(`refresh_source_catalog: ${r.error}`);
  await app.invoke("stop_playback");
  const imports = app.perf("perf.epg_import", since).map((l) => l.ms);
  const zapMs = app.perf("perf.zap", since).map((l) => l.ms);
  if (!imports.length) throw new Error("the refresh wrote no perf.epg_import line");
  if (zapMs.length < 20) throw new Error(`only ${zapMs.length} zaps during the refresh: too few for a p95`);
  log(`epg-refresh: import ${Math.max(...imports).toFixed(0)} ms; ${writes.length} watchlist taps p99 ${pct(writes, 0.99).toFixed(1)} ms; ${zapMs.length} zaps p95 ${pct(zapMs, 0.95).toFixed(2)} ms; ${empty}/${guideSamples} empty guide windows`);
  record("epg-refresh.import_ms", Math.max(...imports));
  record("epg-refresh.write_p99_ms", pct(writes, 0.99));
  record("epg-refresh.zap_db_p95_ms", pct(zapMs, 0.95));
  record("epg-refresh.empty_guide_samples", empty);
}

// ---- ratchet ----------------------------------------------------------------------------------

function machineKey() {
  const cpu = os.cpus()[0]?.model?.trim() || "cpu";
  const raw = `${process.platform}|${cpu}|${os.cpus().length}|${Math.round(os.totalmem() / 2 ** 30)}GB|${SIZE}`;
  return process.env.E2E_MACHINE || crypto.createHash("sha256").update(raw).digest("hex").slice(0, 16);
}
const isCounter = (name) => !/_ms$/.test(name);
const comparedTiming = (name) => /_p50_ms$|^epg-refresh\.import_ms$/.test(name);
// Budgets that measure the machine's speed rather than what the app does: the timings and the
// count of frames over 50 ms. --timings-warn reports these as warnings.
const isTimingBudget = (name) => /_ms$|^group-open\.long_tasks_over_50ms$/.test(name);

function compare(baselineAll) {
  const key = machineKey();
  const base = baselineAll.machines?.[key]?.metrics;
  const known = baselineAll.knownBudgetBreaches || {};
  const failures = [];
  const warnings = [];
  for (const [name, value] of Object.entries(results)) {
    const budget = BUDGETS[name];
    if (budget !== undefined && !(value <= budget)) {
      if (known[name]) warnings.push(`${name} = ${value} is over its budget ${budget} (known: ${known[name]})`);
      else if (TIMINGS_WARN && isTimingBudget(name)) warnings.push(`${name} = ${value} is over its budget ${budget} (a timing: --timings-warn)`);
      else failures.push(`${name} = ${value} is over its budget ${budget}`);
    }
    if (!base || base[name] === undefined) continue;
    const b = base[name];
    if (name === "setup.epg_programs") {
      if (Math.abs(value - b) > b * 0.01) failures.push(`${name} = ${value}, baseline ${b} (more than 1% apart)`);
    } else if (isCounter(name)) {
      // Lower is better for these counters, except the catalogue sizes and hit counts, which
      // must not change at all for the same fixture.
      const exact = /^setup\.|hits_|categories|first_page_items|groups/.test(name);
      if (exact ? value !== b : value > b) failures.push(`${name} = ${value}, baseline ${b}${exact ? " (must be equal)" : ""}`);
    } else if (comparedTiming(name) && value > b * (1 + TIME_TOLERANCE) && value - b > floorMs(name)) {
      const msg = `${name} = ${value} ms, baseline ${b} ms (+${((value / b - 1) * 100).toFixed(0)}%, tolerance ${TIME_TOLERANCE * 100}% and ${floorMs(name)} ms)`;
      // A metric an open defect governs swings with it: reported, not failed, until it is fixed.
      if (known[name]) warnings.push(`${msg} (known: see its budget entry)`);
      else if (TIMINGS_WARN) warnings.push(`${msg} (a timing: --timings-warn)`);
      else failures.push(msg);
    }
  }
  return { key, hasBaseline: !!base, failures, warnings };
}

function updateBaseline(baselineAll, key) {
  const old = flag("reset") ? {} : baselineAll.machines?.[key]?.metrics || {};
  const metrics = { ...old };
  for (const [name, value] of Object.entries(results)) {
    // Ratchet: a baseline only tightens (unless --reset). A counter takes any lower value; a
    // timing only a clearly lower one (20% below), so a lucky run cannot tighten it into noise.
    if (flag("reset") || old[name] === undefined) metrics[name] = value;
    else if (isCounter(name)) metrics[name] = Math.min(old[name], value);
    else if (value < old[name] * 0.8) metrics[name] = value;
    if (/^setup\.|hits_|categories|first_page_items/.test(name)) metrics[name] = value;
  }
  baselineAll.machines = baselineAll.machines || {};
  baselineAll.machines[key] = { recorded: new Date().toISOString(), size: SIZE, cpu: os.cpus()[0]?.model?.trim(), metrics };
  fs.writeFileSync(BASELINE_PATH, JSON.stringify(baselineAll, null, 2) + "\n");
}

// ---- main -------------------------------------------------------------------------------------

const journeys = [
  ["launch", (a) => journeyLaunch(a)],
  ["group-open", (a) => journeyGroupOpen(a)],
  ["zap", (a) => journeyZap(a)],
  ["unified_search", (a) => journeySearch(a)],
  ["vod-open", (a, s) => journeyVodOpen(a, s)],
  ["epg-refresh", (a, s) => journeyEpgRefresh(a, s)],
];

// This run's own output and diagnostics only.
for (const f of [APP_OUTPUT, "launch-diagnostics.txt", "launch-failure.png"]) fs.rmSync(path.resolve(RESULTS_DIR, f), { force: true });
const profile = fs.mkdtempSync(path.join(os.tmpdir(), "echostream-e2e-"));
const key = crypto.randomBytes(32).toString("hex");
const failures = [];
let server, app;
try {
  if (!fs.existsSync(EXE)) throw new Error(`${EXE} not found (see the build commands at the top of this file)`);
  server = startFixtureServer();
  const guideFile = await guideAroundNow();
  await waitHttp(`http://127.0.0.1:${FIXTURE_PORT}/${SIZE}.m3u`, 10_000);
  app = new App(profile, key);
  await app.launch();
  const src = await setup(app, guideFile);
  for (const [name, run] of journeys) {
    if (ONLY && !ONLY.has(name)) continue;
    try {
      await run(app, src);
      if (name === "launch") await followJobs(app);
    } catch (e) {
      failures.push(`${name}: ${e.message}`);
      log(`${name} FAILED: ${e.message}`);
    }
  }
} catch (e) {
  failures.push(`setup: ${e.message}`);
  log(`setup FAILED: ${e.message}`);
} finally {
  await app?.close().catch(() => {});
  server?.kill();
  if (!flag("keep-profile")) {
    // WebView2's helper processes let go of the profile shortly after the app exits.
    try {
      fs.rmSync(profile, { recursive: true, force: true, maxRetries: 40, retryDelay: 250 });
    } catch (e) {
      log(`could not delete the profile ${profile}: ${e.code || e.message}`);
    }
  } else log(`profile kept at ${profile}`);
}

const baselineAll = fs.existsSync(BASELINE_PATH) ? JSON.parse(fs.readFileSync(BASELINE_PATH, "utf8")) : { note: "Per-machine journey baselines (P4-20). Keys hash the CPU model, core count, memory and fixture size.", knownBudgetBreaches: {}, machines: {} };
const cmp = compare(baselineAll);
failures.push(...cmp.failures);
fs.mkdirSync(RESULTS_DIR, { recursive: true });
fs.writeFileSync(path.join(RESULTS_DIR, "latest.json"), JSON.stringify({ when: new Date().toISOString(), machine: cmp.key, size: SIZE, results, failures, warnings: cmp.warnings }, null, 2) + "\n");
console.log("\nmetric".padEnd(42) + "value".padStart(12) + "  budget");
for (const [name, value] of Object.entries(results)) console.log(name.padEnd(41) + String(value).padStart(12) + (BUDGETS[name] !== undefined ? `  <= ${BUDGETS[name]}` : ""));
if (flag("update-baseline") && failures.length === 0) {
  updateBaseline(baselineAll, cmp.key);
  log(`baseline for machine ${cmp.key} written to ${path.relative(repo, BASELINE_PATH)}`);
} else if (!cmp.hasBaseline) {
  log(`no baseline for machine ${cmp.key}: only the budgets were checked (record one with --update-baseline)`);
}
if (cmp.warnings.length) {
  console.log(`\n${cmp.warnings.length} warning(s), not failing the run:\n  ${cmp.warnings.join("\n  ")}`);
  // On GitHub Actions, also as annotations, so they show on the run's summary page.
  if (process.env.GITHUB_ACTIONS) for (const w of cmp.warnings) console.log(`::warning title=Journey budget::${w.replace(/%/g, "%25").replace(/\r?\n/g, " ")}`);
}
if (failures.length) {
  console.log(`\n${failures.length} failure(s):\n  ${failures.join("\n  ")}`);
  process.exit(1);
}
console.log(cmp.warnings.length ? `\nAll journeys passed, with ${cmp.warnings.length} warning(s).` : "\nAll journeys passed.");
