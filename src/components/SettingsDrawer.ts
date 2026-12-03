import { save } from "@tauri-apps/plugin-dialog";
import { api } from "../api/tauri";
import { defaultKeybindings, formatKeyCode, SHORTCUT_DEFS } from "../state/shortcuts";
import { SettingsTab, store } from "../state/store";
import { clear, el, showToast } from "../utils/dom";
import { openAddAccountModal, openEditSourceModal } from "./AccountModal";
import { promptParentalPin } from "./PinModal";
import { openRemoteEditModal } from "./RemoteEditModal";

export function createSettingsDrawer(): HTMLElement {
  const drawer = el("aside", "settings-drawer glass-panel hidden");

  const header = el("div", "panel-header");
  const titleWrap = el("div");
  titleWrap.append(
    el("h2", "panel-title", "Settings"),
    el("p", "panel-subtitle", "Accounts, hardware playback, guide tools, shortcuts & safety")
  );
  const closeBtn = el("button", "btn-glass", "✕ Close");
  closeBtn.onclick = () => store.set({ drawerOpen: false });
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
  ];

  const render = () => {
    const s = store.get();
    drawer.classList.toggle("hidden", !s.drawerOpen);
    if (!s.drawerOpen) return;

    clear(tabsRow);
    for (const [id, label] of TABS) {
      const b = el("button", s.settingsTab === id ? "chip active" : "chip", label);
      b.onclick = () => store.set({ settingsTab: id });
      tabsRow.appendChild(b);
    }

    clear(body);
    if (s.settingsTab === "account") renderAccountsTab();
    else if (s.settingsTab === "playback") renderPlaybackTab();
    else if (s.settingsTab === "guide") renderGuideTab();
    else if (s.settingsTab === "shortcuts") renderShortcutsTab();
    else renderDisplayTab();
  };

  const renderAccountsTab = () => {
    const s = store.get();
    const topActions = el("div", "transport-controls");
    const addXc = el("button", "btn-primary", "+ Add Xtream");
    addXc.onclick = () => openAddAccountModal("xtream", render);
    const addM3u = el("button", "btn-glass", "+ Add M3U");
    addM3u.onclick = () => openAddAccountModal("m3u", render);
    const addQr = el("button", "btn-glass", "📱 Link via Phone QR");
    addQr.onclick = () => openAddAccountModal("qr", render);
    topActions.append(addXc, addM3u, addQr);
    body.appendChild(topActions);

    if (!s.sources.length) {
      body.appendChild(el("p", "panel-subtitle", "No accounts configured yet."));
      return;
    }

    for (const src of s.sources) {
      const card = el("div", "setting-card");
      const top = el("div", "setting-row");
      const left = el("div");
      left.append(
        el("strong", undefined, `${src.name} ${src.isPrimary ? "(Primary)" : ""}`),
        el(
          "div",
          "ch-sub",
          `${src.sourceType.toUpperCase()} · ${src.displayHost} · ${src.channelCount} channels`
        )
      );
      const activeChk = el("input") as HTMLInputElement;
      activeChk.type = "checkbox";
      activeChk.checked = src.isActive;
      activeChk.title = "Enable / Disable Source";
      activeChk.onchange = async () => {
        await api.toggleSourceActive(src.id, activeChk.checked);
        await store.reloadCatalogData();
      };
      top.append(left, activeChk);

      const btns = el("div", "transport-controls");
      btns.style.flexWrap = "wrap";

      const refreshBtn = el("button", "btn-glass", "↻ Refresh");
      refreshBtn.onclick = async () => {
        refreshBtn.disabled = true;
        refreshBtn.textContent = "Syncing...";
        try {
          await api.refreshSourceCatalog(src.id);
          await store.reloadCatalogData();
          showToast(`Refreshed ${src.name}`, "ok");
        } catch (err) {
          showToast(`Refresh failed: ${err}`, "error");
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
        if (!window.confirm(`Remove source "${src.name}"?`)) return;
        await api.deleteSource(src.id);
        await store.reloadCatalogData();
      };

      btns.append(refreshBtn, editBtn, primaryBtn, delBtn);
      card.append(top, btns);
      body.appendChild(card);
    }
  };

  const renderPlaybackTab = () => {
    const p = { ...store.get().playback };
    const card = el("div", "setting-card");

    const addSelect = (label: string, val: string, opts: [string, string][], onChange: (v: string) => void) => {
      const row = el("div", "setting-row");
      row.appendChild(el("span", undefined, label));
      const sel = el("select", "input-field") as HTMLSelectElement;
      sel.style.width = "200px";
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
      const row = el("div", "setting-row");
      row.appendChild(el("span", undefined, label));
      const chk = el("input") as HTMLInputElement;
      chk.type = "checkbox";
      chk.checked = checked;
      chk.onchange = () => onChange(chk.checked);
      row.appendChild(chk);
      card.appendChild(row);
    };

    const save = async (next: typeof p) => {
      store.set({ playback: next });
      await api.savePlaybackSettings(next);
      showToast("Playback setting saved", "ok");
    };

    addSelect(
      "Hardware Video Decode",
      p.hwdec,
      [
        ["auto-safe", "Auto Safe (D3D11VA)"],
        ["d3d11va", "D3D11VA Native"],
        ["dxva2", "DXVA2"],
        ["no", "Software (CPU)"],
      ],
      (v) => void save({ ...p, hwdec: v })
    );

    addSelect(
      "Default Stream Format",
      p.defaultFormat,
      [
        ["ts", "MPEG-TS (.ts)"],
        ["m3u8", "HLS (.m3u8)"],
      ],
      (v) => void save({ ...p, defaultFormat: v })
    );

    addSelect(
      "Deinterlacing",
      p.deinterlace,
      [
        ["auto", "Auto"],
        ["yes", "Always On"],
        ["no", "Off"],
      ],
      (v) => void save({ ...p, deinterlace: v })
    );

    addToggle("WASAPI Exclusive Audio Mode", p.audioExclusive, (v) => void save({ ...p, audioExclusive: v }));
    addToggle("AC-3 / E-AC-3 / DTS Bitstream Passthrough", p.audioPassthrough, (v) => void save({ ...p, audioPassthrough: v }));
    addToggle("1.5s Single-Connection Slot Release", p.singleConnectionRelease, (v) => void save({ ...p, singleConnectionRelease: v }));
    addToggle("Stop Stream When Minimized", p.pauseOnMinimize, (v) => void save({ ...p, pauseOnMinimize: v }));

    const delayRow = el("div", "setting-row");
    delayRow.appendChild(el("span", undefined, `Audio Delay (${p.audioDelayMs} ms)`));
    const delayIn = el("input") as HTMLInputElement;
    delayIn.type = "range";
    delayIn.min = "-1000";
    delayIn.max = "1000";
    delayIn.step = "50";
    delayIn.value = String(p.audioDelayMs);
    delayIn.onchange = () => void save({ ...p, audioDelayMs: Number(delayIn.value) });
    delayRow.appendChild(delayIn);
    card.appendChild(delayRow);

    const logsBtn = el("button", "btn-glass", "View Scrubbed Diagnostic Logs");
    const logBox = el("pre", "setting-card");
    logBox.style.maxHeight = "160px";
    logBox.style.overflowY = "auto";
    logBox.style.fontSize = "11px";
    logBox.classList.add("hidden");
    logsBtn.onclick = async () => {
      const lines = await api.getPlayerLogs();
      logBox.textContent = lines.length ? lines.join("\n") : "No logs recorded yet.";
      logBox.classList.toggle("hidden");
    };

    body.append(card, logsBtn, logBox);
  };

  const renderGuideTab = () => {
    const s = store.get();

    // Category Quick Presets
    const catCard = el("div", "setting-card");
    catCard.appendChild(el("strong", undefined, "Category Visibility Presets"));
    const presetRow = el("div", "chip-row");
    const presets: [string, string][] = [
      ["all", "All"],
      ["us", "US Only"],
      ["us_sports", "US Sports"],
      ["us_movies", "US Movies"],
      ["us_ppv", "US PPV"],
      ["none", "None"],
    ];
    for (const [id, label] of presets) {
      const b = el("button", "chip", label);
      b.onclick = async () => {
        await api.applyGroupPreset(id);
        await store.reloadCatalogData();
        showToast(`Applied "${label}" category filter`, "ok");
      };
      presetRow.appendChild(b);
    }
    catCard.appendChild(presetRow);

    // Individual group toggles (first 60)
    const grpScroll = el("div");
    grpScroll.style.maxHeight = "170px";
    grpScroll.style.overflowY = "auto";
    grpScroll.style.display = "flex";
    grpScroll.style.flexDirection = "column";
    grpScroll.style.gap = "4px";
    for (const g of s.groups.slice(0, 80)) {
      const row = el("label", "setting-row");
      row.appendChild(el("span", undefined, `${g.name} (${g.channelCount})`));
      const chk = el("input") as HTMLInputElement;
      chk.type = "checkbox";
      chk.checked = !g.isHidden;
      chk.onchange = async () => {
        await api.setGroupHidden(g.id, !chk.checked);
        await store.reloadCatalogData();
      };
      row.appendChild(chk);
      grpScroll.appendChild(row);
    }
    catCard.appendChild(grpScroll);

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

    // Remote Edit & Universal Backup v2
    const toolsCard = el("div", "setting-card");
    toolsCard.appendChild(el("strong", undefined, "Remote Edit & Universal Backup v2"));
    const row = el("div", "transport-controls");
    row.style.flexWrap = "wrap";

    const remoteBtn = el("button", "btn-primary", "📱 Edit from Phone / PC");
    remoteBtn.onclick = () => openRemoteEditModal(render);

    const expBtn = el("button", "btn-glass", "Export Backup v2");
    expBtn.onclick = async () => {
      const path = await save({
        defaultPath: "echostream-backup-v2.json",
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (!path) return;
      const json = await api.exportBackupV2Json();
      // Save via Tauri fs or download anchor fallback
      const blob = new Blob([json], { type: "application/json" });
      const a = document.createElement("a");
      a.href = URL.createObjectURL(blob);
      a.download = "echostream-backup-v2.json";
      a.click();
      showToast("Backup v2 exported (no passwords included)", "ok");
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
      void open; // keep import clean
    };

    row.append(remoteBtn, expBtn, impBtn);
    toolsCard.appendChild(row);

    body.append(catCard, cleanCard, toolsCard);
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
        btn.textContent = "Press key...";
        const onKey = async (e: KeyboardEvent) => {
          e.preventDefault();
          e.stopPropagation();
          window.removeEventListener("keydown", onKey, true);
          kb[def.action] = e.code;
          store.set({ keybindings: kb });
          await api.saveKeybindings(kb);
          render();
          showToast(`Bound ${def.label} → ${formatKeyCode(e.code)}`, "ok");
        };
        window.addEventListener("keydown", onKey, true);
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
    body.append(card, resetBtn);
  };

  const renderDisplayTab = () => {
    const d = { ...store.get().display };
    const card = el("div", "setting-card");

    const save = async (next: typeof d) => {
      store.set({ display: next });
      await api.saveDisplaySettings(next);
    };

    const scaleRow = el("div", "setting-row");
    scaleRow.appendChild(el("span", undefined, `Text Scale (${Math.round(d.textScale * 100)}%)`));
    const scaleIn = el("input") as HTMLInputElement;
    scaleIn.type = "range";
    scaleIn.min = "0.9";
    scaleIn.max = "1.35";
    scaleIn.step = "0.05";
    scaleIn.value = String(d.textScale);
    scaleIn.onchange = () => void save({ ...d, textScale: Number(scaleIn.value) });
    scaleRow.appendChild(scaleIn);
    card.appendChild(scaleRow);

    const hcRow = el("label", "setting-row");
    hcRow.appendChild(el("span", undefined, "High Contrast Mode"));
    const hcChk = el("input") as HTMLInputElement;
    hcChk.type = "checkbox";
    hcChk.checked = d.highContrast;
    hcChk.onchange = () => void save({ ...d, highContrast: hcChk.checked });
    hcRow.appendChild(hcChk);
    card.appendChild(hcRow);

    const szRow = el("label", "setting-row");
    szRow.appendChild(el("span", undefined, "5% TV Overscan Safe-Zone Grid"));
    const szChk = el("input") as HTMLInputElement;
    szChk.type = "checkbox";
    szChk.checked = d.safeZoneOverlay;
    szChk.onchange = () => void save({ ...d, safeZoneOverlay: szChk.checked });
    szRow.appendChild(szChk);
    card.appendChild(szRow);

    // Parental PIN Card
    const pinCard = el("div", "setting-card");
    pinCard.appendChild(el("strong", undefined, "Parental PIN Lock (6 Digits)"));
    const pinRow = el("div", "transport-controls");
    const setPinBtn = el("button", "btn-primary", "Set / Change PIN");
    setPinBtn.onclick = async () => {
      const ok = await promptParentalPin("Verify current PIN before changing.");
      if (!ok) return;
      const next = window.prompt("Enter new 6-digit numeric PIN:");
      if (!next) return;
      try {
        const status = await api.getParentalStatus();
        let cur: string | undefined;
        if (status.isSet) {
          cur = window.prompt("Re-enter current PIN to confirm:") ?? undefined;
        }
        await api.setParentalPin(next.trim(), cur);
        showToast("Parental PIN updated", "ok");
      } catch (err) {
        showToast(String(err), "error");
      }
    };
    const clearPinBtn = el("button", "btn-danger", "Remove PIN");
    clearPinBtn.onclick = async () => {
      const cur = window.prompt("Enter current 6-digit PIN to remove:");
      if (!cur) return;
      try {
        await api.clearParentalPin(cur.trim());
        showToast("Parental PIN removed", "info");
      } catch (err) {
        showToast(String(err), "error");
      }
    };
    pinRow.append(setPinBtn, clearPinBtn);
    pinCard.appendChild(pinRow);

    body.append(card, pinCard);
  };

  store.subscribe(render);
  return drawer;
}
