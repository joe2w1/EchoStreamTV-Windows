import { api } from "../api/tauri";
import { store } from "../state/store";
import type { ChannelItem, MultiViewSlotStatusInfo, VideoRect } from "../types";
import { clear, el, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

export type MultiViewLayout = "1x2" | "2x2" | "1plus3" | "3x2" | "3x3";

export interface MultiViewController {
  element: HTMLElement;
  assignTile: (index: number, ch: ChannelItem) => Promise<void>;
  setAudioTile: (index: number) => Promise<void>;
}

const VALID_LAYOUTS: MultiViewLayout[] = ["1x2", "2x2", "1plus3", "3x2", "3x3"];

export function createMultiView(onExpandChannel: (channelId: string) => void): MultiViewController {
  const panel = el("section", "view-panel multiview-panel");

  let layout: MultiViewLayout = "2x2";
  let audioTile = 0;
  let swapSourceIndex: number | null = null;
  // P3-09: every restore takes a new number; a stop, or a newer restore, makes older ones quit.
  let restoreSeq = 0;
  let restoring: Promise<void> | null = null;
  // A stop that came while the window was minimized: restore when it is shown again.
  let pendingRestore = false;

  const tileChannels: (ChannelItem | null)[] = new Array(9).fill(null);
  const tileStatuses: MultiViewSlotStatusInfo[] = Array.from({ length: 9 }, (_, index) => ({
    index,
    channelId: null,
    status: "EMPTY",
    label: "",
    isProblem: false,
  }));
  // P3-09: true while the backend reports a video window for the tile (not EMPTY or LOCKED).
  // Only those tiles are see-through; any other tile stays opaque, so no region shows the desktop.
  const backendLive: boolean[] = new Array(9).fill(false);
  const showsVideo = (i: number) => !!tileChannels[i] && backendLive[i];

  const header = el("div", "panel-header multiview-header glass-panel");
  header.append(
    el("h2", "panel-title", "Multi-View"),
    el("p", "panel-subtitle", "Click tile or press 1–9 for audio · Double-click to expand fullscreen")
  );

  const controls = el("div", "chip-row");
  const layouts: [MultiViewLayout, string][] = [
    ["1x2", "Side-by-Side (2)"],
    ["2x2", "2×2 Grid (4)"],
    ["1plus3", "1 + 3 Focus (4)"],
    ["3x2", "3×2 Grid (6)"],
    ["3x3", "3×3 Grid (9)"],
  ];

  const grid = el("div", "multiview-grid layout-2x2");
  const tileEls: HTMLElement[] = [];
  const tileStatusHosts: HTMLElement[] = [];

  const SVG_NS = "http://www.w3.org/2000/svg";
  const backdropSvg = document.createElementNS(SVG_NS, "svg");
  backdropSvg.setAttribute("class", "multiview-backdrop");
  backdropSvg.setAttribute("aria-hidden", "true");
  const defs = document.createElementNS(SVG_NS, "defs");
  const mask = document.createElementNS(SVG_NS, "mask");
  mask.setAttribute("id", "mv-cutout-mask");
  const maskBg = document.createElementNS(SVG_NS, "rect");
  maskBg.setAttribute("width", "100%");
  maskBg.setAttribute("height", "100%");
  maskBg.setAttribute("fill", "white");
  mask.appendChild(maskBg);
  defs.appendChild(mask);
  const backdropRect = document.createElementNS(SVG_NS, "rect");
  backdropRect.setAttribute("width", "100%");
  backdropRect.setAttribute("height", "100%");
  backdropRect.setAttribute("fill", "#04070d");
  backdropRect.setAttribute("mask", "url(#mv-cutout-mask)");
  backdropSvg.append(defs, backdropRect);

  const syncBackdropCutouts = () => {
    while (mask.children.length > 1) {
      mask.lastChild?.remove();
    }
    const count = tileCountForLayout();
    for (let i = 0; i < count; i++) {
      if (!showsVideo(i) || !tileEls[i]) continue;
      const r = tileEls[i].getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) continue;
      // Unrounded CSS pixels: the backend rounds the same edges once, after scaling (P3-11).
      const hole = document.createElementNS(SVG_NS, "rect");
      hole.setAttribute("x", String(r.left));
      hole.setAttribute("y", String(r.top));
      hole.setAttribute("width", String(r.width));
      hole.setAttribute("height", String(r.height));
      hole.setAttribute("rx", "12");
      hole.setAttribute("ry", "12");
      hole.setAttribute("fill", "black");
      mask.appendChild(hole);
    }
  };

  const tileCountForLayout = (l: MultiViewLayout = layout): number => {
    switch (l) {
      case "1x2":
        return 2;
      case "2x2":
      case "1plus3":
        return 4;
      case "3x2":
        return 6;
      case "3x3":
        return 9;
    }
  };

  // P3-11: rects go to the backend in CSS pixels (DIPs), unrounded; it scales them with the
  // window's DPI each time it places the video windows.
  const cssRect = (elTile: HTMLElement): VideoRect => {
    const r = elTile.getBoundingClientRect();
    return { x: r.left, y: r.top, width: Math.max(1, r.width), height: Math.max(1, r.height) };
  };

  const computeRects = (count: number): (VideoRect | null)[] => {
    const rects: (VideoRect | null)[] = new Array(9).fill(null);
    for (let i = 0; i < count; i++) {
      rects[i] = tileChannels[i] && tileEls[i] ? cssRect(tileEls[i]) : null;
    }
    return rects;
  };

  const getTileRect = (index: number): VideoRect | null => {
    const elTile = tileEls[index];
    return elTile ? cssRect(elTile) : null;
  };

  const persistState = () => {
    const channelIds = tileChannels.map((c) => (c ? c.id : null));
    void api.saveMultiviewState(layout, channelIds, audioTile);
  };

  // P3-10: one sync per frame at most, and none when the rects have not changed. Anything that
  // sends rects another way (layout, tile, restore) clears `lastRectsKey` so the next sync sends.
  let lastRectsKey = "";
  let syncQueued = false;
  const syncNow = () => {
    if (store.get().activeView !== "multiview") return;
    syncBackdropCutouts();
    const rects = computeRects(tileCountForLayout());
    const key = JSON.stringify(rects);
    if (key === lastRectsKey) return;
    lastRectsKey = key;
    void api.updateMultiviewRects(rects);
  };
  const syncRects = () => {
    if (syncQueued) return;
    syncQueued = true;
    window.requestAnimationFrame(() => {
      syncQueued = false;
      syncNow();
    });
  };

  // The grid's own size covers window resizes; window moves are handled in the backend.
  const ro = new ResizeObserver(() => syncRects());
  ro.observe(grid);

  // P3-11: a move to a display with another scale keeps the CSS layout but changes physical
  // pixels; the backend rescales on WM_DPICHANGED, and the page resyncs once as well.
  const watchResolution = () => {
    const mq = window.matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`);
    mq.addEventListener(
      "change",
      () => {
        lastRectsKey = "";
        syncRects();
        watchResolution();
      },
      { once: true }
    );
  };
  watchResolution();

  const nextFrame = () => new Promise<void>((resolve) => window.requestAnimationFrame(() => resolve()));
  const emptyStatus = (index: number): MultiViewSlotStatusInfo => ({
    index,
    channelId: null,
    status: "EMPTY",
    label: "",
    isProblem: false,
  });

  const layoutForTiles = (needed: number): MultiViewLayout => {
    if (needed <= 2) return "1x2";
    if (needed <= 4) return layout === "1plus3" ? "1plus3" : "2x2";
    if (needed <= 6) return "3x2";
    return "3x3";
  };

  const applyLayout = (id: MultiViewLayout) => {
    layout = id;
    grid.className = `multiview-grid layout-${id}`;
    const count = tileCountForLayout(id);
    if (audioTile >= count) {
      audioTile = 0;
      void api.setMultiviewAudioTile(0);
    }
    if (swapSourceIndex !== null && swapSourceIndex >= count) {
      swapSourceIndex = null;
    }
    // P3-09: the backend clears tiles past the new count; so does the saved state.
    for (let i = count; i < 9; i++) {
      tileChannels[i] = null;
      tileStatuses[i] = emptyStatus(i);
      backendLive[i] = false;
    }
    renderTiles();
    renderLayoutButtons();
    persistState();
    window.requestAnimationFrame(() => {
      lastRectsKey = "";
      void api.setMultiviewLayout(count, computeRects(count));
    });
  };

  const renderLayoutButtons = () => {
    clear(controls);
    for (const [id, label] of layouts) {
      const b = el("button", layout === id ? "chip active" : "chip", label);
      b.onclick = () => applyLayout(id);
      controls.appendChild(b);
    }
    const stopAll = el("button", "btn-danger", "Stop All");
    stopAll.onclick = async () => {
      // Save the empty state first: the stop event restores from it (P3-09).
      resetLiveState();
      renderTiles();
      await api.saveMultiviewState(layout, new Array(9).fill(null), audioTile).catch(() => {});
      await api.stopMultiview();
    };
    controls.appendChild(stopAll);
  };

  const openTileChannelPicker = (tileIndex: number) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    const closePicker = () => {
      backdrop.remove();
      store.popModal("mv-picker");
    };
    const hdr = el("div", "panel-header");
    hdr.append(el("h3", "panel-title", `Select Channel for Tile ${tileIndex + 1}`));
    const close = el("button", "btn-glass", "✕ Close");
    close.onclick = closePicker;
    hdr.appendChild(close);

    const search = el("input", "input-field") as HTMLInputElement;
    search.placeholder = "Search channels...";
    const list = el("div");
    list.style.maxHeight = "360px";
    list.style.overflowY = "auto";
    list.style.display = "flex";
    list.style.flexDirection = "column";
    list.style.gap = "6px";

    const renderList = () => {
      clear(list);
      const q = search.value.trim().toLowerCase();
      const items = store
        .get()
        .channels.filter((c) => !c.isHidden && (!q || c.displayName.toLowerCase().includes(q)))
        .slice(0, 60);
      for (const ch of items) {
        const b = el("button", "btn-glass", `${ch.isLocked ? "🔒 " : ""}${ch.displayName} (${ch.groupTitle})`);
        b.style.textAlign = "left";
        b.onclick = async () => {
          closePicker();
          await assignTile(tileIndex, ch);
        };
        list.appendChild(b);
      }
    };

    search.oninput = renderList;
    renderList();
    card.append(hdr, search, list);
    backdrop.appendChild(card);
    backdrop.onclick = (e) => {
      if (e.target === backdrop) closePicker();
    };
    store.pushModal("mv-picker", closePicker);
    document.body.appendChild(backdrop);
  };

  const unlockLockedTile = async (index: number) => {
    const ch = tileChannels[index];
    if (!ch) return;
    const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
    if (!ok) return;
    const rect = getTileRect(index);
    if (!rect) return;
    try {
      await api.setMultiviewTile(index, rect, ch.id, true);
    } catch (err) {
      showToast(String(err), "error");
    }
  };

  const handleSwapClick = async (index: number) => {
    if (swapSourceIndex === null) {
      swapSourceIndex = index;
      renderTiles();
      return;
    }
    if (swapSourceIndex === index) {
      swapSourceIndex = null;
      renderTiles();
      return;
    }
    const a = swapSourceIndex;
    const b = index;
    swapSourceIndex = null;

    const tmpCh = tileChannels[a];
    tileChannels[a] = tileChannels[b];
    tileChannels[b] = tmpCh;

    const tmpSt = { ...tileStatuses[a], index: b };
    tileStatuses[a] = { ...tileStatuses[b], index: a };
    tileStatuses[b] = tmpSt;
    const tmpLive = backendLive[a];
    backendLive[a] = backendLive[b];
    backendLive[b] = tmpLive;

    if (audioTile === a) audioTile = b;
    else if (audioTile === b) audioTile = a;

    renderTiles();
    persistState();
    try {
      await api.swapMultiviewTiles(a, b);
      window.requestAnimationFrame(syncRects);
    } catch (err) {
      showToast(String(err), "error");
    }
  };

  const removeTile = async (index: number) => {
    tileChannels[index] = null;
    tileStatuses[index] = emptyStatus(index);
    backendLive[index] = false;
    if (swapSourceIndex === index) swapSourceIndex = null;
    renderTiles();
    persistState();
    try {
      await api.clearMultiviewTile(index);
      window.requestAnimationFrame(syncRects);
    } catch (err) {
      showToast(String(err), "error");
    }
  };

  // P3-10: a status change rewrites only the tile's status overlay; the tile, its bar and its
  // buttons stay, so a click on another tile's button is never lost to a re-render.
  const fillStatus = (i: number) => {
    const host = tileStatusHosts[i];
    const tile = tileEls[i];
    if (!host || !tile) return;
    const ch = tileChannels[i];
    const slot = tileStatuses[i];
    tile.classList.toggle("has-video", showsVideo(i));
    clear(host);
    if (slot.status === "PLAYING" && showsVideo(i)) return;
    const statusText =
      slot.status === "EMPTY" || (slot.status === "PLAYING" && !showsVideo(i))
        ? ch
          ? "Tuning..."
          : `Tile ${i + 1} · Empty`
        : slot.label || slot.status;
    const overlay = el("div", `mv-tile-status status-${slot.status.toLowerCase()}`);
    overlay.appendChild(el("span", undefined, statusText));
    if (slot.status === "LOCKED" && ch) {
      const unlockBtn = el("button", "btn-primary", "🔒 Unlock");
      unlockBtn.style.pointerEvents = "auto";
      unlockBtn.onclick = (e) => {
        e.stopPropagation();
        void unlockLockedTile(i);
      };
      overlay.appendChild(unlockBtn);
    }
    host.appendChild(overlay);
  };

  const renderTiles = () => {
    clear(grid);
    tileEls.length = 0;
    tileStatusHosts.length = 0;
    const count = tileCountForLayout();

    for (let i = 0; i < count; i++) {
      const ch = tileChannels[i];
      const classes = ["mv-tile"];
      if (i === audioTile) classes.push("audio-active");
      if (i === swapSourceIndex) classes.push("swap-source");
      const tile = el("div", classes.join(" "));
      const statusHost = el("div", "mv-tile-status-host");
      tile.appendChild(statusHost);
      tileEls.push(tile);
      tileStatusHosts.push(statusHost);
      fillStatus(i);

      const bar = el("div", "mv-tile-bar");
      bar.append(
        el("span", undefined, ch ? `${i === audioTile ? "🔊 " : "🔇 "}${ch.displayName}` : `Tile ${i + 1} (Empty)`)
      );

      const actions = el("div", "mv-tile-actions");
      const swapBtn = el("button", "btn-glass", "⇄");
      swapBtn.title = swapSourceIndex === null ? "Swap tile" : swapSourceIndex === i ? "Cancel swap" : "Swap with selected";
      swapBtn.style.padding = "4px 8px";
      swapBtn.onclick = (e) => {
        e.stopPropagation();
        void handleSwapClick(i);
      };
      actions.appendChild(swapBtn);

      if (ch) {
        const rmBtn = el("button", "btn-glass", "✕");
        rmBtn.title = "Remove channel";
        rmBtn.style.padding = "4px 8px";
        rmBtn.onclick = (e) => {
          e.stopPropagation();
          void removeTile(i);
        };
        actions.appendChild(rmBtn);
      }

      const pickBtn = el("button", "btn-glass", ch ? "Change" : "+ Pick");
      pickBtn.style.padding = "4px 10px";
      pickBtn.onclick = (e) => {
        e.stopPropagation();
        openTileChannelPicker(i);
      };
      actions.appendChild(pickBtn);
      bar.appendChild(actions);
      tile.appendChild(bar);

      tile.onclick = () => void setAudioTile(i);
      tile.ondblclick = () => {
        if (ch) onExpandChannel(ch.id);
      };

      grid.appendChild(tile);
    }
    window.requestAnimationFrame(syncBackdropCutouts);
  };

  const setAudioTile = async (index: number) => {
    if (index < 0 || index >= tileCountForLayout()) return;
    audioTile = index;
    await api.setMultiviewAudioTile(index);
    renderTiles();
    persistState();
  };

  const assignTile = async (index: number, ch: ChannelItem) => {
    if (index < 0 || index >= 9) return;
    // A restore that is under way would overwrite this tile; let it finish first (P3-09).
    if (restoring) await restoring;
    // P3-09: the guide can send to tile 9 while the layout has 4 tiles; grow it to fit.
    if (index >= tileCountForLayout()) {
      applyLayout(layoutForTiles(index + 1));
      await nextFrame();
    }
    if (ch.isLocked) {
      const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
      if (!ok) return;
    }
    tileChannels[index] = ch;
    tileStatuses[index] = {
      index,
      channelId: ch.id,
      status: "TUNING",
      label: "Tuning...",
      isProblem: false,
    };
    renderTiles();
    persistState();
    window.requestAnimationFrame(async () => {
      const rect = getTileRect(index);
      if (!rect) return;
      lastRectsKey = "";
      try {
        await api.setMultiviewTile(index, rect, ch.id, ch.isLocked);
      } catch (err) {
        showToast(String(err), "error");
      }
    });
  };

  const resetLiveState = () => {
    restoreSeq++;
    tileChannels.fill(null);
    for (let i = 0; i < 9; i++) tileStatuses[i] = emptyStatus(i);
    backendLive.fill(false);
    swapSourceIndex = null;
    lastRectsKey = "";
  };

  const restorePersistedState = async (seq: number): Promise<void> => {
    const stale = () => seq !== restoreSeq || store.get().activeView !== "multiview";
    const saved = await api.getMultiviewState();
    await store.whenChannelsComplete(); // tiles are found by id in the full list (P3-05)
    if (stale()) return;
    if (saved) {
      const savedLayout = VALID_LAYOUTS.includes(saved.layout as MultiViewLayout)
        ? (saved.layout as MultiViewLayout)
        : "2x2";
      layout = savedLayout;
      grid.className = `multiview-grid layout-${savedLayout}`;
      const savedCount = tileCountForLayout(savedLayout);
      audioTile = Math.max(0, Math.min(savedCount - 1, saved.audioTile || 0));
      for (let i = 0; i < 9; i++) {
        const cid = i < savedCount ? saved.channelIds[i] ?? null : null;
        tileChannels[i] = cid ? store.getChannelById(cid) ?? null : null;
        backendLive[i] = false;
        tileStatuses[i] = {
          index: i,
          channelId: tileChannels[i]?.id ?? null,
          status: tileChannels[i] ? (tileChannels[i]!.isLocked ? "LOCKED" : "TUNING") : "EMPTY",
          label: tileChannels[i] ? (tileChannels[i]!.isLocked ? "Locked" : "Tuning...") : "",
          isProblem: false,
        };
      }
    }
    renderLayoutButtons();
    renderTiles();

    await nextFrame();
    if (stale()) return;
    const count = tileCountForLayout();
    const rects = computeRects(count);
    lastRectsKey = "";
    await api.setMultiviewLayout(count, rects);
    for (let i = 0; i < count; i++) {
      if (stale()) return;
      const ch = tileChannels[i];
      const rect = rects[i];
      if (ch && rect) {
        try {
          await api.setMultiviewTile(i, rect, ch.id, false);
        } catch {
          // ignore individual tile restore errors
        }
      }
    }
    if (!stale()) await api.setMultiviewAudioTile(audioTile);
  };

  const startRestore = (): Promise<void> => {
    pendingRestore = false;
    const seq = ++restoreSeq;
    const run: Promise<void> = restorePersistedState(seq)
      .catch((err) => console.warn("Multi-View restore failed", err))
      .finally(() => {
        if (restoring === run) restoring = null;
      });
    restoring = run;
    return run;
  };

  // P3-09: the backend stopped every tile (the page left Multi-View, Stop All, or the window
  // was minimized). Drop the live tile state, keep the saved layout, and if Multi-View is still
  // on screen, restore from the saved state once the window is visible.
  const restoreWhenVisible = async () => {
    if (store.get().activeView !== "multiview") return;
    const minimized = await api
      .win()
      .isMinimized()
      .catch(() => false);
    if (minimized || document.visibilityState === "hidden") {
      pendingRestore = true;
      return;
    }
    void startRestore();
  };
  void api.onMultiviewStopped(() => {
    resetLiveState();
    if (store.get().activeView !== "multiview") return;
    renderTiles();
    void restoreWhenVisible();
  });
  const resumeIfPending = () => {
    if (pendingRestore) void restoreWhenVisible();
  };
  void api.win().onResized(resumeIfPending);
  document.addEventListener("visibilitychange", resumeIfPending);

  void api.onMultiviewStatus((slots) => {
    let cutoutsChanged = false;
    for (const s of slots) {
      if (s.index < 0 || s.index >= 9) continue;
      const prev = tileStatuses[s.index];
      const live = !!s.videoVisible && s.status !== "EMPTY" && s.status !== "LOCKED";
      // A backend EMPTY for a tile the page just assigned is the slot before its tile starts.
      if (s.status === "EMPTY" && tileChannels[s.index] && prev.status !== "EMPTY") {
        if (backendLive[s.index]) {
          backendLive[s.index] = false;
          cutoutsChanged = true;
          fillStatus(s.index);
        }
        continue;
      }
      const same =
        prev.status === s.status &&
        prev.label === s.label &&
        prev.isProblem === s.isProblem &&
        prev.channelId === s.channelId &&
        prev.videoVisible === s.videoVisible &&
        backendLive[s.index] === live;
      tileStatuses[s.index] = s;
      if (backendLive[s.index] !== live) cutoutsChanged = true;
      backendLive[s.index] = live;
      if (!same && s.index < tileEls.length) fillStatus(s.index);
    }
    if (cutoutsChanged && store.get().activeView === "multiview") syncRects();
  });

  renderLayoutButtons();
  renderTiles();
  header.appendChild(controls);
  panel.append(backdropSvg, header, grid);

  let wasMultiview = false;
  store.subscribe((s) => {
    const isMultiview = s.activeView === "multiview";
    if (!isMultiview && wasMultiview) {
      restoreSeq++; // a restore still running must not start tiles after the stop
      void api.stopMultiview();
    } else if (isMultiview && !wasMultiview) {
      // P3-09: every entry restores from the saved state; the stop on leaving cleared the tiles.
      void startRestore();
    }
    if (isMultiview) syncRects();
    wasMultiview = isMultiview;
  }, ["activeView"]);

  return { element: panel, assignTile, setAudioTile };
}
