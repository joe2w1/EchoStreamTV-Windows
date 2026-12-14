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
  let restoring = false;

  const tileChannels: (ChannelItem | null)[] = new Array(9).fill(null);
  const tileStatuses: MultiViewSlotStatusInfo[] = Array.from({ length: 9 }, (_, index) => ({
    index,
    channelId: null,
    status: "EMPTY",
    label: "",
    isProblem: false,
  }));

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
      if (!tileChannels[i] || !tileEls[i]) continue;
      const r = tileEls[i].getBoundingClientRect();
      if (r.width <= 0 || r.height <= 0) continue;
      const hole = document.createElementNS(SVG_NS, "rect");
      hole.setAttribute("x", String(Math.round(r.left)));
      hole.setAttribute("y", String(Math.round(r.top)));
      hole.setAttribute("width", String(Math.round(r.width)));
      hole.setAttribute("height", String(Math.round(r.height)));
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

  const computeRects = (count: number): (VideoRect | null)[] => {
    const dpr = window.devicePixelRatio || 1;
    const rects: (VideoRect | null)[] = new Array(9).fill(null);
    for (let i = 0; i < count; i++) {
      if (!tileChannels[i] || !tileEls[i]) {
        rects[i] = null;
        continue;
      }
      const r = tileEls[i].getBoundingClientRect();
      rects[i] = {
        x: Math.round(r.left * dpr),
        y: Math.round(r.top * dpr),
        width: Math.max(1, Math.round(r.width * dpr)),
        height: Math.max(1, Math.round(r.height * dpr)),
      };
    }
    return rects;
  };

  const getTileRect = (index: number): VideoRect | null => {
    const elTile = tileEls[index];
    if (!elTile) return null;
    const dpr = window.devicePixelRatio || 1;
    const r = elTile.getBoundingClientRect();
    return {
      x: Math.round(r.left * dpr),
      y: Math.round(r.top * dpr),
      width: Math.max(1, Math.round(r.width * dpr)),
      height: Math.max(1, Math.round(r.height * dpr)),
    };
  };

  const persistState = () => {
    const channelIds = tileChannels.map((c) => (c ? c.id : null));
    void api.saveMultiviewState(layout, channelIds, audioTile);
  };

  const syncRects = () => {
    if (store.get().activeView !== "multiview") return;
    syncBackdropCutouts();
    const count = tileCountForLayout();
    void api.updateMultiviewRects(computeRects(count));
  };

  const ro = new ResizeObserver(() => syncRects());
  ro.observe(grid);
  window.addEventListener("resize", syncRects);

  const renderLayoutButtons = () => {
    clear(controls);
    for (const [id, label] of layouts) {
      const b = el("button", layout === id ? "chip active" : "chip", label);
      b.onclick = () => {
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
        renderTiles();
        renderLayoutButtons();
        persistState();
        window.requestAnimationFrame(() => {
          void api.setMultiviewLayout(count, computeRects(count));
        });
      };
      controls.appendChild(b);
    }
    const stopAll = el("button", "btn-danger", "Stop All");
    stopAll.onclick = async () => {
      await api.stopMultiview();
      tileChannels.fill(null);
      for (let i = 0; i < 9; i++) {
        tileStatuses[i] = { index: i, channelId: null, status: "EMPTY", label: "", isProblem: false };
      }
      swapSourceIndex = null;
      renderTiles();
      persistState();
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
    tileStatuses[index] = { index, channelId: null, status: "EMPTY", label: "", isProblem: false };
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

  const renderTiles = () => {
    clear(grid);
    tileEls.length = 0;
    const count = tileCountForLayout();

    for (let i = 0; i < count; i++) {
      const ch = tileChannels[i];
      const classes = ["mv-tile"];
      if (ch) classes.push("has-video");
      if (i === audioTile) classes.push("audio-active");
      if (i === swapSourceIndex) classes.push("swap-source");
      const tile = el("div", classes.join(" "));
      const slot = tileStatuses[i];

      if (slot.status !== "PLAYING") {
        const statusText =
          slot.status === "EMPTY"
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
        tile.appendChild(overlay);
      }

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

      tileEls.push(tile);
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
      try {
        await api.setMultiviewTile(index, rect, ch.id, ch.isLocked);
      } catch (err) {
        showToast(String(err), "error");
      }
    });
  };

  const restorePersistedState = async () => {
    if (restoring || tileChannels.some((c) => c !== null)) return;
    restoring = true;
    try {
      const saved = await api.getMultiviewState();
      await store.whenChannelsComplete(); // tiles are found by id in the full list (P3-05)
      if (!saved) return;
      const savedLayout = VALID_LAYOUTS.includes(saved.layout as MultiViewLayout)
        ? (saved.layout as MultiViewLayout)
        : "2x2";
      layout = savedLayout;
      grid.className = `multiview-grid layout-${savedLayout}`;
      const count = tileCountForLayout(savedLayout);
      audioTile = Math.max(0, Math.min(count - 1, saved.audioTile || 0));

      for (let i = 0; i < 9; i++) {
        const cid = saved.channelIds[i] ?? null;
        tileChannels[i] = cid ? store.getChannelById(cid) ?? null : null;
        tileStatuses[i] = {
          index: i,
          channelId: tileChannels[i]?.id ?? null,
          status: tileChannels[i] ? (tileChannels[i]!.isLocked ? "LOCKED" : "TUNING") : "EMPTY",
          label: tileChannels[i] ? (tileChannels[i]!.isLocked ? "Locked" : "Tuning...") : "",
          isProblem: false,
        };
      }

      renderLayoutButtons();
      renderTiles();

      window.requestAnimationFrame(async () => {
        if (store.get().activeView !== "multiview") return;
        const rects = computeRects(count);
        await api.setMultiviewLayout(count, rects);
        for (let i = 0; i < count; i++) {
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
        await api.setMultiviewAudioTile(audioTile);
      });
    } finally {
      restoring = false;
    }
  };

  void api.onMultiviewStatus((slots) => {
    for (const s of slots) {
      if (s.index >= 0 && s.index < 9) {
        tileStatuses[s.index] = s;
      }
    }
    if (store.get().activeView === "multiview") {
      renderTiles();
    }
  });

  renderLayoutButtons();
  renderTiles();
  header.appendChild(controls);
  panel.append(backdropSvg, header, grid);

  let wasMultiview = false;
  store.subscribe((s) => {
    const isMultiview = s.activeView === "multiview";
    if (!isMultiview && wasMultiview) {
      void api.stopMultiview();
    } else if (isMultiview) {
      if (!wasMultiview && tileChannels.every((c) => c === null)) {
        void restorePersistedState();
      }
      window.requestAnimationFrame(syncRects);
    }
    wasMultiview = isMultiview;
  }, ["activeView"]);

  return { element: panel, assignTile, setAudioTile };
}
