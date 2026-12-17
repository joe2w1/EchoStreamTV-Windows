import { isPermissionGranted, requestPermission, sendNotification } from "@tauri-apps/plugin-notification";
import { api } from "./api/tauri";
import { openAccountExpiryModal, openVaultKeyModal } from "./components/AccountModal";
import { createBottomBanner } from "./components/BottomBanner";
import { createEpgGrid } from "./components/EpgGrid";
import { createLeftRail } from "./components/LeftRail";
import { createMultiView } from "./components/MultiView";
import { promptParentalPin } from "./components/PinModal";
import { createQuickGuide } from "./components/QuickGuide";
import { createSearchView } from "./components/SearchView";
import { createSettingsDrawer } from "./components/SettingsDrawer";
import { startRecordingProgress } from "./state/recordingProgress";
import { createSetupWizard } from "./components/SetupWizard";
import { waitForStartup } from "./components/StartupScreen";
import { createTitleBar } from "./components/TitleBar";
import { createTopHud } from "./components/TopHud";
import { createVodView } from "./components/VodView";
import { store } from "./state/store";
import { vodContinuity } from "./state/vodContinuity";
import type { ChannelItem, ReminderItem, VodTitle } from "./types";
import { dayNumber, earliestExpiringSource } from "./utils/accountExpiry";
import { clear, el, formatDurationSec, showToast } from "./utils/dom";
import { errorMessage } from "./utils/scrub";
import { installDialogA11y } from "./utils/focusTrap";
import { startJobTracking } from "./state/jobs";
import { loadEpgMappings } from "./state/epgMappings";
import { guideChanged } from "./state/guideChanges";
import { refreshExternalPlayers } from "./state/externalPlayer";
import { initDownloads } from "./state/downloads";
import { createDownloadsView } from "./components/DownloadsView";
import { navigateToView, openSettingsDrawer, toggleSettingsDrawer } from "./state/navigation";

