import { api } from "../api/tauri";
import { store } from "../state/store";
import type {
  ChannelSearchHit,
  EpgSearchHit,
  GroupSearchHit,
  UnifiedSearchResults,
  VodSearchHit,
  VodTitle,
} from "../types";
import { clear, el } from "../utils/dom";

type SearchScope = "all" | "channels" | "groups" | "movies" | "series" | "programs";

/** Pause after the last key before a backend search (P3-04; IPTVnator's guide search uses 300). */
const SEARCH_DEBOUNCE_MS = 300;

const SCOPE_DEFS: { key: SearchScope; label: string }[] = [
  { key: "all", label: "All" },
  { key: "channels", label: "Channels" },
  { key: "groups", label: "Groups" },
  { key: "movies", label: "Movies" },
  { key: "series", label: "Series" },
  { key: "programs", label: "TV Guide" },
];

function getSavedVodLangs(): string[] {
  try {
    const lang = localStorage.getItem("echostream_vod_lang")?.trim();
    if (!lang || lang.toLowerCase() === "all") return [];
    if (lang.toUpperCase() === "EN") return ["EN", "MULTI", "NONE"];
    return [lang];
  } catch {
    return [];
  }
}

function filterCachedResults(cached: UnifiedSearchResults, q: string): UnifiedSearchResults {
  const ql = q.toLowerCase();
  return {
    query: q,
    elapsedMs: cached.elapsedMs,
    indexing: cached.indexing,
    channels: cached.channels.filter(
      (h) =>
        h.channel.displayName.toLowerCase().includes(ql) ||
        h.channel.providerName.toLowerCase().includes(ql) ||
        h.channel.groupTitle.toLowerCase().includes(ql) ||
        String(h.channel.channelNumber).includes(ql)
    ),
    groups: cached.groups.filter(
      (h) =>
        h.group.name.toLowerCase().includes(ql) ||
        (h.group.displayName || "").toLowerCase().includes(ql)
    ),
    movies: cached.movies.filter(
      (h) => h.item.name.toLowerCase().includes(ql) || h.categoryName.toLowerCase().includes(ql)
    ),
    series: cached.series.filter(
      (h) => h.item.name.toLowerCase().includes(ql) || h.categoryName.toLowerCase().includes(ql)
    ),
    programs: cached.programs.filter(
      (h) =>
        h.program.title.toLowerCase().includes(ql) ||
        h.program.description.toLowerCase().includes(ql) ||
        h.channelName.toLowerCase().includes(ql)
    ),
  };
}

function countForScope(res: UnifiedSearchResults, scope: SearchScope): number {
  switch (scope) {
    case "all":
      return (
        res.channels.length +
        res.groups.length +
        res.movies.length +
        res.series.length +
        res.programs.length
      );
    case "channels":
      return res.channels.length;
    case "groups":
      return res.groups.length;
    case "movies":
      return res.movies.length;
    case "series":
      return res.series.length;
    case "programs":
      return res.programs.length;
  }
}

function createThumb(posterUrl: string, fallbackIcon: string): HTMLElement {
  if (posterUrl) {
    const wrap = el("div", "search-thumb");
    wrap.style.display = "flex";
    wrap.style.alignItems = "center";
    wrap.style.justifyContent = "center";
    wrap.style.overflow = "hidden";
    const img = document.createElement("img");
    img.className = "search-thumb";
    img.src = posterUrl;
    img.alt = "";
    img.loading = "lazy";
    img.onerror = () => {
      clear(wrap);
      wrap.textContent = fallbackIcon;
      wrap.style.fontSize = "20px";
    };
    wrap.appendChild(img);
    return wrap;
  }
  const placeholder = el("div", "search-thumb", fallbackIcon);
  placeholder.style.display = "flex";
  placeholder.style.alignItems = "center";
  placeholder.style.justifyContent = "center";
  placeholder.style.fontSize = "20px";
  return placeholder;
}

