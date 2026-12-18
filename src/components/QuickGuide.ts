import { api } from "../api/tauri";
import { store, type AppStoreState } from "../state/store";
import type { ChannelItem, EpgProgram, LiveSortMode } from "../types";
import { clear, el, formatTime, showToast } from "../utils/dom";
import { promptDialog } from "./Dialog";
import { promptParentalPin } from "./PinModal";
import { cachedFallback, inViewFirst, onFallback, wantFallbacks, type FallbackRequest } from "../state/epgFallbackQueue";
import { guideKeys, guideMatchFor, programsByKey } from "../state/epgMappings";
import { openGuideMatchDialog } from "./GuideMatchDialog";
import { onGuideChanged } from "../state/guideChanges";

const getRowHeight = () => Math.max(84, Math.round(84 * Math.max(1, store.get().display.textScale || 1)));
const EPG_CACHE_TTL_MS = 60_000;
/** Pause in typing before the channel filter runs (P3-06). */
const FILTER_DEBOUNCE_MS = 150;
/** Same order as `localeCompare` without arguments, without building a collator per call. */
const nameCollator = new Intl.Collator();

interface NowNextEntry {
  now: EpgProgram | null;
  nowStartMs: number;
  nowStopMs: number;
  next: EpgProgram | null;
  nextStartMs: number;
  nextStopMs: number;
  fetchedAtMs: number;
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

  // Per-list index (P3-05): built once per channel list, so a category click filters nothing.
  let indexedList: ChannelItem[] | null = null;
  let shownChannels: ChannelItem[] = [];
  let byGroup = new Map<string, ChannelItem[]>();
  let favoriteCount = 0;
  /** Ordered lists by `selection|sort`, for the indexed list. */
  const orderedLists = new Map<string, ChannelItem[]>();
  const indexChannels = (channels: ChannelItem[]) => {
    if (indexedList === channels) return;
    indexedList = channels;
    shownChannels = [];
    byGroup = new Map();
    favoriteCount = 0;
    orderedLists.clear();
    for (const c of channels) {
      if (c.isHidden) continue;
      shownChannels.push(c);
      if (c.isFavorite) favoriteCount++;
      const list = byGroup.get(c.groupId);
      if (list) list.push(c);
      else byGroup.set(c.groupId, [c]);
    }
  };

  // Viewport metrics kept here: reading them from the DOM after a change forces a layout.
  let viewportTop = 0;
  let viewportHeight = 0;
  const setViewportTop = (top: number) => {
    viewportTop = top;
    chViewport.scrollTop = top;
  };
  new ResizeObserver(() => {
    const h = chViewport.clientHeight;
    if (h === viewportHeight) return;
    viewportHeight = h;
    // A taller pane (window resized) needs rows below the ones already drawn.
    if (store.get().activeView === "quick-guide") queueRowsDraw();
  }).observe(chViewport);
  let scrollEpgTimer: number | null = null;

  const nowNextCache = new Map<string, NowNextEntry>();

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