async function boot(): Promise<void> {
  installDialogA11y();
  const root = document.getElementById("app")!;
  // P3-17: the splash stays over the page until the settings are loaded (the start-up screen of
  // a library upgrade, the setup wizard or a boot error take its place).
  const splash = root.querySelector<HTMLElement>(".boot-splash");
  clear(root);
  if (splash) {
    splash.classList.add("boot-splash-overlay");
    document.body.appendChild(splash);
  }

  let lastInteractionAt = Date.now();
  let hudTimer: number | null = null;
  const wakeHud = () => {
    lastInteractionAt = Date.now();
    if (!store.get().hudVisible) store.set({ hudVisible: true });
    if (hudTimer !== null) window.clearTimeout(hudTimer);
    const rawTimeout = store.get().display.hudTimeoutSec;
    if (rawTimeout === 0) return;
    const timeoutSec = rawTimeout > 0 ? rawTimeout : 5;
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

  // P3-19: fullscreen can also change outside the app (a system shortcut, a display change):
  // re-read it after each burst of resize events so the store, the body class and the buttons
  // follow the window.
  let fsCheck: number | null = null;
  void api.win().onResized(() => {
    if (fsCheck !== null) window.clearTimeout(fsCheck);
    fsCheck = window.setTimeout(() => {
      fsCheck = null;
      void api
        .win()
        .isFullscreen()
        .then((fullscreen) => {
          if (fullscreen === store.get().fullscreen) return;
          store.set({ fullscreen });
          return api.syncVideoBounds();
        })
        .catch(() => {});
    }, 150);
  });

  // P2-24: after an upgrade the database may still be migrating; only the title bar and the
  // start-up screen show until it is open.
  await waitForStartup(root);

  const isSetup = await api.isInstallerSetupMode();
  store.set({ installerSetupMode: isSetup });

  if (isSetup) {
    removeBootSplash();
    root.appendChild(createSetupWizard(true, () => {}));
    const toast = el("div", "toast glass-pill hidden");
    toast.id = "toast";
    root.appendChild(toast);
    return;
  }

  await store.hydrateSettingsAndPrefs();
  removeBootSplash();

  const tuneChannel = async (channelId: string) => {
    const ch = store.getChannelById(channelId);
    if (!ch) return;
    if (ch.isLocked) {
      const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
      if (!ok) return;
    }
    void vodContinuity.flushAndClear();
    const prev = store.get().currentChannelId;
    store.set({
      currentChannelId: ch.id,
      prevChannelId: prev && prev !== ch.id ? prev : store.get().prevChannelId,
      activeView: "live",
      drawerOpen: false,
    });
    store.recordRecentChannel(ch.id);
    try {
      await api.playChannel(ch.id);
      wakeHud();
    } catch (err) {
      showToast(`Playback error: ${err}`, "error");
    }
  };

  const returnToLiveTv = async () => {
    while (store.closeTopModal()) {}
    const wasVod = vodContinuity.isActive();
    if (wasVod) {
      await vodContinuity.flushAndClear();
    }
    const cur = store.get();
    store.set({ activeView: "live", drawerOpen: false });
    const needsLiveTune =
      wasVod || cur.telemetry.state === "idle" || cur.telemetry.channelId === null;
    if (needsLiveTune && cur.currentChannelId) {
      await tuneChannel(cur.currentChannelId);
    } else {
      wakeHud();
    }
  };

  const stopVodAndReturnToDetail = async () => {
    const info = await vodContinuity.stopAndReturnToDetail();
    // Back from VOD playback to its detail page: VOD was already unlocked.
    store.set({ activeView: "vod", drawerOpen: false });
    if (info) {
      vodView.openItem(info.sourceId, info.item);
    }
  };

  const shell = el("div", "app-shell");
  const topHud = createTopHud(() => void toggleFullscreen());
  const leftRail = createLeftRail(() => void returnToLiveTv());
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
  const vodView = createVodView();
  const downloadsView = createDownloadsView();
  const searchView = createSearchView(
    (id) => void tuneChannel(id),
    (groupId) => store.set({ selectedGroupId: groupId, activeView: "quick-guide", drawerOpen: false }),
    async (sourceId, item: VodTitle) => {
      if (!(await navigateToView("vod"))) return;
      vodView.openItem(sourceId, item);
    },
    async (chId, title, startMs, stopMs) => {
      const ch = store.getChannelById(chId);
      if (ch?.isLocked) {
        const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
        if (!ok) return;
      }
      void api
        .playCatchup(chId, title, startMs, stopMs)
        .then(() => store.set({ activeView: "live", drawerOpen: false }))
        .catch((err) => showToast(`Catch-up error: ${err}`, "error"));
    }
  );

  stage.append(quickGuide, epgGrid, multiview.element, vodView.element, searchView, downloadsView);

  const bottomBanner = createBottomBanner(
    (id) => void tuneChannel(id),
    () => void stopVodAndReturnToDetail()
  );
  shell.append(topHud, leftRail, stage, bottomBanner);

  const settingsDrawer = createSettingsDrawer();

  const safeZone = el("div", "safe-zone-overlay hidden");
  safeZone.appendChild(el("div", "safe-zone-frame"));

  const osdNum = el("div", "osd-number glass-pill hidden");
  const toast = el("div", "toast glass-pill hidden");
  toast.id = "toast";

  root.append(shell, settingsDrawer, safeZone, osdNum, toast);
  vodContinuity.init(root);
  window.addEventListener("beforeunload", () => {
    void vodContinuity.flushAndClear();
  });

  // P3-15: the parental PIN for VOD and Settings is asked for before the store changes
  // (state/navigation.ts), not by reverting the change here after other views have reacted.
  const syncViewPanels = (s: ReturnType<typeof store.get>) => {
    quickGuide.classList.toggle("hidden", s.activeView !== "quick-guide");
    epgGrid.classList.toggle("hidden", s.activeView !== "epg");
    multiview.element.classList.toggle("hidden", s.activeView !== "multiview");
    vodView.element.classList.toggle("hidden", s.activeView !== "vod");
    searchView.classList.toggle("hidden", s.activeView !== "search");
    downloadsView.classList.toggle("hidden", s.activeView !== "downloads");
    safeZone.classList.toggle("hidden", !s.display.safeZoneOverlay);
  };
  store.subscribe(syncViewPanels, ["activeView", "drawerOpen", "display"]);
  // Once now: the panels start shown, and since P3-18 nothing at boot re-sets these keys (the
  // boot catalogue load used to re-set the settings, which ran this the first time).
  syncViewPanels(store.get());

  const guideMatchesReady = loadEpgMappings();
  // Subscribe to native libmpv telemetry
  await api.onTelemetry((tel) => {
    store.set({ telemetry: tel });
  });
  // A background guide or VOD sync that failed kept the previous data (P1-01).
  await api.onSyncProblem((message) => showToast(message, "error"));
  // P4-21: a movie's server said it doesn't have it; the player moved to another source's copy.
  await api.onVodSourceFallback((ev) => {
    vodContinuity.switchMovieSource(ev.toSourceId, ev.toVodId);
    const name = (id: string) => store.get().sources.find((s) => s.id === id)?.name || "another source";
    showToast(`${name(ev.fromSourceId)} doesn't have this movie (HTTP ${ev.httpStatus}). Playing it from ${name(ev.toSourceId)}.`, "warn");
  });
  // P4-10: which external players exist, and what a closed one saved.
  void refreshExternalPlayers();
  void initDownloads();
  await api.onExternalPlayerEnded((ev) => {
    if (ev.saved) {
      const where = ev.finished ? "marked as watched" : `saved at ${formatDurationSec(ev.positionSec)}`;
      showToast(`${ev.player} closed: ${ev.title} ${where}`, "ok");
    }
  });
  // Job progress for the Settings drawer's status rows (P2-12).
  void startJobTracking();
  // Running recordings' size and time, and their starts and ends (P4-06).
  void startRecordingProgress();

  const maybeWarnAccountExpiry = () => {
    const expiring = earliestExpiringSource(store.get().sources);
    if (!expiring) return;
    const todayKey = String(dayNumber(Date.now()));
    try {
      if (localStorage.getItem("echostream_expiry_warn_day") === todayKey) return;
      localStorage.setItem("echostream_expiry_warn_day", todayKey);
    } catch {
      // ignore localStorage errors
    }
    openAccountExpiryModal(expiring, () => void openSettingsDrawer("account"));
  };

  // Guide channels matched by hand (P4-12): the guide views ask for them first.
  await guideMatchesReady;
  await store.reloadCatalogData({ firstWindow: true, includeSettings: false });
  // Launch time (P2-21): the backend closes its `perf.launch` span once the list has painted.
  requestAnimationFrame(() => requestAnimationFrame(() => void api.perfLaunchReady().catch(() => {})));
  maybeWarnAccountExpiry();

  // An unreadable database key is reported, never replaced silently (P1-22).
  api
    .getVaultStatus()
    .then((reason) => {
      if (!reason) return;
      openVaultKeyModal(reason, async () => {
        await api.resetUnreadableVaultKey();
        for (const src of store.get().sources) {
          try {
            await api.refreshSourceCatalog(src.id);
          } catch (err) {
            showToast(`Refresh failed for ${src.name}: ${err}`, "error");
          }
        }
        await store.reloadCatalogData();
        showToast("New key created and sources refreshed", "ok");
      });
    })
    .catch(() => {});

  // The backend refreshes stale sources on its own schedule (P2-06); the renderer reloads when
  // a commit is announced. Updates arriving together are merged, and one already covered by a
  // reload that started after it (a manual refresh reloads itself) is skipped.
  {
    let pending = new Set<string>();
    let firstAt = 0;
    let timer = 0;
    const apply = async () => {
      timer = 0;
      const kinds = pending;
      const since = firstAt;
      pending = new Set();
      // A catalogue reload does not reach the guide views' programmes (P4-12).
      if (kinds.has("guide")) guideChanged();
      if (store.lastCatalogReloadAt >= since) return;
      if (kinds.has("channels")) {
        await store.reloadCatalogData();
        maybeWarnAccountExpiry();
      } else {
        store.set({ sources: await api.listSources() });
      }
    };
    void api.onCatalogUpdated((ev) => {
      if (!pending.size) firstAt = Date.now();
      ev.kinds.forEach((k) => pending.add(k));
      if (!timer) timer = window.setTimeout(() => void apply().catch(() => {}), 750);
    });
  }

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
    lastInteractionAt = Date.now();
    if (store.get().activeView === "live") wakeHud();
  });

  document.addEventListener("click", (e) => {
    lastInteractionAt = Date.now();
    const s = store.get();
    if (s.activeView !== "live" || s.drawerOpen || store.hasActiveModal()) return;
    if (
      (e.target as HTMLElement).closest(
        ".left-rail, .top-hud, .bottom-banner, .titlebar, .modal-backdrop, .context-menu, .settings-drawer"
      )
    )
      return;
    const now = Date.now();
    if (now - lastTapAt < 300) {
      void toggleFullscreen();
      lastTapAt = 0;
    } else {
      lastTapAt = now;
      if (s.hudVisible) store.set({ hudVisible: false });
      else wakeHud();
    }
  });

  document.addEventListener(
    "wheel",
    (e) => {
      const s = store.get();
      if (s.activeView !== "live" || s.drawerOpen || store.hasActiveModal()) return;
      if (document.querySelector(".modal-backdrop, .context-menu")) return;
      if (
        (e.target as HTMLElement).closest(
          ".left-rail, .top-hud, .bottom-banner, .titlebar, .modal-backdrop, .context-menu, .settings-drawer"
        )
      )
        return;
      const curVol = s.telemetry.volume;
      const next = Math.max(0, Math.min(150, curVol + (e.deltaY < 0 ? 5 : -5)));
      void api.setVolume(next);
      wakeHud();
    },
    { passive: true }
  );

  // Keyboard shortcuts + multi-digit channel entry
  const MAX_DIGITS = 5;
  const COMMIT_DELAY_MS = 1800;
  let digitBuf = "";
  let digitTimer: number | null = null;
  const clearDigitTimer = () => {
    if (digitTimer !== null) {
      window.clearTimeout(digitTimer);
      digitTimer = null;
    }
  };
  const cancelDigits = () => {
    clearDigitTimer();
    digitBuf = "";
    osdNum.classList.add("hidden");
  };
  store.subscribe((s) => {
    if (s.drawerOpen || s.modalStack.length > 0) {
      cancelDigits();
    }
  }, ["modalStack", "drawerOpen"]);
  const commitDigits = () => {
    clearDigitTimer();
    osdNum.classList.add("hidden");
    const num = Number(digitBuf);
    digitBuf = "";
    if (!Number.isFinite(num) || num <= 0) return;

    const s = store.get();
    const preferSource = store.getChannelById(s.currentChannelId)?.sourceId ?? null;
    const pickMatch = (list: ChannelItem[]): ChannelItem | undefined => {
      const matches = list.filter((c) => c.channelNumber === num);
      if (!matches.length) return undefined;
      if (preferSource) {
        const sameSource = matches.find((c) => c.sourceId === preferSource);
        if (sameSource) return sameSource;
      }
      return matches[0];
    };
    const shown = s.channels.filter((c) => !c.isHidden);
    const hidden = s.channels.filter((c) => c.isHidden);
    const ch = pickMatch(shown) ?? pickMatch(hidden);
    if (ch) void tuneChannel(ch.id);
    else showToast(`Channel ${num} not found`, "warn");
  };

  window.addEventListener("keydown", (e) => {
    lastInteractionAt = Date.now();
    const targetEl = e.target as HTMLElement | null;
    const tag = targetEl?.tagName;
    const isFormControl =
      tag === "INPUT" ||
      tag === "TEXTAREA" ||
      tag === "SELECT" ||
      Boolean(targetEl?.isContentEditable);
    const modalOpen =
      store.hasActiveModal() ||
      Boolean(document.querySelector(".modal-backdrop, .context-menu"));

    const s = store.get();
    const kb = s.keybindings;

    if (e.key === "Escape" || e.code === "Escape") {
      if (digitBuf.length > 0) {
        e.preventDefault();
        cancelDigits();
        return;
      }
      if (store.hasActiveModal()) {
        e.preventDefault();
        if (isFormControl) targetEl?.blur();
        store.closeTopModal();
        return;
      }
      if (isFormControl) {
        e.preventDefault();
        targetEl?.blur();
        return;
      }
      if (s.drawerOpen) {
        e.preventDefault();
        store.set({ drawerOpen: false });
        return;
      }
      if (s.activeView !== "live") {
        e.preventDefault();
        store.set({ activeView: "live" });
        return;
      }
      if (vodContinuity.isActive()) {
        e.preventDefault();
        void stopVodAndReturnToDetail();
        return;
      }
      if (s.fullscreen) {
        e.preventDefault();
        void toggleFullscreen();
        return;
      }
      return;
    }

    if (isFormControl) return;
    if (modalOpen) return;
    // P3-21: the shortcuts are single keys; with Ctrl, Alt or the Windows key held they belong to
    // the system or WebView2 (Ctrl+F, Ctrl+W, Alt+F4…), so the app does nothing. Shift is allowed.
    if (e.ctrlKey || e.altKey || e.metaKey) return;

    if (s.drawerOpen) {
      if (e.code === kb.back || e.code === kb.settings) {
        e.preventDefault();
        store.set({ drawerOpen: false });
      }
      return;
    }

    // Multi-View quick audio tile keys 1-9 (top row + numpad)
    const mvMatch = /^(?:Digit|Numpad)([1-9])$/.exec(e.code);
    if (s.activeView === "multiview" && mvMatch) {
      e.preventDefault();
      void multiview.setAudioTile(Number(mvMatch[1]) - 1);
      return;
    }

    // Active numeric channel entry controls
    if (digitBuf.length > 0) {
      if (e.code === "Enter" || e.code === "NumpadEnter") {
        e.preventDefault();
        commitDigits();
        return;
      }
      if (e.code === "Backspace") {
        e.preventDefault();
        digitBuf = digitBuf.slice(0, -1);
        if (digitBuf.length === 0) {
          cancelDigits();
        } else {
          osdNum.textContent = digitBuf;
          clearDigitTimer();
          digitTimer = window.setTimeout(commitDigits, COMMIT_DELAY_MS);
        }
        return;
      }
      if (e.code === "Escape") {
        e.preventDefault();
        cancelDigits();
        return;
      }
    }

    // Channel number entry 0-9 (top row + numpad)
    const digitMatch = /^(?:Digit|Numpad)([0-9])$/.exec(e.code);
    if (digitMatch) {
      e.preventDefault();
      const next = (digitBuf + digitMatch[1]).replace(/^0+(?=\d)/, "");
      if (next.length > MAX_DIGITS) return;
      digitBuf = next;
      osdNum.textContent = digitBuf;
      osdNum.classList.remove("hidden");
      clearDigitTimer();
      digitTimer = window.setTimeout(commitDigits, COMMIT_DELAY_MS);
      return;
    }

    if (e.code === "F11" || e.code === kb.fullscreen) {
      e.preventDefault();
      void toggleFullscreen();
    } else if (e.code === kb.playPause) {
      e.preventDefault();
      void api.togglePause().catch((err) => showToast(String(err).replace(/^Invalid input: /, ""), "warn"));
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
      void navigateToView(s.activeView === "vod" ? "live" : "vod");
    } else if (e.code === kb.search) {
      e.preventDefault();
      store.set({ activeView: "search", drawerOpen: false });
    } else if (e.code === kb.settings) {
      e.preventDefault();
      toggleSettingsDrawer();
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
      const ch = store.getChannelById(s.currentChannelId);
      if (ch) {
        const nextFav = !ch.isFavorite;
        store.patchChannelEdit(ch.channelRef, { isFavorite: nextFav });
        void api.saveChannelEdit({ channelRef: ch.channelRef, isFavorite: nextFav });
      }
    } else if (e.code === kb.stopVod && s.activeView === "live" && vodContinuity.isActive()) {
      e.preventDefault();
      void stopVodAndReturnToDetail();
      return;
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

  const stopAllPlayback = async () => {
    try {
      await api.stopPlayback();
      await api.stopMultiview();
    } catch {
      // ignore stop errors
    }
  };

  const openReminderCountdownModal = (r: ReminderItem) => {
    const modalId = `reminder-${r.id}`;
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(420px, 92vw)";

    const TOTAL_SEC = 15;
    let remainingSec = TOTAL_SEC;
    let timerId: number | null = null;

    card.appendChild(el("h3", "panel-title", `🔔 Starting Now: ${r.title}`));
    card.appendChild(el("p", "panel-subtitle", r.channelName));
    const countdownLabel = el("p", "panel-subtitle", `Auto-tuning in ${remainingSec}s...`);

    const bar = el("div", "countdown-modal-bar");
    const fill = el("div", "countdown-modal-fill");
    bar.appendChild(fill);

    const row = el("div", "transport-controls");
    row.style.justifyContent = "flex-end";
    const dismissBtn = el("button", "btn-glass", "Dismiss");
    const tuneBtn = el("button", "btn-primary", "▶ Tune Now");

    const close = () => {
      if (timerId !== null) {
        window.clearInterval(timerId);
        timerId = null;
      }
      backdrop.remove();
      store.popModal(modalId);
    };

    dismissBtn.onclick = () => close();
    tuneBtn.onclick = () => {
      close();
      void tuneChannel(r.channelId);
    };

    row.append(dismissBtn, tuneBtn);
    card.append(countdownLabel, bar, row);
    backdrop.appendChild(card);
    store.pushModal(modalId, close);
    document.body.appendChild(backdrop);

    timerId = window.setInterval(() => {
      remainingSec -= 1;
      if (remainingSec <= 0) {
        close();
        void tuneChannel(r.channelId);
        return;
      }
      countdownLabel.textContent = `Auto-tuning in ${remainingSec}s...`;
      fill.style.transform = `scaleX(${remainingSec / TOTAL_SEC})`;
    }, 1000);
  };

  let activeWarningModal: { reason: "sleep" | "inactivity"; close: () => void } | null = null;
  const openStopWarningModal = (reason: "sleep" | "inactivity", initialSec = 60) => {
    if (activeWarningModal) return;
    const modalId = `stop-warning-${reason}`;
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(440px, 92vw)";

    const totalSec = Math.max(1, initialSec);
    let remainingSec = totalSec;
    let timerId: number | null = null;

    const titleText = reason === "sleep" ? "⏱ Sleep Timer Ending" : "💤 Inactivity Timeout";
    const descText =
      reason === "sleep"
        ? "Playback will stop soon unless you extend the sleep timer."
        : "No recent activity detected. Playback will stop soon.";

    card.appendChild(el("h3", "panel-title", titleText));
    card.appendChild(el("p", "panel-subtitle", descText));
    const countdownLabel = el("p", "panel-subtitle", `Stopping playback in ${remainingSec}s...`);

    const bar = el("div", "countdown-modal-bar");
    const fill = el("div", "countdown-modal-fill");
    bar.appendChild(fill);

    const row = el("div", "transport-controls");
    row.style.justifyContent = "flex-end";
    const stopNowBtn = el("button", "btn-danger", "Stop Playback Now");
    const keepBtn = el("button", "btn-primary", "Keep Watching (+30m)");

    const close = () => {
      if (timerId !== null) {
        window.clearInterval(timerId);
        timerId = null;
      }
      if (activeWarningModal?.reason === reason) {
        activeWarningModal = null;
      }
      backdrop.remove();
      store.popModal(modalId);
    };

    activeWarningModal = { reason, close };

    const handleExpireOrStop = async () => {
      close();
      if (reason === "sleep") {
        store.set({ sleepTimerEndMs: null });
      }
      lastInteractionAt = Date.now();
      await stopAllPlayback();
      showToast(
        reason === "sleep" ? "Sleep timer expired — playback stopped" : "Stopped playback due to inactivity",
        "info"
      );
    };

    stopNowBtn.onclick = () => void handleExpireOrStop();
    keepBtn.onclick = () => {
      close();
      lastInteractionAt = Date.now();
      if (reason === "sleep") {
        store.set({ sleepTimerEndMs: Date.now() + 30 * 60_000 });
        showToast("Sleep timer extended by 30 minutes", "ok");
      } else {
        showToast("Playback kept active", "ok");
      }
    };

    row.append(stopNowBtn, keepBtn);
    card.append(countdownLabel, bar, row);
    backdrop.appendChild(card);
    store.pushModal(modalId, close);
    document.body.appendChild(backdrop);

    timerId = window.setInterval(() => {
      if (reason === "sleep") {
        const endMs = store.get().sleepTimerEndMs;
        if (endMs === null) {
          close();
          return;
        }
        remainingSec = Math.max(0, Math.ceil((endMs - Date.now()) / 1000));
      } else {
        remainingSec -= 1;
      }
      if (remainingSec <= 0) {
        void handleExpireOrStop();
        return;
      }
      countdownLabel.textContent = `Stopping playback in ${remainingSec}s...`;
      fill.style.transform = `scaleX(${Math.min(1, remainingSec / totalSec)})`;
    }, 1000);
  };

  // Reminder, Sleep Timer, Inactivity & Auto-Refresh scheduler (every 1s; auto-refresh throttled to 15s)
  window.setInterval(async () => {
    const now = Date.now();
    const cur = store.get();

    if (cur.sleepTimerEndMs !== null) {
      const remainingMs = cur.sleepTimerEndMs - now;
      if (remainingMs <= 0 && !activeWarningModal) {
        store.set({ sleepTimerEndMs: null });
        await stopAllPlayback();
        showToast("Sleep timer expired — playback stopped", "info");
      } else if (remainingMs > 0 && remainingMs <= 60_000 && !activeWarningModal) {
        openStopWarningModal("sleep", Math.ceil(remainingMs / 1000));
      }
    }

    const inactivityMin = cur.display.inactivityTimeoutMin;
    const isPlayingOrMv = cur.telemetry.state !== "idle" || cur.activeView === "multiview";
    if (
      inactivityMin > 0 &&
      isPlayingOrMv &&
      !activeWarningModal &&
      now - lastInteractionAt >= inactivityMin * 60_000
    ) {
      openStopWarningModal("inactivity", 60);
    }

    for (const r of cur.reminders) {
      if (!r.fired && r.startUtcMs <= now && r.stopUtcMs > now) {
        store.markReminderFiredLocal(r.id);
        void api.markReminderFired(r.id);
        showToast(`🔔 Starting now: ${r.title} (${r.channelName})`, "ok");
        openReminderCountdownModal(r);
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

  }, 1000);
}

function removeBootSplash(): void {
  document.querySelector(".boot-splash")?.remove();
}

/**
 * Replaces the page with an error screen when start-up fails (P3-17), instead of leaving a blank
 * window. Retry reloads the page; the title bar stays so the window can still be moved and closed.
 */
function renderBootError(err: unknown): void {
  const message = errorMessage(err);
  console.error("EchoStreamTV failed to start:", message);
  removeBootSplash();
  document.body.classList.remove("starting-up");
  const root = document.getElementById("app")!;
  const titleBar = root.querySelector(".titlebar");
  clear(root);
  if (titleBar) root.appendChild(titleBar);
  const screen = el("div", "startup-screen boot-error");
  screen.setAttribute("role", "alert");
  const card = el("div", "startup-card");
  const retry = el("button", "btn-primary", "Retry") as HTMLButtonElement;
  retry.onclick = () => window.location.reload();
  card.append(
    el("h1", "startup-title", "EchoStreamTV could not start"),
    el("p", "startup-detail", message),
    el("p", "startup-note", "Try again. If this keeps happening, restart EchoStreamTV."),
    retry
  );
  screen.appendChild(card);
  root.appendChild(screen);
  window.setTimeout(() => retry.focus(), 0);
}

// Promise rejections nobody handled: logged (scrubbed) instead of vanishing (P3-17).
window.addEventListener("unhandledrejection", (e) => {
  console.error("Unhandled rejection:", errorMessage(e.reason));
});

boot().catch(renderBootError);
