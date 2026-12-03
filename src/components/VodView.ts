import { api } from "../api/tauri";
import { store } from "../state/store";
import type { VodCategory, VodTitle } from "../types";
import { clear, el, showToast } from "../utils/dom";

export function createVodView(): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  let isSeries = false;
  let categories: VodCategory[] = [];
  let selectedCatId = "all";
  let titles: VodTitle[] = [];
  let loadedSourceId = "";

  const header = el("div", "panel-header");
  const left = el("div");
  left.append(
    el("h2", "panel-title", "On-Demand"),
    el("p", "panel-subtitle", "Movies & Series from your primary Xtream source")
  );
  const modeRow = el("div", "chip-row");
  const movBtn = el("button", "chip active", "Movies");
  const serBtn = el("button", "chip", "Series");
  const wlBtn = el("button", "chip", "★ Watchlist");

  const catRow = el("div", "chip-row");
  const grid = el("div", "vod-grid");

  header.append(left, modeRow);
  modeRow.append(movBtn, serBtn, wlBtn);
  panel.append(header, catRow, grid);

  const activeXtreamSource = () => {
    const s = store.get().sources;
    return s.find((x) => x.isPrimary && x.sourceType === "xtream") ?? s.find((x) => x.sourceType === "xtream" && x.isActive);
  };

  const loadCategoriesAndTitles = async () => {
    const src = activeXtreamSource();
    if (!src) {
      clear(catRow);
      clear(grid);
      grid.appendChild(el("p", "panel-subtitle", "On-Demand requires an active Xtream Codes account."));
      return;
    }
    loadedSourceId = src.id;
    try {
      categories = await api.fetchVodCategories(src.id, isSeries);
      renderCategories();
      titles = await api.fetchVodTitles(src.id, selectedCatId, isSeries);
      renderTitles();
    } catch (err) {
      showToast(`VOD load error: ${err}`, "warn");
    }
  };

  const renderCategories = () => {
    clear(catRow);
    const allChip = el("button", selectedCatId === "all" ? "chip active" : "chip", "All");
    allChip.onclick = async () => {
      selectedCatId = "all";
      renderCategories();
      titles = await api.fetchVodTitles(loadedSourceId, "all", isSeries);
      renderTitles();
    };
    catRow.appendChild(allChip);

    for (const c of categories.slice(0, 30)) {
      const chip = el("button", selectedCatId === c.id ? "chip active" : "chip", c.name);
      chip.onclick = async () => {
        selectedCatId = c.id;
        renderCategories();
        titles = await api.fetchVodTitles(loadedSourceId, c.id, isSeries);
        renderTitles();
      };
      catRow.appendChild(chip);
    }
  };

  const renderTitles = () => {
    clear(grid);
    if (!titles.length) {
      grid.appendChild(el("p", "panel-subtitle", "No titles in this category."));
      return;
    }
    for (const t of titles) {
      const card = el("div", "vod-card");
      if (t.poster) {
        const img = el("img", "vod-poster") as HTMLImageElement;
        img.src = t.poster;
        img.alt = t.name;
        img.loading = "lazy";
        card.appendChild(img);
      }
      const info = el("div", "vod-card-info");
      info.append(
        el("div", "ch-name", t.name),
        el("div", "ch-sub", [t.year, t.rating && t.rating !== "0" ? `★ ${t.rating}` : ""].filter(Boolean).join(" · "))
      );
      card.appendChild(info);
      card.onclick = () => void openDetailModal(t);
      grid.appendChild(card);
    }
  };

  const openDetailModal = async (t: VodTitle) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    const close = () => {
      backdrop.remove();
      store.popModal("vod-detail");
    };

    const hdr = el("div", "panel-header");
    hdr.append(el("h3", "panel-title", t.name));
    const xBtn = el("button", "btn-glass", "✕ Close");
    xBtn.onclick = close;
    hdr.appendChild(xBtn);
    card.appendChild(hdr);

    const body = el("div");
    body.style.display = "flex";
    body.style.flexDirection = "column";
    body.style.gap = "10px";
    body.appendChild(el("p", "panel-subtitle", "Loading details..."));
    card.appendChild(body);
    backdrop.appendChild(card);
    store.pushModal("vod-detail");
    document.body.appendChild(backdrop);

    try {
      if (!t.isSeries) {
        const detail = await api.fetchMovieDetail(loadedSourceId, t.id);
        const resume = await api.getVodResume(`m:${t.id}`);
        clear(body);
        body.appendChild(
          el("div", "ch-sub", [detail.year, detail.genre, detail.duration, detail.picture, detail.sound].filter(Boolean).join(" · "))
        );
        body.appendChild(el("p", "panel-subtitle", detail.plot || "No synopsis available."));
        if (detail.cast) body.appendChild(el("p", "ch-sub", `Cast: ${detail.cast}`));

        const row = el("div", "transport-controls");
        const playBtn = el(
          "button",
          "btn-primary",
          resume && resume.positionSec > 10
            ? `▶ Resume (${Math.floor(resume.positionSec / 60)}m)`
            : "▶ Play Movie"
        );
        playBtn.onclick = async () => {
          close();
          await api.playVodMovie(loadedSourceId, detail.id, detail.name || t.name, detail.ext, resume?.positionSec);
          store.set({ activeView: "live" });
        };
        const wl = el("button", "btn-glass", "+ Watchlist");
        wl.onclick = async () => {
          const added = await api.toggleWatchlist({
            itemKey: `m:${t.id}`,
            sourceId: loadedSourceId,
            kind: "movie",
            title: detail.name || t.name,
            posterUrl: detail.poster || t.poster,
            year: detail.year || t.year,
            rating: detail.rating || t.rating,
            addedAtMs: Date.now(),
          });
          showToast(added ? "Added to Watchlist" : "Removed from Watchlist", "ok");
        };
        row.append(playBtn, wl);
        body.appendChild(row);
      } else {
        const detail = await api.fetchSeriesDetail(loadedSourceId, t.id);
        clear(body);
        body.appendChild(el("div", "ch-sub", [detail.year, detail.genre].filter(Boolean).join(" · ")));
        body.appendChild(el("p", "panel-subtitle", detail.plot || "No synopsis available."));

        for (const s of detail.seasons) {
          body.appendChild(el("strong", undefined, `Season ${s.season}`));
          for (const ep of s.episodes) {
            const epBtn = el("button", "btn-glass", `E${ep.num} · ${ep.title}`);
            epBtn.style.textAlign = "left";
            epBtn.onclick = async () => {
              const resume = await api.getVodResume(`e:${ep.id}`);
              close();
              await api.playVodEpisode(
                loadedSourceId,
                ep.id,
                `${t.name} S${s.season}E${ep.num} · ${ep.title}`,
                ep.ext,
                resume?.positionSec
              );
              store.set({ activeView: "live" });
            };
            body.appendChild(epBtn);
          }
        }
      }
    } catch (err) {
      clear(body);
      body.appendChild(el("p", "panel-subtitle", `Error loading details: ${err}`));
    }
  };

  movBtn.onclick = () => {
    isSeries = false;
    selectedCatId = "all";
    movBtn.classList.add("active");
    serBtn.classList.remove("active");
    wlBtn.classList.remove("active");
    void loadCategoriesAndTitles();
  };

  serBtn.onclick = () => {
    isSeries = true;
    selectedCatId = "all";
    serBtn.classList.add("active");
    movBtn.classList.remove("active");
    wlBtn.classList.remove("active");
    void loadCategoriesAndTitles();
  };

  wlBtn.onclick = async () => {
    wlBtn.classList.add("active");
    movBtn.classList.remove("active");
    serBtn.classList.remove("active");
    clear(catRow);
    const items = await api.listWatchlist();
    titles = items.map((w) => ({
      id: w.itemKey.replace(/^[me]:/, ""),
      name: w.title,
      poster: w.posterUrl,
      rating: w.rating,
      year: w.year,
      ext: "mp4",
      plot: "",
      isSeries: w.kind === "series",
    }));
    renderTitles();
  };

  store.subscribe((s) => {
    if (s.activeView === "vod" && !loadedSourceId) {
      void loadCategoriesAndTitles();
    }
  });

  return panel;
}
