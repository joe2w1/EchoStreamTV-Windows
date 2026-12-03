import { api } from "../api/tauri";
import { store } from "../state/store";
import type { ChannelItem, VideoRect } from "../types";
import { clear, el, showToast } from "../utils/dom";

export type MultiViewLayout = "2x2" | "1x2" | "1plus3";

export interface MultiViewController {
  element: HTMLElement;
  assignTile: (index: number, ch: ChannelItem) => Promise<void>;
  setAudioTile: (index: number) => Promise<void>;
}

export function createMultiView(onExpandChannel: (channelId: string) => void): MultiViewController {
  const panel = el("section", "view-panel glass-panel");
  panel.style.background = "rgba(8, 12, 20, 0.35)";

  let layout: MultiViewLayout = "2x2";
  let audioTile = 0;
  const tileChannels: (ChannelItem | null)[] = [null, null, null, null];

  const header = el("div", "panel-header");
  header.append(
    el("h2", "panel-title", "Multi-View (GPU Capped at 4 Tiles)"),
    el("p", "panel-subtitle", "Click tile or press 1–4 for audio · Double-click to expand fullscreen")
  );

  const controls = el("div", "chip-row");
  const layouts: [MultiViewLayout, string][] = [
    ["2x2", "2×2 Grid"],
    ["1plus3", "1 + 3 Focus"],
    ["1x2", "Side-by-Side"],
  ];

  const grid = el("div", "multiview-grid layout-2x2");
  const tileEls: HTMLElement[] = [];

  const tileCountForLayout = () => (layout === "1x2" ? 2 : 4);

  const syncRects = () => {
    if (store.get().activeView !== "multiview") return;
    const dpr = window.devicePixelRatio || 1;
    const rects: VideoRect[] = [];
    const count = tileCountForLayout();
    for (let i = 0; i < count; i++) {
      const r = tileEls[i].getBoundingClientRect();
      rects.push({
        x: Math.round(r.left * dpr),
        y: Math.round(r.top * dpr),
        width: Math.max(1, Math.round(r.width * dpr)),
        height: Math.max(1, Math.round(r.height * dpr)),
      });
    }
    void api.updateMultiviewRects(rects);
  };

  const ro = new ResizeObserver(() => syncRects());
  ro.observe(grid);

  const renderLayoutButtons = () => {
    clear(controls);
    for (const [id, label] of layouts) {
      const b = el("button", layout === id ? "chip active" : "chip", label);
      b.onclick = () => {
        layout = id;
        grid.className = `multiview-grid layout-${id}`;
        renderTiles();
        renderLayoutButtons();
        window.requestAnimationFrame(syncRects);
      };
      controls.appendChild(b);
    }
    const stopAll = el("button", "btn-danger", "Stop All");
    stopAll.onclick = async () => {
      await api.stopMultiview();
      tileChannels.fill(null);
      renderTiles();
    };
    controls.appendChild(stopAll);
  };

  const openTileChannelPicker = (tileIndex: number) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    const hdr = el("div", "panel-header");
    hdr.append(el("h3", "panel-title", `Select Channel for Tile ${tileIndex + 1}`));
    const close = el("button", "btn-glass", "✕ Close");
    close.onclick = () => backdrop.remove();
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
        const b = el("button", "btn-glass", `${ch.displayName} (${ch.groupTitle})`);
        b.style.textAlign = "left";
        b.onclick = async () => {
          backdrop.remove();
          await assignTile(tileIndex, ch);
        };
        list.appendChild(b);
      }
    };

    search.oninput = renderList;
    renderList();
    card.append(hdr, search, list);
    backdrop.appendChild(card);
    document.body.appendChild(backdrop);
  };

  const renderTiles = () => {
    clear(grid);
    tileEls.length = 0;
    const count = tileCountForLayout();

    for (let i = 0; i < count; i++) {
      const tile = el("div", i === audioTile ? "mv-tile audio-active" : "mv-tile");
      const ch = tileChannels[i];

      const bar = el("div", "mv-tile-bar");
      bar.append(
        el("span", undefined, ch ? `${i === audioTile ? "🔊 " : "🔇 "}${ch.displayName}` : `Tile ${i + 1} (Empty)`)
      );
      const pickBtn = el("button", "btn-glass", ch ? "Change" : "+ Pick");
      pickBtn.style.padding = "4px 10px";
      pickBtn.onclick = (e) => {
        e.stopPropagation();
        openTileChannelPicker(i);
      };
      bar.appendChild(pickBtn);
      tile.appendChild(bar);

      tile.onclick = () => void setAudioTile(i);
      tile.ondblclick = () => {
        if (ch) onExpandChannel(ch.id);
      };

      tileEls.push(tile);
      grid.appendChild(tile);
    }
  };

  const setAudioTile = async (index: number) => {
    audioTile = index;
    await api.setMultiviewAudioTile(index);
    renderTiles();
  };

  const assignTile = async (index: number, ch: ChannelItem) => {
    tileChannels[index] = ch;
    renderTiles();
    window.requestAnimationFrame(async () => {
      const dpr = window.devicePixelRatio || 1;
      const elTile = tileEls[index];
      if (!elTile) return;
      const r = elTile.getBoundingClientRect();
      try {
        await api.setMultiviewTile(
          index,
          {
            x: Math.round(r.left * dpr),
            y: Math.round(r.top * dpr),
            width: Math.max(1, Math.round(r.width * dpr)),
            height: Math.max(1, Math.round(r.height * dpr)),
          },
          ch.id
        );
      } catch (err) {
        showToast(String(err), "error");
      }
    });
  };

  renderLayoutButtons();
  renderTiles();
  header.appendChild(controls);
  panel.append(header, grid);

  store.subscribe((s) => {
    if (s.activeView !== "multiview") {
      void api.stopMultiview();
    } else {
      window.requestAnimationFrame(syncRects);
    }
  });

  return { element: panel, assignTile, setAudioTile };
}