export function createSearchView(
  onTuneChannel: (id: string) => void,
  onOpenGroup: (groupId: string) => void,
  onOpenVodItem: (sourceId: string, item: VodTitle) => void,
  onPlayCatchup?: (chId: string, title: string, startMs: number, stopMs: number) => void
): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  const header = el("div", "panel-header");
  header.append(
    el("h2", "panel-title", "Search"),
    el("p", "panel-subtitle", "Search across live channels, groups, movies, series, and TV guide")
  );

  const bar = el("div", "transport-controls search-bar");
  bar.style.display = "flex";
  bar.style.alignItems = "center";
  bar.style.gap = "10px";
  bar.style.width = "100%";
  bar.style.maxWidth = "100%";
  bar.style.minWidth = "0";

  const input = el("input", "input-field") as HTMLInputElement;
  input.placeholder = "Type a channel, group, movie, series, or show...";
  input.style.flex = "1";
  input.style.minWidth = "0";
  input.style.width = "auto";

  const clearBtn = el("button", "btn-glass", "Clear");
  clearBtn.style.flexShrink = "0";
  bar.append(input, clearBtn);

  const quickChips = el("div", "chip-row");
  for (const term of ["News", "Sports", "ESPN", "HBO", "Movies", "4K"]) {
    const c = el("button", "chip", term);
    c.onclick = () => {
      input.value = term;
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      void runSearch(term);
    };
    quickChips.appendChild(c);
  }

  const scopeBar = el("div", "chip-row");
  scopeBar.style.alignItems = "center";
  scopeBar.style.justifyContent = "space-between";
  scopeBar.style.flexWrap = "wrap";
  scopeBar.style.gap = "8px";

  const scopeChipsWrap = el("div", "chip-row");
  scopeChipsWrap.style.flexWrap = "wrap";
  const timingPill = el("span", "search-badge hidden");
  scopeBar.append(scopeChipsWrap, timingPill);

  const resultsBox = el("div", "search-results-grid");
  resultsBox.style.flex = "1";

  let activeScope: SearchScope = "all";
  let timer: number | null = null;
  let latestReqId = 0;
  let lastQuery = "";
  let lastResult: UnifiedSearchResults | null = null;
  let currentResults: UnifiedSearchResults | null = null;

  const renderScopeBar = () => {
    clear(scopeChipsWrap);
    for (const def of SCOPE_DEFS) {
      const count = currentResults ? countForScope(currentResults, def.key) : null;
      const label = count !== null ? `${def.label} (${count})` : def.label;
      const chip = el("button", `chip${activeScope === def.key ? " active" : ""}`, label);
      chip.onclick = () => {
        if (activeScope === def.key) return;
        activeScope = def.key;
        renderResults();
      };
      scopeChipsWrap.appendChild(chip);
    }

    if (currentResults) {
      timingPill.textContent = `${currentResults.elapsedMs.toFixed(1)} ms`;
      timingPill.classList.remove("hidden");
    } else {
      timingPill.classList.add("hidden");
    }
  };

  const appendSectionHeader = (title: string, count: number) => {
    const hdr = el("div", "search-section-header");
    hdr.append(el("span", undefined, title), el("span", undefined, String(count)));
    resultsBox.appendChild(hdr);
  };

  const renderChannelHit = (hit: ChannelSearchHit) => {
    const ch = hit.channel;
    const row = el("button", "search-hit-row");
    row.style.textAlign = "left";
    row.style.width = "100%";

    const numStr = ch.channelNumber > 0 ? `#${ch.channelNumber}` : "—";
    const numEl = el("span", "search-badge", numStr);
    numEl.style.minWidth = "44px";
    numEl.style.justifyContent = "center";

    const info = el("div");
    info.style.flex = "1";
    info.style.minWidth = "0";
    info.style.display = "flex";
    info.style.flexDirection = "column";
    info.style.gap = "2px";

    const nameRow = el("div");
    nameRow.style.display = "flex";
    nameRow.style.alignItems = "center";
    nameRow.style.gap = "6px";

    const titleEl = el("strong", undefined, ch.displayName);
    titleEl.style.overflow = "hidden";
    titleEl.style.textOverflow = "ellipsis";
    titleEl.style.whiteSpace = "nowrap";
    nameRow.appendChild(titleEl);

    if (ch.isFavorite) nameRow.appendChild(el("span", undefined, "★"));
    if (ch.isLocked) nameRow.appendChild(el("span", undefined, "🔒"));

    const subEl = el("span", "panel-subtitle", ch.groupTitle);
    subEl.style.margin = "0";
    subEl.style.fontSize = "calc(12px * var(--text-scale))";

    info.append(nameRow, subEl);
    row.append(numEl, info);

    row.onclick = () => onTuneChannel(ch.id);
    resultsBox.appendChild(row);
  };

  const renderGroupHit = (hit: GroupSearchHit) => {
    const grp = hit.group;
    const row = el("button", "search-hit-row");
    row.style.textAlign = "left";
    row.style.width = "100%";
    row.style.justifyContent = "space-between";

    const nameEl = el("strong", undefined, grp.displayName || grp.name);
    const countEl = el("span", "search-badge", `${grp.channelCount} ch`);
    row.append(nameEl, countEl);
    row.onclick = () => onOpenGroup(grp.id);
    resultsBox.appendChild(row);
  };

  const renderVodHit = (hit: VodSearchHit, fallbackIcon: string) => {
    const row = el("button", "search-vod-row");
    row.style.textAlign = "left";
    row.style.width = "100%";

    const thumb = createThumb(hit.item.poster, fallbackIcon);
    const info = el("div");
    info.style.flex = "1";
    info.style.minWidth = "0";
    info.style.display = "flex";
    info.style.flexDirection = "column";
    info.style.gap = "3px";

    const titleEl = el("strong", undefined, hit.item.name);
    titleEl.style.overflow = "hidden";
    titleEl.style.textOverflow = "ellipsis";
    titleEl.style.whiteSpace = "nowrap";

    const metaParts: string[] = [];
    if (hit.item.year) metaParts.push(hit.item.year);
    if (hit.item.rating) metaParts.push(`★ ${hit.item.rating}`);
    if (hit.categoryName) metaParts.push(hit.categoryName);

    const metaEl = el("span", "panel-subtitle", metaParts.join(" · "));
    metaEl.style.margin = "0";
    metaEl.style.fontSize = "calc(12px * var(--text-scale))";

    info.append(titleEl, metaEl);
    row.append(thumb, info);
    row.onclick = () => onOpenVodItem(hit.sourceId, hit.item);
    resultsBox.appendChild(row);
  };

  const renderEpgHit = (hit: EpgSearchHit) => {
    const row = el("button", "search-hit-row");
    row.style.textAlign = "left";
    row.style.width = "100%";
    row.style.alignItems = "flex-start";

    const badgeClass =
      hit.whenKind === "now"
        ? "search-badge badge-now"
        : hit.whenKind === "later"
          ? "search-badge badge-later"
          : "search-badge badge-past";
    const badge = el("span", badgeClass, hit.whenKind.toUpperCase());

    const info = el("div");
    info.style.flex = "1";
    info.style.minWidth = "0";
    info.style.display = "flex";
    info.style.flexDirection = "column";
    info.style.gap = "2px";

    const topLine = el("div");
    topLine.style.display = "flex";
    topLine.style.alignItems = "center";
    topLine.style.gap = "8px";
    topLine.style.flexWrap = "wrap";

    const titleEl = el("strong", undefined, hit.program.title);
    const metaEl = el("span", "panel-subtitle", `${hit.channelName} · ${hit.timeLabel}`);
    metaEl.style.margin = "0";
    metaEl.style.fontSize = "calc(12px * var(--text-scale))";
    topLine.append(titleEl, metaEl);
    info.appendChild(topLine);

    if (hit.program.description) {
      const desc =
        hit.program.description.length > 140
          ? `${hit.program.description.slice(0, 140)}…`
          : hit.program.description;
      const descEl = el("span", "panel-subtitle", desc);
      descEl.style.margin = "0";
      descEl.style.fontSize = "calc(11px * var(--text-scale))";
      descEl.style.opacity = "0.85";
      info.appendChild(descEl);
    }

    row.append(badge, info);

    if (hit.whenKind === "past" && hit.catchupDays > 0 && onPlayCatchup) {
      row.appendChild(el("span", "search-badge badge-later", "Catch-up"));
      row.onclick = () =>
        onPlayCatchup(
          hit.channelId,
          hit.program.title,
          hit.program.startUtcMs,
          hit.program.stopUtcMs
        );
    } else {
      row.onclick = () => {
        if (hit.channelId) onTuneChannel(hit.channelId);
      };
    }

    resultsBox.appendChild(row);
  };

  const renderResults = () => {
    renderScopeBar();
    clear(resultsBox);

    if (!currentResults) {
      resultsBox.appendChild(
        el("p", "panel-subtitle", "Enter a query to search across channels, groups, VOD, and TV guide.")
      );
      return;
    }

    const res = currentResults;
    const showAll = activeScope === "all";
    let renderedCount = 0;

    if (res.indexing && (showAll || activeScope === "programs")) {
      resultsBox.appendChild(
        el("p", "panel-subtitle", "The TV guide search index is still being rebuilt after the update; guide results may be incomplete.")
      );
    }

    if ((showAll || activeScope === "channels") && res.channels.length) {
      appendSectionHeader("Live Channels", res.channels.length);
      for (const hit of res.channels) renderChannelHit(hit);
      renderedCount += res.channels.length;
    }

    if ((showAll || activeScope === "groups") && res.groups.length) {
      appendSectionHeader("Channel Groups", res.groups.length);
      for (const hit of res.groups) renderGroupHit(hit);
      renderedCount += res.groups.length;
    }

    if ((showAll || activeScope === "movies") && res.movies.length) {
      appendSectionHeader("Movies", res.movies.length);
      for (const hit of res.movies) renderVodHit(hit, "🎬");
      renderedCount += res.movies.length;
    }

    if ((showAll || activeScope === "series") && res.series.length) {
      appendSectionHeader("Series", res.series.length);
      for (const hit of res.series) renderVodHit(hit, "📺");
      renderedCount += res.series.length;
    }

    if ((showAll || activeScope === "programs") && res.programs.length) {
      appendSectionHeader("TV Guide", res.programs.length);
      for (const hit of res.programs) renderEpgHit(hit);
      renderedCount += res.programs.length;
    }

    if (renderedCount === 0) {
      resultsBox.appendChild(el("p", "panel-subtitle", `No results for "${res.query}".`));
    }
  };

  const runSearch = async (rawQuery: string) => {
    const q = rawQuery.trim();
    if (!q) {
      latestReqId++;
      currentResults = null;
      renderResults();
      return;
    }

    const reqId = ++latestReqId;
    try {
      // The request id lets the backend stop the previous search as soon as this one arrives;
      // a stopped search rejects and is dropped below (P3-04).
      const res = await api.unifiedSearch(q, getSavedVodLangs(), 40, reqId);
      if (reqId !== latestReqId) return;
      lastQuery = q;
      lastResult = res;
      currentResults = res;
      renderResults();
    } catch (err) {
      if (reqId !== latestReqId) return;
      clear(resultsBox);
      resultsBox.appendChild(el("p", "panel-subtitle", `Search error: ${err}`));
    }
  };

  input.oninput = () => {
    const q = input.value.trim();
    if (timer !== null) {
      window.clearTimeout(timer);
      timer = null;
    }

    if (!q) {
      latestReqId++;
      currentResults = null;
      renderResults();
      return;
    }

    if (lastResult && lastQuery && q.toLowerCase().startsWith(lastQuery.toLowerCase())) {
      currentResults = filterCachedResults(lastResult, q);
      renderResults();
    }

    // One debounce (P3-04): typing at a normal pace sends a single search after the last key;
    // the cached results above keep filtering as each key lands.
    timer = window.setTimeout(() => {
      timer = null;
      void runSearch(q);
    }, SEARCH_DEBOUNCE_MS);
  };

  input.onkeydown = (e) => {
    if (e.key === "Enter") {
      if (timer !== null) {
        window.clearTimeout(timer);
        timer = null;
      }
      void runSearch(input.value);
    }
  };

  clearBtn.onclick = () => {
    if (timer !== null) {
      window.clearTimeout(timer);
      timer = null;
    }
    latestReqId++;
    input.value = "";
    currentResults = null;
    renderResults();
    input.focus();
  };

  store.subscribe((s) => {
    if (s.activeView === "search") {
      requestAnimationFrame(() => input.focus());
    }
  }, ["activeView"]);

  renderResults();
  panel.append(header, bar, quickChips, scopeBar, resultsBox);
  return panel;
}
