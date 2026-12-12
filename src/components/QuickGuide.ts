import { api } from "../api/tauri";
import { store } from "../state/store";
import type { ChannelItem, EpgProgram, LiveSortMode } from "../types";
import { clear, el, formatTime, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

const getRowHeight = () => Math.max(84, Math.round(84 * Math.max(1, store.get().display.textScale || 1)));
const EPG_CACHE_TTL_MS = 60_000;
const FALLBACK_MAX_CONCURRENT = 4;

interface NowNextEntry {
  now: EpgProgram | null;
  nowStartMs: number;
  nowStopMs: number;
  next: EpgProgram | null;
  nextStartMs: number;
  nextStopMs: number;
  fetchedAtMs: number;
  triedFallback: boolean;
}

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
  let sortMode: LiveSortMode = store.get().uiPrefs.liveSortMode || "custom";
  const sortSelect = el("select", "input-field qg-sort-select") as HTMLSelectElement;
  const sortOptions: [LiveSortMode, string][] = [
    ["custom", "Custom / Provider Order"],
    ["az", "Name (A–Z)"],
    ["za", "Name (Z–A)"],
    ["num", "Channel #"],
  ];
  for (const [val, label] of sortOptions) {
    const opt = el("option", undefined, label) as HTMLOptionElement;
    opt.value = val;
    sortSelect.appendChild(opt);
  }
  sortSelect.value = sortMode;

  const filterIn = el("input", "input-field") as HTMLInputElement;
  filterIn.placeholder = "Filter channels...";
  filterIn.style.width = "220px";

  const controls = el("div", "qg-controls");
  controls.append(sortSelect, filterIn);
  header.append(titleWrap, controls);

  const split = el("div", "qg-split");
  const groupList = el("div", "qg-group-list");
  const chViewport = el("div", "virtual-scroll");
  const spacer = el("div", "virtual-spacer");
  chViewport.appendChild(spacer);
  split.append(groupList, chViewport);
  panel.append(header, split);

  let filteredChannels: ChannelItem[] = [];
  let activeMenu: HTMLElement | null = null;
  let scrollEpgTimer: number | null = null;

  const nowNextCache = new Map<string, NowNextEntry>();
  const fallbackInFlight = new Set<string>();

  const closeMenu = () => {
    if (activeMenu) {
      activeMenu.remove();
      activeMenu = null;
      store.popModal("context-menu");
    }
  };
  document.addEventListener("click", closeMenu);

  const getChannelOffsetMs = (ch: ChannelItem): number => {
    const s = store.get();
    const globalOffsetMin = (s.display as { globalEpgOffsetMinutes?: number }).globalEpgOffsetMinutes ?? 0;
    const src = s.sources.find((x) => x.id === ch.sourceId);
    const sourceOffsetMin = src?.epgOffsetMinutes || 0;
    return (sourceOffsetMin + globalOffsetMin + (ch.tvgShiftMinutes || 0)) * 60_000;
  };

  const pickNowNext = (progs: EpgProgram[], offsetMs: number, nowMs: number): Omit<NowNextEntry, "fetchedAtMs" | "triedFallback"> => {
    let nowProg: EpgProgram | null = null;
    let nowStartMs = 0;
    let nowStopMs = 0;
    let nextProg: EpgProgram | null = null;
    let nextStartMs = Number.MAX_SAFE_INTEGER;
    let nextStopMs = 0;

    for (const p of progs) {
      const adjStart = p.startUtcMs + offsetMs;
      const adjStop = p.stopUtcMs + offsetMs;
      if (adjStart <= nowMs && nowMs < adjStop) {
        nowProg = p;
        nowStartMs = adjStart;
        nowStopMs = adjStop;
      } else if (adjStart >= nowMs && adjStart < nextStartMs) {
        nextProg = p;
        nextStartMs = adjStart;
        nextStopMs = adjStop;
      }
    }
    return {
      now: nowProg,
      nowStartMs,
      nowStopMs,
      next: nextProg,
      nextStartMs: nextProg ? nextStartMs : 0,
      nextStopMs: nextProg ? nextStopMs : 0,
    };
  };

  const getVisibleSlice = (): ChannelItem[] => {
    if (filteredChannels.length === 0) return [];
    const rowH = getRowHeight();
    const scrollTop = chViewport.scrollTop;
    const viewH = chViewport.clientHeight || 520;
    const startIdx = Math.max(0, Math.floor(scrollTop / rowH) - 3);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / rowH) + 3);
    return filteredChannels.slice(startIdx, endIdx + 1);
  };

  const refreshVisibleEpg = async () => {
    const s = store.get();
    if (s.activeView !== "quick-guide") return;
    const visible = getVisibleSlice();
    if (visible.length === 0) return;

    const nowMs = Date.now();
    const stale = visible.filter((ch) => {
      const cached = nowNextCache.get(ch.id);
      if (!cached) return true;
      if (cached.now && nowMs >= cached.nowStopMs) return true;
      return nowMs - cached.fetchedAtMs > EPG_CACHE_TTL_MS;
    });
    if (stale.length === 0) return;

    let maxAbsOffsetMs = 0;
    for (const ch of stale) {
      const absOff = Math.abs(getChannelOffsetMs(ch));
      if (absOff > maxAbsOffsetMs) maxAbsOffsetMs = absOff;
    }

    const tvgIds = Array.from(
      new Set(
        stale
          .flatMap((c) => [c.tvgId, c.tvgName, c.providerName, c.displayName])
          .map((v) => v.trim())
          .filter(Boolean)
      )
    );

    const byTvg = new Map<string, EpgProgram[]>();
    if (tvgIds.length > 0) {
      try {
        const progs = await api.queryEpgWindow(
          tvgIds,
          nowMs - 3600_000,
          nowMs + 6 * 3600_000,
          maxAbsOffsetMs + 60_000
        );
        for (const p of progs) {
          const key = p.channelTvgId.trim().toLowerCase();
          if (!key) continue;
          const list = byTvg.get(key) ?? [];
          list.push(p);
          byTvg.set(key, list);
        }
      } catch {
        // ignore transient EPG query error
      }
    }

    const sourceById = new Map(s.sources.map((src) => [src.id, src]));
    const fallbackQueue: ChannelItem[] = [];
    let anyUpdated = false;

    for (const ch of stale) {
      const tvgKey = (ch.tvgId || "").trim().toLowerCase();
      const tvgNameKey = (ch.tvgName || "").trim().toLowerCase();
      const provKey = (ch.providerName || "").trim().toLowerCase();
      const dispKey = (ch.displayName || "").trim().toLowerCase();
      const chProgs =
        (tvgKey ? byTvg.get(tvgKey) : undefined) ??
        (tvgNameKey ? byTvg.get(tvgNameKey) : undefined) ??
        (provKey ? byTvg.get(provKey) : undefined) ??
        (dispKey ? byTvg.get(dispKey) : undefined) ??
        [];

      if (chProgs.length > 0) {
        const picked = pickNowNext(chProgs, getChannelOffsetMs(ch), nowMs);
        nowNextCache.set(ch.id, {
          ...picked,
          fetchedAtMs: nowMs,
          triedFallback: false,
        });
        anyUpdated = true;
      } else {
        const prev = nowNextCache.get(ch.id);
        const src = sourceById.get(ch.sourceId);
        if (src?.sourceType === "xtream" && !prev?.triedFallback && !fallbackInFlight.has(ch.id)) {
          fallbackQueue.push(ch);
        } else if (!prev) {
          nowNextCache.set(ch.id, {
            now: null,
            nowStartMs: 0,
            nowStopMs: 0,
            next: null,
            nextStartMs: 0,
            nextStopMs: 0,
            fetchedAtMs: nowMs,
            triedFallback: false,
          });
        }
      }
    }

    if (anyUpdated && store.get().activeView === "quick-guide") {
      renderVirtualRows();
    }

    // Fallback to Xtream short EPG (max 4 concurrent)
    if (fallbackQueue.length > 0) {
      let idx = 0;
      const worker = async () => {
        while (idx < fallbackQueue.length) {
          const ch = fallbackQueue[idx++];
          if (fallbackInFlight.has(ch.id)) continue;
          fallbackInFlight.add(ch.id);
          try {
            const progs = await api.fetchChannelEpgFallback(ch.id, "short");
            const tNow = Date.now();
            const picked = pickNowNext(progs, getChannelOffsetMs(ch), tNow);
            nowNextCache.set(ch.id, {
              ...picked,
              fetchedAtMs: tNow,
              triedFallback: true,
            });
            if (store.get().activeView === "quick-guide") {
              renderVirtualRows();
            }
          } catch {
            nowNextCache.set(ch.id, {
              now: null,
              nowStartMs: 0,
              nowStopMs: 0,
              next: null,
              nextStartMs: 0,
              nextStopMs: 0,
              fetchedAtMs: Date.now(),
              triedFallback: true,
            });
          } finally {
            fallbackInFlight.delete(ch.id);
          }
        }
      };
      const concurrency = Math.min(FALLBACK_MAX_CONCURRENT, fallbackQueue.length);
      await Promise.all(Array.from({ length: concurrency }, () => worker()));
    }
  };

  const scheduleEpgRefresh = () => {
    if (scrollEpgTimer !== null) window.clearTimeout(scrollEpgTimer);
    scrollEpgTimer = window.setTimeout(() => {
      void refreshVisibleEpg();
    }, 150);
  };

  const computeChannels = () => {
    const s = store.get();
    const q = filterIn.value.trim().toLowerCase();
    let list = s.channels.filter((c) => !c.isHidden);

    if (s.selectedGroupId === "favorites") {
      list = list.filter((c) => c.isFavorite);
      if (sortMode === "custom") {
        list.sort((a, b) => (a.favoriteOrder ?? 1e9) - (b.favoriteOrder ?? 1e9));
      }
    } else if (s.selectedGroupId === "recent") {
      const idxMap = new Map(s.recentIds.map((id, i) => [id, i]));
      list = list.filter((c) => idxMap.has(c.id));
      if (sortMode === "custom") {
        list.sort((a, b) => (idxMap.get(a.id) ?? 999) - (idxMap.get(b.id) ?? 999));
      }
    } else if (s.selectedGroupId !== "all") {
      list = list.filter((c) => c.groupId === s.selectedGroupId);
      if (sortMode === "custom") {
        list.sort((a, b) => (a.groupOrder ?? 1e9) - (b.groupOrder ?? 1e9));
      }
    }

    if (sortMode === "az") {
      list.sort((a, b) => a.displayName.localeCompare(b.displayName));
    } else if (sortMode === "za") {
      list.sort((a, b) => b.displayName.localeCompare(a.displayName));
    } else if (sortMode === "num") {
      list.sort((a, b) => {
        const na = a.channelNumber > 0 ? a.channelNumber : 1e9;
        const nb = b.channelNumber > 0 ? b.channelNumber : 1e9;
        if (na !== nb) return na - nb;
        return a.displayName.localeCompare(b.displayName);
      });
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
      const nameSpan = el("span", undefined, g.displayName || g.name);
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
    const rowH = getRowHeight();
    clear(spacer);
    spacer.style.height = `${filteredChannels.length * rowH}px`;

    if (filteredChannels.length === 0) {
      const empty = el("p", "panel-subtitle", s.sources.length === 0 ? "No accounts linked yet. Open Settings → Accounts to add one." : "No channels match this filter.");
      empty.style.padding = "20px";
      spacer.appendChild(empty);
      return;
    }

    const nowMs = Date.now();
    const scrollTop = chViewport.scrollTop;
    const viewH = chViewport.clientHeight || 520;
    const startIdx = Math.max(0, Math.floor(scrollTop / rowH) - 3);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / rowH) + 3);

    for (let i = startIdx; i <= endIdx; i++) {
      const ch = filteredChannels[i];
      const row = el(
        "div",
        ch.id === s.currentChannelId ? "channel-row playing" : "channel-row"
      );
      row.dataset.channelId = ch.id;
      row.style.top = `${i * rowH}px`;
      row.style.height = `${rowH - 6}px`;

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
      const cached = nowNextCache.get(ch.id);

      let subTxt = `${ch.groupTitle}${ch.catchupDays > 0 ? ` · ↺ ${ch.catchupDays}d Catch-up` : ""}`;
      let nextTxt = "";
      let pct = 0;

      if (cached?.now) {
        subTxt = `Now: ${cached.now.title} (${formatTime(cached.nowStartMs)}–${formatTime(cached.nowStopMs)})`;
        if (cached.next) {
          nextTxt = `Next: ${cached.next.title} (${formatTime(cached.nextStartMs)})`;
        }
        const dur = Math.max(1, cached.nowStopMs - cached.nowStartMs);
        pct = Math.max(0, Math.min(100, ((nowMs - cached.nowStartMs) / dur) * 100));
      } else if (cached?.next) {
        subTxt = `Next: ${cached.next.title} (${formatTime(cached.nextStartMs)})`;
      }

      const progBar = el("div", "qg-epg-progress");
      progBar.style.width = "100%";
      progBar.style.height = "3px";
      progBar.style.borderRadius = "99px";
      progBar.style.background = "rgba(255, 255, 255, 0.12)";
      progBar.style.overflow = "hidden";
      progBar.style.marginTop = "4px";

      const progFill = el("div", "qg-epg-progress-fill");
      progFill.style.height = "100%";
      progFill.style.width = `${pct}%`;
      progFill.style.background = "linear-gradient(90deg, var(--accent-cyan), var(--accent-emerald))";
      progBar.appendChild(progFill);

      meta.append(
        el("div", "ch-name", nameTxt),
        el("div", "ch-sub", subTxt),
      );
      if (nextTxt) {
        const nextEl = el("div", "ch-sub", nextTxt);
        nextEl.style.opacity = "0.78";
        meta.appendChild(nextEl);
      }
      meta.appendChild(progBar);

      const badges = el("div", "transport-controls");
      if (ch.isLocked) badges.appendChild(el("span", undefined, "🔒"));
      if (ch.isFavorite) {
        const star = el("span", undefined, "★");
        star.style.color = "var(--accent-amber)";
        badges.appendChild(star);
      }

      row.append(meta, badges);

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

  const moveChannelOrder = async (ch: ChannelItem, direction: "up" | "down" | "top") => {
    const s = store.get();
    if (s.selectedGroupId === "all" || s.selectedGroupId === "recent") return;
    const scope: "favorite" | "group" = s.selectedGroupId === "favorites" ? "favorite" : "group";

    const scoped = s.channels
      .filter((c) => !c.isHidden && (scope === "favorite" ? c.isFavorite : c.groupId === s.selectedGroupId))
      .sort((a, b) =>
        scope === "favorite"
          ? (a.favoriteOrder ?? 1e9) - (b.favoriteOrder ?? 1e9)
          : (a.groupOrder ?? 1e9) - (b.groupOrder ?? 1e9)
      );

    const orderedRefs = scoped.map((c) => c.channelRef);
    const idx = orderedRefs.indexOf(ch.channelRef);
    if (idx < 0) return;

    if (direction === "up") {
      if (idx === 0) return;
      [orderedRefs[idx - 1], orderedRefs[idx]] = [orderedRefs[idx], orderedRefs[idx - 1]];
    } else if (direction === "down") {
      if (idx >= orderedRefs.length - 1) return;
      [orderedRefs[idx], orderedRefs[idx + 1]] = [orderedRefs[idx + 1], orderedRefs[idx]];
    } else if (direction === "top") {
      if (idx === 0) return;
      const [ref] = orderedRefs.splice(idx, 1);
      orderedRefs.unshift(ref);
    }

    store.patchChannelOrders(scope, orderedRefs);
    await api.reorderChannels(scope, orderedRefs);
  };

  const openChannelContextMenu = (x: number, y: number, ch: ChannelItem) => {
    closeMenu();
    const menu = el("div", "context-menu glass-panel");
    menu.style.visibility = "hidden";

    const addItem = (label: string, fn: () => void) => {
      const btn = el("button", "context-item", label);
      btn.onclick = () => {
        closeMenu();
        fn();
      };
      menu.appendChild(btn);
    };

    addItem("▶ Watch Live", () => onTuneChannel(ch.id));
    addItem("⏺ Record Current Show", async () => {
      if (ch.isLocked) {
        const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
        if (!ok) return;
      }
      const cached = nowNextCache.get(ch.id);
      const nowMs = Date.now();
      const title = cached?.now?.title || `${ch.displayName} (Live)`;
      const startUtcMs = cached?.now ? cached.now.startUtcMs : nowMs;
      const stopUtcMs = cached?.now && cached.now.stopUtcMs > startUtcMs
        ? cached.now.stopUtcMs
        : nowMs + 3_600_000;
      try {
        const rec = await api.scheduleRecording({
          channelId: ch.id,
          title,
          startUtcMs,
          stopUtcMs,
        });
        store.upsertRecording(rec);
        showToast(`Recording scheduled: ${title}`, "ok");
      } catch (err) {
        showToast(String(err), "warn");
      }
    });
    addItem(ch.isFavorite ? "☆ Remove Favorite" : "★ Add to Favorites", async () => {
      const nextFav = !ch.isFavorite;
      store.patchChannelEdit(ch.channelRef, { isFavorite: nextFav });
      await api.saveChannelEdit({ channelRef: ch.channelRef, isFavorite: nextFav });
    });
    addItem("✎ Rename Channel", async () => {
      const next = window.prompt("Custom channel name (leave blank to reset):", ch.customName ?? ch.displayName);
      if (next !== null) {
        const trimmed = next.trim();
        store.patchChannelEdit(ch.channelRef, {
          customName: trimmed || null,
          displayName: trimmed || ch.providerName || ch.displayName,
        });
        await api.saveChannelEdit({ channelRef: ch.channelRef, customName: next });
      }
    });
    addItem("👁 Hide Channel", async () => {
      store.patchChannelEdit(ch.channelRef, { isHidden: true });
      await api.saveChannelEdit({ channelRef: ch.channelRef, isHidden: true });
      showToast(`Hid ${ch.displayName}`, "info");
    });
    addItem(ch.isLocked ? "🔓 Unlock Channel" : "🔒 Lock with PIN", async () => {
      const ok = await promptParentalPin("Confirm Parental PIN to change channel lock.", { scope: "lock_toggle" });
      if (!ok) return;
      const nextLocked = !ch.isLocked;
      store.patchChannelEdit(ch.channelRef, { isLocked: nextLocked });
      await api.saveChannelEdit({ channelRef: ch.channelRef, isLocked: nextLocked });
    });

    const mvSection = el("div");
    mvSection.style.padding = "6px 10px";
    mvSection.style.display = "flex";
    mvSection.style.flexDirection = "column";
    mvSection.style.gap = "6px";
    const mvLabel = el("div", "ch-sub", "⊞ Send to Multi-View Tile 1..9");
    const mvRow = el("div");
    mvRow.style.display = "grid";
    mvRow.style.gridTemplateColumns = "repeat(9, 1fr)";
    mvRow.style.gap = "3px";
    for (let t = 0; t < 9; t++) {
      const tileBtn = el("button", "btn-glass", String(t + 1));
      tileBtn.style.padding = "4px 0";
      tileBtn.style.fontSize = "11px";
      tileBtn.style.textAlign = "center";
      tileBtn.title = `Send to Multi-View Tile ${t + 1}`;
      tileBtn.onclick = (e) => {
        e.stopPropagation();
        closeMenu();
        onSendToMultiview(t, ch);
      };
      mvRow.appendChild(tileBtn);
    }
    mvSection.append(mvLabel, mvRow);
    menu.appendChild(mvSection);

    const s = store.get();
    if (s.selectedGroupId !== "all" && s.selectedGroupId !== "recent") {
      addItem("▲ Move Up", () => void moveChannelOrder(ch, "up"));
      addItem("▼ Move Down", () => void moveChannelOrder(ch, "down"));
      addItem("⤒ Move to Top", () => void moveChannelOrder(ch, "top"));
    }

    activeMenu = menu;
    document.body.appendChild(menu);

    const topMin = store.get().fullscreen ? 8 : 44;
    const pad = 8;
    menu.style.maxHeight = `${Math.max(120, window.innerHeight - topMin - pad)}px`;
    menu.style.overflowY = "auto";
    let rect = menu.getBoundingClientRect();
    const left = Math.max(pad, Math.min(x, window.innerWidth - rect.width - pad));
    const top = Math.max(topMin, Math.min(y, window.innerHeight - rect.height - pad));
    menu.style.left = `${left}px`;
    menu.style.top = `${top}px`;
    menu.style.visibility = "visible";

    store.pushModal("context-menu", closeMenu);
  };

  spacer.addEventListener("click", (e) => {
    const row = (e.target as HTMLElement | null)?.closest(".channel-row") as HTMLElement | null;
    const chId = row?.dataset.channelId;
    if (chId) {
      onTuneChannel(chId);
    }
  });

  sortSelect.onchange = () => {
    sortMode = sortSelect.value as LiveSortMode;
    store.updateUiPrefs({ liveSortMode: sortMode });
    computeChannels();
    chViewport.scrollTop = 0;
    renderVirtualRows();
    scheduleEpgRefresh();
  };

  chViewport.addEventListener(
    "scroll",
    () => {
      renderVirtualRows();
      scheduleEpgRefresh();
    },
    { passive: true }
  );

  filterIn.addEventListener("input", () => {
    computeChannels();
    chViewport.scrollTop = 0;
    renderVirtualRows();
    scheduleEpgRefresh();
  });

  // 30s tick for progress bars & stale Now/Next refresh
  window.setInterval(() => {
    if (store.get().activeView !== "quick-guide") return;
    renderVirtualRows();
    void refreshVisibleEpg();
  }, 30_000);

  store.subscribe(() => {
    const savedSort = store.get().uiPrefs.liveSortMode || "custom";
    if (savedSort !== sortMode) {
      sortMode = savedSort;
      sortSelect.value = sortMode;
    }
    if (store.get().activeView !== "quick-guide") return;
    renderGroups();
    computeChannels();
    renderVirtualRows();
    scheduleEpgRefresh();
  }, ["activeView", "sources", "groups", "channels", "recentIds", "selectedGroupId", "currentChannelId", "display", "uiPrefs"]);

  return panel;
}