  const pickNowNext = (progs: EpgProgram[], offsetMs: number, nowMs: number): Omit<NowNextEntry, "fetchedAtMs"> => {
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

  /** The rows on screen and three either side; those on screen first (P3-08). */
  const getVisibleSlice = (): ChannelItem[] => {
    if (filteredChannels.length === 0) return [];
    const rowH = getRowHeight();
    const scrollTop = viewportTop;
    const viewH = viewportHeight || 520;
    const firstInView = Math.floor(scrollTop / rowH);
    const startIdx = Math.max(0, firstInView - 3);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / rowH) + 3);
    return inViewFirst(filteredChannels.slice(startIdx, endIdx + 1), firstInView - startIdx);
  };

  /** Channels asked for through the shared queue, to place their answers (P3-08). */
  const fallbackChannels = new Map<string, ChannelItem>();

  const refreshVisibleEpg = async () => {
    const s = store.get();
    if (s.activeView !== "quick-guide") return wantFallbacks("quick-guide", []);
    const visible = getVisibleSlice();
    if (visible.length === 0) return wantFallbacks("quick-guide", []);

    const nowMs = Date.now();
    const stale = visible.filter((ch) => {
      const cached = nowNextCache.get(ch.id);
      if (!cached) return true;
      if (cached.now && nowMs >= cached.nowStopMs) return true;
      return nowMs - cached.fetchedAtMs > EPG_CACHE_TTL_MS;
    });
    if (stale.length === 0) return wantFallbacks("quick-guide", []);

    let maxAbsOffsetMs = 0;
    for (const ch of stale) {
      const absOff = Math.abs(getChannelOffsetMs(ch));
      if (absOff > maxAbsOffsetMs) maxAbsOffsetMs = absOff;
    }

    const tvgIds = Array.from(new Set(stale.flatMap((c) => guideKeys(c))));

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
    const fallbackWanted: FallbackRequest[] = [];
    let anyUpdated = false;
    const setEntry = (ch: ChannelItem, progs: EpgProgram[]) => {
      nowNextCache.set(ch.id, { ...pickNowNext(progs, getChannelOffsetMs(ch), nowMs), fetchedAtMs: nowMs });
      anyUpdated = true;
    };

    for (const ch of stale) {
      const chProgs = programsByKey(ch, byTvg) ?? [];

      if (chProgs.length > 0) {
        setEntry(ch, chProgs);
        continue;
      }
      if (sourceById.get(ch.sourceId)?.sourceType !== "xtream") {
        if (!nowNextCache.has(ch.id)) setEntry(ch, []);
        continue;
      }
      // Xtream short EPG through the queue shared with the guide grid (P3-08): an answer is kept
      // 5 minutes and now/next is picked again from it; a channel without one is asked for.
      const req: FallbackRequest = { channelId: ch.id, mode: "short" };
      const cached = cachedFallback(req);
      if (cached !== undefined) setEntry(ch, cached);
      else {
        fallbackChannels.set(ch.id, ch);
        fallbackWanted.push(req);
      }
    }

    if (anyUpdated && store.get().activeView === "quick-guide") {
      // Now/next data arrives while the list may still be scrolling: redraw with the next
      // frame's draw instead of now, so a frame never draws the rows twice (P3-06).
      rowsStale = true;
      queueRowsDraw();
    }
    wantFallbacks("quick-guide", fallbackWanted);
  };


  const scheduleEpgRefresh = () => {
    if (scrollEpgTimer !== null) window.clearTimeout(scrollEpgTimer);
    scrollEpgTimer = window.setTimeout(() => {
      void refreshVisibleEpg();
    }, 150);
  };

  const orderedList = (sel: string): ChannelItem[] => {
    const s = store.get();
    if (sel === "recent") {
      // Recent order is the list's own; not cached, as it changes on every tune.
      const list = s.recentIds
        .map((id) => store.getChannelById(id))
        .filter((c): c is ChannelItem => c !== undefined && !c.isHidden);
      return sortMode === "custom" ? list : sortList(list);
    }
    const key = `${sel}|${sortMode}`;
    const cached = orderedLists.get(key);
    if (cached) return cached;
    let list: ChannelItem[];
    if (sel === "favorites") {
      list = shownChannels.filter((c) => c.isFavorite);
      if (sortMode === "custom") list.sort((a, b) => (a.favoriteOrder ?? 1e9) - (b.favoriteOrder ?? 1e9));
    } else if (sel === "all") {
      list = sortMode === "custom" ? shownChannels : shownChannels.slice();
    } else {
      list = (byGroup.get(sel) ?? []).slice();
      if (sortMode === "custom") list.sort((a, b) => (a.groupOrder ?? 1e9) - (b.groupOrder ?? 1e9));
    }
    if (sortMode !== "custom") sortList(list);
    orderedLists.set(key, list);
    return list;
  };

  /** Sorts in place by the chosen name or number order. */
  const sortList = (list: ChannelItem[]): ChannelItem[] => {
    if (sortMode === "az") {
      list.sort((a, b) => nameCollator.compare(a.displayName, b.displayName));
    } else if (sortMode === "za") {
      list.sort((a, b) => nameCollator.compare(b.displayName, a.displayName));
    } else if (sortMode === "num") {
      list.sort((a, b) => {
        const na = a.channelNumber > 0 ? a.channelNumber : 1e9;
        const nb = b.channelNumber > 0 ? b.channelNumber : 1e9;
        if (na !== nb) return na - nb;
        return nameCollator.compare(a.displayName, b.displayName);
      });
    }
    return list;
  };

  const computeChannels = () => {
    const s = store.get();
    indexChannels(s.channels);
    const q = filterIn.value.trim().toLowerCase();
    let list = orderedList(s.selectedGroupId);
    if (q) {
      list = list.filter(
        (c) =>
          c.displayName.toLowerCase().includes(q) ||
          c.groupTitle.toLowerCase().includes(q)
      );
    }
    filteredChannels = list;
  };

  // The category list keeps its buttons (P3-05): a toggle adds or removes one, a click moves
  // the active mark between two, and counts and names are updated in place.
  const groupButtons = new Map<string, HTMLElement>();
  let groupsFor: unknown[] | null = null;
  let activeGroupId: string | null = null;

  const markActiveGroup = (id: string) => {
    if (activeGroupId === id) return;
    if (activeGroupId !== null) groupButtons.get(activeGroupId)?.classList.remove("active");
    groupButtons.get(id)?.classList.add("active");
    activeGroupId = id;
  };

  const selectGroup = (id: string) => {
    setViewportTop(0);
    store.set({ selectedGroupId: id });
  };

  const makeGroupButton = (id: string, name: string, count: string, ellipsis: boolean): HTMLElement => {
    const btn = el("button", "qg-group-btn");
    const nameSpan = el("span", undefined, name);
    if (ellipsis) {
      nameSpan.style.overflow = "hidden";
      nameSpan.style.textOverflow = "ellipsis";
      nameSpan.style.whiteSpace = "nowrap";
    }
    btn.append(nameSpan, el("span", "panel-subtitle", count));
    btn.onclick = () => selectGroup(id);
    return btn;
  };

  const renderGroups = () => {
    const s = store.get();
    indexChannels(s.channels);
    const key: unknown[] = [s.groups, s.channels, s.recentIds, s.channelsPartial];
    if (groupsFor && key.every((v, i) => v === groupsFor![i])) {
      markActiveGroup(s.selectedGroupId);
      return;
    }
    groupsFor = key;

    // While only the first rows are loaded, the list's own counts are not known yet.
    const pending = s.channelsPartial;
    const wanted: [id: string, name: string, count: string, ellipsis: boolean][] = [
      ["all", "All Channels", pending ? "…" : String(shownChannels.length), false],
      ["favorites", "★ Favorites", pending ? "…" : String(favoriteCount), false],
      ["recent", "↺ Recent", String(s.recentIds.length), false],
    ];
    for (const g of s.groups) {
      if (!g.isHidden) wanted.push([g.id, g.displayName || g.name, String(g.channelCount), true]);
    }

    const wantedIds = new Set(wanted.map((w) => w[0]));
    for (const [id, btn] of groupButtons) {
      if (wantedIds.has(id)) continue;
      btn.remove();
      groupButtons.delete(id);
      if (activeGroupId === id) activeGroupId = null;
    }
    let cursor = groupList.firstChild;
    for (const [id, name, count, ellipsis] of wanted) {
      let btn = groupButtons.get(id);
      if (!btn) {
        btn = makeGroupButton(id, name, count, ellipsis);
        groupButtons.set(id, btn);
      } else {
        const [nameSpan, countSpan] = btn.children;
        if (nameSpan.textContent !== name) nameSpan.textContent = name;
        if (countSpan.textContent !== count) countSpan.textContent = count;
      }
      if (btn === cursor) cursor = cursor.nextSibling;
      else groupList.insertBefore(btn, cursor);
    }
    while (cursor) {
      const next = cursor.nextSibling;
      groupList.removeChild(cursor);
      cursor = next;
    }
    markActiveGroup(s.selectedGroupId);
  };

  // Rows on screen, by list index (P3-06): a scroll keeps the rows still in range and builds only
  // the new ones; a data change (`renderVirtualRows`) rebuilds them all.
  let shownRows = new Map<number, HTMLElement>();
  let shownStart = -1;
  let shownEnd = -1;
  let rowsStale = true;
  let drawQueued = false;

  /** Re-draws every row now (the list or its data changed). */
  const renderVirtualRows = () => {
    rowsStale = true;
    drawRows();
  };

  /** Scrolls and resizes: at most one draw per animation frame (P3-06). */
  const queueRowsDraw = () => {
    if (drawQueued) return;
    drawQueued = true;
    requestAnimationFrame(() => {
      drawQueued = false;
      drawRows();
    });
  };

  const drawRows = () => {
    const s = store.get();
    const rowH = getRowHeight();
    const height = `${filteredChannels.length * rowH}px`;
    if (spacer.style.height !== height) spacer.style.height = height;

    if (filteredChannels.length === 0) {
      clear(spacer);
      shownRows = new Map();
      shownStart = shownEnd = -1;
      rowsStale = false;
      const empty = el("p", "panel-subtitle", s.sources.length === 0 ? "No accounts linked yet. Open Settings → Accounts to add one." : "No channels match this filter.");
      empty.style.padding = "20px";
      spacer.appendChild(empty);
      return;
    }

    const scrollTop = viewportTop;
    const viewH = viewportHeight || 520;
    const startIdx = Math.max(0, Math.floor(scrollTop / rowH) - 3);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / rowH) + 3);
    if (!rowsStale && startIdx === shownStart && endIdx === shownEnd) return;

    if (rowsStale) {
      clear(spacer);
      shownRows = new Map();
    }
    const nowMs = Date.now();
    const kept = shownRows;
    const next = new Map<number, HTMLElement>();
    const fresh = document.createDocumentFragment();
    for (let i = startIdx; i <= endIdx; i++) {
      let row = kept.get(i);
      if (row) kept.delete(i);
      else fresh.appendChild((row = buildRow(filteredChannels[i], i, s, rowH, nowMs)));
      next.set(i, row);
    }
    for (const old of kept.values()) old.remove();
    spacer.appendChild(fresh);
    shownRows = next;
    shownStart = startIdx;
    shownEnd = endIdx;
    rowsStale = false;
  };

  const buildRow = (ch: ChannelItem, i: number, s: AppStoreState, rowH: number, nowMs: number): HTMLElement => {
    const row = el(
      "div",
      ch.id === s.currentChannelId ? "channel-row playing" : "channel-row"
    );
    row.dataset.channelId = ch.id;
    row.dataset.idx = String(i);
    row.style.top = "0";
    row.style.transform = `translateY(${i * rowH}px)`;
    row.style.height = `${rowH - 6}px`;

    if (ch.logoUrl) {
      const img = el("img", "ch-logo") as HTMLImageElement;
      img.loading = "lazy";
      img.decoding = "async";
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

    return row;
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
      const next = await promptDialog({
        title: "Rename channel",
        label: "Custom channel name (leave blank to reset)",
        value: ch.customName ?? ch.displayName,
      });
      if (next !== null) {
        const trimmed = next.trim();
        store.patchChannelEdit(ch.channelRef, {
          customName: trimmed || null,
          displayName: trimmed || ch.providerName || ch.displayName,
        });
        await api.saveChannelEdit({ channelRef: ch.channelRef, customName: trimmed });
      }
    });
    addItem(guideMatchFor(ch.channelRef) ? "📺 Change Guide Match…" : "📺 Match Guide Channel…", () =>
      openGuideMatchDialog(ch)
    );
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

    // Below the title bar, which is on screen whenever menus are (P3-19).
    const topMin = 44;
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
    setViewportTop(0);
    renderVirtualRows();
    scheduleEpgRefresh();
  };

  chViewport.addEventListener(
    "scroll",
    () => {
      viewportTop = chViewport.scrollTop;
      queueRowsDraw();
      scheduleEpgRefresh();
    },
    { passive: true }
  );

  // The list is filtered once typing pauses (P3-06).
  let filterTimer: number | null = null;
  filterIn.addEventListener("input", () => {
    if (filterTimer !== null) window.clearTimeout(filterTimer);
    filterTimer = window.setTimeout(() => {
      filterTimer = null;
      computeChannels();
      setViewportTop(0);
      renderVirtualRows();
      scheduleEpgRefresh();
    }, FILTER_DEBOUNCE_MS);
  });

  // 30s tick for progress bars & stale Now/Next refresh
  window.setInterval(() => {
    if (store.get().activeView !== "quick-guide") return;
    rowsStale = true;
    queueRowsDraw();
    void refreshVisibleEpg();
  }, 30_000);

  onFallback("quick-guide", (req, programs) => {
    const ch = fallbackChannels.get(req.channelId);
    if (!ch) return;
    fallbackChannels.delete(req.channelId);
    const tNow = Date.now();
    // A failure shows no programme until the entry is stale (60 s) and the channel is asked for
    // again, by when the queue's 60 s failure cooldown has passed.
    nowNextCache.set(ch.id, { ...pickNowNext(programs ?? [], getChannelOffsetMs(ch), tNow), fetchedAtMs: tNow });
    if (store.get().activeView !== "quick-guide") return;
    rowsStale = true;
    queueRowsDraw();
  });

  // After a guide import or a match change every row asks again; rows keep what they show until
  // the answer arrives (P4-12).
  onGuideChanged(() => {
    for (const entry of nowNextCache.values()) entry.fetchedAtMs = 0;
    if (store.get().activeView === "quick-guide") scheduleEpgRefresh();
  });

  store.subscribe(() => {
    const savedSort = store.get().uiPrefs.liveSortMode || "custom";
    if (savedSort !== sortMode) {
      sortMode = savedSort;
      sortSelect.value = sortMode;
    }
    if (store.get().activeView !== "quick-guide") return wantFallbacks("quick-guide", []);
    renderGroups();
    computeChannels();
    renderVirtualRows();
    scheduleEpgRefresh();
  }, ["activeView", "sources", "groups", "channels", "channelsPartial", "recentIds", "selectedGroupId", "currentChannelId", "display", "uiPrefs"]);

  return panel;
}
