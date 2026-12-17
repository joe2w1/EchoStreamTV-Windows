import { api } from "../api/tauri";
import { store } from "../state/store";
import { findNextEpisode, MIN_RESUME_SEC, vodContinuity } from "../state/vodContinuity";
import type {
  SourceSummary,
  VodCategory,
  VodEpisode,
  VodLanguageCount,
  VodMovieDetail,
  VodResumeEntry,
  VodSeriesDetail,
  VodSortMode,
  VodTitle,
  TmdbEnrichRequest,
  TmdbInfo,
  TmdbPerson,
  PlayedCopy,
  TitleSources,
} from "../types";
import { clear, el, formatDurationSec, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";
import { createDownloadButton } from "../state/downloads";
import { TMDB_ATTRIBUTION } from "../utils/tmdb";

const LANG_STORAGE_KEY = "echostream_vod_lang";
const PAGE_LIMIT = 200;
/** A search runs this long after the last key (P3-07). */
const SEARCH_DEBOUNCE_MS = 250;
/** Past this many cards the grid keeps only the rows around the view in the page (P3-07). */
const WINDOW_ABOVE = 1000;
/** Rows kept above and below the view while windowed. */
const OVERSCAN_ROWS = 3;
/** The grid's geometry in main.css (`.vod-grid`): padding, gap, a card's narrowest width. */
const GRID_PAD = 6;
const GRID_GAP = 16;
const CARD_MIN_W = 160;

type VodMode = "movies" | "series" | "continue" | "history" | "watchlist";

const SORT_OPTIONS: { value: VodSortMode; label: string }[] = [
  { value: "provider", label: "Provider Order" },
  { value: "az", label: "Title (A–Z)" },
  { value: "za", label: "Title (Z–A)" },
  { value: "year_desc", label: "Release Year (Newest)" },
  { value: "year_asc", label: "Release Year (Oldest)" },
  { value: "rating_desc", label: "Rating (Highest)" },
  { value: "recent", label: "Recently Added" },
];

export interface VodViewHandle {
  element: HTMLElement;
  openItem: (sourceId: string, item: VodTitle) => void;
}

function titleMonogram(name: string): string {
  const words = name
    .replace(/[^a-zA-Z0-9\s]/g, " ")
    .trim()
    .split(/\s+/)
    .filter(Boolean);
  if (words.length >= 2) return (words[0][0] + words[1][0]).toUpperCase();
  if (words.length === 1) return words[0].slice(0, 2).toUpperCase();
  return "TV";
}

function attachImageGuard(
  img: HTMLImageElement,
  opts?: { onLoad?: () => void; onBroken?: () => void },
): void {
  const hide = () => {
    img.style.display = "none";
    img.classList.remove("loaded");
    img.removeAttribute("src");
    opts?.onBroken?.();
  };
  const markLoaded = () => {
    if (img.naturalWidth <= 1 || img.naturalHeight <= 1) {
      hide();
      return;
    }
    img.style.display = "";
    img.classList.add("loaded");
    opts?.onLoad?.();
  };
  img.onload = markLoaded;
  img.onerror = hide;
  if (img.complete && img.getAttribute("src")) {
    if (img.naturalWidth <= 1 || img.naturalHeight <= 1) hide();
    else markLoaded();
  }
}

function yearOf(...values: (string | undefined)[]): number | null {
  for (const v of values) {
    const m = /(19|20)\d{2}/.exec(v || "");
    if (m) return Number(m[0]);
  }
  return null;
}

function tmdbPeopleRow(label: string, people: TmdbPerson[]): HTMLElement {
  const row = el("div", "tmdb-people");
  row.appendChild(el("div", "tmdb-people-label", label));
  const list = el("div", "tmdb-people-list");
  for (const p of people) {
    const chip = el("div", "tmdb-person");
    const face = el("div", "tmdb-person-face");
    face.textContent = titleMonogram(p.name);
    if (p.profileUrl) {
      const img = el("img") as HTMLImageElement;
      img.alt = "";
      img.loading = "lazy";
      attachImageGuard(img, { onLoad: () => face.classList.add("has-photo") });
      img.src = p.profileUrl;
      face.appendChild(img);
    }
    const text = el("div", "tmdb-person-text");
    text.append(el("span", "tmdb-person-name", p.name));
    if (p.role) text.append(el("span", "tmdb-person-role", p.role));
    chip.append(face, text);
    list.appendChild(chip);
  }
  row.appendChild(list);
  return row;
}

/**
 * P4-15: patches a detail pane the provider's data already fills. TMDB's backdrop and poster are
 * used where the provider has none; its overview, tagline, cast, directors, genres and score
 * are added. Stream details (quality, audio, subtitles) stay the provider's.
 */
function applyTmdbDetail(body: HTMLElement, info: TmdbInfo): void {
  const hero = body.querySelector<HTMLElement>(".vod-detail-hero");
  if (hero && info.backdropUrl && !hero.querySelector(".vod-detail-backdrop")) {
    const bg = el("img", "vod-detail-backdrop tmdb-backdrop") as HTMLImageElement;
    bg.alt = "";
    attachImageGuard(bg);
    bg.src = info.backdropUrl;
    hero.prepend(bg);
  }
  const posterWrap = hero?.querySelector<HTMLElement>(".vod-detail-poster-wrap");
  if (posterWrap && info.posterUrl && !posterWrap.querySelector(".vod-detail-poster")) {
    const poster = el("img", "vod-detail-poster") as HTMLImageElement;
    poster.alt = info.title;
    attachImageGuard(poster, {
      onLoad: () => posterWrap.classList.add("has-poster"),
      onBroken: () => posterWrap.classList.remove("has-poster"),
    });
    poster.src = info.posterUrl;
    posterWrap.appendChild(poster);
  }
  const textCol = hero?.querySelector<HTMLElement>(".panel-title")?.parentElement;
  if (textCol) {
    const badges: string[] = [];
    if (info.voteCount > 0) badges.push(`TMDB ★ ${info.voteAverage.toFixed(1)}`);
    badges.push(...info.genres.slice(0, 4));
    if (info.status) badges.push(info.status);
    if (badges.length) {
      const row = el("div", "vod-badge-row tmdb-badges");
      for (const b of badges) row.appendChild(el("span", "vod-meta-badge", b));
      textCol.appendChild(row);
    }
  }
  const plot = body.querySelector<HTMLElement>(".vod-detail-plot");
  if (plot) {
    if (info.overview) plot.textContent = info.overview;
    if (info.tagline) plot.before(el("p", "tmdb-tagline", info.tagline));
  }
  if (info.directors.length || info.cast.length) {
    const people = el("div", "tmdb-people-block");
    if (info.directors.length) {
      people.appendChild(tmdbPeopleRow(info.media === "tv" ? "Created by" : "Directed by", info.directors));
    }
    if (info.cast.length) people.appendChild(tmdbPeopleRow("Cast", info.cast));
    const grid = body.querySelector(".vod-meta-grid");
    if (grid) grid.replaceWith(people);
    else plot?.after(people);
  }
  const credit = el("p", "tmdb-attribution", `Details and images from TMDB. ${TMDB_ATTRIBUTION}`);
  body.appendChild(credit);
  body.dataset.tmdb = String(info.tmdbId);
  body.dataset.tmdbAt = performance.now().toFixed(0);
}

/** P4-21: after a play, the session follows the copy that actually started. */
function followPlayedCopy(played: PlayedCopy | null | undefined, sourceId: string, vodId: string): void {
  if (!played || (played.sourceId === sourceId && played.vodId === vodId)) return;
  vodContinuity.switchMovieSource(played.sourceId, played.vodId);
  showToast(`Playing from ${played.sourceName || "another source"}${played.pinned ? " (your preferred source)" : ""}`, "ok");
}

/**
 * P4-21: the movie's copies in other sources, each with "Prefer" to pin it. Shown only when
 * there is more than one; re-reads the list after each change.
 */
function fillSourcesBlock(box: HTMLElement, sourceId: string, vodId: string, ts: TitleSources): void {
  clear(box);
  box.hidden = ts.copies.length < 2;
  if (box.hidden) return;
  box.appendChild(el("div", "tmdb-people-label", `Available from ${ts.copies.length} sources`));
  const list = el("div", "vod-source-list");
  for (const c of ts.copies) {
    const row = el("div", `vod-source-row${c.pinned ? " pinned" : ""}${c.current ? " current" : ""}`);
    row.dataset.sourceId = c.sourceId;
    row.dataset.vodId = c.vodId;
    const text = el("div", "vod-source-text");
    text.appendChild(el("span", "vod-source-name", c.sourceName || c.sourceId));
    const meta = [c.title, c.year, (c.ext || "").toUpperCase(), c.current ? "this page" : "", c.exact ? "" : "similar title"].filter(Boolean);
    text.appendChild(el("span", "vod-source-meta", meta.join(" · ")));
    const pin = el("button", `btn-glass vod-source-pin${c.pinned ? " active" : ""}`, c.pinned ? "★ Preferred" : "☆ Prefer");
    pin.title = c.pinned ? "Stop preferring this source" : "Play this movie from this source first";
    pin.onclick = async () => {
      pin.disabled = true;
      try {
        await api.setVodSourcePin(c.sourceId, c.vodId, !c.pinned);
        fillSourcesBlock(box, sourceId, vodId, await api.vodTitleSources(sourceId, vodId));
      } catch (err) {
        showToast(`${err}`, "error");
        pin.disabled = false;
      }
    };
    row.append(text, pin);
    list.appendChild(row);
  }
  box.appendChild(list);
  const pinned = ts.copies.find((c) => c.pinned);
  const first = pinned || ts.copies.find((c) => c.current);
  box.appendChild(
    el(
      "p",
      "panel-subtitle vod-source-note",
      `Plays from ${first?.sourceName || "this source"}${pinned ? " (preferred)" : ""}. If its server doesn't have the file, the next source plays.`,
    ),
  );
}

function resetImagesIn(container: HTMLElement): void {
  container.querySelectorAll("img").forEach((img) => {
    img.onload = null;
    img.onerror = null;
    img.removeAttribute("src");
  });
}

function buildPosterBox(title: string, posterUrl: string): HTMLElement {
  const posterWrap = el("div", "vod-poster-wrap");
  const fallback = el("div", "vod-poster-fallback");
  fallback.append(el("span", undefined, "🎬"), el("span", undefined, titleMonogram(title)));
  posterWrap.appendChild(fallback);

  const cleanUrl = (posterUrl || "").trim();
  if (cleanUrl) {
    const img = el("img", "vod-poster") as HTMLImageElement;
    img.alt = title;
    img.loading = "lazy";
    img.removeAttribute("src");
    attachImageGuard(img, {
      onLoad: () => posterWrap.classList.add("has-poster"),
      onBroken: () => posterWrap.classList.remove("has-poster"),
    });
    img.src = cleanUrl;
    posterWrap.appendChild(img);
  }
  return posterWrap;
}

function appendProgressOverlay(
  posterWrap: HTMLElement,
  positionSec: number,
  durationSec: number,
  finished: boolean,
): void {
  if (finished) {
    posterWrap.appendChild(el("div", "vod-watched-pill", "✓ Watched"));
    return;
  }
  if (positionSec > 0) {
    const bar = el("div", "vod-card-progress");
    const fill = el("div", "vod-card-progress-fill");
    const pct = durationSec > 0 ? Math.min(100, Math.max(4, (positionSec / durationSec) * 100)) : 25;
    fill.style.width = `${pct}%`;
    bar.appendChild(fill);
    posterWrap.appendChild(bar);
  }
}

function extractWatchlistId(itemKey: string, sourceId: string): string {
  for (const prefix of [`movie:${sourceId}:`, `series:${sourceId}:`]) {
    if (itemKey.startsWith(prefix)) return itemKey.slice(prefix.length);
  }
  return itemKey.replace(/^(?:movie|series|episode|m|s|e):/, "");
}

function categoryMatchesLanguage(
  categoryName: string,
  langCode: string,
  languages: VodLanguageCount[],
): boolean {
  const upper = categoryName.toUpperCase();
  const codeUpper = langCode.toUpperCase();
  if (codeUpper === "MULTI") {
    return /\bMULTI[\s-]?(LANG|LANGUAGE|AUDIO|SUB|SUBS)?\b/.test(upper);
  }
  if (codeUpper === "EN") {
    if (/\b(EN|ENG|US|USA|UK|ENGLISH)\b/.test(upper)) return true;
    if (/\bMULTI[\s-]?(LANG|LANGUAGE|AUDIO|SUB|SUBS)?\b/.test(upper)) return true;
    // Also include untagged categories (no other language prefix/marker)
    const hasOtherLang = languages.some(
      (l) =>
        l.code !== "EN" &&
        l.code !== "MULTI" &&
        l.code !== "NONE" &&
        (new RegExp(`^\\s*[\\[(|]?\\s*${l.code}\\s*[\\])|:\\-]`).test(upper) ||
          (l.label ? upper.includes(l.label.toUpperCase()) : false)),
    );
    return !hasOtherLang;
  }
  if (new RegExp(`\\b${codeUpper}\\b`).test(upper)) return true;
  if (upper.startsWith(`${codeUpper}|`) || upper.startsWith(`${codeUpper} `) || upper.startsWith(`[${codeUpper}]`)) {
    return true;
  }
  const lang = languages.find((l) => l.code === langCode);
  if (lang && lang.label) {
    const labelUpper = lang.label.toUpperCase();
    if (upper.includes(labelUpper)) return true;
  }
  return false;
}

export function createVodView(): VodViewHandle {
  const panel = el("section", "view-panel glass-panel");

  let mode: VodMode = "movies";
  let categories: VodCategory[] = [];
  let languages: VodLanguageCount[] = [];
  let selectedCatId = "all";
  let selectedLang = store.get().uiPrefs.vodLang || localStorage.getItem(LANG_STORAGE_KEY) || "all";
  let sortBy: VodSortMode = store.get().uiPrefs.vodSortMode || "provider";
  let titles: VodTitle[] = [];
  let totalTitles = 0;
  let loadedSourceId = "";
  let selectedSourceId = store.get().uiPrefs.vodSourceId || "";
  let lastPrimarySourceId = "";
  let searchQuery = "";
  /** The shown list is stale and a background sync is refreshing it (P2-07). */
  let titlesStale = false;
  /** Bumped by every new list: mode, source, category, language, sort or search. A response for
   *  an older list is dropped (P3-07); Load More keeps the number of the list it extends. */
  let viewSeq = 0;
  /** The list a Load More is running for, or -1. */
  let loadingMoreSeq = -1;
  let searchTimer = 0;
  /** The last Continue / History and Watchlist lists, filtered again on a search (P3-07). */
  let progressEntries: VodResumeEntry[] = [];
  let watchlistItems: Awaited<ReturnType<typeof api.listWatchlist>> = [];

  const header = el("div", "panel-header");
  const left = el("div");
  left.style.minWidth = "0";
  const subtitle = el("p", "panel-subtitle", "Movies & Series from your active sources");
  left.append(el("h2", "panel-title", "On-Demand"), subtitle);

  const controls = el("div", "vod-header-controls");
  const sourceSelect = el("select", "input-field vod-source-select") as HTMLSelectElement;
  sourceSelect.title = "Select source";
  sourceSelect.style.display = "none";

  const searchInput = el("input", "input-field vod-search-input") as HTMLInputElement;
  searchInput.type = "search";
  searchInput.placeholder = "Filter titles...";

  const modeRow = el("div", "chip-row");
  const movBtn = el("button", "chip active", "Movies");
  const serBtn = el("button", "chip", "Series");
  const contBtn = el("button", "chip", "▶ Continue Watching");
  const histBtn = el("button", "chip", "↺ History");
  const wlBtn = el("button", "chip", "★ Watchlist");
  modeRow.append(movBtn, serBtn, contBtn, histBtn, wlBtn);

  controls.append(sourceSelect, searchInput, modeRow);
  header.append(left, controls);

  const filterBar = el("div", "vod-filter-bar");
  const langSelect = el("select", "input-field vod-source-select") as HTMLSelectElement;
  langSelect.title = "Filter by language";

  const sortSelect = el("select", "input-field vod-source-select") as HTMLSelectElement;
  sortSelect.title = "Sort titles";
  for (const optDef of SORT_OPTIONS) {
    const opt = document.createElement("option");
    opt.value = optDef.value;
    opt.textContent = optDef.label;
    if (optDef.value === sortBy) opt.selected = true;
    sortSelect.appendChild(opt);
  }
  filterBar.append(langSelect, sortSelect);

  const catRow = el("div", "chip-row");
  const grid = el("div", "vod-grid");
  panel.append(header, filterBar, catRow, grid);

  const isBrowseMode = (): boolean => mode === "movies" || mode === "series";
  const isSeriesMode = (): boolean => mode === "series";

  const getActiveSources = (): SourceSummary[] =>
    store.get().sources.filter((x) => x.isActive);

  const getPrimarySource = (active: SourceSummary[]): SourceSummary | undefined =>
    active.find((x) => x.isPrimary) ?? active[0];

  const resolveSelectedSource = (): SourceSummary | undefined => {
    const active = getActiveSources();
    if (!active.length) return undefined;
    const explicit = active.find((x) => x.id === selectedSourceId);
    if (explicit) return explicit;
    return getPrimarySource(active);
  };

  const syncModeButtons = () => {
    movBtn.classList.toggle("active", mode === "movies");
    serBtn.classList.toggle("active", mode === "series");
    contBtn.classList.toggle("active", mode === "continue");
    histBtn.classList.toggle("active", mode === "history");
    wlBtn.classList.toggle("active", mode === "watchlist");

    const browse = isBrowseMode();
    filterBar.style.display = browse ? "" : "none";
    catRow.style.display = browse ? "" : "none";
    if (!browse) syncSourceSelector(true);
    else syncSourceSelector(false);
  };

  const syncSourceSelector = (forceHide = false) => {
    const active = getActiveSources();
    const current = resolveSelectedSource();
    clear(sourceSelect);
    if (forceHide || active.length <= 1) {
      sourceSelect.style.display = "none";
      return;
    }
    sourceSelect.style.display = "";
    for (const src of active) {
      const opt = document.createElement("option");
      opt.value = src.id;
      opt.textContent = `${src.name} (${src.sourceType.toUpperCase()})`;
      if (current && src.id === current.id) opt.selected = true;
      sourceSelect.appendChild(opt);
    }
  };

  const renderLanguageOptions = () => {
    clear(langSelect);
    const allOpt = document.createElement("option");
    allOpt.value = "all";
    allOpt.textContent = "All Languages";
    langSelect.appendChild(allOpt);

    let hasSaved = selectedLang === "all";
    for (const lang of languages) {
      const opt = document.createElement("option");
      opt.value = lang.code;
      opt.textContent = `${lang.label} (${lang.count})`;
      if (lang.code === selectedLang) {
        opt.selected = true;
        hasSaved = true;
      }
      langSelect.appendChild(opt);
    }
    if (!hasSaved) {
      allOpt.selected = true;
    }
  };

  const effectiveLangFilter = (): string[] => {
    if (selectedLang === "all") return [];
    if (selectedLang.toUpperCase() === "EN") {
      return ["EN", "MULTI", "NONE"];
    }
    if (!languages.some((l) => l.code === selectedLang)) return [];
    return [selectedLang];
  };

  const updateBrowseSubtitle = (src: SourceSummary) => {
    const label = isSeriesMode() ? "Series" : "Movies";
    const q = searchQuery.trim();
    subtitle.textContent = `${label} · ${src.name} (${src.sourceType.toUpperCase()}) · Showing ${titles.length} of ${totalTitles}${q ? ` matching "${q}"` : ""}${titlesStale ? " · Updating…" : ""}`;
  };

  /** Loads a page of the browse list (P3-07). Offset 0 starts a new list: the shown cards are
   *  dimmed until it arrives, unless `quiet` (a background refresh). A later page (Load More)
   *  extends the list shown, and is dropped if another list replaced it meanwhile. */
  const fetchTitlePage = async (offset: number, limit = PAGE_LIMIT, quiet = false) => {
    const src = resolveSelectedSource();
    if (!src) return;
    const seq = offset === 0 ? ++viewSeq : viewSeq;
    if (offset === 0 && !quiet) grid.classList.add("is-loading");
    let page;
    try {
      page = await api.fetchVodTitlesFiltered(
        src.id,
        selectedCatId,
        isSeriesMode(),
        effectiveLangFilter(),
        sortBy,
        limit,
        offset,
        searchQuery.trim(),
      );
    } catch (err) {
      if (offset > 0) throw err;
      if (seq === viewSeq) {
        grid.classList.remove("is-loading");
        showToast(`VOD load error: ${err}`, "warn");
      }
      return;
    }
    if (seq !== viewSeq) return;
    totalTitles = page.total;
    titlesStale = !!page.stale;
    if (offset === 0) {
      titles = page.items;
      updateBrowseSubtitle(src);
      renderTitles();
    } else {
      const from = titles.length;
      titles = titles.concat(page.items);
      updateBrowseSubtitle(src);
      appendTitles(from);
    }
  };

  const renderCategories = () => {
    clear(catRow);
    const allChip = el("button", selectedCatId === "all" ? "chip active" : "chip", "All");
    allChip.onclick = () => {
      selectedCatId = "all";
      renderCategories();
      void fetchTitlePage(0);
    };
    catRow.appendChild(allChip);

    const activeLangs = effectiveLangFilter();
    let visibleCats = categories;
    if (activeLangs.length > 0) {
      const matched = categories.filter((c) => categoryMatchesLanguage(c.name, activeLangs[0], languages));
      if (matched.length > 0) visibleCats = matched;
    }

    for (const c of visibleCats) {
      const chip = el("button", selectedCatId === c.id ? "chip active" : "chip", c.name);
      chip.onclick = () => {
        selectedCatId = c.id;
        renderCategories();
        void fetchTitlePage(0);
      };
      catRow.appendChild(chip);
    }
  };

  const loadCategoriesAndTitles = async () => {
    syncModeButtons();
    const src = resolveSelectedSource();
    if (!src) {
      loadedSourceId = "";
      ++viewSeq;
      clear(catRow);
      resetGrid();
      subtitle.textContent = "Link and enable an active source to browse On-Demand.";
      grid.appendChild(el("p", "panel-subtitle", "No active streaming sources found."));
      return;
    }

    loadedSourceId = src.id;
    selectedSourceId = src.id;
    const seq = ++viewSeq;
    grid.classList.add("is-loading");

    try {
      const [cats, langs] = await Promise.all([
        api.fetchVodCategories(src.id, isSeriesMode()),
        api.listVodLanguages(src.id, isSeriesMode()),
      ]);
      if (seq !== viewSeq) return;
      categories = cats;
      languages = langs;
      renderLanguageOptions();
      renderCategories();
      await fetchTitlePage(0);
    } catch (err) {
      if (seq !== viewSeq) return;
      clear(catRow);
      resetGrid();
      grid.appendChild(el("p", "panel-subtitle", `Could not load On-Demand titles from ${src.name}.`));
      showToast(`VOD load error: ${err}`, "warn");
    }
  };

  // P2-07: a stale list is shown at once while it syncs. When the sync commits, the open page is
  // re-read in place: the titles already loaded stay loaded and the scroll position is kept.
  let refreshing = false;
  const refreshInPlace = async () => {
    const src = resolveSelectedSource();
    if (!src || src.id !== loadedSourceId || refreshing) return;
    refreshing = true;
    const top = grid.scrollTop;
    const seq = viewSeq;
    try {
      const [cats, langs] = await Promise.all([
        api.fetchVodCategories(src.id, isSeriesMode()),
        api.listVodLanguages(src.id, isSeriesMode()),
      ]);
      if (seq !== viewSeq) return;
      categories = cats;
      languages = langs;
      if (selectedCatId !== "all" && !cats.some((c) => c.id === selectedCatId)) selectedCatId = "all";
      renderLanguageOptions();
      renderCategories();
      await fetchTitlePage(0, Math.max(PAGE_LIMIT, titles.length), true);
      grid.scrollTop = top;
    } catch {
      // keep the list shown
    } finally {
      refreshing = false;
    }
  };
  void api.onCatalogUpdated((ev) => {
    if (!isBrowseMode() || store.get().activeView !== "vod" || ev.sourceId !== loadedSourceId) return;
    const src = resolveSelectedSource();
    const kind = isSeriesMode() ? "series" : "movies";
    if (ev.kinds.includes(kind) || (src?.sourceType === "m3u" && ev.kinds.includes("channels"))) {
      void refreshInPlace();
    }
  });

  // ---- The browse grid (P3-07) ----
  // A new list is drawn once; Load More appends only its own cards. Past WINDOW_ABOVE cards only
  // the rows around the view are in the page, as IPTVnator's grid-window.ts: two full-width
  // spacers stand in for the rows above and below, so the scroll height stays the whole list's,
  // and every card gets one fixed height for the arithmetic. (Not the grid's padding, as
  // IPTVnator does: here the grid is the scroll container, and padding would make it taller.)
  let windowed = false;
  let cols = 1;
  let rowH = 0;
  /** A card's height below its poster, and its poster's height per pixel of card width. */
  let cardExtraH = 0;
  let posterRatio = 1.5;
  /** Windowed: the cards in the page by title index, and that range. */
  const shownCards = new Map<number, HTMLElement>();
  let winStart = 0;
  let winEnd = 0;
  let windowQueued = false;
  let moreWrap: HTMLElement | null = null;
  const makeSpacer = () => {
    const sp = el("div", "vod-window-spacer");
    sp.style.gridColumn = "1 / -1";
    return sp;
  };
  const topSpacer = makeSpacer();
  const bottomSpacer = makeSpacer();

  const buildTitleCard = (t: VodTitle): HTMLElement => {
    const card = el("div", "vod-card");
    card.appendChild(buildPosterBox(t.name, t.poster));
    const info = el("div", "vod-card-info");
    info.append(
      el("div", "ch-name", t.name),
      el("div", "ch-sub", [t.year, t.rating && t.rating !== "0" ? `★ ${t.rating}` : ""].filter(Boolean).join(" · ")),
    );
    card.appendChild(info);
    card.onclick = () => void openDetailModal(t, loadedSourceId);
    return card;
  };

  const dropCard = (card: HTMLElement) => {
    resetImagesIn(card);
    card.remove();
  };

  /** Empties the grid and leaves window mode; for a new list or another view. */
  const resetGrid = () => {
    resetImagesIn(grid);
    clear(grid);
    grid.classList.remove("is-loading", "windowed");
    grid.style.removeProperty("--vod-row-h");
    windowed = false;
    shownCards.clear();
    winStart = winEnd = 0;
    moreWrap = null;
  };

  const loadMore = async () => {
    if (loadingMoreSeq === viewSeq) return;
    const seq = (loadingMoreSeq = viewSeq);
    syncMoreButton();
    try {
      await fetchTitlePage(titles.length);
    } catch (err) {
      if (seq === viewSeq) showToast(`Failed to load more titles: ${err}`, "warn");
    } finally {
      if (loadingMoreSeq === seq) loadingMoreSeq = -1;
      if (seq === viewSeq) syncMoreButton();
    }
  };

  /** Shows the Load More row after the last card while titles remain: while windowed, only
   *  when the window reaches the end of the list. */
  const syncMoreButton = () => {
    if (!isBrowseMode() || titles.length >= totalTitles) {
      moreWrap?.remove();
      moreWrap = null;
      return;
    }
    if (!moreWrap) {
      moreWrap = el("div");
      moreWrap.style.gridColumn = "1 / -1";
      moreWrap.style.display = "flex";
      moreWrap.style.justifyContent = "center";
      moreWrap.style.padding = "10px 0 4px";
      const btn = el("button", "btn-glass") as HTMLButtonElement;
      btn.onclick = () => void loadMore();
      moreWrap.appendChild(btn);
    }
    const btn = moreWrap.firstElementChild as HTMLButtonElement;
    const busy = loadingMoreSeq === viewSeq;
    btn.disabled = busy;
    btn.textContent = busy ? "Loading..." : `Load More (${titles.length} / ${totalTitles})`;
    if (windowed && winEnd < titles.length) moreWrap.remove();
    else if (grid.lastElementChild !== moreWrap) grid.appendChild(moreWrap);
  };

  /** Reads the card geometry from the cards in the page and enters window mode. The cards
   *  stay, as the window's first range (they are titles 0.. in page order); the first draw
   *  then drops the ones out of view, so the ones in view keep their loaded posters. */
  const enterWindowed = () => {
    const cards = [...grid.querySelectorAll<HTMLElement>(":scope > .vod-card")];
    if (!cards.length || grid.clientWidth === 0) return false;
    let extra = 0;
    for (const card of cards.slice(0, 60)) {
      const poster = card.firstElementChild as HTMLElement;
      extra = Math.max(extra, card.offsetHeight - poster.offsetHeight);
      posterRatio = poster.offsetHeight / Math.max(1, card.offsetWidth);
    }
    cardExtraH = extra;
    windowed = true;
    grid.classList.add("windowed");
    measureWindow();
    shownCards.clear();
    cards.forEach((card, i) => shownCards.set(i, card));
    winStart = 0;
    winEnd = cards.length;
    drawWindow();
    return true;
  };

  /** Columns and row height for the grid's current width. */
  const measureWindow = () => {
    const inner = grid.clientWidth - 2 * GRID_PAD;
    cols = Math.max(1, Math.floor((inner + GRID_GAP) / (CARD_MIN_W + GRID_GAP)));
    const cardW = (inner - (cols - 1) * GRID_GAP) / cols;
    rowH = Math.ceil(cardW * posterRatio + cardExtraH);
    grid.style.setProperty("--vod-row-h", `${rowH}px`);
  };

  /** Puts the rows around the view in the page; cards still in range stay, by title index,
   *  also across a width change (the grid places them in page order). */
  const drawWindow = () => {
    windowQueued = false;
    if (!windowed) return;
    const n = titles.length;
    const pitch = rowH + GRID_GAP;
    const totalRows = Math.ceil(n / cols);
    const top = Math.max(0, grid.scrollTop - GRID_PAD);
    const firstVisible = Math.min(totalRows - 1, Math.floor(top / pitch));
    const lastVisible = Math.min(totalRows - 1, Math.floor((top + grid.clientHeight) / pitch));
    const firstRow = Math.max(0, firstVisible - OVERSCAN_ROWS);
    const endRow = Math.min(totalRows, lastVisible + 1 + OVERSCAN_ROWS);
    const start = firstRow * cols;
    const end = Math.min(n, endRow * cols);
    // A spacer's row plus the gap after it is the height of the rows it stands for.
    const setSpacer = (sp: HTMLElement, rows: number, atStart: boolean) => {
      if (rows <= 0) {
        sp.remove();
        return;
      }
      sp.style.height = `${rows * pitch - GRID_GAP}px`;
      if (!sp.isConnected) {
        if (atStart) grid.prepend(sp);
        else grid.appendChild(sp);
      }
    };
    if (start === winStart && end === winEnd) {
      setSpacer(topSpacer, firstRow, true);
      setSpacer(bottomSpacer, totalRows - endRow, false);
      syncMoreButton();
      return;
    }
    if (end <= winStart || start >= winEnd) {
      for (const card of shownCards.values()) dropCard(card);
      shownCards.clear();
      winStart = winEnd = start;
    }
    for (const [i, card] of shownCards) {
      if (i < start || i >= end) {
        dropCard(card);
        shownCards.delete(i);
      }
    }
    setSpacer(topSpacer, firstRow, true);
    setSpacer(bottomSpacer, totalRows - endRow, false);
    // The grid places cards in page order: new rows above go before the first card kept, new
    // rows below after the last.
    const tail = bottomSpacer.isConnected ? bottomSpacer : moreWrap && moreWrap.parentNode === grid ? moreWrap : null;
    const firstKept = shownCards.get(Math.max(start, winStart)) ?? tail;
    const above = document.createDocumentFragment();
    for (let i = start; i < Math.min(end, Math.max(start, winStart)); i++) {
      const card = buildTitleCard(titles[i]);
      shownCards.set(i, card);
      above.appendChild(card);
    }
    grid.insertBefore(above, firstKept);
    const below = document.createDocumentFragment();
    for (let i = Math.max(start, winEnd); i < end; i++) {
      const card = buildTitleCard(titles[i]);
      shownCards.set(i, card);
      below.appendChild(card);
    }
    grid.insertBefore(below, tail);
    winStart = start;
    winEnd = end;
    syncMoreButton();
  };

  const queueWindowDraw = () => {
    if (windowQueued) return;
    windowQueued = true;
    requestAnimationFrame(() => drawWindow());
  };
  grid.addEventListener("scroll", () => {
    if (windowed) queueWindowDraw();
  }, { passive: true });
  new ResizeObserver(() => {
    if (!windowed || grid.clientWidth === 0) return;
    measureWindow();
    drawWindow();
  }).observe(grid);

  /** Draws a new browse list from the top. */
  const renderTitles = () => {
    resetGrid();
    grid.scrollTop = 0;
    const q = searchQuery.trim();
    if (!titles.length) {
      grid.appendChild(el("p", "panel-subtitle", q ? `No titles matching "${q}".` : "No titles in this category."));
      return;
    }
    // A long list (a refresh of one already past the limit) draws one screen, measures it and
    // switches to window mode.
    const first = titles.length > WINDOW_ABOVE ? Math.min(titles.length, 60) : titles.length;
    const frag = document.createDocumentFragment();
    for (let i = 0; i < first; i++) frag.appendChild(buildTitleCard(titles[i]));
    grid.appendChild(frag);
    if (titles.length > WINDOW_ABOVE && enterWindowed()) return;
    syncMoreButton();
  };

  /** Adds the cards of a page Load More fetched, from title index `from`. */
  const appendTitles = (from: number) => {
    if (!windowed) {
      const frag = document.createDocumentFragment();
      for (let i = from; i < titles.length; i++) frag.appendChild(buildTitleCard(titles[i]));
      grid.insertBefore(frag, moreWrap && moreWrap.parentNode === grid ? moreWrap : null);
      if (titles.length > WINDOW_ABOVE && enterWindowed()) return;
      syncMoreButton();
      return;
    }
    drawWindow();
  };

  const openProgressChooser = (
    entry: VodResumeEntry,
    onRemoved: () => void,
    onPlayCustom?: (resumeSec: number) => Promise<void>,
  ) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    const close = () => {
      backdrop.remove();
      store.popModal("vod-resume-chooser");
    };

    const hdr = el("div", "panel-header");
    hdr.append(el("h3", "panel-title", entry.title));
    const xBtn = el("button", "btn-glass", "✕ Close");
    xBtn.onclick = close;
    hdr.appendChild(xBtn);
    card.appendChild(hdr);

    if (entry.subtitle) {
      card.appendChild(el("p", "panel-subtitle", entry.subtitle));
    }
    if (entry.durationSec > 0) {
      card.appendChild(
        el(
          "p",
          "ch-sub",
          `${formatDurationSec(entry.positionSec)} of ${formatDurationSec(entry.durationSec)}`,
        ),
      );
    }

    const playWithResume = async (resumeSec: number) => {
      try {
        if (onPlayCustom) {
          await onPlayCustom(resumeSec);
        } else if (entry.kind === "episode") {
          const ep: VodEpisode = {
            id: entry.streamId,
            title: entry.subtitle || entry.title,
            ext: entry.ext || "mp4",
            plot: "",
            duration: "",
            durationSecs: entry.durationSec,
            num: entry.episode,
            season: entry.season,
            image: entry.posterUrl,
          };
          vodContinuity.startEpisode({
            sourceId: entry.sourceId,
            seriesId: entry.seriesId,
            seriesTitle: entry.title,
            season: entry.season,
            episode: ep,
            posterUrl: entry.posterUrl,
            resumeSec,
          });
          await api.playVodEpisode(
            entry.sourceId,
            entry.streamId,
            `${entry.title} S${entry.season}E${entry.episode}${entry.subtitle ? ` · ${entry.subtitle}` : ""}`,
            entry.ext || "mp4",
            resumeSec,
            entry.seriesId || undefined,
          );
        } else {
          vodContinuity.startMovie({
            sourceId: entry.sourceId,
            vodId: entry.streamId,
            title: entry.title,
            ext: entry.ext || "mp4",
            posterUrl: entry.posterUrl,
            resumeSec,
          });
          followPlayedCopy(
            await api.playVodMovie(entry.sourceId, entry.streamId, entry.title, entry.ext || "mp4", resumeSec),
            entry.sourceId,
            entry.streamId,
          );
        }
        close();
        store.set({ activeView: "live" });
      } catch (err) {
        showToast(`Playback failed: ${err}`, "error");
      }
    };

    const actions = el("div", "transport-controls");
    actions.style.flexWrap = "wrap";

    if (!entry.finished && entry.positionSec >= MIN_RESUME_SEC) {
      const resumeBtn = el("button", "btn-primary", `▶ Resume from ${formatDurationSec(entry.positionSec)}`);
      resumeBtn.onclick = () => void playWithResume(entry.positionSec);
      const restartBtn = el("button", "btn-glass", "↺ Play from Beginning");
      restartBtn.onclick = () => void playWithResume(0);
      actions.append(resumeBtn, restartBtn);
    } else {
      const watchBtn = el("button", "btn-primary", entry.finished ? "▶ Watch Again" : "▶ Play from Beginning");
      watchBtn.onclick = () => void playWithResume(0);
      actions.append(watchBtn);
    }

    if (entry.kind === "episode" && entry.seriesId) {
      const viewSeriesBtn = el("button", "btn-glass", "View Series");
      viewSeriesBtn.onclick = () => {
        close();
        void openDetailModal(
          {
            id: entry.seriesId,
            name: entry.title,
            poster: entry.posterUrl,
            rating: "",
            year: "",
            ext: entry.ext || "mp4",
            plot: "",
            isSeries: true,
          },
          entry.sourceId,
        );
      };
      actions.appendChild(viewSeriesBtn);
    }

    const removeBtn = el("button", "btn-danger", "✕ Remove from History");
    removeBtn.onclick = async () => {
      try {
        await api.deleteWatchProgress(entry.itemKey);
        close();
        showToast("Removed from watch history", "ok");
        onRemoved();
      } catch (err) {
        showToast(`Could not remove: ${err}`, "warn");
      }
    };
    actions.appendChild(removeBtn);

    card.appendChild(actions);
    backdrop.appendChild(card);
    backdrop.onclick = (e) => {
      if (e.target === backdrop) close();
    };
    store.pushModal("vod-resume-chooser", close);
    document.body.appendChild(backdrop);
  };

  const loadProgressView = async (unfinishedOnly: boolean) => {
    const seq = ++viewSeq;
    syncModeButtons();
    clear(catRow);
    resetGrid();
    subtitle.textContent = unfinishedOnly
      ? "Resume movies and episodes you started"
      : "Recently watched movies and episodes";

    try {
      const entries = await api.listWatchProgress(unfinishedOnly, unfinishedOnly ? 100 : 200);
      if (seq !== viewSeq) return;
      progressEntries = entries;
      renderProgress(unfinishedOnly);
    } catch (err) {
      if (seq === viewSeq) grid.appendChild(el("p", "panel-subtitle", `Error loading progress: ${err}`));
    }
  };

  const renderProgress = (unfinishedOnly: boolean) => {
    resetGrid();
    const q = searchQuery.trim().toLowerCase();
    const filtered = q
      ? progressEntries.filter(
          (e) => e.title.toLowerCase().includes(q) || e.subtitle.toLowerCase().includes(q),
        )
      : progressEntries;

    if (!filtered.length) {
      grid.appendChild(
        el(
          "p",
          "panel-subtitle",
          q && progressEntries.length
            ? `No titles matching "${searchQuery.trim()}".`
            : unfinishedOnly
              ? "Nothing in Continue Watching yet."
              : "No watch history yet.",
        ),
      );
      return;
    }

    const frag = document.createDocumentFragment();
    for (const entry of filtered) {
      const card = el("div", "vod-card");
      const posterWrap = buildPosterBox(entry.title, entry.posterUrl);
      appendProgressOverlay(posterWrap, entry.positionSec, entry.durationSec, entry.finished);
      card.appendChild(posterWrap);

      const info = el("div", "vod-card-info");
      const subText =
        entry.subtitle || (entry.kind === "episode" ? `S${entry.season}E${entry.episode}` : "Movie");
      const timeText =
        entry.durationSec > 0
          ? `${formatDurationSec(entry.positionSec)} of ${formatDurationSec(entry.durationSec)}`
          : formatDurationSec(entry.positionSec);

      info.append(
        el("div", "ch-name", entry.title),
        el("div", "ch-sub", subText),
        el("div", "ch-sub", timeText),
      );
      card.appendChild(info);
      card.onclick = () =>
        openProgressChooser(entry, () => {
          void loadProgressView(unfinishedOnly);
        });
      frag.appendChild(card);
    }
    grid.appendChild(frag);
  };

  const loadWatchlistView = async () => {
    const seq = ++viewSeq;
    syncModeButtons();
    clear(catRow);
    resetGrid();
    subtitle.textContent = "Saved Movies & Series";

    try {
      const items = await api.listWatchlist();
      if (seq !== viewSeq) return;
      watchlistItems = items;
      renderWatchlist();
    } catch (err) {
      if (seq === viewSeq) grid.appendChild(el("p", "panel-subtitle", `Error loading Watchlist: ${err}`));
    }
  };

  const renderWatchlist = () => {
    resetGrid();
    const q = searchQuery.trim().toLowerCase();
    const filtered = q ? watchlistItems.filter((w) => w.title.toLowerCase().includes(q)) : watchlistItems;

    if (!filtered.length) {
      grid.appendChild(
        el(
          "p",
          "panel-subtitle",
          q && watchlistItems.length ? `No titles matching "${searchQuery.trim()}".` : "Your Watchlist is empty.",
        ),
      );
      return;
    }

    const frag = document.createDocumentFragment();
    for (const w of filtered) {
      const card = el("div", "vod-card");
      card.appendChild(buildPosterBox(w.title, w.posterUrl));

      const info = el("div", "vod-card-info");
      const kindLabel = w.kind === "series" ? "Series" : "Movie";
      info.append(
        el("div", "ch-name", w.title),
        el(
          "div",
          "ch-sub",
          [kindLabel, w.year, w.rating && w.rating !== "0" ? `★ ${w.rating}` : ""]
            .filter(Boolean)
            .join(" · "),
        ),
      );
      card.appendChild(info);
      card.onclick = () =>
        void openDetailModal(
          {
            id: extractWatchlistId(w.itemKey, w.sourceId),
            name: w.title,
            poster: w.posterUrl,
            rating: w.rating,
            year: w.year,
            ext: "mp4",
            plot: "",
            isSeries: w.kind === "series",
          },
          w.sourceId,
        );
      frag.appendChild(card);
    }
    grid.appendChild(frag);
  };

  const createWatchlistButton = async (params: {
    itemKey: string;
    legacyKey: string;
    sourceId: string;
    kind: "movie" | "series";
    title: string;
    posterUrl: string;
    year: string;
    rating: string;
  }): Promise<HTMLButtonElement> => {
    const existing = await api.listWatchlist().catch(() => []);
    let inList = existing.some(
      (w) => w.itemKey === params.itemKey || w.itemKey === params.legacyKey,
    );
    const btn = el("button", "btn-glass", inList ? "★ In Watchlist" : "+ Watchlist") as HTMLButtonElement;
    btn.onclick = async () => {
      try {
        const added = await api.toggleWatchlist({
          itemKey: params.itemKey,
          sourceId: params.sourceId,
          kind: params.kind,
          title: params.title,
          posterUrl: params.posterUrl,
          year: params.year,
          rating: params.rating,
          addedAtMs: Date.now(),
        });
        inList = added;
        btn.textContent = inList ? "★ In Watchlist" : "+ Watchlist";
        showToast(added ? "Added to Watchlist" : "Removed from Watchlist", "ok");
        if (mode === "watchlist") {
          void loadWatchlistView();
        }
      } catch (err) {
        showToast(`Watchlist update failed: ${err}`, "warn");
      }
    };
    return btn;
  };

  const createVodLockButton = async (
    sourceId: string,
    kind: "movie" | "series",
    itemId: string,
    onLockChange?: (locked: boolean) => void,
  ): Promise<{ btn: HTMLButtonElement; isLocked: () => boolean }> => {
    let locked = await api.isVodLocked(sourceId, kind, itemId).catch(() => false);
    const btn = el("button", "btn-glass", locked ? "🔒 Locked" : "🔓 Lock with PIN") as HTMLButtonElement;
    btn.onclick = async () => {
      const status = await api.getParentalStatus().catch(() => null);
      if (!status?.isSet) {
        showToast("Set a Parental PIN in Settings → Display & Safety first.", "warn");
        return;
      }
      const ok = await promptParentalPin("Confirm Parental PIN to change title lock.", {
        scope: "lock_toggle",
      });
      if (!ok) return;
      const next = !locked;
      try {
        locked = await api.setVodLocked(sourceId, kind, itemId, next);
        btn.textContent = locked ? "🔒 Locked" : "🔓 Lock with PIN";
        onLockChange?.(locked);
        showToast(locked ? "Title locked with Parental PIN" : "Title unlocked", "ok");
      } catch (err) {
        showToast(`Lock update failed: ${err}`, "warn");
      }
    };
    return { btn, isLocked: () => locked };
  };

  const buildHeroSection = (opts: {
    backdropUrl: string;
    posterUrl: string;
    title: string;
    metaLine: string;
    badges?: string[];
  }): HTMLElement => {
    const hero = el("div", "vod-detail-hero");
    const cleanBackdrop = (opts.backdropUrl || "").trim();
    if (cleanBackdrop) {
      const bg = el("img", "vod-detail-backdrop") as HTMLImageElement;
      bg.alt = "";
      bg.removeAttribute("src");
      attachImageGuard(bg);
      bg.src = cleanBackdrop;
      hero.appendChild(bg);
    }

    const posterWrap = el("div", "vod-detail-poster-wrap");
    const fallback = el("div", "vod-poster-fallback");
    fallback.append(el("span", undefined, "🎬"), el("span", undefined, titleMonogram(opts.title)));
    posterWrap.appendChild(fallback);

    const cleanPoster = (opts.posterUrl || "").trim();
    if (cleanPoster) {
      const poster = el("img", "vod-detail-poster") as HTMLImageElement;
      poster.alt = opts.title;
      poster.removeAttribute("src");
      attachImageGuard(poster, {
        onLoad: () => posterWrap.classList.add("has-poster"),
        onBroken: () => posterWrap.classList.remove("has-poster"),
      });
      poster.src = cleanPoster;
      posterWrap.appendChild(poster);
    }
    hero.appendChild(posterWrap);

    const textCol = el("div");
    textCol.style.display = "flex";
    textCol.style.flexDirection = "column";
    textCol.style.gap = "8px";
    textCol.style.minWidth = "0";
    textCol.style.flex = "1";

    textCol.appendChild(el("h3", "panel-title", opts.title));
    if (opts.metaLine) {
      textCol.appendChild(el("div", "ch-sub", opts.metaLine));
    }
    if (opts.badges && opts.badges.length > 0) {
      const badgeRow = el("div", "vod-badge-row");
      for (const b of opts.badges) {
        badgeRow.appendChild(el("span", "vod-meta-badge", b));
      }
      textCol.appendChild(badgeRow);
    }

    hero.appendChild(textCol);
    return hero;
  };

  const renderMovieDetail = async (
    body: HTMLElement,
    sourceId: string,
    t: VodTitle,
    close: () => void,
  ): Promise<TmdbEnrichRequest> => {
    const detail: VodMovieDetail = await api.fetchMovieDetail(sourceId, t.id);
    const resumeKey = `movie:${sourceId}:${t.id}`;
    let resume = await api.getVodResume(resumeKey);

    clear(body);

    const metaParts = [
      detail.year || t.year,
      detail.rating && detail.rating !== "0" ? `★ ${detail.rating}` : "",
      detail.duration,
      detail.country,
      detail.releaseDate,
    ].filter(Boolean);

    const badges: string[] = [];
    if (detail.picture) badges.push(detail.picture);
    if (detail.sound) badges.push(detail.sound);
    if (detail.audioLanguages?.length) badges.push(`Audio: ${detail.audioLanguages.join(", ")}`);
    else if (detail.audioLanguage) badges.push(`Audio: ${detail.audioLanguage}`);
    if (detail.subtitles?.length) badges.push(`Subtitles: ${detail.subtitles.join(", ")}`);
    const extLabel = (detail.ext || t.ext || "").toUpperCase();
    if (extLabel) badges.push(extLabel);
    if (detail.genre) badges.push(detail.genre);

    body.appendChild(
      buildHeroSection({
        backdropUrl: detail.backdrop,
        posterUrl: detail.poster || t.poster,
        title: detail.name || t.name,
        metaLine: metaParts.join(" · "),
        badges,
      }),
    );

    if (resume) {
      if (resume.finished) {
        const badgeRow = el("div", "vod-badge-row");
        badgeRow.appendChild(el("span", "vod-meta-badge", "✓ Watched"));
        body.appendChild(badgeRow);
      } else if (resume.positionSec >= MIN_RESUME_SEC) {
        const progInfo = el("div");
        progInfo.style.display = "flex";
        progInfo.style.flexDirection = "column";
        progInfo.style.gap = "4px";
        const label = resume.durationSec > 0
          ? `Progress: ${formatDurationSec(resume.positionSec)} of ${formatDurationSec(resume.durationSec)}`
          : `Progress: ${formatDurationSec(resume.positionSec)}`;
        progInfo.appendChild(el("div", "ch-sub", label));
        const bar = el("div", "vod-card-progress");
        bar.style.position = "relative";
        bar.style.borderRadius = "999px";
        const fill = el("div", "vod-card-progress-fill");
        const pct = resume.durationSec > 0
          ? Math.min(100, Math.max(4, (resume.positionSec / resume.durationSec) * 100))
          : 25;
        fill.style.width = `${pct}%`;
        bar.appendChild(fill);
        progInfo.appendChild(bar);
        body.appendChild(progInfo);
      }
    }

    body.appendChild(el("p", "vod-detail-plot", detail.plot || t.plot || "No synopsis available."));

    if (detail.director || detail.cast) {
      const metaGrid = el("div", "vod-meta-grid");
      if (detail.director) metaGrid.appendChild(el("div", undefined, `Director: ${detail.director}`));
      if (detail.cast) metaGrid.appendChild(el("div", undefined, `Cast: ${detail.cast}`));
      body.appendChild(metaGrid);
    }

    const movieId = detail.id || t.id;
    const movieItemKey = `movie:${sourceId}:${movieId}`;
    const lockCtrl = await createVodLockButton(sourceId, "movie", movieId);

    const playMovie = async (resumeSec: number) => {
      try {
        const title = detail.name || t.name;
        if (lockCtrl.isLocked()) {
          const ok = await promptParentalPin(`"${title}" is locked.`, { channelId: movieItemKey });
          if (!ok) return;
        }
        const ext = detail.ext || t.ext || "mp4";
        const poster = detail.poster || t.poster || "";
        vodContinuity.startMovie({
          sourceId,
          vodId: movieId,
          title,
          ext,
          posterUrl: poster,
          resumeSec,
        });
        followPlayedCopy(await api.playVodMovie(sourceId, movieId, title, ext, resumeSec), sourceId, movieId);
        close();
        store.set({ activeView: "live" });
      } catch (err) {
        showToast(`Playback failed: ${err}`, "error");
      }
    };

    // P4-11: downloads the movie for offline playback; a locked movie asks for the PIN first.
    const dlBtn = createDownloadButton(
      movieItemKey,
      () => ({
        kind: "movie",
        sourceId,
        refId: movieId,
        title: detail.name || t.name,
        subtitle: detail.year || t.year || "",
        ext: detail.ext || t.ext || "mp4",
        posterUrl: detail.poster || t.poster || "",
      }),
      "btn-glass",
      async () =>
        !lockCtrl.isLocked() ||
        (await promptParentalPin(`"${detail.name || t.name}" is locked.`, { channelId: movieItemKey })),
    );

    const wlBtn = await createWatchlistButton({
      itemKey: `movie:${sourceId}:${t.id}`,
      legacyKey: `m:${t.id}`,
      sourceId,
      kind: "movie",
      title: detail.name || t.name,
      posterUrl: detail.poster || t.poster,
      year: detail.year || t.year,
      rating: detail.rating || t.rating,
    });

    const row = el("div", "transport-controls");
    row.style.flexWrap = "wrap";

    const renderActionButtons = () => {
      clear(row);
      if (resume && !resume.finished && resume.positionSec >= MIN_RESUME_SEC) {
        const rSec = resume.positionSec;
        const resBtn = el("button", "btn-primary", `▶ Resume from ${formatDurationSec(rSec)}`);
        resBtn.onclick = () => void playMovie(rSec);
        const startBtn = el("button", "btn-glass", "↺ Play from Beginning");
        startBtn.onclick = () => void playMovie(0);
        const rmBtn = el("button", "btn-danger", "✕ Remove from History");
        rmBtn.onclick = async () => {
          await api.deleteWatchProgress(resumeKey);
          resume = null;
          showToast("Removed from watch history", "ok");
          renderActionButtons();
        };
        row.append(resBtn, startBtn, rmBtn, wlBtn, dlBtn, lockCtrl.btn);
      } else if (resume && resume.finished) {
        const againBtn = el("button", "btn-primary", "▶ Watch Again");
        againBtn.onclick = () => void playMovie(0);
        const rmBtn = el("button", "btn-danger", "✕ Remove from History");
        rmBtn.onclick = async () => {
          await api.deleteWatchProgress(resumeKey);
          resume = null;
          showToast("Removed from watch history", "ok");
          renderActionButtons();
        };
        row.append(againBtn, rmBtn, wlBtn, dlBtn, lockCtrl.btn);
      } else {
        const playBtn = el("button", "btn-primary", "▶ Play Movie");
        playBtn.onclick = () => void playMovie(0);
        row.append(playBtn, wlBtn, dlBtn, lockCtrl.btn);
      }
    };

    renderActionButtons();
    body.appendChild(row);
    // P4-21: the same movie in the other sources, filled in when found.
    const sourcesBox = el("div", "vod-sources");
    sourcesBox.hidden = true;
    body.appendChild(sourcesBox);
    void api
      .vodTitleSources(sourceId, movieId)
      .then((ts) => {
        if (sourcesBox.isConnected) fillSourcesBlock(sourcesBox, sourceId, movieId, ts);
      })
      .catch(() => {});
    return {
      kind: "movie",
      title: detail.name || t.name,
      originalTitle: t.name,
      year: yearOf(detail.releaseDate, detail.year, t.year, t.name),
      tmdbId: detail.tmdbId || "",
    };
  };

  const renderSeriesDetail = async (
    body: HTMLElement,
    sourceId: string,
    t: VodTitle,
    close: () => void,
  ): Promise<TmdbEnrichRequest> => {
    const detail: VodSeriesDetail = await api.fetchSeriesDetail(sourceId, t.id);
    const progressList = await api.listSeriesProgress(sourceId, detail.id || t.id).catch(() => []);

    const progressByEpId = new Map<string, VodResumeEntry>();
    for (const p of progressList) {
      progressByEpId.set(p.streamId, p);
      progressByEpId.set(p.itemKey, p);
    }

    const findEpProgress = (ep: VodEpisode): VodResumeEntry | undefined =>
      progressByEpId.get(`episode:${sourceId}:${ep.id}`) ?? progressByEpId.get(ep.id);

    // Default season: most recently watched unfinished episode, else first season
    let defaultSeason = detail.seasons[0]?.season ?? 1;
    const unfinishedSorted = progressList
      .filter((p) => !p.finished && p.positionSec >= MIN_RESUME_SEC && p.season > 0)
      .sort((a, b) => b.updatedAtMs - a.updatedAtMs);
    if (unfinishedSorted.length > 0 && detail.seasons.some((s) => s.season === unfinishedSorted[0].season)) {
      defaultSeason = unfinishedSorted[0].season;
    }

    let selectedSeason = defaultSeason;

    clear(body);

    const metaParts = [
      detail.year || t.year,
      detail.rating && detail.rating !== "0" ? `★ ${detail.rating}` : "",
      detail.genre,
      detail.episodeRunTime > 0 ? `about ${detail.episodeRunTime} min each` : "",
    ].filter(Boolean);

    body.appendChild(
      buildHeroSection({
        backdropUrl: detail.backdrop,
        posterUrl: detail.poster || t.poster,
        title: detail.name || t.name,
        metaLine: metaParts.join(" · "),
      }),
    );

    const wlBtn = await createWatchlistButton({
      itemKey: `series:${sourceId}:${t.id}`,
      legacyKey: `s:${t.id}`,
      sourceId,
      kind: "series",
      title: detail.name || t.name,
      posterUrl: detail.poster || t.poster,
      year: detail.year || t.year,
      rating: detail.rating || t.rating,
    });
    const actionRow = el("div", "transport-controls");
    actionRow.style.flexWrap = "wrap";
    body.appendChild(actionRow);

    body.appendChild(el("p", "vod-detail-plot", detail.plot || t.plot || "No synopsis available."));

    if (detail.director || detail.cast) {
      const metaGrid = el("div", "vod-meta-grid");
      if (detail.director) metaGrid.appendChild(el("div", undefined, `Director: ${detail.director}`));
      if (detail.cast) metaGrid.appendChild(el("div", undefined, `Cast: ${detail.cast}`));
      body.appendChild(metaGrid);
    }

    const seasonTabs = el("div", "vod-season-tabs");
    const epList = el("div", "vod-episode-list");
    body.append(seasonTabs, epList);

    const seriesId = detail.id || t.id;
    const seriesItemKey = `series:${sourceId}:${seriesId}`;
    const lockCtrl = await createVodLockButton(sourceId, "series", seriesId);

    const playEpisodeNow = async (seasonNum: number, ep: VodEpisode, resumeSec: number) => {
      try {
        const seriesTitle = detail.name || t.name;
        if (lockCtrl.isLocked()) {
          const ok = await promptParentalPin(`"${seriesTitle}" is locked.`, { channelId: seriesItemKey });
          if (!ok) return;
        }
        vodContinuity.startEpisode({
          sourceId,
          seriesId,
          seriesTitle,
          season: seasonNum,
          episode: ep,
          seriesDetail: detail,
          posterUrl: detail.poster || t.poster || "",
          resumeSec,
        });
        await api.playVodEpisode(
          sourceId,
          ep.id,
          `${seriesTitle} S${seasonNum}E${ep.num} · ${ep.title}`,
          ep.ext || "mp4",
          resumeSec,
          seriesId,
        );
        close();
        store.set({ activeView: "live" });
      } catch (err) {
        showToast(`Playback failed: ${err}`, "error");
      }
    };

    const sortedProgress = [...progressList].sort((a, b) => b.updatedAtMs - a.updatedAtMs);
    const latest = sortedProgress[0];
    if (latest) {
      const latestSeason = detail.seasons.find((s) => s.season === latest.season);
      const latestEp =
        latestSeason?.episodes.find((e) => e.id === latest.streamId || e.num === latest.episode) ??
        detail.seasons.flatMap((s) => s.episodes).find((e) => e.id === latest.streamId);

      if (!latest.finished && latest.positionSec >= MIN_RESUME_SEC && latestEp) {
        const resumeEpBtn = el(
          "button",
          "btn-primary",
          `▶ Resume S${latest.season}E${latest.episode} from ${formatDurationSec(latest.positionSec)}`,
        );
        resumeEpBtn.onclick = () => void playEpisodeNow(latest.season, latestEp, latest.positionSec);
        actionRow.appendChild(resumeEpBtn);

        const next = findNextEpisode(detail, latest.season, latest.episode, latest.streamId);
        if (next) {
          const nextBtn = el(
            "button",
            "btn-glass",
            `⏭ Next Episode (S${next.season}E${next.episode.num})`,
          );
          nextBtn.onclick = () => void playEpisodeNow(next.season, next.episode, 0);
          actionRow.appendChild(nextBtn);
        }
      } else if (latest.finished) {
        const next = findNextEpisode(detail, latest.season, latest.episode, latest.streamId);
        if (next) {
          const nextBtn = el(
            "button",
            "btn-primary",
            `▶ Next Episode: S${next.season}E${next.episode.num}`,
          );
          nextBtn.onclick = () => void playEpisodeNow(next.season, next.episode, 0);
          actionRow.appendChild(nextBtn);
        }
      }
    }
    actionRow.append(wlBtn, lockCtrl.btn);

    const renderSeasonEpisodes = () => {
      clear(seasonTabs);
      for (const s of detail.seasons) {
        const tab = el(
          "button",
          s.season === selectedSeason ? "chip active" : "chip",
          `Season ${s.season}`,
        );
        tab.onclick = () => {
          selectedSeason = s.season;
          renderSeasonEpisodes();
        };
        seasonTabs.appendChild(tab);
      }

      clear(epList);
      const seasonObj = detail.seasons.find((s) => s.season === selectedSeason) ?? detail.seasons[0];
      if (!seasonObj || !seasonObj.episodes.length) {
        epList.appendChild(el("p", "panel-subtitle", "No episodes available for this season."));
        return;
      }

      for (const ep of seasonObj.episodes) {
        const epCard = el("div", "vod-episode-card");
        const thumbWrap = el("div");
        thumbWrap.style.position = "relative";
        thumbWrap.style.flexShrink = "0";
        thumbWrap.style.overflow = "hidden";
        thumbWrap.style.borderRadius = "var(--radius-sm)";

        const placeholder = el("div", "vod-episode-thumb");
        placeholder.style.display = "grid";
        placeholder.style.placeItems = "center";
        placeholder.textContent = `S${seasonObj.season}E${ep.num}`;
        thumbWrap.appendChild(placeholder);

        const cleanEpImg = (ep.image || "").trim();
        if (cleanEpImg) {
          const thumb = el("img", "vod-episode-thumb") as HTMLImageElement;
          thumb.style.position = "absolute";
          thumb.style.inset = "0";
          thumb.style.zIndex = "2";
          thumb.alt = ep.title;
          thumb.loading = "lazy";
          thumb.removeAttribute("src");
          attachImageGuard(thumb, {
            onLoad: () => {
              placeholder.style.display = "none";
            },
          });
          thumb.src = cleanEpImg;
          thumbWrap.appendChild(thumb);
        }

        const prog = findEpProgress(ep);
        if (prog) {
          appendProgressOverlay(thumbWrap, prog.positionSec, prog.durationSec, prog.finished);
        }

        const textCol = el("div");
        textCol.style.display = "flex";
        textCol.style.flexDirection = "column";
        textCol.style.gap = "5px";
        textCol.style.minWidth = "0";
        textCol.style.flex = "1";

        const topRow = el("div");
        topRow.style.display = "flex";
        topRow.style.alignItems = "center";
        topRow.style.justifyContent = "space-between";
        topRow.style.gap = "8px";

        topRow.appendChild(el("strong", undefined, `S${seasonObj.season}E${ep.num} · ${ep.title}`));
        // P4-11: each episode can be downloaded on its own.
        const epSeriesTitle = detail.name || t.name;
        const epLabel = `S${seasonObj.season}E${ep.num} · ${ep.title}`;
        const epDl = createDownloadButton(
          `episode:${sourceId}:${ep.id}`,
          () => ({
            kind: "episode",
            sourceId,
            refId: ep.id,
            seriesId,
            title: `${epSeriesTitle} ${epLabel}`,
            subtitle: epLabel,
            ext: ep.ext || "mp4",
            posterUrl: detail.poster || t.poster || "",
            season: seasonObj.season,
            episodeNum: ep.num,
          }),
          "btn-glass download-btn-small",
          async () =>
            !lockCtrl.isLocked() ||
            (await promptParentalPin(`"${epSeriesTitle}" is locked.`, { channelId: seriesItemKey })),
        );
        topRow.appendChild(epDl);
        const durLabel =
          ep.duration || (ep.durationSecs > 0 ? formatDurationSec(ep.durationSecs) : "");
        if (durLabel) {
          topRow.appendChild(el("span", "vod-meta-badge", durLabel));
        }

        textCol.appendChild(topRow);
        if (ep.plot) {
          textCol.appendChild(el("p", "vod-episode-plot", ep.plot));
        }

        epCard.append(thumbWrap, textCol);
        epCard.onclick = () => {
          if (prog && !prog.finished && prog.positionSec >= MIN_RESUME_SEC) {
            openProgressChooser(
              prog,
              () => {
                progressByEpId.delete(`episode:${sourceId}:${ep.id}`);
                progressByEpId.delete(ep.id);
                renderSeasonEpisodes();
              },
              async (resumeSec) => {
                close();
                await playEpisodeNow(seasonObj.season, ep, resumeSec);
              },
            );
          } else {
            void playEpisodeNow(seasonObj.season, ep, 0);
          }
        };
        epList.appendChild(epCard);
      }
    };

    renderSeasonEpisodes();
    return {
      kind: "series",
      title: detail.name || t.name,
      originalTitle: t.name,
      year: yearOf(detail.releaseDate, detail.year, t.year, t.name),
      tmdbId: detail.tmdbId || "",
    };
  };

  /** Each detail pane opened; a TMDB answer for an older one is dropped (P4-15). */
  let detailSeq = 0;

  const openDetailModal = async (t: VodTitle, explicitSourceId?: string) => {
    if (store.get().modalStack.includes("vod-detail")) {
      store.closeTopModal();
    }
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel vod-detail-modal");
    const body = el("div");
    const close = () => {
      resetImagesIn(body);
      backdrop.remove();
      store.popModal("vod-detail");
    };

    const hdr = el("div", "panel-header");
    hdr.append(el("h3", "panel-title", t.name));
    const xBtn = el("button", "btn-glass", "✕ Close");
    xBtn.onclick = close;
    hdr.appendChild(xBtn);
    card.appendChild(hdr);

    body.style.display = "flex";
    body.style.flexDirection = "column";
    body.style.gap = "12px";
    body.appendChild(el("p", "panel-subtitle", "Loading details..."));
    card.appendChild(body);
    backdrop.appendChild(card);
    backdrop.onclick = (e) => {
      if (e.target === backdrop) close();
    };
    store.pushModal("vod-detail", close);
    document.body.appendChild(backdrop);

    const sourceId = explicitSourceId || loadedSourceId || resolveSelectedSource()?.id || "";
    const seq = ++detailSeq;
    let request: TmdbEnrichRequest;
    try {
      if (!t.isSeries) {
        request = await renderMovieDetail(body, sourceId, t, close);
      } else {
        request = await renderSeriesDetail(body, sourceId, t, close);
      }
    } catch (err) {
      clear(body);
      body.appendChild(el("p", "panel-subtitle", `Error loading details: ${err}`));
      return;
    }
    // P4-15: the provider's details are on screen; TMDB's patch them when they come (at once from
    // the cache), unless another pane opened meanwhile. Off or failing, nothing changes here.
    body.dataset.providerAt = performance.now().toFixed(0);
    try {
      const out = await api.tmdbEnrich(request);
      if (seq !== detailSeq || !body.isConnected) return;
      body.dataset.tmdbNote = out.note;
      if (out.info) applyTmdbDetail(body, out.info);
    } catch {
      // TMDB is an extra: the provider's details stay.
    }
  };

  sourceSelect.onchange = () => {
    selectedSourceId = sourceSelect.value;
    store.updateUiPrefs({ vodSourceId: selectedSourceId });
    selectedCatId = "all";
    if (isBrowseMode()) {
      void loadCategoriesAndTitles();
    }
  };

  langSelect.onchange = () => {
    selectedLang = langSelect.value || "all";
    store.updateUiPrefs({ vodLang: selectedLang });
    selectedCatId = "all";
    renderCategories();
    if (isBrowseMode()) {
      void fetchTitlePage(0);
    }
  };

  sortSelect.onchange = () => {
    sortBy = sortSelect.value as VodSortMode;
    store.updateUiPrefs({ vodSortMode: sortBy });
    if (isBrowseMode()) {
      void fetchTitlePage(0);
    }
  };

  // A search runs once typing pauses (P3-07): Movies and Series ask the backend for the whole
  // list; Continue, History and Watchlist filter the list already loaded.
  searchInput.oninput = () => {
    window.clearTimeout(searchTimer);
    searchTimer = window.setTimeout(() => {
      const changed = searchInput.value.trim() !== searchQuery.trim();
      searchQuery = searchInput.value;
      if (!changed) return;
      if (isBrowseMode()) void fetchTitlePage(0);
      else if (mode === "continue") renderProgress(true);
      else if (mode === "history") renderProgress(false);
      else if (mode === "watchlist") renderWatchlist();
    }, SEARCH_DEBOUNCE_MS);
  };

  movBtn.onclick = () => {
    mode = "movies";
    selectedCatId = "all";
    void loadCategoriesAndTitles();
  };

  serBtn.onclick = () => {
    mode = "series";
    selectedCatId = "all";
    void loadCategoriesAndTitles();
  };

  contBtn.onclick = () => {
    mode = "continue";
    void loadProgressView(true);
  };

  histBtn.onclick = () => {
    mode = "history";
    void loadProgressView(false);
  };

  wlBtn.onclick = () => {
    mode = "watchlist";
    void loadWatchlistView();
  };

  // P4-10: an external player closed; its last position is in the progress lists now.
  void api.onExternalPlayerEnded((ev) => {
    if (!ev.saved || store.get().activeView !== "vod") return;
    if (mode === "continue") void loadProgressView(true);
    else if (mode === "history") void loadProgressView(false);
  });

  store.subscribe((s) => {
    const active = s.sources.filter((x) => x.isActive);
    const primary = active.find((x) => x.isPrimary) ?? active[0];
    const primaryId = primary?.id ?? "";
    const loadedStillActive = loadedSourceId !== "" && active.some((x) => x.id === loadedSourceId);
    const primaryChanged = primaryId !== lastPrimarySourceId;

    const savedSort = s.uiPrefs.vodSortMode || "provider";
    const sortChanged = savedSort !== sortBy;
    if (sortChanged) {
      sortBy = savedSort;
      sortSelect.value = sortBy;
    }

    if (s.activeView === "vod") {
      const savedLang = s.uiPrefs.vodLang || localStorage.getItem(LANG_STORAGE_KEY) || "all";
      const langChanged = savedLang !== selectedLang;
      if (langChanged) {
        selectedLang = savedLang;
        selectedCatId = "all";
      }
      if (!selectedSourceId || !active.some((x) => x.id === selectedSourceId)) {
        const prefSrc = s.uiPrefs.vodSourceId;
        selectedSourceId = prefSrc && active.some((x) => x.id === prefSrc) ? prefSrc : primaryId;
      }
      if (mode === "continue") {
        void loadProgressView(true);
      } else if (mode === "history") {
        void loadProgressView(false);
      } else if (mode === "watchlist") {
        void loadWatchlistView();
      } else if (!loadedSourceId || !loadedStillActive || primaryChanged || langChanged || sortChanged) {
        lastPrimarySourceId = primaryId;
        if (!loadedStillActive || primaryChanged) {
          const prefSrc = s.uiPrefs.vodSourceId;
          selectedSourceId = prefSrc && active.some((x) => x.id === prefSrc) ? prefSrc : primaryId;
          selectedCatId = "all";
        }
        void loadCategoriesAndTitles();
      }
    } else if (primaryChanged) {
      lastPrimarySourceId = primaryId;
    }
  }, ["activeView", "sources", "uiPrefs"]);

  syncModeButtons();

  return {
    element: panel,
    openItem: (sourceId: string, item: VodTitle) => {
      if (sourceId) selectedSourceId = sourceId;
      void openDetailModal(item, sourceId);
    },
  };
}
