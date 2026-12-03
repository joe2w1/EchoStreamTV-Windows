import { api } from "../api/tauri";
import { store } from "../state/store";
import type { ChannelItem, EpgProgram } from "../types";
import { clear, el, formatTime, showToast } from "../utils/dom";

const PX_PER_MIN = 4.2;
const WINDOW_HOURS = 6;

export function createEpgGrid(onTuneChannel: (id: string) => void): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  const header = el("div", "panel-header");
  header.append(
    el("h2", "panel-title", "TV Guide"),
    el("p", "panel-subtitle", "Click a program for details, Catch-Up, or Reminder · Shift+Wheel scrolls timeline")
  );
  const catRow = el("div", "chip-row");
  header.appendChild(catRow);

  const gridScroll = el("div", "epg-grid-scroll");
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
  const remindBtn = el("button", "btn-glass", "🔔 Remind Me");
  const favBtn = el("button", "btn-glass", "★ Favorite");
  synActions.append(watchBtn, catchupBtn, remindBtn, favBtn);
  synopsis.append(synInfo, synActions);

  panel.append(header, gridScroll, synopsis);

  let selectedChannel: ChannelItem | null = null;
  let selectedProgram: EpgProgram | null = null;
  let debounceTimer: number | null = null;

  watchBtn.onclick = () => {
    if (selectedChannel) onTuneChannel(selectedChannel.id);
  };

  catchupBtn.onclick = async () => {
    if (!selectedChannel || !selectedProgram) return;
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

  remindBtn.onclick = async () => {
    if (!selectedChannel || !selectedProgram) return;
    await api.addReminder({
      id: `rem:${selectedChannel.id}:${selectedProgram.startUtcMs}`,
      channelId: selectedChannel.id,
      channelRef: selectedChannel.channelRef,
      channelName: selectedChannel.displayName,
      title: selectedProgram.title,
      startUtcMs: selectedProgram.startUtcMs,
      stopUtcMs: selectedProgram.stopUtcMs,
      fired: false,
    });
    await store.reloadCatalogData();
    showToast(`Reminder set for ${selectedProgram.title}`, "ok");
  };

  favBtn.onclick = async () => {
    if (!selectedChannel) return;
    await api.saveChannelEdit({
      channelRef: selectedChannel.channelRef,
      isFavorite: !selectedChannel.isFavorite,
    });
    await store.reloadCatalogData();
  };

  gridScroll.addEventListener("wheel", (e) => {
    if (e.shiftKey && e.deltaY !== 0) {
      e.preventDefault();
      gridScroll.scrollLeft += e.deltaY;
    }
  });

  const renderCategories = () => {
    const s = store.get();
    clear(catRow);
    const allBtn = el("button", s.selectedGroupId === "all" ? "chip active" : "chip", "All");
    allBtn.onclick = () => store.set({ selectedGroupId: "all" });
    catRow.appendChild(allBtn);

    const favBtnChip = el("button", s.selectedGroupId === "favorites" ? "chip active" : "chip", "★ Favorites");
    favBtnChip.onclick = () => store.set({ selectedGroupId: "favorites" });
    catRow.appendChild(favBtnChip);

    for (const g of s.groups.filter((x) => !x.isHidden).slice(0, 24)) {
      const b = el("button", s.selectedGroupId === g.id ? "chip active" : "chip", g.name);
      b.onclick = () => store.set({ selectedGroupId: g.id });
      catRow.appendChild(b);
    }
  };

  const renderGrid = async () => {
    const s = store.get();
    let channels = s.channels.filter((c) => !c.isHidden);
    if (s.selectedGroupId === "favorites") {
      channels = channels.filter((c) => c.isFavorite);
    } else if (s.selectedGroupId !== "all" && s.selectedGroupId !== "recent") {
      channels = channels.filter((c) => c.groupId === s.selectedGroupId);
    }
    channels = channels.slice(0, 80); // bounded viewport slice for snappy EPG

    const nowMs = Date.now();
    const startMs = Math.floor(nowMs / 1800_000) * 1800_000 - 3600_000;
    const endMs = startMs + WINDOW_HOURS * 3600_000;
    const trackWidth = WINDOW_HOURS * 60 * PX_PER_MIN;

    const tvgIds = Array.from(new Set(channels.map((c) => c.tvgId || c.providerName).filter(Boolean)));
    const programs = await api.queryEpgWindow(tvgIds, startMs, endMs);

    const byTvg = new Map<string, EpgProgram[]>();
    for (const p of programs) {
      const list = byTvg.get(p.channelTvgId) ?? [];
      list.push(p);
      byTvg.set(p.channelTvgId, list);
    }

    clear(gridScroll);

    // Time header
    const timeBar = el("div", "epg-time-bar");
    const corner = el("div", "epg-ch-cell", "Channel");
    corner.style.fontWeight = "700";
    const ruler = el("div", "epg-prog-track");
    ruler.style.width = `${trackWidth}px`;
    ruler.style.height = "34px";
    for (let t = startMs; t < endMs; t += 1800_000) {
      const tick = el("span", "panel-subtitle", formatTime(t));
      tick.style.position = "absolute";
      tick.style.left = `${((t - startMs) / 60000) * PX_PER_MIN + 6}px`;
      tick.style.top = "8px";
      ruler.appendChild(tick);
    }
    timeBar.append(corner, ruler);
    gridScroll.appendChild(timeBar);

    for (const ch of channels) {
      const row = el("div", "epg-row");
      const chCell = el("div", "epg-ch-cell");
      chCell.append(el("span", "ch-name", ch.displayName));
      chCell.onclick = () => onTuneChannel(ch.id);

      const track = el("div", "epg-prog-track");
      track.style.width = `${trackWidth}px`;

      const chProgs = byTvg.get(ch.tvgId || ch.providerName) ?? [];
      if (chProgs.length === 0) {
        const placeholder = el("div", "epg-prog-block");
        placeholder.style.left = "4px";
        placeholder.style.width = `${trackWidth - 8}px`;
        placeholder.append(el("div", "ch-name", ch.displayName), el("div", "ch-sub", "No EPG data"));
        placeholder.onclick = () => {
          selectedChannel = ch;
          selectedProgram = null;
          synTitle.textContent = ch.displayName;
          synMeta.textContent = ch.groupTitle;
          synDesc.textContent = "Click Watch Live to tune this channel.";
        };
        track.appendChild(placeholder);
      } else {
        for (const p of chProgs) {
          const left = Math.max(0, ((p.startUtcMs - startMs) / 60000) * PX_PER_MIN);
          const right = Math.min(trackWidth, ((p.stopUtcMs - startMs) / 60000) * PX_PER_MIN);
          const w = Math.max(40, right - left - 3);
          const isNow = nowMs >= p.startUtcMs && nowMs < p.stopUtcMs;

          const block = el("div", isNow ? "epg-prog-block live-now" : "epg-prog-block");
          block.style.left = `${left}px`;
          block.style.width = `${w}px`;
          block.append(
            el("div", "ch-name", p.title),
            el("div", "ch-sub", `${formatTime(p.startUtcMs)} – ${formatTime(p.stopUtcMs)}`)
          );
          block.onclick = () => {
            selectedChannel = ch;
            selectedProgram = p;
            synTitle.textContent = p.title;
            synMeta.textContent = `${ch.displayName} · ${formatTime(p.startUtcMs)} – ${formatTime(p.stopUtcMs)}${p.episode ? " · " + p.episode : ""}`;
            synDesc.textContent = p.description || "No description provided.";
          };
          track.appendChild(block);
        }
      }

      row.append(chCell, track);
      gridScroll.appendChild(row);
    }
  };

  store.subscribe(() => {
    if (store.get().activeView !== "epg") return;
    renderCategories();
    if (debounceTimer !== null) window.clearTimeout(debounceTimer);
    debounceTimer = window.setTimeout(() => {
      void renderGrid();
    }, 150);
  });

  return panel;
}
