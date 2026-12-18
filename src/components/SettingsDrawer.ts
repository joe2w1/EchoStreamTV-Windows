import logoHorizontal from "../assets/logo-horizontal.png";
import { api } from "../api/tauri";
import { defaultKeybindings, formatKeyCode, SHORTCUT_DEFS } from "../state/shortcuts";
import { SettingsTab, store } from "../state/store";
import type {
  CatalogStats,
  ChannelItem,
  ExternalPlayerSettings,
  ExternalPlayersFound,
  RecordingItem,
  RepeatRule,
} from "../types";
import { externalPlayersFound, refreshExternalPlayers } from "../state/externalPlayer";
import { expiryBadgeText, shouldWarnExpiry } from "../utils/accountExpiry";
import { clear, el, formatTime, showToast } from "../utils/dom";
import { isCancelledError, renderJobsPanel } from "../state/jobs";
import { latestRecordingProgress, recordingProgressText } from "../state/recordingProgress";
import { openAddAccountModal, openEditSourceModal } from "./AccountModal";
import { confirmDialog } from "./Dialog";
import { promptParentalPin, promptPinEntryModal } from "./PinModal";
import { openRemoteEditModal } from "./RemoteEditModal";
import { TMDB_ATTRIBUTION } from "../utils/tmdb";

/**
 * P4-06: padding before and after (minutes) and the repeat rule of a scheduled recording; while
 * it records, only the rule.
 */
function recordingRulesEditor(rec: RecordingItem): HTMLElement {
  const box = el("div", "transport-controls");
  box.style.flexBasis = "100%";
  box.style.gap = "6px";
  const minutes = (label: string, sec: number) => {
    const input = el("input") as HTMLInputElement;
    input.type = "number";
    input.min = "0";
    input.max = "60";
    input.step = "0.5";
    input.value = String(sec / 60);
    input.style.width = "64px";
    input.disabled = rec.state !== "scheduled";
    input.setAttribute("aria-label", label);
    box.append(el("span", "panel-subtitle", label), input);
    return input;
  };
  const pre = minutes("Start early (min)", rec.prePadSec);
  const post = minutes("End late (min)", rec.postPadSec);
  const repeat = el("select") as HTMLSelectElement;
  repeat.setAttribute("aria-label", "Repeat");
  for (const [value, label] of [["once", "Once"], ["daily", "Daily"], ["weekly", "Weekly"]] as const) {
    const o = el("option", undefined, label) as HTMLOptionElement;
    o.value = value;
    o.selected = rec.repeatRule === value;
    repeat.append(o);
  }
  const save = el("button", "btn-glass", "Save");
  save.onclick = async () => {
    const preSec = Math.round(Number(pre.value) * 60);
    const postSec = Math.round(Number(post.value) * 60);
    if (!Number.isFinite(preSec) || !Number.isFinite(postSec)) {
      showToast("Enter the padding in minutes", "warn");
      return;
    }
    try {
      const updated = await api.updateRecordingSchedule(rec.id, preSec, postSec, repeat.value as RepeatRule);
      store.upsertRecording(updated);
      api.listRecordings().then((r) => store.set({ recordings: r })).catch(() => {});
      showToast("Recording updated", "ok");
    } catch (err) {
      showToast(String(err).replace(/^Invalid input: /, ""), "warn");
    }
  };
  box.append(el("span", "panel-subtitle", "Repeat"), repeat, save);
  return box;
}

