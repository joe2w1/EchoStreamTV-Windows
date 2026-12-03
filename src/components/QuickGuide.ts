import { api } from "../api/tauri";
import { store } from "../state/store";
import type { ChannelItem } from "../types";
import { clear, el, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

const ROW_HEIGHT = 64;

export function createQuickGuide(
  onTuneChannel: (id: string) => void,
  onSendToMultiview: (tileIdx: number, ch: ChannelItem) => void
): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  const header = el("div", "panel-header");
  const titleWrap = el("div");
  titleWrap.append(
    el("h2", "panel-title", "Quick Guide"),
    el("p", "panel-subtitle", "1-click instant tune · Right-click or long-press for options")
  );
  const filterIn = el("input", "input-field") as HTMLInputElement;
  filterIn.placeholder = "Filter channels...";
  filterIn.style.width = "220px";
  header.append(titleWrap, filterIn);

  const split = el("div", "qg-split");
  const groupList = el("div", "qg-group-list");
  const chViewport = el("div", "virtual-scroll");
  const spacer = el("div", "virtual-spacer");
  chViewport.appendChild(spacer);
  split.append(groupList, chViewport);
  panel.append(header, split);

  let filteredChannels: ChannelItem[] = [];
  let activeMenu: HTMLElement | null = null;

  const closeMenu = () => {
    if (activeMenu) {
      activeMenu.remove();
      activeMenu = null;
    }
  };
  document.addEventListener("click", closeMenu);

  const computeChannels = () => {
    const s = store.get();
    const q = filterIn.value.trim().toLowerCase();
    let list = s.channels.filter((c) => !c.isHidden);

    if (s.selectedGroupId === "favorites") {
      list = list.filter((c) => c.isFavorite);
    } else if (s.selectedGroupId === "recent") {
      const idxMap = new Map(s.recentIds.map((id, i) => [id, i]));
      list = list
        .filter((c) => idxMap.has(c.id))
        .sort((a, b) => (idxMap.get(a.id) ?? 999) - (idxMap.get(b.id) ?? 999));
    } else if (s.selectedGroupId !== "all") {
      list = list.filter((c) => c.groupId === s.selectedGroupId);
    }

    if (q) {
      list = list.filter(
        (c) =>
          c.displayName.toLowerCase().includes(q) ||
          c.groupTitle.toLowerCase().includes(q)
      );
    }
    filteredChannels = list;
  };

  const renderGroups = () => {
    const s = store.get();
    clear(groupList);

    const visibleGroups = s.groups.filter((g) => !g.isHidden);
    const favCount = s.channels.filter((c) => !c.isHidden && c.isFavorite).length;

    const presets: [string, string, number][] = [
      ["all", "All Channels", s.channels.filter((c) => !c.isHidden).length],
      ["favorites", "★ Favorites", favCount],
      ["recent", "↺ Recent", s.recentIds.length],
    ];

    for (const [id, name, cnt] of presets) {
      const btn = el("button", s.selectedGroupId === id ? "qg-group-btn active" : "qg-group-btn");
      btn.append(el("span", undefined, name), el("span", "panel-subtitle", String(cnt)));
      btn.onclick = () => {
        store.set({ selectedGroupId: id });
        chViewport.scrollTop = 0;
      };
      groupList.appendChild(btn);
    }

    for (const g of visibleGroups) {
      const btn = el("button", s.selectedGroupId === g.id ? "qg-group-btn active" : "qg-group-btn");
      const nameSpan = el("span", undefined, g.name);
      nameSpan.style.overflow = "hidden";
      nameSpan.style.textOverflow = "ellipsis";
      nameSpan.style.whiteSpace = "nowrap";
      btn.append(nameSpan, el("span", "panel-subtitle", String(g.channelCount)));
      btn.onclick = () => {
        store.set({ selectedGroupId: g.id });
        chViewport.scrollTop = 0;
      };
      groupList.appendChild(btn);
    }
  };

  const renderVirtualRows = () => {
    const s = store.get();
    clear(spacer);
    spacer.style.height = `${filteredChannels.length * ROW_HEIGHT}px`;

    if (filteredChannels.length === 0) {
      const empty = el("p", "panel-subtitle", s.sources.length === 0 ? "No accounts linked yet. Open Settings → Accounts to add one." : "No channels match this filter.");
      empty.style.padding = "20px";
      spacer.appendChild(empty);
      return;
    }

    const scrollTop = chViewport.scrollTop;
    const viewH = chViewport.clientHeight || 520;
    const startIdx = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - 3);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / ROW_HEIGHT) + 3);

    for (let i = startIdx; i <= endIdx; i++) {
      const ch = filteredChannels[i];
      const row = el(
        "div",
        ch.id === s.currentChannelId ? "channel-row playing" : "channel-row"
      );
      row.style.top = `${i * ROW_HEIGHT}px`;

      if (ch.logoUrl) {
        const img = el("img", "ch-logo") as HTMLImageElement;
        img.src = ch.logoUrl;
        img.alt = "";
        img.onerror = () => (img.style.display = "none");
        row.appendChild(img);
      } else {
        const ph = el("div", "ch-logo", ch.displayName.slice(0, 2).toUpperCase());
        ph.style.display = "grid";
        ph.style.placeItems = "center";
        ph.style.fontWeight = "700";
        ph.style.fontSize = "12px";
        row.appendChild(ph);
      }

      const meta = el("div", "ch-meta");
      const nameTxt = `${ch.channelNumber > 0 ? ch.channelNumber + " · " : ""}${ch.displayName}`;
      meta.append(
        el("div", "ch-name", nameTxt),
        el("div", "ch-sub", `${ch.groupTitle}${ch.catchupDays > 0 ? ` · ↺ ${ch.catchupDays}d Catch-up` : ""}`)
      );

      const badges = el("div", "transport-controls");
      if (ch.isLocked) badges.appendChild(el("span", undefined, "🔒"));
      if (ch.isFavorite) {
        const star = el("span", undefined, "★");
        star.style.color = "var(--accent-amber)";
        badges.appendChild(star);
      }

      row.append(meta, badges);

      row.onclick = () => onTuneChannel(ch.id);
      row.oncontextmenu = (e) => {
        e.preventDefault();
        e.stopPropagation();
        openChannelContextMenu(e.clientX, e.clientY, ch);
      };

      // Long-press touch support for context menu
      let pressTimer: number | null = null;
      row.ontouchstart = (e) => {
        const touch = e.touches[0];
        pressTimer = window.setTimeout(() => {
          openChannelContextMenu(touch.clientX, touch.clientY, ch);
        }, 550);
      };
      row.ontouchend = () => {
        if (pressTimer !== null) window.clearTimeout(pressTimer);
      };
      row.ontouchmove = () => {
        if (pressTimer !== null) window.clearTimeout(pressTimer);
      };

      spacer.appendChild(row);
    }
  };

  const openChannelContextMenu = (x: number, y: number, ch: ChannelItem) => {
    closeMenu();
    const menu = el("div", "context-menu glass-panel");
    menu.style.left = `${Math.min(x, window.innerWidth - 230)}px`;
    menu.style.top = `${Math.min(y, window.innerHeight - 280)}px`;

    const addItem = (label: string, fn: () => void) => {
      const btn = el("button", "context-item", label);
      btn.onclick = () => {
        closeMenu();
        fn();
      };
      menu.appendChild(btn);
    };

    addItem("▶ Watch Live", () => onTuneChannel(ch.id));
    addItem(ch.isFavorite ? "☆ Remove Favorite" : "★ Add to Favorites", async () => {
      await api.saveChannelEdit({ channelRef: ch.channelRef, isFavorite: !ch.isFavorite });
      await store.reloadCatalogData();
    });
    addItem("✎ Rename Channel", async () => {
      const next = window.prompt("Custom channel name (leave blank to reset):", ch.customName ?? ch.displayName);
      if (next !== null) {
        await api.saveChannelEdit({ channelRef: ch.channelRef, customName: next });
        await store.reloadCatalogData();
      }
    });
    addItem("👁 Hide Channel", async () => {
      await api.saveChannelEdit({ channelRef: ch.channelRef, isHidden: true });
      await store.reloadCatalogData();
      showToast(`Hid ${ch.displayName}`, "info");
    });
    addItem(ch.isLocked ? "🔓 Unlock Channel" : "🔒 Lock with PIN", async () => {
      const ok = await promptParentalPin("Confirm Parental PIN to change channel lock.");
      if (!ok) return;
      await api.saveChannelEdit({ channelRef: ch.channelRef, isLocked: !ch.isLocked });
      await store.reloadCatalogData();
    });
    for (let t = 0; t < 4; t++) {
      addItem(`⊞ Send to Multi-View Tile ${t + 1}`, () => onSendToMultiview(t, ch));
    }

    activeMenu = menu;
    document.body.appendChild(menu);
  };

  chViewport.addEventListener("scroll", () => renderVirtualRows(), { passive: true });
  filterIn.addEventListener("input", () => {
    computeChannels();
    chViewport.scrollTop = 0;
    renderVirtualRows();
  });

  store.subscribe(() => {
    if (store.get().activeView !== "quick-guide") return;
    renderGroups();
    computeChannels();
    renderVirtualRows();
  });

  return panel;
}
