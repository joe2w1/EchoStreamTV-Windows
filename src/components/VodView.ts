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
} from "../types";
import { clear, el, formatDurationSec, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

const LANG_STORAGE_KEY = "echostream_vod_lang";
const PAGE_LIMIT = 200;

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
  let loadingMore = false;
  /** The shown list is stale and a background sync is refreshing it (P2-07). */
  let titlesStale = false;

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
    subtitle.textContent = `${label} · ${src.name} (${src.sourceType.toUpperCase()}) · Showing ${titles.length} of ${totalTitles}${titlesStale ? " · Updating…" : ""}`;
  };

  const fetchTitlePage = async (offset: number, limit = PAGE_LIMIT) => {
    const src = resolveSelectedSource();
    if (!src) return;
    const page = await api.fetchVodTitlesFiltered(
      src.id,
      selectedCatId,
      isSeriesMode(),
      effectiveLangFilter(),
      sortBy,
      limit,
      offset,
    );
    titles = offset === 0 ? page.items : [...titles, ...page.items];
    totalTitles = page.total;
    titlesStale = !!page.stale;
    updateBrowseSubtitle(src);
    renderTitles();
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
      clear(catRow);
      clear(grid);
      subtitle.textContent = "Link and enable an active source to browse On-Demand.";
      grid.appendChild(el("p", "panel-subtitle", "No active streaming sources found."));
      return;
    }

    loadedSourceId = src.id;
    selectedSourceId = src.id;

    try {
      const [cats, langs] = await Promise.all([
        api.fetchVodCategories(src.id, isSeriesMode()),
        api.listVodLanguages(src.id, isSeriesMode()),
      ]);
      categories = cats;
      languages = langs;
      renderLanguageOptions();
      renderCategories();
      await fetchTitlePage(0);
    } catch (err) {
      clear(catRow);
      clear(grid);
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
    try {
      const [cats, langs] = await Promise.all([
        api.fetchVodCategories(src.id, isSeriesMode()),
        api.listVodLanguages(src.id, isSeriesMode()),
      ]);
      categories = cats;
      languages = langs;
      if (selectedCatId !== "all" && !cats.some((c) => c.id === selectedCatId)) selectedCatId = "all";
      renderLanguageOptions();
      renderCategories();
      await fetchTitlePage(0, Math.max(PAGE_LIMIT, titles.length));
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

  const renderTitles = () => {
    resetImagesIn(grid);
    clear(grid);
    const q = searchQuery.trim().toLowerCase();
    const filtered = q ? titles.filter((t) => t.name.toLowerCase().includes(q)) : titles;
    if (!filtered.length) {
      grid.appendChild(
        el("p", "panel-subtitle", q ? `No titles matching "${searchQuery.trim()}".` : "No titles in this category."),
      );
      return;
    }

    for (const t of filtered) {
      const card = el("div", "vod-card");
      card.appendChild(buildPosterBox(t.name, t.poster));

      const info = el("div", "vod-card-info");
      info.append(
        el("div", "ch-name", t.name),
        el("div", "ch-sub", [t.year, t.rating && t.rating !== "0" ? `★ ${t.rating}` : ""].filter(Boolean).join(" · ")),
      );
      card.appendChild(info);
      card.onclick = () => void openDetailModal(t, loadedSourceId);
      grid.appendChild(card);
    }

    if (isBrowseMode() && titles.length < totalTitles) {
      const moreWrap = el("div");
      moreWrap.style.gridColumn = "1 / -1";
      moreWrap.style.display = "flex";
      moreWrap.style.justifyContent = "center";
      moreWrap.style.padding = "10px 0 4px";

      const moreBtn = el(
        "button",
        "btn-glass",
        loadingMore ? "Loading..." : `Load More (${titles.length} / ${totalTitles})`,
      ) as HTMLButtonElement;
      moreBtn.disabled = loadingMore;
      moreBtn.onclick = async () => {
        if (loadingMore) return;
        loadingMore = true;
        moreBtn.textContent = "Loading...";
        moreBtn.disabled = true;
        try {
          await fetchTitlePage(titles.length);
        } catch (err) {
          showToast(`Failed to load more titles: ${err}`, "warn");
        } finally {
          loadingMore = false;
        }
      };
      moreWrap.appendChild(moreBtn);
      grid.appendChild(moreWrap);
    }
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
          await api.playVodMovie(
            entry.sourceId,
            entry.streamId,
            entry.title,
            entry.ext || "mp4",
            resumeSec,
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
    syncModeButtons();
    clear(catRow);
    clear(grid);
    subtitle.textContent = unfinishedOnly
      ? "Resume movies and episodes you started"
      : "Recently watched movies and episodes";

    try {
      const entries = await api.listWatchProgress(unfinishedOnly, unfinishedOnly ? 100 : 200);
      const q = searchQuery.trim().toLowerCase();
      const filtered = q
        ? entries.filter(
            (e) => e.title.toLowerCase().includes(q) || e.subtitle.toLowerCase().includes(q),
          )
        : entries;

      if (!filtered.length) {
        grid.appendChild(
          el(
            "p",
            "panel-subtitle",
            unfinishedOnly ? "Nothing in Continue Watching yet." : "No watch history yet.",
          ),
        );
        return;
      }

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
        grid.appendChild(card);
      }
    } catch (err) {
      grid.appendChild(el("p", "panel-subtitle", `Error loading progress: ${err}`));
    }
  };

  const loadWatchlistView = async () => {
    syncModeButtons();
    clear(catRow);
    clear(grid);
    subtitle.textContent = "Saved Movies & Series";

    try {
      const items = await api.listWatchlist();
      const q = searchQuery.trim().toLowerCase();
      const filtered = q ? items.filter((w) => w.title.toLowerCase().includes(q)) : items;

      if (!filtered.length) {
        grid.appendChild(el("p", "panel-subtitle", "Your Watchlist is empty."));
        return;
      }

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
        grid.appendChild(card);
      }
    } catch (err) {
      grid.appendChild(el("p", "panel-subtitle", `Error loading Watchlist: ${err}`));
    }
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
  ) => {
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
        await api.playVodMovie(sourceId, movieId, title, ext, resumeSec);
        close();
        store.set({ activeView: "live" });
      } catch (err) {
        showToast(`Playback failed: ${err}`, "error");
      }
    };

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
        row.append(resBtn, startBtn, rmBtn, wlBtn, lockCtrl.btn);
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
        row.append(againBtn, rmBtn, wlBtn, lockCtrl.btn);
      } else {
        const playBtn = el("button", "btn-primary", "▶ Play Movie");
        playBtn.onclick = () => void playMovie(0);
        row.append(playBtn, wlBtn, lockCtrl.btn);
      }
    };

    renderActionButtons();
    body.appendChild(row);
  };

  const renderSeriesDetail = async (
    body: HTMLElement,
    sourceId: string,
    t: VodTitle,
    close: () => void,
  ) => {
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
  };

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
    try {
      if (!t.isSeries) {
        await renderMovieDetail(body, sourceId, t, close);
      } else {
        await renderSeriesDetail(body, sourceId, t, close);
      }
    } catch (err) {
      clear(body);
      body.appendChild(el("p", "panel-subtitle", `Error loading details: ${err}`));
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

  searchInput.oninput = () => {
    searchQuery = searchInput.value;
    if (isBrowseMode()) renderTitles();
    else if (mode === "continue") void loadProgressView(true);
    else if (mode === "history") void loadProgressView(false);
    else if (mode === "watchlist") void loadWatchlistView();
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
