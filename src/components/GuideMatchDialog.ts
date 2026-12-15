import { api } from "../api/tauri";
import { clearGuideMatch, guideMatchFor, setGuideMatch } from "../state/epgMappings";
import type { ChannelItem, EpgChannelHit } from "../types";
import { el, showToast } from "../utils/dom";
import { openDialog } from "./Dialog";

// P4-12: match a channel to a channel of one of the sources' guides, when its own tvg-id and
// names find no programmes. The guide lists come from each source's last guide import.

const SEARCH_DELAY_MS = 150;

export function openGuideMatchDialog(ch: ChannelItem): void {
  const current = guideMatchFor(ch.channelRef);
  const intro = el(
    "p",
    "panel-subtitle",
    current
      ? `Matched to guide channel "${current}". Pick another, or remove the match.`
      : "Pick the guide channel whose programmes this channel shows."
  );
  const input = el("input", "input-field") as HTMLInputElement;
  input.type = "search";
  input.placeholder = "Search the guides' channels";
  input.value = ch.displayName;
  input.setAttribute("aria-label", "Search the guides' channels");
  const status = el("div", "ch-sub", "");
  status.setAttribute("aria-live", "polite");
  const list = el("div", "guide-match-list");
  list.setAttribute("role", "listbox");
  list.style.maxHeight = "min(320px, 50vh)";
  list.style.overflowY = "auto";
  list.style.display = "flex";
  list.style.flexDirection = "column";
  list.style.gap = "4px";
  list.style.margin = "8px 0";

  const buttons = [{ label: "Cancel", onClick: () => d.close() }];
  if (current) {
    buttons.unshift({
      label: "Remove Match",
      onClick: () => {
        d.close();
        clearGuideMatch(ch)
          .then(() => showToast(`Removed the guide match of ${ch.displayName}`, "info"))
          .catch((err) => showToast(`Could not remove the match: ${err}`, "error"));
      },
    });
  }
  const d = openDialog({
    title: `Match Guide Channel \u2014 ${ch.displayName}`,
    content: [intro, input, status, list],
    buttons,
    onCancel: () => {},
    width: "min(520px, 94vw)",
  });

  const choose = async (hit: EpgChannelHit) => {
    d.close();
    const name = hit.names[0] || hit.xmltvId;
    try {
      await setGuideMatch(ch, hit.sourceId, hit.xmltvId);
    } catch (err) {
      showToast(`Could not save the match: ${err}`, "error");
      return;
    }
    showToast(`${ch.displayName} now uses the guide of ${name}; loading its programmes\u2026`, "ok");
    // Its programmes are kept from the next import of that guide: start one now.
    api.refreshSourceGuide(hit.sourceId).catch((err) => showToast(`Guide refresh failed: ${err}`, "error"));
  };

  let seq = 0;
  const search = async () => {
    const mine = ++seq;
    let hits: EpgChannelHit[];
    try {
      hits = await api.searchEpgChannels(input.value, 50);
    } catch (err) {
      if (mine === seq) status.textContent = `Search failed: ${err}`;
      return;
    }
    if (mine !== seq) return;
    list.replaceChildren();
    status.textContent = hits.length
      ? `${hits.length}${hits.length === 50 ? "+" : ""} guide channels`
      : "No guide channel matches. A guide's channels are listed after its first import.";
    for (const hit of hits) {
      const row = el("button", "btn-glass guide-match-row") as HTMLButtonElement;
      row.setAttribute("role", "option");
      row.style.display = "flex";
      row.style.flexDirection = "column";
      row.style.alignItems = "flex-start";
      row.style.textAlign = "left";
      row.style.padding = "6px 10px";
      if (current && hit.xmltvId.toLowerCase() === current.toLowerCase()) row.setAttribute("aria-selected", "true");
      row.append(
        el("span", "ch-name", hit.names[0] || hit.xmltvId),
        el("span", "ch-sub", [hit.xmltvId, ...hit.names.slice(1), hit.sourceName].join(" \u00b7 "))
      );
      row.onclick = () => void choose(hit);
      list.appendChild(row);
    }
  };
  let timer: number | null = null;
  input.oninput = () => {
    if (timer !== null) window.clearTimeout(timer);
    timer = window.setTimeout(() => void search(), SEARCH_DELAY_MS);
  };
  input.onkeydown = (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      list.querySelector<HTMLButtonElement>("button")?.click();
    }
  };
  void search();
  window.setTimeout(() => input.select(), 0);
}
