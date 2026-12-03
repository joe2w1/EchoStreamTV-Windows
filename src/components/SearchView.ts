import { api } from "../api/tauri";
import { store } from "../state/store";
import { clear, el, formatTime } from "../utils/dom";

export function createSearchView(onTuneChannel: (id: string) => void): HTMLElement {
  const panel = el("section", "view-panel glass-panel");

  const header = el("div", "panel-header");
  header.append(el("h2", "panel-title", "Search"), el("p", "panel-subtitle", "Search across live channels and TV guide programs"));

  const bar = el("div", "transport-controls");
  const input = el("input", "input-field") as HTMLInputElement;
  input.placeholder = "Type a channel, team, movie, or show...";
  const clearBtn = el("button", "btn-glass", "Clear");
  bar.append(input, clearBtn);

  const quickChips = el("div", "chip-row");
  for (const term of ["News", "Sports", "ESPN", "HBO", "Movies", "4K"]) {
    const c = el("button", "chip", term);
    c.onclick = () => {
      input.value = term;
      void runSearch();
    };
    quickChips.appendChild(c);
  }

  const resultsBox = el("div");
  resultsBox.style.flex = "1";
  resultsBox.style.overflowY = "auto";
  resultsBox.style.display = "flex";
  resultsBox.style.flexDirection = "column";
  resultsBox.style.gap = "8px";

  let timer: number | null = null;

  const runSearch = async () => {
    const q = input.value.trim();
    clear(resultsBox);
    if (!q) {
      resultsBox.appendChild(el("p", "panel-subtitle", "Enter at least 2 characters to search."));
      return;
    }

    const ql = q.toLowerCase();
    const chMatches = store
      .get()
      .channels.filter((c) => !c.isHidden && (c.displayName.toLowerCase().includes(ql) || c.groupTitle.toLowerCase().includes(ql)))
      .slice(0, 35);

    if (chMatches.length) {
      resultsBox.appendChild(el("strong", undefined, `Channels (${chMatches.length})`));
      for (const ch of chMatches) {
        const row = el("button", "btn-glass", `📺 ${ch.displayName}  ·  ${ch.groupTitle}`);
        row.style.textAlign = "left";
        row.onclick = () => onTuneChannel(ch.id);
        resultsBox.appendChild(row);
      }
    }

    const epgMatches = await api.searchEpg(q, 30);
    if (epgMatches.length) {
      resultsBox.appendChild(el("strong", undefined, `TV Guide Programs (${epgMatches.length})`));
      for (const p of epgMatches) {
        const ch = store.get().channels.find((c) => (c.tvgId || c.providerName) === p.channelTvgId);
        const row = el(
          "button",
          "btn-glass",
          `📅 ${p.title} · ${ch ? ch.displayName : p.channelTvgId} · ${formatTime(p.startUtcMs)}`
        );
        row.style.textAlign = "left";
        row.onclick = () => {
          if (ch) onTuneChannel(ch.id);
        };
        resultsBox.appendChild(row);
      }
    }

    if (!chMatches.length && !epgMatches.length) {
      resultsBox.appendChild(el("p", "panel-subtitle", `No results for "${q}".`));
    }
  };

  input.oninput = () => {
    if (timer !== null) window.clearTimeout(timer);
    timer = window.setTimeout(() => void runSearch(), 180);
  };
  clearBtn.onclick = () => {
    input.value = "";
    void runSearch();
  };

  panel.append(header, bar, quickChips, resultsBox);
  return panel;
}
