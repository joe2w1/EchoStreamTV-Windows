import { api } from "../api/tauri";
import type { DownloadItem, DownloadProgress, EnqueueDownloadInput } from "../types";
import { el, showToast } from "../utils/dom";
import { store } from "./store";
import { MIN_RESUME_SEC, vodContinuity } from "./vodContinuity";

/** The download queue as the backend last listed it, plus live progress (P4-11). */
let items: DownloadItem[] = [];
const progress = new Map<string, DownloadProgress>();
const listeners = new Set<() => void>();
let started = false;
let refreshing: Promise<void> | null = null;
let again = false;

export function downloadItems(): DownloadItem[] {
  return items;
}

export function downloadProgress(id: string): DownloadProgress | undefined {
  return progress.get(id);
}

export function onDownloadsUpdate(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

function notify(): void {
  for (const fn of [...listeners]) fn();
}

/** Lists the queue again; a call while one runs makes it run once more after. */
export function refreshDownloads(): Promise<void> {
  if (refreshing) {
    again = true;
    return refreshing;
  }
  refreshing = (async () => {
    do {
      again = false;
      try {
        items = await api.listDownloads();
        for (const id of [...progress.keys()]) {
          if (!items.some((i) => i.id === id && i.status === "downloading")) progress.delete(id);
        }
        notify();
      } catch {
        // The next change event lists again.
      }
    } while (again);
    refreshing = null;
  })();
  return refreshing;
}

export async function initDownloads(): Promise<void> {
  if (started) return;
  started = true;
  await api.onDownloadsChanged(() => void refreshDownloads());
  await api.onDownloadProgress((list) => {
    for (const p of list) progress.set(p.id, p);
    notify();
  });
  await refreshDownloads();
}

/** The newest download of `itemKey` that wasn't canceled. */
export function downloadForKey(itemKey: string): DownloadItem | undefined {
  for (let i = items.length - 1; i >= 0; i--) {
    if (items[i].itemKey === itemKey && items[i].status !== "canceled") return items[i];
  }
  return undefined;
}

export function formatBytes(bytes: number): string {
  if (bytes >= 1 << 30) return `${(bytes / (1 << 30)).toFixed(2)} GB`;
  if (bytes >= 1 << 20) return `${(bytes / (1 << 20)).toFixed(1)} MB`;
  return `${Math.round(bytes / 1024)} KB`;
}

export function downloadLabel(d: DownloadItem | undefined): string {
  if (!d) return "⬇ Download";
  switch (d.status) {
    case "completed":
      return d.filePresent ? "✓ Downloaded" : "⬇ Download";
    case "downloading": {
      const p = progress.get(d.id);
      const done = p?.bytesDone ?? d.bytesDone;
      const total = p?.totalBytes || d.totalBytes;
      return total > 0 ? `⬇ ${Math.floor((done * 100) / total)}%` : "⬇ Downloading";
    }
    case "queued":
      return "⬇ Queued";
    case "paused":
      return "⏸ Download Paused";
    case "failed":
      return "⚠ Download Failed";
    default:
      return "⬇ Download";
  }
}

export async function startDownload(input: EnqueueDownloadInput): Promise<void> {
  try {
    const r = await api.enqueueDownload(input);
    if (!r.existing) showToast(`Downloading "${r.item.title}"`, "ok");
    else if (r.item.status === "completed") showToast(`"${r.item.title}" is already downloaded`, "info");
    else showToast(`"${r.item.title}" is already in Downloads`, "info");
    await refreshDownloads();
  } catch (err) {
    showToast(`Could not download: ${err}`, "error");
  }
}

/**
 * A button that downloads what `input()` names, then shows that download's state. A paused or
 * failed download continues from where it stopped when clicked again.
 */
export function createDownloadButton(
  itemKey: string,
  input: () => EnqueueDownloadInput,
  className = "btn-glass",
  /** Asks for the PIN of a locked title first; false stops the download. */
  guard?: () => Promise<boolean>,
): HTMLButtonElement {
  const btn = el("button", className) as HTMLButtonElement;
  btn.classList.add("download-btn");
  const born = Date.now();
  let seen = false;
  let off: () => void = () => {};
  const render = () => {
    if (btn.isConnected) {
      seen = true;
    } else if (seen || Date.now() - born > 10_000) {
      off();
      return;
    }
    const d = downloadForKey(itemKey);
    btn.textContent = downloadLabel(d);
    btn.title = d?.error || (d?.status === "completed" && d.filePresent ? "Play it from Downloads, also offline" : "");
  };
  btn.onclick = async (e) => {
    e.stopPropagation();
    const d = downloadForKey(itemKey);
    if (d && (d.status === "paused" || d.status === "failed")) {
      await api.resumeDownload(d.id).catch((err) => showToast(String(err), "error"));
      return;
    }
    if (d && d.status === "completed" && d.filePresent) {
      showToast(`"${d.title}" is downloaded: play it from Downloads`, "info");
      return;
    }
    if (d && (d.status === "queued" || d.status === "downloading")) {
      showToast(`"${d.title}" is in Downloads`, "info");
      return;
    }
    if (guard && !(await guard())) return;
    await startDownload(input());
  };
  off = onDownloadsUpdate(render);
  render();
  return btn;
}

/** An episode download's series title and episode title, from how it was named. */
export function episodeParts(d: DownloadItem): { seriesTitle: string; episodeTitle: string } {
  const sub = d.subtitle;
  const seriesTitle = sub && d.title.endsWith(` ${sub}`) ? d.title.slice(0, -(sub.length + 1)) : d.title;
  const dot = sub.indexOf("· ");
  return { seriesTitle, episodeTitle: dot >= 0 ? sub.slice(dot + 2) : sub };
}

/** Plays a finished download from its file, resuming where the title was left (P4-11). */
export async function playDownloaded(d: DownloadItem): Promise<void> {
  try {
    let resumeSec = 0;
    if (d.kind !== "catchup") {
      const r = await api.getVodResume(d.itemKey);
      if (r && !r.finished && r.positionSec >= MIN_RESUME_SEC) resumeSec = r.positionSec;
    }
    if (d.kind === "movie") {
      vodContinuity.startMovie({
        sourceId: d.sourceId,
        vodId: d.refId,
        title: d.title,
        ext: d.ext,
        posterUrl: d.posterUrl,
        resumeSec,
      });
    } else if (d.kind === "episode") {
      const { seriesTitle, episodeTitle } = episodeParts(d);
      vodContinuity.startEpisode({
        sourceId: d.sourceId,
        seriesId: d.seriesId,
        seriesTitle,
        season: d.season,
        episode: {
          id: d.refId,
          title: episodeTitle,
          ext: d.ext,
          plot: "",
          duration: "",
          durationSecs: 0,
          num: d.episodeNum,
          season: d.season,
          image: "",
        },
        posterUrl: d.posterUrl,
        resumeSec,
      });
    }
    await api.playDownload(d.id, resumeSec > 0 ? resumeSec : null);
    store.set({ activeView: "live", drawerOpen: false });
  } catch (err) {
    showToast(`Could not play the download: ${err}`, "error");
  }
}
