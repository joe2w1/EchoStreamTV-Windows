import { isPermissionGranted, requestPermission, sendNotification } from "@tauri-apps/plugin-notification";
import { api } from "./api/tauri";
import { createBottomBanner } from "./components/BottomBanner";
import { createEpgGrid } from "./components/EpgGrid";
import { createLeftRail } from "./components/LeftRail";
import { createMultiView } from "./components/MultiView";
import { promptParentalPin } from "./components/PinModal";
import { createQuickGuide } from "./components/QuickGuide";
import { createSearchView } from "./components/SearchView";
import { createSettingsDrawer } from "./components/SettingsDrawer";
import { createSetupWizard } from "./components/SetupWizard";
import { createTitleBar } from "./components/TitleBar";
import { createTopHud } from "./components/TopHud";
import { store } from "./state/store";
import type { ChannelItem } from "./types";
import { clear, el, showToast } from "./utils/dom";

async function boot(): Promise<void> {
  const root = document.getElementById("app")!;
  clear(root);

  const isSetup = await api.isInstallerSetupMode();
  store.set({ installerSetupMode: isSetup });

  let hudTimer: number | null = null;
  const wakeHud = () => {
    store.set({ hudVisible: true });
    if (hudTimer !== null) window.clearTimeout(hudTimer);
    const timeoutSec = store.get().display.hudTimeoutSec || 5;
    hudTimer = window.setTimeout(() => {
      if (store.get().activeView === "live" && !store.get().drawerOpen && store.get().modalStack.length === 0) {
        store.set({ hudVisible: false });
      }
    }, timeoutSec * 1000);
  };

  const toggleFullscreen = async () => {
    const win = api.win();
    const cur = await win.isFullscreen();
    await win.setFullscreen(!cur);
    store.set({ fullscreen: !cur });
    await api.syncVideoBounds();
    wakeHud();
  };

  const titleBar = createTitleBar(() => void toggleFullscreen());
  root.appendChild(titleBar);

  if (isSetup) {
    root.appendChild(createSetupWizard(true, () => {}));
    const toast = el("div", "toast glass-pill hidden");
    toast.id = "toast";
    root.appendChild(toast);
    return;
  }

  const tuneChannel = async (channelId: string) => {
    const ch = store.get().channels.find((c) => c.id === channelId);
    if (!ch) return;
    if (ch.isLocked) {
      const ok = await promptParentalPin(`"${ch.displayName}" is locked.`);
      if (!ok) return;
    }
    const prev = store.get().currentChannelId;
    store.set({
      currentChannelId: ch.id,
      prevChannelId: prev && prev !== ch.id ? prev : store.get().prevChannelId,
      activeView: "live",
      drawerOpen: false,
    });
    try {
      await api.playChannel(ch.id);
      wakeHud();
    } catch (err) {
      showToast(`Playback error: ${err}`, "error");
    }
  };

  const shell = el("div", "app-shell");
  const topHud = createTopHud(() => void toggleFullscreen());
  const leftRail = createLeftRail();
  const stage = el("main", "overlay-stage");

  const quickGuide = createQuickGuide(
    (id) => void tuneChannel(id),
    (tileIdx, ch: ChannelItem) => {
      store.set({ activeView: "multiview", drawerOpen: false });
      void multiview.assignTile(tileIdx, ch);
    }
  );
  const epgGrid = createEpgGrid((id) => void tuneChannel(id));
  const multiview = createMultiView((id) => void tuneChannel(id));
  const vodView = createVodViewSafe();
  const searchView = createSearchView((id) => void tuneChannel(id));

  stage.append(quickGuide, epgGrid, multiview.element, vodView, searchView);

  const bottomBanner = createBottomBanner((id) => void tuneChannel(id));
  shell.append(topHud, leftRail, stage, bottomBanner);

  const settingsDrawer = createSettingsDrawer();

  const safeZone = el("div", "safe-zone-overlay hidden");
  safeZone.appendChild(el("div", "safe-zone-frame"));

  const osdNum = el("div", "osd-number glass-pill hidden");
  const toast = el("div", "toast glass-pill hidden");
  toast.id = "toast";

  root.append(shell, settingsDrawer, safeZone, osdNum, toast);

  store.subscribe((s) => {
    quickGuide.classList.toggle("hidden", s.activeView !== "quick-guide");
    epgGrid.classList.toggle("hidden", s.activeView !== "epg");
    multiview.element.classList.toggle("hidden", s.activeView !== "multiview");
    vodView.classList.toggle("hidden", s.activeView !== "vod");
    searchView.classList.toggle("hidden", s.activeView !== "search");
    safeZone.classList.toggle("hidden", !s.display.safeZoneOverlay);
  });

  // Subscribe to native libmpv telemetry
  await api.onTelemetry((tel) => {
    store.set({ telemetry: tel });
  });

  await store.reloadCatalogData();

  if (store.get().sources.length === 0) {
    root.appendChild(
      createSetupWizard(false, () => {
        store.set({ activeView: "quick-guide" });
      })
    );
  }

  // Mouse & Touch ergonomics on Live TV background
  let lastTapAt = 0;
  document.addEventListener("pointermove", () => {
    if (store.get().activeView === "live") wakeHud();
  });

  document.addEventListener("click", (e) => {
    if (store.get().activeView !== "live" || store.get().drawerOpen || store.get().modalStack.length > 0) return;
    if ((e.target as HTMLElement).closest(".left-rail, .top-hud, .bottom-banner, .titlebar")) return;
    const now = Date.now();
    if (now - lastTapAt < 300) {
      void toggleFullscreen();
      lastTapAt = 0;
    } else {
      lastTapAt = now;
      if (store.get().hudVisible) store.set({ hudVisible: false });
      else wakeHud();
    }
  });

  document.addEventListener(
    "wheel",
    (e) => {
      if (store.get().activeView !== "live" || store.get().drawerOpen) return;
      if ((e.target as HTMLElement).closest(".left-rail, .top-hud, .bottom-banner")) return;
      const curVol = store.get().telemetry.volume;
      const next = Math.max(0, Math.min(150, curVol + (e.deltaY < 0 ? 5 : -5)));
      void api.setVolume(next);
      wakeHud();
    },
    { passive: true }
  );

  // Keyboard shortcuts + multi-digit channel entry
  let digitBuf = "";
  let digitTimer: number | null = null;
  const commitDigits = () => {
    osdNum.classList.add("hidden");
    const num = Number(digitBuf);
    digitBuf = "";
    if (!Number.isFinite(num) || num <= 0) return;
    const ch = store.get().channels.find((c) => c.channelNumber === num);
    if (ch) void tuneChannel(ch.id);
    else showToast(`Channel ${num} not found`, "warn");
  };

  window.addEventListener("keydown", (e) => {
    const tag = (e.target as HTMLElement)?.tagName;
    if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
      if (e.key === "Escape") (e.target as HTMLElement).blur();
      return;
    }

    const s = store.get();
    const kb = s.keybindings;

    // Multi-View quick audio tile keys 1-4
    if (s.activeView === "multiview" && ["Digit1", "Digit2", "Digit3", "Digit4"].includes(e.code)) {
      e.preventDefault();
      void multiview.setAudioTile(Number(e.code.replace("Digit", "")) - 1);
      return;
    }

    // Channel number entry 0-9
    if (/^Digit[0-9]$/.test(e.code) && !e.ctrlKey && !e.altKey) {
      e.preventDefault();
      digitBuf += e.code.replace("Digit", "");
      osdNum.textContent = digitBuf;
      osdNum.classList.remove("hidden");
      if (digitTimer !== null) window.clearTimeout(digitTimer);
      digitTimer = window.setTimeout(commitDigits, 1500);
      return;
    }

    if (e.code === "F11" || e.code === kb.fullscreen) {
      e.preventDefault();
      void toggleFullscreen();
    } else if (e.code === kb.playPause) {
      e.preventDefault();
      void api.togglePause();
      wakeHud();
    } else if (e.code === kb.mute) {
      e.preventDefault();
      void api.toggleMute();
      wakeHud();
    } else if (e.code === kb.quickGuide) {
      e.preventDefault();
      store.set({ activeView: s.activeView === "quick-guide" ? "live" : "quick-guide", drawerOpen: false });
    } else if (e.code === kb.fullEpg) {
      e.preventDefault();
      store.set({ activeView: s.activeView === "epg" ? "live" : "epg", drawerOpen: false });
    } else if (e.code === kb.multiview) {
      e.preventDefault();
      store.set({ activeView: s.activeView === "multiview" ? "live" : "multiview", drawerOpen: false });
    } else if (e.code === kb.vod) {
      e.preventDefault();
      store.set({ activeView: s.activeView === "vod" ? "live" : "vod", drawerOpen: false });
    } else if (e.code === kb.search) {
      e.preventDefault();
      store.set({ activeView: "search", drawerOpen: false });
    } else if (e.code === kb.settings) {
      e.preventDefault();
      store.set({ drawerOpen: !s.drawerOpen });
    } else if (e.code === kb.lastChannel) {
      e.preventDefault();
      if (s.prevChannelId) void tuneChannel(s.prevChannelId);
    } else if (e.code === kb.channelUp || e.code === kb.channelDown) {
      e.preventDefault();
      const visible = s.channels.filter((c) => !c.isHidden);
      if (!visible.length) return;
      const idx = visible.findIndex((c) => c.id === s.currentChannelId);
      const delta = e.code === kb.channelUp ? -1 : 1;
      const next = visible[(idx + delta + visible.length) % visible.length];
      if (next) void tuneChannel(next.id);
    } else if (e.code === kb.volumeUp || e.code === kb.volumeDown) {
      e.preventDefault();
      const next = Math.max(0, Math.min(150, s.telemetry.volume + (e.code === kb.volumeUp ? 5 : -5)));
      void api.setVolume(next);
      wakeHud();
    } else if (e.code === kb.favorite && s.currentChannelId) {
      e.preventDefault();
      const ch = s.channels.find((c) => c.id === s.currentChannelId);
      if (ch) {
        void api.saveChannelEdit({ channelRef: ch.channelRef, isFavorite: !ch.isFavorite }).then(() => store.reloadCatalogData());
      }
    } else if (e.code === kb.safeZone) {
      e.preventDefault();
      const next = { ...s.display, safeZoneOverlay: !s.display.safeZoneOverlay };
      store.set({ display: next });
      void api.saveDisplaySettings(next);
    } else if (e.code === kb.back) {
      e.preventDefault();
      if (s.drawerOpen) store.set({ drawerOpen: false });
      else if (s.activeView !== "live") store.set({ activeView: "live" });
      else if (s.fullscreen) void toggleFullscreen();
    }
  });

  // Reminder scheduler (every 15s)
  window.setInterval(async () => {
    const now = Date.now();
    for (const r of store.get().reminders) {
      if (!r.fired && r.startUtcMs <= now && r.stopUtcMs > now) {
        r.fired = true;
        showToast(`🔔 Starting now: ${r.title} (${r.channelName})`, "ok");
        try {
          let granted = await isPermissionGranted();
          if (!granted) {
            const p = await requestPermission();
            granted = p === "granted";
          }
          if (granted) {
            sendNotification({
              title: `EchoStreamTV: ${r.title}`,
              body: `Starting now on ${r.channelName}`,
            });
          }
        } catch {
          // ignore notification permission errors
        }
      }
    }
  }, 15_000);
}

import { createVodView } from "./components/VodView";
function createVodViewSafe(): HTMLElement {
  return createVodView();
}

void boot();
