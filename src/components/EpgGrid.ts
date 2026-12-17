import { api } from "../api/tauri";
import { store, type AppStoreState } from "../state/store";
import type { ChannelItem, EpgProgram } from "../types";
import { clear, el, formatTime, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";
import { isCancelledError } from "../state/jobs";
import { cachedFallback, clearFallbacks, inViewFirst, onFallback, wantFallbacks, type FallbackRequest } from "../state/epgFallbackQueue";
import { guideKeys, programsByKey } from "../state/epgMappings";
import { onGuideChanged } from "../state/guideChanges";
import { startDownload } from "../state/downloads";

const getRowHeight = () => Math.max(62, Math.round(62 * Math.max(1, store.get().display.textScale || 1)));
const WINDOW_HOURS = 6;
const PX_PER_MIN = 4.2;
const OVERSCAN_ROWS = 4;
const CHANNEL_CELL_WIDTH = 210;
const DAY_MIN_OFFSET = -7;
const DAY_MAX_OFFSET = 3;

interface RowContext {
  s: AppStoreState;
  rowH: number;
  nowMs: number;
  startMs: number;
  endMs: number;
  trackWidth: number;
  reminderKeys: Set<string>;
  recordingKeys: Set<string>;
}

export function createEpgGrid(onTuneChannel: (id: string) => void): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  const header = el("div", "panel-header");
  const titleWrap = el("div");
  titleWrap.append(
    el("h2", "panel-title", "TV Guide"),
    el("p", "panel-subtitle", "Click a program for details, Catch-Up, Record, or Reminder · Shift+Wheel scrolls timeline")
  );

  const navControls = el("div", "transport-controls");
  const daySelect = el("select", "input-field") as HTMLSelectElement;
  daySelect.style.width = "auto";
  daySelect.style.minWidth = "130px";
  const prevBtn = el("button", "btn-glass", "◀ -2h");
  const nowBtn = el("button", "btn-primary", "● Now");
  const nextBtn = el("button", "btn-glass", "+2h ▶");
  const refreshBtn = el("button", "btn-glass", "↻ Refresh");
  navControls.append(daySelect, prevBtn, nowBtn, nextBtn, refreshBtn);

  const catRow = el("div", "chip-row");
  catRow.style.width = "100%";
  header.append(titleWrap, navControls, catRow);

  const gridScroll = el("div", "epg-grid-scroll");
  const timeBar = el("div", "epg-time-bar");
  const virtualSpacer = el("div", "epg-virtual-spacer");
  virtualSpacer.style.position = "relative";

  const nowLine = el("div", "epg-now-line");
  nowLine.style.position = "absolute";
  nowLine.style.top = "0";
  nowLine.style.bottom = "0";
  nowLine.style.width = "2px";
  nowLine.style.background = "var(--accent-red, #ff4558)";
  nowLine.style.boxShadow = "0 0 8px rgba(255, 69, 88, 0.75)";
  nowLine.style.zIndex = "4";
  nowLine.style.pointerEvents = "none";
  nowLine.style.display = "none";

  const rowsLayer = el("div");
  rowsLayer.style.position = "relative";
  rowsLayer.style.width = "100%";
  rowsLayer.style.height = "100%";
  virtualSpacer.append(rowsLayer, nowLine);

  const synopsis = el("div", "epg-synopsis-dock");
  const synInfo = el("div");
  synInfo.style.flex = "1";
  synInfo.style.minWidth = "0";
  const synTitle = el("div", "ch-name", "Select a program in the grid");
  const synMeta = el("div", "ch-sub", "");
  const synDesc = el("p", "panel-subtitle", "");
  synInfo.append(synTitle, synMeta, synDesc);

  const synActions = el("div", "transport-controls");
  const watchBtn = el("button", "btn-primary", "▶ Watch Live");
  const catchupBtn = el("button", "btn-glass", "↺ Catch-Up");
  const recordBtn = el("button", "btn-glass", "⏺ Record");
  const remindBtn = el("button", "btn-glass", "🔔 Remind Me");
  const favBtn = el("button", "btn-glass", "★ Favorite");
  const downloadBtn = el("button", "btn-glass", "⬇ Download");
  synActions.append(watchBtn, catchupBtn, recordBtn, downloadBtn, remindBtn, favBtn);
  synopsis.append(synInfo, synActions);

  panel.append(header, gridScroll, synopsis);

  let selectedChannel: ChannelItem | null = null;
  let selectedProgram: EpgProgram | null = null;
  let selectedProgramKey: string | null = null;
  let selectedBlockEl: HTMLElement | null = null;
  let focusedChannelIdx = 0;

  const makeProgramKey = (chId: string, p: EpgProgram): string =>
    `${chId}:${p.startUtcMs}:${p.stopUtcMs}`;

  let windowStartMs = Math.floor(Date.now() / 1800_000) * 1800_000 - 3600_000;
  let filteredChannels: ChannelItem[] = [];
  const byTvg = new Map<string, EpgProgram[]>();

  let storeDebounceTimer: number | null = null;
  let scrollFetchTimer: number | null = null;
  let refreshing = false;
  let renderVersion = 0;

  const getBoundsMs = () => {
    const todayStart = new Date();
    todayStart.setHours(0, 0, 0, 0);
    const minMs = todayStart.getTime() + DAY_MIN_OFFSET * 86_400_000;
    const maxMs = todayStart.getTime() + (DAY_MAX_OFFSET + 1) * 86_400_000 - WINDOW_HOURS * 3600_000;
    return { todayStartMs: todayStart.getTime(), minMs, maxMs };
  };

  const clampWindowStart = (ms: number): number => {
    const { minMs, maxMs } = getBoundsMs();
    return Math.max(minMs, Math.min(maxMs, ms));
  };

  const populateDaySelect = () => {
    const { todayStartMs } = getBoundsMs();
    clear(daySelect);
    for (let d = DAY_MIN_OFFSET; d <= DAY_MAX_OFFSET; d++) {
      const dayMs = todayStartMs + d * 86_400_000;
      const date = new Date(dayMs);
      let label: string;
      if (d === 0) label = "Today";
      else if (d === -1) label = "Yesterday";
      else if (d === 1) label = "Tomorrow";
      else label = date.toLocaleDateString([], { weekday: "short", month: "short", day: "numeric" });
      const opt = el("option", undefined, label) as HTMLOptionElement;
      opt.value = String(d);
      daySelect.appendChild(opt);
    }
    const diffDays = Math.round((windowStartMs - todayStartMs) / 86_400_000);
    const clampedDay = Math.max(DAY_MIN_OFFSET, Math.min(DAY_MAX_OFFSET, diffDays));
    daySelect.value = String(clampedDay);
  };

  const updateNowLine = () => {
    const nowMs = Date.now();
    const endMs = windowStartMs + WINDOW_HOURS * 3600_000;
    if (nowMs >= windowStartMs && nowMs <= endMs && filteredChannels.length > 0) {
      const leftPx = CHANNEL_CELL_WIDTH + ((nowMs - windowStartMs) / 60_000) * PX_PER_MIN;
      nowLine.style.left = `${leftPx}px`;
      nowLine.style.display = "block";
    } else {
      nowLine.style.display = "none";
    }
  };

  const refreshGuideAndChannels = async () => {
    if (refreshing) return;
    refreshing = true;
    try {
      const activeSources = store.get().sources.filter((x) => x.isActive);
      if (!activeSources.length) {
        showToast("No active sources to refresh.", "warn");
        return;
      }
      showToast("Refreshing TV guide & channels...", "ok");
      for (const src of activeSources) {
        await api.refreshSourceCatalog(src.id);
      }
      byTvg.clear();
      clearFallbacks();
      await store.reloadCatalogData();
      await renderGrid(true);
      showToast("TV guide & channels refreshed", "ok");
    } catch (err) {
      if (isCancelledError(err)) showToast("Refresh cancelled; previous data kept", "warn");
      else showToast(`Refresh failed: ${err}`, "warn");
    } finally {
      refreshing = false;
    }
  };

  const makeRefreshBtn = () => {
    const btn = el("button", "btn-primary", "↻ Refresh Guide & Channels");
    btn.onclick = () => void refreshGuideAndChannels();
    return btn;
  };

  const openFromStartChooser = (ch: ChannelItem, p: EpgProgram, adjStart: number, adjStop: number) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(440px, 92vw)";

    card.appendChild(el("h3", "panel-title", p.title));
    card.appendChild(
      el(
        "p",
        "panel-subtitle",
        `${ch.displayName} · ${formatTime(adjStart)} – ${formatTime(adjStop)} · This program is currently airing with Catch-Up archive available.`
      )
    );

    const actions = el("div", "transport-controls");
    actions.style.justifyContent = "flex-end";
    actions.style.flexWrap = "wrap";

    const cancelBtn = el("button", "btn-glass", "Cancel");
    const startBtn = el("button", "btn-glass", "↺ Watch from the Start");
    const liveBtn = el("button", "btn-primary", "▶ Watch Live");

    const close = () => {
      backdrop.remove();
      store.popModal("from-start");
    };

    cancelBtn.onclick = close;
    liveBtn.onclick = () => {
      close();
      onTuneChannel(ch.id);
    };
    startBtn.onclick = async () => {
      close();
      if (ch.isLocked) {
        const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
        if (!ok) return;
      }
      try {
        await api.playCatchup(ch.id, p.title, p.startUtcMs, p.stopUtcMs);
        store.set({ activeView: "live" });
      } catch (err) {
        showToast(String(err), "warn");
      }
    };

    backdrop.onclick = (e) => {
      if (e.target === backdrop) close();
    };

    actions.append(cancelBtn, startBtn, liveBtn);
    card.appendChild(actions);
    backdrop.appendChild(card);
    store.pushModal("from-start", close);
    document.body.appendChild(backdrop);
  };

  const selectProgram = (ch: ChannelItem, p: EpgProgram, adjStart: number, adjStop: number, blockEl?: HTMLElement) => {
    selectedChannel = ch;
    selectedProgram = p;
    selectedProgramKey = makeProgramKey(ch.id, p);
    if (selectedBlockEl && selectedBlockEl !== blockEl) {
      selectedBlockEl.classList.remove("selected");
    }
    if (blockEl) {
      blockEl.classList.add("selected");
      selectedBlockEl = blockEl;
    } else {
      selectedBlockEl = null;
    }
    const nowMs = Date.now();
    const isNowWithCatchup =
      ch.catchupDays > 0 &&
      adjStart <= nowMs &&
      adjStop > nowMs &&
      adjStart >= nowMs - ch.catchupDays * 86_400_000;
    catchupBtn.textContent = isNowWithCatchup ? "↺ Watch from the Start" : "↺ Catch-Up";
    synTitle.textContent = p.title;
    synMeta.textContent = `${ch.displayName} · ${formatTime(adjStart)} – ${formatTime(adjStop)}${p.episode ? " · " + p.episode : ""}`;
    synDesc.textContent = p.description || "No description provided.";
  };

  watchBtn.onclick = () => {
    if (selectedChannel) onTuneChannel(selectedChannel.id);
  };

  catchupBtn.onclick = async () => {
    if (!selectedChannel || !selectedProgram) {
      showToast("Select a program in the guide for Catch-Up.", "info");
      return;
    }
    const nowMs = Date.now();
    const offsetMs = getChannelOffsetMs(selectedChannel);
    const adjStart = selectedProgram.startUtcMs + offsetMs;
    if (selectedChannel.catchupDays <= 0 && !selectedChannel.catchupType) {
      showToast(`${selectedChannel.displayName} does not have Catch-Up archive.`, "info");
      return;
    }
    if (adjStart > nowMs) {
      showToast("Catch-Up is only available for live or past programs.", "info");
      return;
    }
    if (selectedChannel.isLocked) {
      const ok = await promptParentalPin(`"${selectedChannel.displayName}" is locked.`, {
        channelId: selectedChannel.id,
      });
      if (!ok) return;
    }
    try {
      await api.playCatchup(
        selectedChannel.id,
        selectedProgram.title,
        selectedProgram.startUtcMs,
        selectedProgram.stopUtcMs
      );
      store.set({ activeView: "live" });
    } catch (err) {
      showToast(String(err), "warn");
    }
  };

  // P4-11: a programme that has ended, on a channel with catch-up, downloads from the archive.
  downloadBtn.onclick = async () => {
    const ch = selectedChannel;
    const p = selectedProgram;
    if (!ch || !p) {
      showToast("Select a past program in the guide to download it.", "info");
      return;
    }
    if (ch.catchupDays <= 0 && !ch.catchupType) {
      showToast(`${ch.displayName} does not have Catch-Up archive.`, "info");
      return;
    }
    const offsetMs = getChannelOffsetMs(ch);
    if (p.stopUtcMs + offsetMs > Date.now()) {
      showToast("Only a program that has ended can be downloaded.", "info");
      return;
    }
    if (ch.isLocked) {
      const ok = await promptParentalPin(`"${ch.displayName}" is locked.`, { channelId: ch.id });
      if (!ok) return;
    }
    const start = new Date(p.startUtcMs + offsetMs);
    await startDownload({
      kind: "catchup",
      refId: ch.id,
      title: `${ch.displayName} · ${p.title}`,
      subtitle: `${start.toLocaleDateString()} ${formatTime(p.startUtcMs + offsetMs)}`,
      startUtcMs: p.startUtcMs,
      stopUtcMs: p.stopUtcMs,
    });
  };

  recordBtn.onclick = async () => {
    const fallbackCh =
      selectedChannel ??
      filteredChannels[focusedChannelIdx] ??
      store.getChannelById(store.get().currentChannelId) ??
      null;
    if (!fallbackCh) {
      showToast("No channel available to record.", "info");
      return;
    }

    let targetProg = selectedProgram;
    if (!targetProg || selectedChannel?.id !== fallbackCh.id) {
      const endMs = windowStartMs + WINDOW_HOURS * 3600_000;
      const progs = getChannelPrograms(fallbackCh, endMs);
      const offsetMs = getChannelOffsetMs(fallbackCh);
      const nowMs = Date.now();
      targetProg =
        (selectedProgramKey
          ? progs.find((p) => makeProgramKey(fallbackCh.id, p) === selectedProgramKey)
          : undefined) ??
        progs.find((p) => p.startUtcMs + offsetMs <= nowMs && p.stopUtcMs + offsetMs > nowMs) ??
        progs.find((p) => p.startUtcMs + offsetMs >= nowMs) ??
        null;
    }

    if (fallbackCh.isLocked) {
      const ok = await promptParentalPin(`"${fallbackCh.displayName}" is locked.`, {
        channelId: fallbackCh.id,
      });
      if (!ok) return;
    }

    const nowMs = Date.now();
    const recTitle = targetProg ? targetProg.title : `${fallbackCh.displayName} (Live)`;
    const startUtcMs = targetProg ? targetProg.startUtcMs : nowMs;
    const stopUtcMs =
      targetProg && targetProg.stopUtcMs > startUtcMs ? targetProg.stopUtcMs : nowMs + 3_600_000;

    try {
      const rec = await api.scheduleRecording({
        channelId: fallbackCh.id,
        title: recTitle,
        startUtcMs,
        stopUtcMs,
      });
      store.upsertRecording(rec);
      showToast(`Recording scheduled: ${recTitle}`, "ok");
      renderVisibleRows();
    } catch (err) {
      showToast(String(err), "warn");
    }
  };

  remindBtn.onclick = async () => {
    if (!selectedChannel || !selectedProgram) return;
    const reminder = {
      id: `rem:${selectedChannel.id}:${selectedProgram.startUtcMs}`,
      channelId: selectedChannel.id,
      channelRef: selectedChannel.channelRef,
      channelName: selectedChannel.displayName,
      title: selectedProgram.title,
      startUtcMs: selectedProgram.startUtcMs,
      stopUtcMs: selectedProgram.stopUtcMs,
      fired: false,
    };
    store.upsertReminder(reminder);
    await api.addReminder(reminder);
    showToast(`Reminder set for ${selectedProgram.title}`, "ok");
    renderVisibleRows();
  };

  favBtn.onclick = async () => {
    if (!selectedChannel) return;
    const nextFav = !selectedChannel.isFavorite;
    selectedChannel = { ...selectedChannel, isFavorite: nextFav };
    store.patchChannelEdit(selectedChannel.channelRef, { isFavorite: nextFav });
    await api.saveChannelEdit({
      channelRef: selectedChannel.channelRef,
      isFavorite: nextFav,
    });
  };

  const shiftWindow = (deltaHours: number) => {
    windowStartMs = clampWindowStart(windowStartMs + deltaHours * 3600_000);
    populateDaySelect();
    void renderGrid(true);
  };

  const jumpToNow = () => {
    windowStartMs = clampWindowStart(Math.floor(Date.now() / 1800_000) * 1800_000 - 3600_000);
    populateDaySelect();
    gridScroll.scrollLeft = 0;
    void renderGrid(true);
  };

  daySelect.onchange = () => {
    const d = Number(daySelect.value);
    const { todayStartMs } = getBoundsMs();
    if (d === 0) {
      jumpToNow();
      return;
    }
    const curDate = new Date(windowStartMs);
    const timeOfDayMs = (curDate.getHours() * 60 + curDate.getMinutes()) * 60_000;
    windowStartMs = clampWindowStart(todayStartMs + d * 86_400_000 + timeOfDayMs);
    void renderGrid(true);
  };

  prevBtn.onclick = () => shiftWindow(-2);
  nowBtn.onclick = () => jumpToNow();
  nextBtn.onclick = () => shiftWindow(2);
  refreshBtn.onclick = () => void refreshGuideAndChannels();

  gridScroll.addEventListener("wheel", (e) => {
    if (e.shiftKey && e.deltaY !== 0) {
      e.preventDefault();
      gridScroll.scrollLeft += e.deltaY;
    }
  });

  const getVisibleRange = () => {
    const rowH = getRowHeight();
    const scrollTop = gridScroll.scrollTop;
    const viewH = gridScroll.clientHeight || 520;
    const startIdx = Math.max(0, Math.floor(scrollTop / rowH) - OVERSCAN_ROWS);
    const endIdx = Math.min(filteredChannels.length - 1, Math.ceil((scrollTop + viewH) / rowH) + OVERSCAN_ROWS);
    return { startIdx, endIdx };
  };

  const getChannelOffsetMs = (ch: ChannelItem): number => {
    const s = store.get();
    const globalOffsetMin = (s.display as { globalEpgOffsetMinutes?: number }).globalEpgOffsetMinutes ?? 0;
    const src = s.sources.find((x) => x.id === ch.sourceId);
    const sourceOffsetMin = src?.epgOffsetMinutes || 0;
    return (sourceOffsetMin + globalOffsetMin + (ch.tvgShiftMinutes || 0)) * 60_000;
  };

  const getChannelPrograms = (ch: ChannelItem, endMs: number): EpgProgram[] => {
    const xmltv = programsByKey(ch, byTvg);
    if (xmltv) return xmltv;
    return cachedFallback({ channelId: ch.id, mode: "table", fromMs: windowStartMs, toMs: endMs }) ?? [];
  };

  // Rows on screen, by list index (P3-06): a vertical scroll keeps the rows still in range and
  // builds only the new ones; a data or selection change (`renderVisibleRows`) rebuilds them all.
  let shownRows = new Map<number, HTMLElement>();
  let shownStart = -1;
  let shownEnd = -1;
  let rowsStale = true;
  let drawQueued = false;

  /** Re-draws every row now (channels, programmes, selection, reminders or recordings changed). */
  const renderVisibleRows = () => {
    rowsStale = true;
    drawRows();
  };

  /** Vertical scrolls: at most one draw per animation frame (P3-06). */
  const queueRowsDraw = () => {
    if (drawQueued) return;
    drawQueued = true;
    requestAnimationFrame(() => {
      drawQueued = false;
      drawRows();
    });
  };

  const drawRows = () => {
    if (filteredChannels.length === 0) {
      clear(rowsLayer);
      shownRows = new Map();
      shownStart = shownEnd = -1;
      selectedBlockEl = null;
      rowsStale = false;
      return;
    }
    const { startIdx, endIdx } = getVisibleRange();
    if (!rowsStale && startIdx === shownStart && endIdx === shownEnd) return;
    if (rowsStale) {
      clear(rowsLayer);
      shownRows = new Map();
      selectedBlockEl = null;
    }

    const s = store.get();
    const ctx: RowContext = {
      s,
      rowH: getRowHeight(),
      nowMs: Date.now(),
      startMs: windowStartMs,
      endMs: windowStartMs + WINDOW_HOURS * 3600_000,
      trackWidth: WINDOW_HOURS * 60 * PX_PER_MIN,
      reminderKeys: new Set(s.reminders.map((r) => `${r.channelId}:${r.startUtcMs}`)),
      recordingKeys: new Set(
        s.recordings
          .filter((rec) => rec.state !== "cancelled" && rec.state !== "failed")
          .map((rec) => `${rec.channelId}:${rec.startUtcMs}`)
      ),
    };
    const kept = shownRows;
    const next = new Map<number, HTMLElement>();
    const fresh = document.createDocumentFragment();
    for (let i = startIdx; i <= endIdx; i++) {
      let row = kept.get(i);
      if (row) kept.delete(i);
      else fresh.appendChild((row = buildRow(filteredChannels[i], i, ctx)));
      next.set(i, row);
    }
    for (const old of kept.values()) old.remove();
    if (selectedBlockEl && !selectedBlockEl.isConnected) selectedBlockEl = null;
    rowsLayer.appendChild(fresh);
    shownRows = next;
    shownStart = startIdx;
    shownEnd = endIdx;
    rowsStale = false;
    updateNowLine();
  };

  const buildRow = (ch: ChannelItem, i: number, ctx: RowContext): HTMLElement => {
    const { s, rowH, nowMs, startMs, endMs, trackWidth, reminderKeys, recordingKeys } = ctx;
    const row = el("div", "epg-row");
    row.style.position = "absolute";
    row.style.left = "0";
    row.style.top = "0";
    row.style.transform = `translateY(${i * rowH}px)`;
    row.style.height = `${rowH}px`;
    row.style.width = `${CHANNEL_CELL_WIDTH + trackWidth}px`;

    const chCell = el("div", "epg-ch-cell");
    const nameSpan = el("span", "ch-name", ch.displayName);
    nameSpan.style.flex = "1";
    nameSpan.style.minWidth = "0";
    chCell.appendChild(nameSpan);

    const chBadges = el("span");
    chBadges.style.display = "inline-flex";
    chBadges.style.alignItems = "center";
    chBadges.style.gap = "4px";
    chBadges.style.flexShrink = "0";
    if (ch.id === s.currentChannelId) {
      const activeIcon = el("span", undefined, "🔊");
      activeIcon.title = "Active channel";
      chBadges.appendChild(activeIcon);
    }
    if (ch.isFavorite) {
      const favIcon = el("span", undefined, "★");
      favIcon.style.color = "var(--accent-amber)";
      favIcon.title = "Favorite";
      chBadges.appendChild(favIcon);
    }
    if (ch.isLocked) {
      const lockIcon = el("span", undefined, "🔒");
      lockIcon.title = "Locked";
      chBadges.appendChild(lockIcon);
    }
    if (chBadges.childNodes.length > 0) chCell.appendChild(chBadges);
    chCell.onclick = () => {
      focusedChannelIdx = i;
      const chProgsNow = getChannelPrograms(ch, endMs);
      const offMs = getChannelOffsetMs(ch);
      const liveP = chProgsNow.find((p) => p.startUtcMs + offMs <= nowMs && p.stopUtcMs + offMs > nowMs);
      if (liveP) {
        selectProgram(ch, liveP, liveP.startUtcMs + offMs, liveP.stopUtcMs + offMs);
      } else {
        selectedChannel = ch;
        selectedProgram = null;
        selectedProgramKey = null;
        catchupBtn.textContent = "↺ Catch-Up";
      }
      onTuneChannel(ch.id);
    };

    const track = el("div", "epg-prog-track");
    track.style.width = `${trackWidth}px`;

    const chProgs = getChannelPrograms(ch, endMs);
    const totalOffsetMs = getChannelOffsetMs(ch);

    if (chProgs.length === 0) {
      const placeholder = el("div", "epg-prog-block");
      placeholder.style.left = "4px";
      placeholder.style.width = `${trackWidth - 8}px`;
      placeholder.append(el("div", "ch-name", ch.displayName), el("div", "ch-sub", "No EPG data"));
      placeholder.onclick = () => {
        focusedChannelIdx = i;
        selectedChannel = ch;
        selectedProgram = null;
        selectedProgramKey = null;
        catchupBtn.textContent = "↺ Catch-Up";
        synTitle.textContent = ch.displayName;
        synMeta.textContent = ch.groupTitle;
        synDesc.textContent = "Click Watch Live to tune this channel.";
      };
      track.appendChild(placeholder);
    } else {
      for (const p of chProgs) {
        const adjStart = p.startUtcMs + totalOffsetMs;
        const adjStop = p.stopUtcMs + totalOffsetMs;
        if (adjStop <= startMs || adjStart >= endMs) continue;

        const left = Math.max(0, ((adjStart - startMs) / 60_000) * PX_PER_MIN);
        const right = Math.min(trackWidth, ((adjStop - startMs) / 60_000) * PX_PER_MIN);
        const w = Math.max(40, right - left - 3);
        const isNow = nowMs >= adjStart && nowMs < adjStop;
        const isSelected = selectedProgramKey === makeProgramKey(ch.id, p);

        let cls = "epg-prog-block";
        if (isNow) cls += " live-now";
        if (isSelected) cls += " selected";

        const block = el("div", cls);
        block.style.left = `${left}px`;
        block.style.width = `${w}px`;
        if (isSelected) selectedBlockEl = block;

        const canCatchup =
          ch.catchupDays > 0 &&
          adjStart <= nowMs &&
          adjStart >= nowMs - ch.catchupDays * 86_400_000;
        const hasReminder = reminderKeys.has(`${ch.id}:${p.startUtcMs}`);
        const hasRecording = recordingKeys.has(`${ch.id}:${p.startUtcMs}`);

        const badgePrefix = [canCatchup ? "↺" : "", hasReminder ? "⏰" : "", hasRecording ? "⏺" : ""]
          .filter(Boolean)
          .join(" ");
        const titleText = badgePrefix ? `${badgePrefix} ${p.title}` : p.title;

        block.append(
          el("div", "ch-name", titleText),
          el("div", "ch-sub", `${formatTime(adjStart)} – ${formatTime(adjStop)}`)
        );
        block.onclick = () => {
          focusedChannelIdx = i;
          selectProgram(ch, p, adjStart, adjStop, block);
          if (isNow && canCatchup) {
            openFromStartChooser(ch, p, adjStart, adjStop);
          }
        };
        track.appendChild(block);
      }
    }

    row.append(chCell, track);
    return row;
  };

  const fetchVisibleEpg = async (version: number) => {
    if (filteredChannels.length === 0) return wantFallbacks("guide", []);
    const s = store.get();
    const { startIdx, endIdx } = getVisibleRange();
    const visible = filteredChannels.slice(startIdx, endIdx + 1);
    if (visible.length === 0) return wantFallbacks("guide", []);

    const startMs = windowStartMs;
    const endMs = startMs + WINDOW_HOURS * 3600_000;
    const sourceById = new Map(s.sources.map((src) => [src.id, src]));

    let maxAbsOffsetMs = 0;
    for (const ch of visible) {
      const absOff = Math.abs(getChannelOffsetMs(ch));
      if (absOff > maxAbsOffsetMs) maxAbsOffsetMs = absOff;
    }

    const tvgIds = Array.from(new Set(visible.flatMap((c) => guideKeys(c))));

    if (tvgIds.length > 0) {
      try {
        const programs = await api.queryEpgWindow(tvgIds, startMs, endMs, maxAbsOffsetMs);
        if (version !== renderVersion) return;
        for (const p of programs) {
          const key = p.channelTvgId.trim().toLowerCase();
          if (!key) continue;
          const list = byTvg.get(key) ?? [];
          if (!list.some((x) => x.startUtcMs === p.startUtcMs && x.title === p.title)) {
            list.push(p);
            byTvg.set(key, list);
          }
        }
        // Programmes arrive while the guide may still be scrolling: redraw in the next frame's
        // draw, with the scroll, rather than now, so a frame never draws the rows twice (P3-06).
        rowsStale = true;
        queueRowsDraw();
      } catch {
        // ignore transient EPG query error
      }
    }

    // Xtream get_simple_data_table fallback for the shown Xtream channels with no XMLTV, through
    // the queue shared with the Quick Guide (P3-08): two calls at a time, 200 ms apart, and
    // channels scrolled away before their turn are not asked for. Answers redraw the rows.
    const missingXtream: FallbackRequest[] = [];
    const firstInView = Math.floor(gridScroll.scrollTop / getRowHeight()) - startIdx;
    for (const ch of inViewFirst(visible, firstInView)) {
      const src = sourceById.get(ch.sourceId);
      if (src?.sourceType !== "xtream") continue;
      const hasXmltv = programsByKey(ch, byTvg) !== undefined;
      if (!hasXmltv) missingXtream.push({ channelId: ch.id, mode: "table", fromMs: startMs, toMs: endMs });
    }
    if (version === renderVersion) wantFallbacks("guide", missingXtream);
  };

  // The chips are rebuilt only when the categories or the selection change: a large list has
  // ~1,000 of them, and this runs on every store change while the guide is open (P3-06).
  let chipsFor: unknown = null;
  let chipsSelected = "";
  const renderCategories = () => {
    const s = store.get();
    if (s.groups === chipsFor && s.selectedGroupId === chipsSelected) return;
    chipsFor = s.groups;
    chipsSelected = s.selectedGroupId;
    clear(catRow);
    const allBtn = el("button", s.selectedGroupId === "all" ? "chip active" : "chip", "All");
    allBtn.onclick = () => store.set({ selectedGroupId: "all" });
    catRow.appendChild(allBtn);

    const favBtnChip = el("button", s.selectedGroupId === "favorites" ? "chip active" : "chip", "★ Favorites");
    favBtnChip.onclick = () => store.set({ selectedGroupId: "favorites" });
    catRow.appendChild(favBtnChip);

    for (const g of s.groups.filter((x) => !x.isHidden)) {
      const b = el("button", s.selectedGroupId === g.id ? "chip active" : "chip", g.displayName || g.name);
      b.onclick = () => store.set({ selectedGroupId: g.id });
      catRow.appendChild(b);
    }
  };

  const renderGrid = async (clearXmltvCache = false) => {
    const s = store.get();
    if (clearXmltvCache) byTvg.clear();
    const version = ++renderVersion;

    let channels = s.channels.filter((c) => !c.isHidden);
    if (s.selectedGroupId === "favorites") {
      channels = channels.filter((c) => c.isFavorite);
    } else if (s.selectedGroupId !== "all" && s.selectedGroupId !== "recent") {
      channels = channels.filter((c) => c.groupId === s.selectedGroupId);
    }
    filteredChannels = channels;
    if (focusedChannelIdx >= filteredChannels.length) {
      focusedChannelIdx = Math.max(0, filteredChannels.length - 1);
    }

    clear(gridScroll);

    if (channels.length === 0) {
      const empty = el("div", "epg-empty-state");
      empty.append(
        el("div", "ch-name", "No channels available in this view"),
        el(
          "p",
          "panel-subtitle",
          s.channels.length === 0
            ? "Link an active source in Settings or refresh your guide & channels."
            : "Try selecting All categories or refresh your guide & channels."
        ),
        makeRefreshBtn()
      );
      gridScroll.appendChild(empty);
      return;
    }

    const startMs = windowStartMs;
    const endMs = startMs + WINDOW_HOURS * 3600_000;
    const trackWidth = WINDOW_HOURS * 60 * PX_PER_MIN;

    clear(timeBar);
    timeBar.style.width = `${CHANNEL_CELL_WIDTH + trackWidth}px`;
    const corner = el("div", "epg-ch-cell", "Channel");
    corner.style.fontWeight = "700";
    const ruler = el("div", "epg-prog-track");
    ruler.style.width = `${trackWidth}px`;
    ruler.style.height = "34px";
    for (let t = startMs; t < endMs; t += 1800_000) {
      const tick = el("span", "panel-subtitle", formatTime(t));
      tick.style.position = "absolute";
      tick.style.left = `${((t - startMs) / 60_000) * PX_PER_MIN + 6}px`;
      tick.style.top = "8px";
      ruler.appendChild(tick);
    }
    timeBar.append(corner, ruler);

    virtualSpacer.style.height = `${channels.length * getRowHeight()}px`;
    virtualSpacer.style.width = `${CHANNEL_CELL_WIDTH + trackWidth}px`;

    gridScroll.append(timeBar, virtualSpacer);
    renderVisibleRows();
    await fetchVisibleEpg(version);
  };

  onFallback("guide", (req, programs) => {
    if (!programs?.length || req.fromMs !== windowStartMs || store.get().activeView !== "epg") return;
    rowsStale = true;
    queueRowsDraw();
  });

  // A horizontal scroll moves the ruler and the programme tracks natively (the channel column
  // is sticky): rows change only with the vertical position (P3-06).
  let lastScrollTop = -1;
  gridScroll.addEventListener(
    "scroll",
    () => {
      if (gridScroll.scrollTop === lastScrollTop) return;
      lastScrollTop = gridScroll.scrollTop;
      queueRowsDraw();
      if (scrollFetchTimer !== null) window.clearTimeout(scrollFetchTimer);
      const version = renderVersion;
      scrollFetchTimer = window.setTimeout(() => {
        void fetchVisibleEpg(version);
      }, 120);
    },
    { passive: true }
  );

  // Keyboard navigation when EPG view is active
  document.addEventListener("keydown", (e) => {
    const s = store.get();
    if (s.activeView !== "epg" || s.drawerOpen || s.modalStack.length > 0) return;
    const tag = (document.activeElement?.tagName || "").toLowerCase();
    if (tag === "input" || tag === "textarea" || tag === "select") return;
    if (filteredChannels.length === 0) return;

    const endMs = windowStartMs + WINDOW_HOURS * 3600_000;

    if (e.key === "ArrowUp" || e.key === "ArrowDown") {
      e.preventDefault();
      const delta = e.key === "ArrowUp" ? -1 : 1;
      focusedChannelIdx = Math.max(0, Math.min(filteredChannels.length - 1, focusedChannelIdx + delta));
      const rowH = getRowHeight();
      const rowTop = focusedChannelIdx * rowH;
      const viewTop = gridScroll.scrollTop;
      const viewBottom = viewTop + (gridScroll.clientHeight || 520) - 40;
      if (rowTop < viewTop) gridScroll.scrollTop = rowTop;
      else if (rowTop + rowH > viewBottom) gridScroll.scrollTop = rowTop + rowH - (gridScroll.clientHeight || 520) + 40;

      const ch = filteredChannels[focusedChannelIdx];
      const progs = getChannelPrograms(ch, endMs);
      const offsetMs = getChannelOffsetMs(ch);
      const firstInWin = progs.find((p) => p.stopUtcMs + offsetMs > windowStartMs && p.startUtcMs + offsetMs < endMs);
      if (firstInWin) {
        selectProgram(ch, firstInWin, firstInWin.startUtcMs + offsetMs, firstInWin.stopUtcMs + offsetMs);
      } else {
        selectedChannel = ch;
        selectedProgram = null;
        selectedProgramKey = null;
        catchupBtn.textContent = "↺ Catch-Up";
        synTitle.textContent = ch.displayName;
        synMeta.textContent = ch.groupTitle;
        synDesc.textContent = "Click Watch Live to tune this channel.";
      }
      renderVisibleRows();
    } else if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
      e.preventDefault();
      const ch = filteredChannels[focusedChannelIdx];
      const offsetMs = getChannelOffsetMs(ch);
      const progs = getChannelPrograms(ch, endMs)
        .filter((p) => p.stopUtcMs + offsetMs > windowStartMs && p.startUtcMs + offsetMs < endMs)
        .sort((a, b) => a.startUtcMs - b.startUtcMs);

      if (progs.length > 0 && selectedChannel?.id === ch.id && selectedProgram) {
        const curIdx = progs.findIndex((p) => p.startUtcMs === selectedProgram?.startUtcMs && p.title === selectedProgram?.title);
        const nextIdx = curIdx + (e.key === "ArrowLeft" ? -1 : 1);
        if (nextIdx >= 0 && nextIdx < progs.length) {
          const nextProg = progs[nextIdx];
          selectProgram(ch, nextProg, nextProg.startUtcMs + offsetMs, nextProg.stopUtcMs + offsetMs);
          renderVisibleRows();
          return;
        }
      }
      shiftWindow(e.key === "ArrowLeft" ? -2 : 2);
    } else if (e.key === "Home") {
      e.preventDefault();
      jumpToNow();
    }
  });

  // Update live red now-line every 60s
  window.setInterval(() => {
    if (store.get().activeView === "epg") {
      updateNowLine();
    }
  }, 60_000);

  populateDaySelect();

  // A guide import or a match change: the programmes held are dropped (P4-12).
  onGuideChanged(() => {
    if (store.get().activeView === "epg") void renderGrid(true);
    else byTvg.clear();
  });

  store.subscribe(() => {
    if (store.get().activeView !== "epg") return wantFallbacks("guide", []);
    populateDaySelect();
    renderCategories();
    if (storeDebounceTimer !== null) window.clearTimeout(storeDebounceTimer);
    storeDebounceTimer = window.setTimeout(() => {
      void renderGrid();
    }, 150);
  }, ["activeView", "sources", "groups", "channels", "selectedGroupId", "display", "reminders", "recordings", "currentChannelId"]);

  return panel;
}