export function createSettingsDrawer(): HTMLElement {
  const drawer = el("aside", "settings-drawer glass-panel hidden");

  const header = el("div", "panel-header");
  const titleWrap = el("div");
  titleWrap.append(
    el("h2", "panel-title", "Settings"),
    el("p", "panel-subtitle", "Accounts, hardware playback, guide tools, shortcuts, safety & diagnostics")
  );
  const closeBtn = el("button", "btn-glass", "✕ Close");
  closeBtn.onclick = () => {
    cancelActiveRebind();
    store.set({ drawerOpen: false });
  };
  header.append(titleWrap, closeBtn);

  const tabsRow = el("div", "drawer-tabs");
  const body = el("div", "drawer-body");
  drawer.append(header, tabsRow, body);

  const TABS: [SettingsTab, string][] = [
    ["account", "Accounts & Sources"],
    ["playback", "Playback Engine"],
    ["guide", "Guide & Backup"],
    ["shortcuts", "Input & Shortcuts"],
    ["display", "Display & Safety"],
    ["about", "About & Diagnostics"],
  ];

  let groupSearchQuery = "";
  /** Category toggles from this drawer still in flight (P3-05). */
  let ownCategoryToggles = 0;
  let hiddenExpanded = false;
  let sleepCountdownTimer: number | null = null;
  let activeRebindCleanup: (() => void) | null = null;

  const cancelActiveRebind = () => {
    if (activeRebindCleanup) {
      const fn = activeRebindCleanup;
      activeRebindCleanup = null;
      fn();
    }
  };
  window.addEventListener("beforeunload", cancelActiveRebind);

  const clearTimers = () => {
    cancelActiveRebind();
    if (sleepCountdownTimer !== null) {
      window.clearInterval(sleepCountdownTimer);
      sleepCountdownTimer = null;
    }
  };

  const renderBody = () => {
    clearTimers();
    const tab = store.get().settingsTab;
    clear(body);
    if (tab === "account") renderAccountsTab();
    else if (tab === "playback") renderPlaybackTab();
    else if (tab === "guide") renderGuideTab();
    else if (tab === "shortcuts") renderShortcutsTab();
    else if (tab === "display") renderDisplayTab();
    else renderAboutTab();
  };

  /** Opening the drawer or switching tab: the tab row and the tab, from the top. */
  const render = () => {
    clearTimers();
    const s = store.get();
    drawer.classList.toggle("hidden", !s.drawerOpen);
    if (!s.drawerOpen) return;

    clear(tabsRow);
    for (const [id, label] of TABS) {
      const b = el("button", s.settingsTab === id ? "chip active" : "chip", label);
      b.onclick = () => store.set({ settingsTab: id });
      tabsRow.appendChild(b);
    }
    renderBody();
    body.scrollTop = 0;
  };

  // P3-14: a change to data the open tab shows redraws only that tab, keeping its scroll position
  // and the focused control (and a text field's caret), so toggling settings one after another
  // never throws the user back to the top. Changes to data other tabs show leave it alone.
  const FOCUSABLE = "button, input, select, textarea, [tabindex]";
  const pathTo = (node: Element): number[] | null => {
    const path: number[] = [];
    let cur: Element | null = node;
    while (cur && cur !== body) {
      const parent: Element | null = cur.parentElement;
      if (!parent) return null;
      path.unshift(Array.prototype.indexOf.call(parent.children, cur));
      cur = parent;
    }
    return cur === body ? path : null;
  };
  const atPath = (path: number[]): Element | null => {
    let cur: Element | null = body;
    for (const i of path) cur = cur?.children[i] ?? null;
    return cur;
  };
  const rowLabel = (node: Element): string | null =>
    node.closest(".setting-row")?.firstElementChild?.textContent?.replace(/\(.*\)/, "").trim() || null;

  const refreshTab = () => {
    const scroll = body.scrollTop;
    const active = document.activeElement as HTMLElement | null;
    const inside = active && body.contains(active) ? active : null;
    const path = inside ? pathTo(inside) : null;
    const label = inside ? rowLabel(inside) : null;
    const field = inside instanceof HTMLInputElement || inside instanceof HTMLTextAreaElement ? inside : null;
    const caret = field && typeof field.selectionStart === "number" ? [field.selectionStart, field.selectionEnd ?? field.selectionStart] : null;

    renderBody();
    body.scrollTop = scroll;
    if (!inside) return;
    let next = path ? (atPath(path) as HTMLElement | null) : null;
    if (!next || next.tagName !== inside.tagName || !next.matches(FOCUSABLE)) {
      const row = label ? [...body.querySelectorAll(".setting-row")].find((r) => rowLabel(r.firstElementChild ?? r) === label) : undefined;
      next = (row?.querySelector<HTMLElement>(inside.tagName.toLowerCase()) ?? null);
    }
    if (!next) return;
    next.focus({ preventScroll: true });
    if (caret && (next instanceof HTMLInputElement || next instanceof HTMLTextAreaElement)) {
      try {
        next.setSelectionRange(caret[0], caret[1]);
      } catch {
        // not a text field (checkbox, range)
      }
    }
  };

  const buildDiagnosticsText = async (): Promise<string> => {
    const [lines, stats, logPath, report] = await Promise.all([
      api.getDiagnosticLogs().catch(() => [] as string[]),
      api.getCatalogStats().catch(() => null),
      api.getPlaybackLogPath().catch(() => ""),
      api.getPlaybackReport().catch(() => ""),
    ]);
    const headerLines = [
      "=== EchoStreamTV Diagnostics ===",
      `Exported: ${new Date().toISOString()}`,
      `Playback Log Path: ${logPath || "Unknown"}`,
    ];
    if (stats) {
      headerLines.push(
        `Sources: ${stats.sourceCount} | Groups: ${stats.groupCount} | Channels: ${stats.channelCount} (Hidden: ${stats.hiddenChannelCount})`,
        `VOD Movies: ${stats.vodMovieCount} | VOD Series: ${stats.vodSeriesCount} | EPG Programs: ${stats.epgProgramCount}`,
        `Data Directory: ${stats.dataDir}`
      );
    }
    if (report) headerLines.push("", "=== Playback Report ===", report);
    headerLines.push("", "=== Scrubbed Playback Logs ===", lines.length ? lines.join("\n") : "No logs recorded yet.");
    return headerLines.join("\n");
  };

  const copyDiagnostics = async () => {
    try {
      const text = await buildDiagnosticsText();
      await navigator.clipboard.writeText(text);
      showToast("Diagnostics copied to clipboard", "ok");
    } catch {
      showToast("Failed to copy diagnostics", "warn");
    }
  };

  const exportDiagnostics = async () => {
    try {
      const text = await buildDiagnosticsText();
      if (!(await api.exportFile("diagnostics", "echostream-diagnostics.txt", text))) return;
      showToast("Diagnostics exported", "ok");
    } catch (err) {
      showToast(`Export failed: ${err}`, "error");
    }
  };

  const refreshAllActiveSources = async (btn?: HTMLButtonElement) => {
    const active = store.get().sources.filter((x) => x.isActive);
    if (!active.length) {
      showToast("No active sources to refresh", "warn");
      return;
    }
    if (btn) {
      btn.disabled = true;
      btn.textContent = "Syncing all...";
    }
    let okCount = 0;
    let cancelled = 0;
    for (const src of active) {
      try {
        await api.refreshSourceCatalog(src.id);
        okCount++;
      } catch (err) {
        if (isCancelledError(err)) cancelled++;
        else showToast(`Failed to refresh ${src.name}: ${err}`, "error");
      }
    }
    if (cancelled) showToast(`${cancelled} refresh(es) cancelled; previous data kept`, "warn");
    await store.reloadCatalogData();
    showToast(`Refreshed ${okCount}/${active.length} active source(s)`, okCount > 0 ? "ok" : "warn");
  };

  const renderAccountsTab = () => {
    const s = store.get();
    const topActions = el("div", "transport-controls");
    topActions.style.flexWrap = "wrap";

    const addXc = el("button", "btn-primary", "+ Add Xtream");
    addXc.onclick = () => openAddAccountModal("xtream", render);
    const addM3u = el("button", "btn-glass", "+ Add M3U");
    addM3u.onclick = () => openAddAccountModal("m3u", render);
    const addQr = el("button", "btn-glass", "📱 Link via Phone QR");
    addQr.onclick = () => openAddAccountModal("qr", render);
    const refreshAllBtn = el("button", "btn-glass", "↻ Refresh All Accounts & EPG");
    refreshAllBtn.onclick = () => void refreshAllActiveSources(refreshAllBtn);

    topActions.append(addXc, addM3u, addQr, refreshAllBtn);
    body.appendChild(topActions);
    // Running refreshes and syncs, with progress and Cancel (P2-12).
    body.appendChild(renderJobsPanel());

    if (!s.sources.length) {
      body.appendChild(el("p", "panel-subtitle", "No accounts configured yet."));
      return;
    }

    for (const src of s.sources) {
      const card = el("div", "setting-card");
      const top = el("div", "setting-row");
      const left = el("div");
      const titleLine = el("div");
      titleLine.style.display = "flex";
      titleLine.style.alignItems = "center";
      titleLine.style.gap = "8px";
      titleLine.style.flexWrap = "wrap";
      titleLine.appendChild(el("strong", undefined, `${src.name}${src.isPrimary ? " (Primary)" : ""}`));

      const epgBadge = el(
        "span",
        "titlebar-source-badge",
        src.hasEpgUrl || src.sourceType === "xtream" ? "EPG ✓" : "No EPG"
      );
      titleLine.appendChild(epgBadge);

      if (shouldWarnExpiry(src.expiryEpoch) && src.expiryEpoch != null) {
        const expBadge = el("span", "titlebar-source-badge", expiryBadgeText(src.expiryEpoch));
        expBadge.style.background = "rgba(245, 158, 11, 0.18)";
        expBadge.style.borderColor = "rgba(245, 158, 11, 0.5)";
        expBadge.style.color = "var(--accent-amber, #fbbf24)";
        titleLine.appendChild(expBadge);
      }

      const lastSynced = src.lastSyncMs > 0 ? new Date(src.lastSyncMs).toLocaleString() : "Never";
      const expiryStr = src.expiryEpoch ? new Date(src.expiryEpoch * 1000).toLocaleDateString() : "—";
      const maxConnStr = src.maxConnections !== null ? String(src.maxConnections) : "—";

      left.append(
        titleLine,
        el(
          "div",
          "ch-sub",
          `${src.sourceType.toUpperCase()} · ${src.displayHost} · ${src.channelCount} live · ${src.vodCount} VOD`
        ),
        el(
          "div",
          "ch-sub",
          `Synced: ${lastSynced} · Expires: ${expiryStr} · Max Conn: ${maxConnStr}`
        )
      );

      const activeChk = el("input") as HTMLInputElement;
      activeChk.type = "checkbox";
      activeChk.checked = src.isActive;
      activeChk.title = "Enable / Disable Source";
      activeChk.onchange = async () => {
        if (!activeChk.checked && store.get().sources.filter((x) => x.isActive).length <= 1) {
          activeChk.checked = true;
          showToast("At least one source must remain active.", "warn");
          return;
        }
        try {
          await api.toggleSourceActive(src.id, activeChk.checked);
          await store.reloadCatalogData();
        } catch (err) {
          activeChk.checked = !activeChk.checked;
          showToast(String(err), "error");
        }
      };
      top.append(left, activeChk);

      const btns = el("div", "transport-controls");
      btns.style.flexWrap = "wrap";

      const refreshBtn = el("button", "btn-glass", "↻ Refresh");
      refreshBtn.onclick = async () => {
        refreshBtn.disabled = true;
        refreshBtn.textContent = "Syncing...";
        try {
          const updated = await api.refreshSourceCatalog(src.id);
          await store.reloadCatalogData();
          showToast(`Refreshed ${src.name}: ${updated.channelCount} live, ${updated.vodCount} VOD`, "ok");
        } catch (err) {
          if (isCancelledError(err)) showToast(`Refresh of ${src.name} cancelled; previous data kept`, "warn");
          else showToast(`Refresh failed: ${err}`, "error");
          refreshBtn.disabled = false;
          refreshBtn.textContent = "↻ Refresh";
        }
      };

      const editBtn = el("button", "btn-glass", "✎ Edit");
      editBtn.onclick = () => openEditSourceModal(src, render);

      const primaryBtn = el("button", "btn-glass", "★ Make Primary");
      primaryBtn.disabled = src.isPrimary;
      primaryBtn.onclick = async () => {
        await api.setSourcePrimary(src.id);
        await store.reloadCatalogData();
      };

      const delBtn = el("button", "btn-danger", "Remove");
      delBtn.onclick = async () => {
        const ok = await confirmDialog({
          title: "Remove source",
          message: `Remove source "${src.name}"? Its channels, guide and on-demand titles are deleted.`,
          confirmLabel: "Remove",
          danger: true,
        });
        if (!ok) return;
        await api.deleteSource(src.id);
        await store.reloadCatalogData();
      };

      btns.append(refreshBtn, editBtn, primaryBtn, delBtn);
      card.append(top, btns);
      body.appendChild(card);
    }
    body.appendChild(buildTmdbCard());
  };

  /** P4-15: opt-in TMDB details for movies and series, with the user's own key. */
  const buildTmdbCard = (): HTMLElement => {
    const card = el("div", "setting-card tmdb-settings");
    card.appendChild(el("h4", undefined, "Movie & Series Details (TMDB)"));
    card.appendChild(
      el(
        "p",
        "panel-subtitle",
        "Adds backdrops, cast and synopses from TMDB (themoviedb.org) to On-Demand details. When on, the title of each movie or series you open is sent to TMDB. Needs your own free TMDB API key or read access token.",
      ),
    );
    const onRow = el("label", "setting-row");
    onRow.appendChild(el("span", undefined, "Look Up Details on TMDB"));
    const onChk = el("input") as HTMLInputElement;
    onChk.type = "checkbox";
    onChk.className = "tmdb-enabled";
    onRow.appendChild(onChk);
    const keyIn = el("input", "input-field tmdb-key") as HTMLInputElement;
    keyIn.type = "password";
    keyIn.autocomplete = "off";
    keyIn.spellcheck = false;
    keyIn.style.width = "100%";
    const keyRow = el("label", "setting-row");
    keyRow.append(el("span", undefined, "API Key"), keyIn);
    const langIn = el("input", "input-field tmdb-language") as HTMLInputElement;
    langIn.style.width = "90px";
    langIn.placeholder = "en-US";
    const langRow = el("label", "setting-row");
    langRow.append(el("span", undefined, "Language"), langIn);
    const status = el("p", "panel-subtitle tmdb-status", "");
    const actions = el("div", "transport-controls");
    actions.style.flexWrap = "wrap";
    const saveBtn = el("button", "btn-glass tmdb-save", "Save");
    const checkBtn = el("button", "btn-glass tmdb-check", "Check Key");
    const removeBtn = el("button", "btn-glass tmdb-remove", "Remove Key");
    const clearBtn = el("button", "btn-glass tmdb-clear", "Clear Cache");
    actions.append(saveBtn, checkBtn, removeBtn, clearBtn);
    card.append(onRow, keyRow, langRow, status, actions, el("p", "panel-subtitle tmdb-credit", TMDB_ATTRIBUTION));

    let hasKey = false;
    const showView = (v: { enabled: boolean; language: string; hasKey: boolean; pausedSec: number }) => {
      hasKey = v.hasKey;
      onChk.checked = v.enabled;
      langIn.value = v.language;
      keyIn.value = "";
      keyIn.placeholder = v.hasKey ? "A key is saved (type to replace it)" : "TMDB API key or read access token";
      removeBtn.disabled = !v.hasKey;
      const paused = v.pausedSec > 0 ? ` · TMDB asked to slow down: lookups resume in ${v.pausedSec} s` : "";
      void api.tmdbCacheStats().then((c) => {
        status.textContent = `${v.enabled ? (v.hasKey ? "On" : "On, but no key is saved") : "Off"} · Cache: ${c.rows} entries (${Math.ceil(c.bytes / 1024)} KB)${paused}`;
      });
    };
    void api.getTmdbSettings().then(showView);
    const run = async (btn: HTMLButtonElement, fn: () => Promise<void>) => {
      btn.disabled = true;
      try {
        await fn();
      } catch (err) {
        showToast(`${err}`, "error");
      } finally {
        btn.disabled = false;
        removeBtn.disabled = !hasKey;
      }
    };
    saveBtn.onclick = () =>
      void run(saveBtn, async () => {
        const typed = keyIn.value.trim();
        if (onChk.checked && !typed && !hasKey) {
          showToast("Enter your TMDB API key to turn this on", "warn");
          return;
        }
        const v = await api.saveTmdbSettings({
          enabled: onChk.checked,
          language: langIn.value.trim() || "en-US",
          ...(typed ? { apiKey: typed } : {}),
        });
        showView(v);
        showToast(v.enabled ? "TMDB details on" : "TMDB details off", "ok");
      });
    checkBtn.onclick = () =>
      void run(checkBtn, async () => {
        showToast(await api.checkTmdbKey(keyIn.value.trim() || null), "ok");
      });
    removeBtn.onclick = () =>
      void run(removeBtn, async () => {
        const v = await api.saveTmdbSettings({ enabled: false, language: langIn.value.trim() || "en-US", apiKey: "" });
        showView(v);
        showToast("TMDB key removed; details off", "ok");
      });
    clearBtn.onclick = () =>
      void run(clearBtn, async () => {
        const n = await api.clearTmdbCache();
        showView(await api.getTmdbSettings());
        showToast(`TMDB cache cleared (${n} entries)`, "ok");
      });
    return card;
  };

  const renderPlaybackTab = () => {
    const p = { ...store.get().playback };
    const card = el("div", "setting-card");

    const addSelect = (label: string, val: string, opts: [string, string][], onChange: (v: string) => void) => {
      const row = el("div", "setting-row");
      row.appendChild(el("span", undefined, label));
      const sel = el("select", "input-field") as HTMLSelectElement;
      sel.style.width = "210px";
      for (const [ov, ol] of opts) {
        const opt = el("option", undefined, ol) as HTMLOptionElement;
        opt.value = ov;
        if (ov === val) opt.selected = true;
        sel.appendChild(opt);
      }
      sel.onchange = () => onChange(sel.value);
      row.appendChild(sel);
      card.appendChild(row);
    };

    const addToggle = (label: string, checked: boolean, onChange: (v: boolean) => void) => {
      const row = el("label", "setting-row");
      row.appendChild(el("span", undefined, label));
      const chk = el("input") as HTMLInputElement;
      chk.type = "checkbox";
      chk.checked = checked;
      chk.onchange = () => onChange(chk.checked);
      row.appendChild(chk);
      card.appendChild(row);
    };

    const savePlayback = async (patch: Partial<typeof p>) => {
      const next = { ...store.get().playback, ...patch };
      store.set({ playback: next });
      try {
        await api.savePlaybackSettings(next);
        showToast("Playback setting saved", "ok");
      } catch (err) {
        showToast(`Failed to save playback setting: ${err}`, "error");
      }
    };

    const normalizedHwdec =
      !p.hwdec ||
      p.hwdec === "auto" ||
      p.hwdec === "d3d11va-copy" ||
      p.hwdec === "d3d11va,d3d11va-copy,auto-safe,no"
        ? "d3d11va-copy,auto-safe,no"
        : p.hwdec;
    addSelect(
      "Hardware Video Decode",
      normalizedHwdec,
      [
        ["d3d11va-copy,auto-safe,no", "D3D11VA Copy (Recommended)"],
        ["auto-safe", "Auto Safe (D3D11VA)"],
        ["d3d11va", "D3D11VA Native"],
        ["dxva2", "DXVA2"],
        ["no", "Software (CPU)"],
      ],
      (v) => void savePlayback({ hwdec: v })
    );

    addSelect(
      "Default Stream Format",
      p.defaultFormat,
      [
        ["auto", "Auto (HLS → MPEG-TS)"],
        ["ts", "MPEG-TS (.ts)"],
        ["m3u8", "HLS (.m3u8)"],
      ],
      (v) => void savePlayback({ defaultFormat: v })
    );

    addSelect(
      "Deinterlacing",
      p.deinterlace,
      [
        ["auto", "Auto"],
        ["yes", "Always On"],
        ["no", "Off"],
      ],
      (v) => void savePlayback({ deinterlace: v })
    );

    const presetMbMap: Record<string, number> = {
      FAST: 32,
      BALANCED: 64,
      STEADY: 128,
    };
    addSelect(
      "Buffer Preset",
      p.bufferPreset || "BALANCED",
      [
        ["FAST", "Fast (Quick Start)"],
        ["BALANCED", "Balanced (Default)"],
        ["STEADY", "Steady (Weak Connection)"],
      ],
      (v) =>
        void savePlayback({
          bufferPreset: v as "FAST" | "BALANCED" | "STEADY",
          bufferSizeMb: presetMbMap[v] ?? store.get().playback.bufferSizeMb,
        })
    );

    addSelect(
      "Stream Buffer Size",
      String(p.bufferSizeMb),
      [
        ["16", "16 MiB"],
        ["32", "32 MiB"],
        ["64", "64 MiB"],
        ["128", "128 MiB"],
        ["256", "256 MiB"],
      ],
      (v) => void savePlayback({ bufferSizeMb: Number(v) })
    );

    addSelect(
      "Network Timeout",
      String(p.networkTimeoutSec),
      [
        ["10", "10s"],
        ["15", "15s"],
        ["20", "20s"],
        ["30", "30s"],
        ["45", "45s"],
      ],
      (v) => void savePlayback({ networkTimeoutSec: Number(v) })
    );

    addToggle("Auto-Reconnect on Stream Drop", p.autoReconnect, (v) => void savePlayback({ autoReconnect: v }));

    addSelect(
      "Picture Aspect Mode",
      p.aspectMode,
      [
        ["fit", "Fit (Letterbox)"],
        ["stretch", "Stretch"],
        ["zoom", "Zoom / Fill"],
        ["16:9", "Force 16:9"],
        ["4:3", "Force 4:3"],
      ],
      (v) => void savePlayback({ aspectMode: v })
    );

    const audioDevRow = el("div", "setting-row");
    audioDevRow.appendChild(el("span", undefined, "Audio Output Device"));
    const audioDevWrap = el("div", "transport-controls");
    const audioDevSel = el("select", "input-field") as HTMLSelectElement;
    audioDevSel.style.width = "180px";
    const audioDevRefreshBtn = el("button", "btn-glass", "↻");
    audioDevRefreshBtn.title = "Refresh audio devices";

    const populateAudioDevices = async () => {
      const currentVal = store.get().playback.audioDevice || "auto";
      let devices: { name?: string; id?: string; description?: string; label?: string }[] = [];
      try {
        const res = await api.listAudioDevices();
        devices = (res as unknown as typeof devices) || [];
      } catch {
        devices = [];
      }

      clear(audioDevSel);
      const seen = new Set<string>();
      const addOpt = (val: string, label: string) => {
        if (!val || seen.has(val)) return;
        seen.add(val);
        const opt = el("option", undefined, label) as HTMLOptionElement;
        opt.value = val;
        if (val === currentVal) opt.selected = true;
        audioDevSel.appendChild(opt);
      };

      addOpt("auto", "Auto (System Default)");
      for (const dev of devices) {
        const val = dev.name ?? dev.id ?? "";
        const label = dev.description || dev.label || val;
        addOpt(val, label);
      }
      if (currentVal && !seen.has(currentVal)) {
        addOpt(currentVal, currentVal);
      }
      audioDevSel.value = seen.has(currentVal) ? currentVal : "auto";
    };

    audioDevSel.onchange = () =>
      void savePlayback({ audioDevice: audioDevSel.value || "auto" });
    audioDevRefreshBtn.onclick = () => void populateAudioDevices();
    audioDevWrap.append(audioDevSel, audioDevRefreshBtn);
    audioDevRow.appendChild(audioDevWrap);
    card.appendChild(audioDevRow);
    void populateAudioDevices();

    const langOpts: [string, string][] = [
      ["", "Default / Auto"],
      ["eng", "English (eng)"],
      ["spa", "Spanish (spa)"],
      ["fra", "French (fra)"],
      ["deu", "German (deu)"],
      ["ita", "Italian (ita)"],
      ["por", "Portuguese (por)"],
    ];

    addSelect("Preferred Audio Language", p.preferredAudioLang, langOpts, (v) =>
      void savePlayback({ preferredAudioLang: v })
    );
    addToggle("Subtitles Default On", p.subtitlesDefaultOn, (v) =>
      void savePlayback({ subtitlesDefaultOn: v })
    );
    addSelect("Preferred Subtitle Language", p.preferredSubLang, langOpts, (v) =>
      void savePlayback({ preferredSubLang: v })
    );
    addSelect(
      "Subtitle Font",
      p.subFont ?? "",
      [
        ["", "Default Sans-Serif"],
        ["Segoe UI", "Segoe UI"],
        ["Arial", "Arial"],
        ["Verdana", "Verdana"],
        ["Consolas", "Consolas"],
      ],
      (v) => void savePlayback({ subFont: v })
    );
    addSelect(
      "Subtitle Size",
      String(p.subFontSize ?? 48),
      [
        ["32", "32 px (Small)"],
        ["40", "40 px"],
        ["48", "48 px (Default)"],
        ["56", "56 px"],
        ["64", "64 px"],
        ["72", "72 px (Large)"],
      ],
      (v) => void savePlayback({ subFontSize: Number(v) })
    );
    addSelect(
      "Subtitle Color",
      p.subColor || "#FFFFFFFF",
      [
        ["#FFFFFFFF", "White"],
        ["#FFFFE040", "Yellow"],
        ["#FF40F0FF", "Cyan"],
        ["#FF70FF80", "Green"],
      ],
      (v) => void savePlayback({ subColor: v })
    );

    addToggle("WASAPI Exclusive Audio Mode", p.audioExclusive, (v) => void savePlayback({ audioExclusive: v }));
    addToggle(
      "AC-3 / E-AC-3 / DTS Bitstream Passthrough",
      p.audioPassthrough,
      (v) => void savePlayback({ audioPassthrough: v })
    );
    addToggle(
      "1.5s Single-Connection Slot Release (Only if provider blocks rapid zapping)",
      p.singleConnectionRelease,
      (v) => void savePlayback({ singleConnectionRelease: v })
    );
    addToggle("Stop Stream When Minimized", p.pauseOnMinimize, (v) =>
      void savePlayback({ pauseOnMinimize: v })
    );

    const delayRow = el("div", "setting-row");
    delayRow.appendChild(el("span", undefined, `Audio Delay (${p.audioDelayMs} ms)`));
    const delayIn = el("input") as HTMLInputElement;
    delayIn.type = "range";
    delayIn.min = "-1000";
    delayIn.max = "1000";
    delayIn.step = "50";
    delayIn.value = String(p.audioDelayMs);
    delayIn.onchange = () => void savePlayback({ audioDelayMs: Number(delayIn.value) });
    delayRow.appendChild(delayIn);
    card.appendChild(delayRow);

    // Sleep Timer Card
    const sleepCard = el("div", "setting-card");
    const sleepHeader = el("div", "setting-row");
    sleepHeader.appendChild(el("strong", undefined, "Sleep Timer"));
    const sleepStatus = el("span", "panel-subtitle", "Off");
    sleepHeader.appendChild(sleepStatus);
    sleepCard.appendChild(sleepHeader);

    const updateSleepStatus = () => {
      const endMs = store.get().sleepTimerEndMs;
      if (!endMs) {
        sleepStatus.textContent = "Off";
        return;
      }
      const remSec = Math.max(0, Math.ceil((endMs - Date.now()) / 1000));
      if (remSec <= 0) {
        sleepStatus.textContent = "Stopping...";
        return;
      }
      const m = Math.floor(remSec / 60);
      const sec = remSec % 60;
      sleepStatus.textContent = `${m}m ${sec < 10 ? "0" : ""}${sec}s remaining`;
    };
    updateSleepStatus();
    sleepCountdownTimer = window.setInterval(updateSleepStatus, 1000);

    const sleepChips = el("div", "chip-row");
    const sleepOptions: [number, string][] = [
      [0, "Off"],
      [15, "15m"],
      [30, "30m"],
      [45, "45m"],
      [60, "60m"],
      [90, "90m"],
      [120, "120m"],
    ];
    for (const [mins, label] of sleepOptions) {
      const chip = el("button", "chip", label);
      chip.onclick = () => {
        store.set({ sleepTimerEndMs: mins > 0 ? Date.now() + mins * 60_000 : null });
        showToast(mins > 0 ? `Sleep timer set for ${mins} minutes` : "Sleep timer turned off", "info");
      };
      sleepChips.appendChild(chip);
    }
    sleepCard.appendChild(sleepChips);

    const inactivityRow = el("div", "setting-row");
    inactivityRow.appendChild(el("span", undefined, "Auto-Stop on Inactivity"));
    const inactivitySel = el("select", "input-field") as HTMLSelectElement;
    inactivitySel.style.width = "160px";
    for (const [val, label] of [
      [0, "Off"],
      [60, "1 hour"],
      [120, "2 hours"],
      [180, "3 hours"],
      [240, "4 hours"],
    ] as [number, string][]) {
      const opt = el("option", undefined, label) as HTMLOptionElement;
      opt.value = String(val);
      if (val === store.get().display.inactivityTimeoutMin) opt.selected = true;
      inactivitySel.appendChild(opt);
    }
    inactivitySel.onchange = async () => {
      const nextDisplay = { ...store.get().display, inactivityTimeoutMin: Number(inactivitySel.value) };
      store.set({ display: nextDisplay });
      await api.saveDisplaySettings(nextDisplay);
      showToast("Inactivity timeout saved", "ok");
    };
    inactivityRow.appendChild(inactivitySel);
    sleepCard.appendChild(inactivityRow);

    // External player (P4-10): where mpv and VLC are, and which one a handoff uses.
    const extCard = el("div", "setting-card");
    extCard.appendChild(el("h4", undefined, "External Player"));
    const extNote = el("p", "panel-subtitle", "Looking for mpv and VLC…");
    const extPref = el("select", "input-field") as HTMLSelectElement;
    extPref.style.width = "210px";
    for (const [v, l] of [
      ["auto", "Auto (mpv, else VLC)"],
      ["mpv", "mpv"],
      ["vlc", "VLC"],
    ]) {
      const opt = el("option", undefined, l) as HTMLOptionElement;
      opt.value = v;
      extPref.appendChild(opt);
    }
    const prefRow = el("div", "setting-row");
    prefRow.append(el("span", undefined, "Open Streams In"), extPref);
    const pathInput = (placeholder: string) => {
      const i = el("input", "input-field") as HTMLInputElement;
      i.placeholder = placeholder;
      i.spellcheck = false;
      i.style.width = "100%";
      return i;
    };
    const mpvPath = pathInput("Found automatically, or C:\\…\\mpv.exe");
    const vlcPath = pathInput("Found automatically, or C:\\…\\vlc.exe");
    const mpvRow = el("label", "setting-row");
    mpvRow.append(el("span", undefined, "mpv Path"), mpvPath);
    const vlcRow = el("label", "setting-row");
    vlcRow.append(el("span", undefined, "VLC Path"), vlcPath);
    const extSave = el("button", "btn-glass", "Save External Player");
    extCard.append(prefRow, mpvRow, vlcRow, extNote, extSave);
    const showFound = (f: ExternalPlayersFound) => {
      extNote.textContent = `mpv: ${f.mpv ?? "not found"} · VLC: ${f.vlc ?? "not found"}`;
    };
    void api.getExternalPlayerSettings().then((s) => {
      extPref.value = s.preferred;
      mpvPath.value = s.mpvPath;
      vlcPath.value = s.vlcPath;
    });
    showFound(externalPlayersFound());
    void refreshExternalPlayers().then(showFound);
    extSave.onclick = async () => {
      extSave.disabled = true;
      try {
        await api.saveExternalPlayerSettings({
          preferred: extPref.value as ExternalPlayerSettings["preferred"],
          mpvPath: mpvPath.value.trim(),
          vlcPath: vlcPath.value.trim(),
        });
        showFound(await refreshExternalPlayers());
        showToast("External player saved", "ok");
      } catch (err) {
        showToast(`${err}`, "error");
      } finally {
        extSave.disabled = false;
      }
    };

    // Diagnostic Logs
    const logActions = el("div", "transport-controls");
    logActions.style.flexWrap = "wrap";
    const logsBtn = el("button", "btn-glass", "View Scrubbed Logs");
    const copyLogsBtn = el("button", "btn-glass", "📋 Copy Diagnostics");
    const exportLogsBtn = el("button", "btn-glass", "💾 Export Diagnostics");
    const logBox = el("pre", "setting-card");
    logBox.style.maxHeight = "160px";
    logBox.style.overflowY = "auto";
    logBox.style.fontSize = "11px";
    logBox.classList.add("hidden");

    logsBtn.onclick = async () => {
      const lines = await api.getDiagnosticLogs();
      logBox.textContent = lines.length ? lines.join("\n") : "No logs recorded yet.";
      logBox.classList.toggle("hidden");
    };
    copyLogsBtn.onclick = () => void copyDiagnostics();
    exportLogsBtn.onclick = () => void exportDiagnostics();
    logActions.append(logsBtn, copyLogsBtn, exportLogsBtn);

    body.append(card, extCard, sleepCard, logActions, logBox);
  };

  const renderGuideTab = () => {
    const s = store.get();
    const d = { ...s.display };

    // Sync & EPG Timing
    const syncCard = el("div", "setting-card");
    syncCard.appendChild(el("strong", undefined, "Catalog Auto-Refresh & EPG Timing"));

    const refreshRow = el("div", "setting-row");
    refreshRow.appendChild(el("span", undefined, "Auto-Refresh Interval"));
    const refreshSel = el("select", "input-field") as HTMLSelectElement;
    refreshSel.style.width = "180px";
    for (const [val, label] of [
      [0, "Manual Only"],
      [3, "Every 3 hours"],
      [6, "Every 6 hours"],
      [12, "Every 12 hours"],
      [24, "Every 24 hours"],
    ] as [number, string][]) {
      const opt = el("option", undefined, label) as HTMLOptionElement;
      opt.value = String(val);
      if (val === d.autoRefreshHours) opt.selected = true;
      refreshSel.appendChild(opt);
    }
    refreshSel.onchange = async () => {
      const next = { ...store.get().display, autoRefreshHours: Number(refreshSel.value) };
      store.set({ display: next });
      try {
        await api.saveDisplaySettings(next);
        showToast("Auto-refresh interval saved", "ok");
      } catch (err) {
        showToast(`Failed to save auto-refresh interval: ${err}`, "error");
      }
    };
    refreshRow.appendChild(refreshSel);

    const epgOffsetRow = el("div", "setting-row");
    epgOffsetRow.appendChild(el("span", undefined, "Global EPG Time Offset (minutes)"));
    const epgOffsetIn = el("input", "input-field") as HTMLInputElement;
    epgOffsetIn.type = "number";
    epgOffsetIn.min = "-720";
    epgOffsetIn.max = "720";
    epgOffsetIn.step = "15";
    epgOffsetIn.style.width = "120px";
    epgOffsetIn.value = String(d.globalEpgOffsetMinutes);
    epgOffsetIn.onchange = async () => {
      const clamped = Math.max(-720, Math.min(720, Number(epgOffsetIn.value) || 0));
      epgOffsetIn.value = String(clamped);
      const next = { ...store.get().display, globalEpgOffsetMinutes: clamped };
      store.set({ display: next });
      try {
        await api.saveDisplaySettings(next);
        showToast(`Global EPG offset set to ${clamped} min`, "ok");
      } catch (err) {
        showToast(`Failed to save EPG offset: ${err}`, "error");
      }
    };
    epgOffsetRow.appendChild(epgOffsetIn);

    const refreshNowBtn = el("button", "btn-glass", "↻ Refresh All Channels & EPG Now");
    refreshNowBtn.onclick = () => void refreshAllActiveSources(refreshNowBtn);

    syncCard.append(refreshRow, epgOffsetRow, refreshNowBtn);

    // Category Quick Presets + Searchable Full Checklist
    const catCard = el("div", "setting-card");
    catCard.appendChild(el("strong", undefined, `Category Visibility (${s.groups.length} groups)`));
    const presetRow = el("div", "chip-row");
    const presets: [string, string][] = [
      ["all", "Show All"],
      ["us", "US Only"],
      ["us_sports", "US Sports"],
      ["us_movies", "US Movies"],
      ["us_ppv", "US PPV"],
      ["none", "Hide All"],
    ];
    for (const [id, label] of presets) {
      const b = el("button", s.uiPrefs.activeGroupPreset === id ? "chip active" : "chip", label);
      b.onclick = async () => {
        await api.applyGroupPreset(id);
        store.updateUiPrefs({
          activeGroupPreset: id,
          ...(id.startsWith("us") ? { vodLang: "EN" } : id === "all" ? { vodLang: "all" } : {}),
        });
        await store.reloadCatalogData();
        showToast(`Applied "${label}" category filter`, "ok");
      };
      presetRow.appendChild(b);
    }

    const searchIn = el("input", "input-field") as HTMLInputElement;
    searchIn.placeholder = "Search all categories...";
    searchIn.value = groupSearchQuery;

    const grpScroll = el("div");
    grpScroll.style.maxHeight = "220px";
    grpScroll.style.overflowY = "auto";
    grpScroll.style.display = "flex";
    grpScroll.style.flexDirection = "column";
    grpScroll.style.gap = "4px";

    const renderGroupList = () => {
      clear(grpScroll);
      const q = groupSearchQuery.trim().toLowerCase();
      const groups = store.get().groups; // current: a toggle does not re-render the drawer (P3-05)
      const filtered = q
        ? groups.filter((g) => (g.displayName || g.name).toLowerCase().includes(q))
        : groups;
      if (!filtered.length) {
        grpScroll.appendChild(el("p", "panel-subtitle", "No categories match your filter."));
        return;
      }
      for (const g of filtered) {
        const row = el("label", "setting-row");
        row.appendChild(el("span", undefined, `${g.displayName || g.name} (${g.channelCount})`));
        const chk = el("input") as HTMLInputElement;
        chk.type = "checkbox";
        chk.checked = !g.isHidden;
        chk.onchange = async () => {
          // The store hides or shows the category's channels in place (P3-05); the drawer keeps
          // its rows and only clears the active preset, as the backend does.
          ownCategoryToggles++;
          try {
            await store.setGroupHidden(g.id, !chk.checked);
            for (const c of presetRow.querySelectorAll(".chip.active")) c.classList.remove("active");
          } catch (err) {
            chk.checked = !chk.checked;
            showToast(`Could not change category: ${err}`, "error");
          } finally {
            ownCategoryToggles--;
          }
        };
        row.appendChild(chk);
        grpScroll.appendChild(row);
      }
    };
    searchIn.oninput = () => {
      groupSearchQuery = searchIn.value;
      renderGroupList();
    };
    renderGroupList();

    catCard.append(presetRow, searchIn, grpScroll);

    // Name Cleanup
    const cleanCard = el("div", "setting-card");
    cleanCard.appendChild(el("strong", undefined, "Channel Name Cleanup"));
    const ctryRow = el("label", "setting-row");
    ctryRow.appendChild(el("span", undefined, "Strip Country Tags (US|, UK:, [EN])"));
    const ctryChk = el("input") as HTMLInputElement;
    ctryChk.type = "checkbox";
    ctryChk.checked = s.nameCleanup.countryPrefixes;
    ctryRow.appendChild(ctryChk);

    const prefIn = el("input", "input-field") as HTMLInputElement;
    prefIn.value = s.nameCleanup.prefixes.join(", ");
    prefIn.placeholder = "Custom prefixes (comma-separated, e.g. VIP |, HD:)";
    const saveCleanBtn = el("button", "btn-glass", "Apply Name Cleanup");
    saveCleanBtn.onclick = async () => {
      const prefixes = prefIn.value
        .split(",")
        .map((x) => x.trim())
        .filter(Boolean);
      await api.saveNameCleanup({ countryPrefixes: ctryChk.checked, prefixes });
      await store.reloadCatalogData();
      showToast("Name cleanup updated", "ok");
    };
    cleanCard.append(ctryRow, prefIn, saveCleanBtn);

    // Hidden Channels Manager
    const hiddenCard = el("div", "setting-card");
    const hiddenHeader = el("div", "setting-row");
    const hiddenTitle = el("strong", undefined, "Hidden Channels");
    const hiddenBtns = el("div", "transport-controls");
    const toggleHiddenBtn = el("button", "btn-glass", hiddenExpanded ? "Hide List" : "Manage Hidden");
    const unhideAllBtn = el("button", "btn-glass", "Unhide All");
    hiddenBtns.append(toggleHiddenBtn, unhideAllBtn);
    hiddenHeader.append(hiddenTitle, hiddenBtns);
    hiddenCard.appendChild(hiddenHeader);

    const hiddenListEl = el("div");
    hiddenListEl.style.maxHeight = "160px";
    hiddenListEl.style.overflowY = "auto";
    hiddenListEl.style.display = hiddenExpanded ? "flex" : "none";
    hiddenListEl.style.flexDirection = "column";
    hiddenListEl.style.gap = "4px";

    const loadHidden = async () => {
      const items: ChannelItem[] = await api.listHiddenChannels();
      hiddenTitle.textContent = `Hidden Channels (${items.length})`;
      clear(hiddenListEl);
      if (!items.length) {
        hiddenListEl.appendChild(el("p", "panel-subtitle", "No individually hidden channels."));
        return;
      }
      for (const ch of items) {
        const row = el("div", "setting-row");
        row.appendChild(el("span", undefined, `${ch.displayName} (${ch.groupTitle})`));
        const unhideBtn = el("button", "btn-glass", "Unhide");
        unhideBtn.onclick = async () => {
          store.patchChannelEdit(ch.channelRef, { isHidden: false });
          await api.saveChannelEdit({ channelRef: ch.channelRef, isHidden: false });
          void loadHidden();
          showToast(`Unhid ${ch.displayName}`, "ok");
        };
        row.appendChild(unhideBtn);
        hiddenListEl.appendChild(row);
      }
    };
    void loadHidden();

    toggleHiddenBtn.onclick = () => {
      hiddenExpanded = !hiddenExpanded;
      hiddenListEl.style.display = hiddenExpanded ? "flex" : "none";
      toggleHiddenBtn.textContent = hiddenExpanded ? "Hide List" : "Manage Hidden";
    };

    unhideAllBtn.onclick = async () => {
      const count = await api.unhideAllChannelsAndGroups();
      store.updateUiPrefs({ activeGroupPreset: "all" });
      await store.reloadCatalogData();
      showToast(`Unhid ${count} hidden channel(s) and all groups`, "ok");
    };
    hiddenCard.appendChild(hiddenListEl);

    // Reminders Manager
    const remCard = el("div", "setting-card");
    remCard.appendChild(el("strong", undefined, `Program Reminders (${s.reminders.length})`));
    if (!s.reminders.length) {
      remCard.appendChild(el("p", "panel-subtitle", "No program reminders scheduled."));
    } else {
      for (const r of s.reminders) {
        const row = el("div", "setting-row");
        const remTitle = el("span");
        remTitle.append(document.createTextNode(`${r.title} · ${r.channelName} (${formatTime(r.startUtcMs)})`));
        if (r.fired) {
          const firedBadge = el("span", "search-badge", "(Fired)");
          firedBadge.style.marginLeft = "8px";
          remTitle.appendChild(firedBadge);
        }
        row.appendChild(remTitle);
        const rmBtn = el("button", "btn-danger", "Remove");
        rmBtn.onclick = async () => {
          store.removeReminder(r.id);
          await api.deleteReminder(r.id);
          showToast("Reminder removed", "info");
        };
        row.appendChild(rmBtn);
        remCard.appendChild(row);
      }
    }

    // DVR Recordings Manager
    const recCard = el("div", "setting-card");
    const recHeader = el("div", "setting-row");
    recHeader.appendChild(el("strong", undefined, `DVR Recordings (${s.recordings.length})`));
    const refreshRecBtn = el("button", "btn-glass", "↻ Refresh");
    refreshRecBtn.onclick = async () => {
      try {
        const recs = await api.listRecordings();
        store.set({ recordings: recs });
      } catch (err) {
        showToast(`Failed to refresh recordings: ${err}`, "error");
      }
    };
    recHeader.appendChild(refreshRecBtn);
    recCard.appendChild(recHeader);

    if (!s.recordings.length) {
      recCard.appendChild(el("p", "panel-subtitle", "No DVR recordings yet."));
    } else {
      for (const rec of s.recordings) {
        const row = el("div", "setting-row");
        row.style.flexWrap = "wrap";
        row.style.gap = "8px";

        const info = el("div");
        info.style.display = "flex";
        info.style.alignItems = "center";
        info.style.gap = "8px";
        info.style.flexWrap = "wrap";
        const sizeMb = (rec.bytesWritten / (1024 * 1024)).toFixed(1);
        if (rec.state === "recording") {
          // Size and time recorded, updated once a second in place (P4-06).
          const live = el("span", undefined, "");
          live.dataset.recProgress = rec.id;
          const p = latestRecordingProgress(rec.id);
          live.textContent = p ? recordingProgressText(p) : `● REC · ${sizeMb} MB`;
          info.append(el("span", undefined, `${rec.title} · ${rec.channelName}`), live);
        } else {
          info.append(el("span", undefined, `${rec.title} · ${rec.channelName} (${sizeMb} MB)`));
        }
        info.append(el("span", "search-badge", rec.state));
        if (rec.repeatRule !== "once") info.append(el("span", "search-badge", `↻ ${rec.repeatRule}`));
        if (rec.state === "scheduled") {
          info.append(el("span", "panel-subtitle", `${formatTime(rec.startUtcMs)}–${formatTime(rec.stopUtcMs)}`));
        }

        const actions = el("div", "transport-controls");
        const playBtn = el("button", "btn-glass", "▶ Play");
        playBtn.onclick = async () => {
          const ch = store.get().channels.find((c) => c.id === rec.channelId);
          if (ch?.isLocked) {
            const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, {
              channelId: ch.id,
            });
            if (!ok) return;
          }
          try {
            await api.playRecording(rec.id);
            store.set({ activeView: "live", drawerOpen: false });
          } catch (err) {
            showToast(`Play failed: ${err}`, "error");
          }
        };

        const stopBtn = el("button", "btn-glass", "⏹ Stop");
        stopBtn.disabled = rec.state !== "recording" && rec.state !== "scheduled";
        stopBtn.onclick = async () => {
          try {
            await api.stopRecording(rec.id);
            const recs = await api.listRecordings();
            store.set({ recordings: recs });
            showToast("Recording stopped", "info");
          } catch (err) {
            showToast(`Stop failed: ${err}`, "error");
          }
        };

        const delBtn = el("button", "btn-danger", "🗑 Delete");
        delBtn.onclick = async () => {
          try {
            await api.deleteRecording(rec.id);
            store.removeRecording(rec.id);
            showToast("Recording deleted", "info");
          } catch (err) {
            showToast(`Delete failed: ${err}`, "error");
          }
        };

        actions.append(playBtn, stopBtn, delBtn);
        row.append(info, actions);
        if (rec.state === "scheduled" || rec.state === "recording") row.append(recordingRulesEditor(rec));
        recCard.appendChild(row);
      }
    }

    // Remote Edit & Universal Backup v2
    const toolsCard = el("div", "setting-card");
    toolsCard.appendChild(el("strong", undefined, "Remote Edit & Universal Backup v2"));
    const row = el("div", "transport-controls");
    row.style.flexWrap = "wrap";

    const remoteBtn = el("button", "btn-primary", "📱 Edit from Phone / PC");
    remoteBtn.onclick = () => openRemoteEditModal(render);

    const expBtn = el("button", "btn-glass", "Export Backup v2");
    expBtn.onclick = async () => {
      try {
        const json = await api.exportBackupV2Json();
        if (!(await api.exportFile("backup", "echostream-backup-v2.json", json))) return;
        showToast("Backup v2 exported (no passwords included)", "ok");
      } catch (err) {
        showToast(`Export failed: ${err}`, "error");
      }
    };

    const impBtn = el("button", "btn-glass", "Import Backup v2");
    impBtn.onclick = async () => {
      const fileInput = document.createElement("input");
      fileInput.type = "file";
      fileInput.accept = ".json,application/json";
      fileInput.onchange = async () => {
        const file = fileInput.files?.[0];
        if (!file) return;
        const text = await file.text();
        const count = await api.importBackupV2Json(text);
        await store.reloadCatalogData();
        showToast(`Restored ${count} item(s) from backup`, "ok");
      };
      fileInput.click();
    };

    row.append(remoteBtn, expBtn, impBtn);
    toolsCard.appendChild(row);

    body.append(syncCard, catCard, cleanCard, hiddenCard, remCard, recCard, toolsCard);
  };

  const renderShortcutsTab = () => {
    const kb = { ...store.get().keybindings };
    const card = el("div", "setting-card");
    card.appendChild(el("p", "panel-subtitle", "Click any key button and press a new key to rebind."));

    for (const def of SHORTCUT_DEFS) {
      const row = el("div", "setting-row");
      row.appendChild(el("span", undefined, def.label));
      const btn = el("button", "btn-glass", formatKeyCode(kb[def.action]));
      btn.style.minWidth = "100px";
      btn.onclick = () => {
        cancelActiveRebind();
        const origLabel = formatKeyCode(kb[def.action]);
        btn.textContent = "Press key... (Esc to cancel)";

        const cleanup = () => {
          window.removeEventListener("keydown", onKey, true);
          window.removeEventListener("blur", cancelActiveRebind);
          btn.removeEventListener("blur", cancelActiveRebind);
          if (btn.isConnected) {
            btn.textContent = origLabel;
          }
        };

        const onKey = async (e: KeyboardEvent) => {
          if (!btn.isConnected || !store.get().drawerOpen) {
            cancelActiveRebind();
            return;
          }
          if (
            e.code === "ShiftLeft" ||
            e.code === "ShiftRight" ||
            e.code === "ControlLeft" ||
            e.code === "ControlRight" ||
            e.code === "AltLeft" ||
            e.code === "AltRight" ||
            e.code === "MetaLeft" ||
            e.code === "MetaRight"
          ) {
            return;
          }
          e.preventDefault();
          e.stopImmediatePropagation();
          cancelActiveRebind();
          if (e.code === "Escape") {
            showToast("Shortcut rebind cancelled", "info");
            return;
          }
          kb[def.action] = e.code;
          store.set({ keybindings: kb });
          await api.saveKeybindings(kb);
          render();
          showToast(`Bound ${def.label} → ${formatKeyCode(e.code)}`, "ok");
        };

        activeRebindCleanup = cleanup;
        window.addEventListener("keydown", onKey, true);
        window.addEventListener("blur", cancelActiveRebind);
        btn.addEventListener("blur", cancelActiveRebind);
      };
      row.appendChild(btn);
      card.appendChild(row);
    }

    const resetBtn = el("button", "btn-danger", "Reset All Shortcuts to Default");
    resetBtn.onclick = async () => {
      const defs = defaultKeybindings();
      store.set({ keybindings: defs });
      await api.saveKeybindings(defs);
      render();
      showToast("Shortcuts reset to defaults", "info");
    };

    const refCard = el("div", "setting-card");
    refCard.append(
      el("strong", undefined, "Built-In Key & Mouse Reference"),
      el("div", "ch-sub", "0–9: Direct channel number entry"),
      el("div", "ch-sub", "1–4 (in Multi-View): Switch active audio tile"),
      el("div", "ch-sub", "F11 / Double-Click Live TV: Toggle fullscreen"),
      el("div", "ch-sub", "Mouse Wheel (on Live TV): Adjust volume (0–150%)"),
      el("div", "ch-sub", "Single-Click Live TV: Toggle HUD visibility")
    );

    body.append(card, resetBtn, refCard);
  };

  const renderDisplayTab = () => {
    const d = { ...store.get().display };
    const card = el("div", "setting-card");

    const saveDisplay = async (patch: Partial<typeof d>) => {
      const next = { ...store.get().display, ...patch };
      store.set({ display: next });
      try {
        await api.saveDisplaySettings(next);
      } catch (err) {
        showToast(`Failed to save display setting: ${err}`, "error");
      }
    };

    const scaleRow = el("div", "setting-row");
    scaleRow.appendChild(el("span", undefined, `Text Scale (${Math.round(d.textScale * 100)}%)`));
    const scaleIn = el("input") as HTMLInputElement;
    scaleIn.type = "range";
    scaleIn.min = "0.9";
    scaleIn.max = "1.35";
    scaleIn.step = "0.05";
    scaleIn.value = String(d.textScale);
    scaleIn.onchange = () => void saveDisplay({ textScale: Number(scaleIn.value) });
    scaleRow.appendChild(scaleIn);
    card.appendChild(scaleRow);

    const hudRow = el("div", "setting-row");
    hudRow.appendChild(el("span", undefined, "HUD Auto-Hide Timeout"));
    const hudSel = el("select", "input-field") as HTMLSelectElement;
    hudSel.style.width = "160px";
    for (const [val, label] of [
      [3, "3 seconds"],
      [5, "5 seconds"],
      [8, "8 seconds"],
      [12, "12 seconds"],
      [0, "Never"],
    ] as [number, string][]) {
      const opt = el("option", undefined, label) as HTMLOptionElement;
      opt.value = String(val);
      if (val === d.hudTimeoutSec) opt.selected = true;
      hudSel.appendChild(opt);
    }
    hudSel.onchange = () => void saveDisplay({ hudTimeoutSec: Number(hudSel.value) });
    hudRow.appendChild(hudSel);
    card.appendChild(hudRow);

    const hcRow = el("label", "setting-row");
    hcRow.appendChild(el("span", undefined, "High Contrast Mode"));
    const hcChk = el("input") as HTMLInputElement;
    hcChk.type = "checkbox";
    hcChk.checked = d.highContrast;
    hcChk.onchange = () => void saveDisplay({ highContrast: hcChk.checked });
    hcRow.appendChild(hcChk);
    card.appendChild(hcRow);

    const szRow = el("label", "setting-row");
    szRow.appendChild(el("span", undefined, "5% TV Overscan Safe-Zone Grid"));
    const szChk = el("input") as HTMLInputElement;
    szChk.type = "checkbox";
    szChk.checked = d.safeZoneOverlay;
    szChk.onchange = () => void saveDisplay({ safeZoneOverlay: szChk.checked });
    szRow.appendChild(szChk);
    card.appendChild(szRow);

    // Parental PIN Card
    const pinCard = el("div", "setting-card");
    const pinHeader = el("div", "setting-row");
    pinHeader.appendChild(el("strong", undefined, "Parental PIN Lock (6 Digits)"));
    const pinStatusText = el("span", "panel-subtitle", "Checking...");
    pinHeader.appendChild(pinStatusText);
    pinCard.appendChild(pinHeader);

    void api.getParentalStatus().then((st) => {
      pinStatusText.textContent = st.isSet
        ? st.remainingLockoutSec > 0
          ? `Set (Locked for ${st.remainingLockoutSec}s)`
          : "PIN Active"
        : "Not Set";
    });

    const handleLockToggle = async (
      chk: HTMLInputElement,
      key: "parentalLockSettings" | "parentalLockVod"
    ) => {
      const nextChecked = chk.checked;
      const status = await api.getParentalStatus();
      if (!status.isSet) {
        if (nextChecked) {
          chk.checked = false;
          showToast("Set a 6-digit Parental PIN first.", "warn");
        }
        return;
      }
      const ok = await promptParentalPin("Confirm Parental PIN to change lock settings.", {
        scope: "lock_toggle",
        forcePrompt: !nextChecked,
      });
      if (!ok) {
        chk.checked = !nextChecked;
        return;
      }
      await saveDisplay({ [key]: nextChecked });
    };

    const lockSettingsRow = el("label", "setting-row");
    lockSettingsRow.appendChild(el("span", undefined, "Lock Settings Behind PIN"));
    const lockSettingsChk = el("input") as HTMLInputElement;
    lockSettingsChk.type = "checkbox";
    lockSettingsChk.checked = d.parentalLockSettings;
    lockSettingsChk.onchange = () => void handleLockToggle(lockSettingsChk, "parentalLockSettings");
    lockSettingsRow.appendChild(lockSettingsChk);

    const lockVodRow = el("label", "setting-row");
    lockVodRow.appendChild(el("span", undefined, "Lock On-Demand (VOD) Behind PIN"));
    const lockVodChk = el("input") as HTMLInputElement;
    lockVodChk.type = "checkbox";
    lockVodChk.checked = d.parentalLockVod;
    lockVodChk.onchange = () => void handleLockToggle(lockVodChk, "parentalLockVod");
    lockVodRow.appendChild(lockVodChk);

    const pinRow = el("div", "transport-controls");
    pinRow.style.flexWrap = "wrap";
    const setPinBtn = el("button", "btn-primary", "Set / Change PIN");
    setPinBtn.onclick = async () => {
      const status = await api.getParentalStatus();
      let cur: string | undefined;
      if (status.isSet) {
        const enteredCur = await promptPinEntryModal({
          title: "Verify Current PIN",
          description: "Enter your current Parental PIN before setting a new one.",
          allowLegacyLength: true,
        });
        if (!enteredCur) return;
        const ver = await api.verifyParentalPin(enteredCur);
        if (!ver.ok) {
          showToast(
            ver.lockedOut
              ? `Locked for ${ver.remainingLockoutSec}s.`
              : `Incorrect PIN (${ver.remainingTries} tries left).`,
            "error"
          );
          return;
        }
        cur = enteredCur;
      }

      const next = await promptPinEntryModal({
        title: status.isSet ? "Set New Parental PIN" : "Create Parental PIN",
        description: "Enter a new 6-digit numeric PIN.",
      });
      if (!next) return;

      const confirmNext = await promptPinEntryModal({
        title: "Confirm New Parental PIN",
        description: "Re-enter your new 6-digit PIN to confirm.",
      });
      if (!confirmNext) return;
      if (next !== confirmNext) {
        showToast("PINs do not match. Please try again.", "error");
        return;
      }

      try {
        await api.setParentalPin(next, confirmNext, cur);
        showToast("Parental PIN updated", "ok");
        render();
      } catch (err) {
        showToast(String(err), "error");
      }
    };

    const clearPinBtn = el("button", "btn-danger", "Remove PIN");
    clearPinBtn.onclick = async () => {
      const status = await api.getParentalStatus();
      if (!status.isSet) {
        showToast("No Parental PIN is currently set", "info");
        return;
      }
      const cur = await promptPinEntryModal({
        title: "Remove Parental PIN",
        description: "Enter your current Parental PIN to remove it.",
        allowLegacyLength: true,
      });
      if (!cur) return;
      try {
        await api.clearParentalPin(cur);
        await store.reloadCatalogData();
        showToast("Parental PIN removed", "info");
        render();
      } catch (err) {
        showToast(String(err), "error");
      }
    };

    const relockBtn = el("button", "btn-glass", "🔒 Re-Lock Session");
    relockBtn.onclick = async () => {
      try {
        await api.lockParentalSession();
        showToast("Parental session re-locked", "info");
      } catch (err) {
        showToast(String(err), "error");
      }
    };

    pinRow.append(setPinBtn, clearPinBtn, relockBtn);
    pinCard.append(lockSettingsRow, lockVodRow, pinRow);

    body.append(card, pinCard);
  };

  const renderAboutTab = () => {
    const brandCard = el("div", "setting-card");
    brandCard.style.alignItems = "center";
    brandCard.style.textAlign = "center";

    const logo = el("img") as HTMLImageElement;
    logo.src = logoHorizontal;
    logo.alt = "EchoStreamTV";
    logo.style.maxWidth = "260px";
    logo.style.height = "auto";
    logo.style.marginBottom = "4px";

    brandCard.append(
      logo,
      el("strong", undefined, `EchoStreamTV for Windows · v${__APP_VERSION__}`),
      el("p", "panel-subtitle", "Native Tauri v2 + libmpv Hardware IPTV & On-Demand Player"),
      el("p", "ch-sub", "Licensed under the Apache License, Version 2.0")
    );

    const statsCard = el("div", "setting-card");
    statsCard.appendChild(el("strong", undefined, "Catalog & Storage Diagnostics"));
    const statsBody = el("div");
    statsBody.style.display = "flex";
    statsBody.style.flexDirection = "column";
    statsBody.style.gap = "6px";
    statsBody.appendChild(el("p", "panel-subtitle", "Loading catalog statistics..."));
    statsCard.appendChild(statsBody);

    void Promise.all([api.getCatalogStats(), api.getPlaybackLogPath().catch(() => "")])
      .then(([st, logPath]: [CatalogStats, string]) => {
        clear(statsBody);
        const rows: [string, string][] = [
          ["Configured Sources", String(st.sourceCount)],
          ["Channel Groups", String(st.groupCount)],
          ["Live Channels", String(st.channelCount)],
          ["Hidden Channels", String(st.hiddenChannelCount)],
          ["VOD Movies", String(st.vodMovieCount)],
          ["VOD Series", String(st.vodSeriesCount)],
          ["EPG Programs", String(st.epgProgramCount)],
          ["Data Directory", st.dataDir],
          ["Playback Log", logPath || "—"],
        ];
        for (const [k, v] of rows) {
          const r = el("div", "setting-row");
          r.appendChild(el("span", "panel-subtitle", k));
          const valEl = el("span", undefined, v);
          valEl.style.fontSize = "12px";
          valEl.style.wordBreak = "break-all";
          valEl.style.textAlign = "right";
          r.appendChild(valEl);
          statsBody.appendChild(r);
        }
      })
      .catch((err) => {
        clear(statsBody);
        statsBody.appendChild(el("p", "panel-subtitle", `Failed to load stats: ${err}`));
      });

    const diagActions = el("div", "transport-controls");
    diagActions.style.flexWrap = "wrap";
    const copyDiagBtn = el("button", "btn-glass", "📋 Copy Diagnostics");
    copyDiagBtn.onclick = () => void copyDiagnostics();
    const exportDiagBtn = el("button", "btn-glass", "💾 Export Diagnostics");
    exportDiagBtn.onclick = () => void exportDiagnostics();
    diagActions.append(copyDiagBtn, exportDiagBtn);

    const creditCard = el("div", "setting-card");
    creditCard.append(
      el("strong", undefined, "Movie & Series Details"),
      el("p", "panel-subtitle", `Optional details and images from TMDB (themoviedb.org). ${TMDB_ATTRIBUTION}`),
    );

    body.append(brandCard, statsCard, diagActions, creditCard);
  };

  // A category toggle from this drawer changes only what its rows already show (P3-05).
  const TOGGLE_KEYS: ReadonlySet<string> = new Set(["groups", "channels", "channelsPartial", "uiPrefs", "selectedGroupId"]);
  // The store keys each tab shows (P3-14).
  const TAB_KEYS: Record<SettingsTab, ReadonlySet<string>> = {
    account: new Set(["sources"]),
    playback: new Set(["playback", "display", "sleepTimerEndMs"]),
    guide: new Set(["channels", "display", "groups", "nameCleanup", "recordings", "reminders", "uiPrefs"]),
    shortcuts: new Set(["keybindings"]),
    display: new Set(["display"]),
    about: new Set(),
  };
  store.subscribe((s, changed) => {
    if (changed.has("drawerOpen") || changed.has("settingsTab")) {
      render();
      return;
    }
    if (!s.drawerOpen) return;
    if (ownCategoryToggles > 0 && [...changed].every((k) => TOGGLE_KEYS.has(k))) return;
    const shown = TAB_KEYS[s.settingsTab];
    if (![...changed].some((k) => shown.has(k))) return;
    refreshTab();
  }, [
    "drawerOpen",
    "settingsTab",
    "sources",
    "groups",
    "channels",
    "reminders",
    "recordings",
    "playback",
    "display",
    "nameCleanup",
    "keybindings",
    "uiPrefs",
    "sleepTimerEndMs",
  ]);
  return drawer;
}
