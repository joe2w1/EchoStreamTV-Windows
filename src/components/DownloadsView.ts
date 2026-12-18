import { api } from "../api/tauri";
import {
  downloadItems,
  downloadProgress,
  formatBytes,
  onDownloadsUpdate,
  playDownloaded,
  refreshDownloads,
} from "../state/downloads";
import type { DownloadItem } from "../types";
import { clear, el, showToast } from "../utils/dom";
import { confirmDialog } from "./Dialog";

const KIND_LABEL: Record<DownloadItem["kind"], string> = {
  movie: "Movie",
  episode: "Episode",
  catchup: "Catch-Up",
};

const STATUS_LABEL: Record<DownloadItem["status"], string> = {
  queued: "Queued",
  downloading: "Downloading",
  paused: "Paused",
  completed: "Downloaded",
  failed: "Failed",
  canceled: "Canceled",
};

interface RowRefs {
  row: HTMLElement;
  status: HTMLElement;
  bar: HTMLElement;
  fill: HTMLElement;
  actions: HTMLElement;
  /** Status and file state the actions were built for. */
  actionsKey: string;
}

/** The Downloads view (P4-11): the queue, its progress, and offline playback. */
export function createDownloadsView(): HTMLElement {
  const panel = el("section", "view-panel glass-panel downloads-panel");
  panel.setAttribute("data-view", "downloads");

  const header = el("div", "panel-header");
  const titles = el("div");
  const summary = el("p", "panel-subtitle", "");
  titles.append(el("h2", "panel-title", "Downloads"), summary);
  const headerActions = el("div", "transport-controls");
  const folderBtn = el("button", "btn-glass", "📁 Open Folder");
  folderBtn.onclick = () => void api.showDownload(null).catch((e) => showToast(String(e), "error"));
  const resumeAllBtn = el("button", "btn-glass", "▶ Resume All");
  resumeAllBtn.onclick = async () => {
    for (const d of downloadItems()) {
      if (d.status === "paused") await api.resumeDownload(d.id).catch(() => {});
    }
  };
  headerActions.append(resumeAllBtn, folderBtn);
  header.append(titles, headerActions);

  const list = el("div", "downloads-list");
  const empty = el(
    "p",
    "panel-subtitle downloads-empty",
    "Nothing downloaded yet. Use ⬇ Download on a movie, an episode, or a past programme with catch-up.",
  );
  panel.append(header, list, empty);

  const rows = new Map<string, RowRefs>();

  const statusText = (d: DownloadItem): string => {
    const p = downloadProgress(d.id);
    const done = p?.bytesDone ?? d.bytesDone;
    const total = p?.totalBytes || d.totalBytes;
    const size = total > 0 ? `${formatBytes(done)} of ${formatBytes(total)}` : done > 0 ? formatBytes(done) : "";
    const parts: string[] = [STATUS_LABEL[d.status]];
    if (d.status === "completed") {
      parts.push(formatBytes(d.totalBytes || d.bytesDone));
      if (!d.filePresent) parts.push("the file is missing");
    } else if (size) {
      parts.push(size);
    }
    if (d.status === "downloading" && p && p.bytesPerSec > 0) parts.push(`${formatBytes(p.bytesPerSec)}/s`);
    const note = (d.status === "downloading" && p?.note) || d.error;
    if (note) parts.push(note);
    return parts.join(" · ");
  };

  const buildActions = (d: DownloadItem, box: HTMLElement) => {
    clear(box);
    const btn = (label: string, cls: string, fn: () => Promise<unknown> | void) => {
      const b = el("button", cls, label) as HTMLButtonElement;
      b.onclick = async () => {
        b.disabled = true;
        try {
          await fn();
        } catch (err) {
          showToast(String(err), "error");
        } finally {
          b.disabled = false;
        }
      };
      box.appendChild(b);
    };
    const remove = async () => {
      if (d.status === "completed" && d.filePresent) {
        const ok = await confirmDialog({
          title: "Delete Download",
          message: `Delete "${d.title}" and its file (${formatBytes(d.totalBytes || d.bytesDone)})?`,
          confirmLabel: "Delete",
          danger: true,
        });
        if (!ok) return;
      }
      await api.removeDownload(d.id, true);
    };
    switch (d.status) {
      case "downloading":
      case "queued":
        btn("⏸ Pause", "btn-glass", () => api.pauseDownload(d.id));
        btn("✕ Cancel", "btn-danger", () => api.cancelDownload(d.id));
        break;
      case "paused":
        btn("▶ Resume", "btn-primary", () => api.resumeDownload(d.id));
        btn("✕ Cancel", "btn-danger", () => api.cancelDownload(d.id));
        break;
      case "failed":
        btn("↻ Retry", "btn-primary", () => api.resumeDownload(d.id));
        btn("✕ Cancel", "btn-danger", () => api.cancelDownload(d.id));
        break;
      case "completed":
        if (d.filePresent) {
          btn("▶ Play", "btn-primary", () => playDownloaded(d));
          btn("📁 Show", "btn-glass", () => api.showDownload(d.id));
        }
        btn("🗑 Remove", "btn-danger", remove);
        break;
      default:
        btn("🗑 Remove", "btn-glass", remove);
    }
  };

  const fillRow = (d: DownloadItem, refs: RowRefs) => {
    refs.status.textContent = statusText(d);
    refs.row.dataset.status = d.status;
    const p = downloadProgress(d.id);
    const done = p?.bytesDone ?? d.bytesDone;
    const total = p?.totalBytes || d.totalBytes;
    const showBar = d.status !== "completed" && d.status !== "canceled" && total > 0;
    refs.bar.classList.toggle("hidden", !showBar);
    if (showBar) refs.fill.style.width = `${Math.min(100, (done * 100) / total)}%`;
    const key = `${d.status}:${d.filePresent}`;
    if (key !== refs.actionsKey) {
      refs.actionsKey = key;
      buildActions(d, refs.actions);
    }
  };

  const newRow = (d: DownloadItem): RowRefs => {
    const row = el("div", "download-row");
    row.dataset.id = d.id;
    const info = el("div", "download-info");
    const title = el("strong", "download-title", d.title);
    const meta: string[] = [KIND_LABEL[d.kind]];
    if (d.kind === "catchup" && d.startUtcMs > 0) meta.push(new Date(d.startUtcMs).toLocaleString());
    else if (d.subtitle && d.kind !== "episode") meta.push(d.subtitle);
    info.append(title, el("span", "ch-sub", meta.join(" · ")));
    const status = el("span", "download-status ch-sub");
    const bar = el("div", "download-progress");
    const fill = el("div", "vod-card-progress-fill");
    bar.appendChild(fill);
    info.append(status, bar);
    const actions = el("div", "transport-controls download-actions");
    row.append(info, actions);
    return { row, status, bar, fill, actions, actionsKey: "" };
  };

  const render = () => {
    const all = downloadItems();
    const shown = [...all].reverse(); // newest first
    const ids = new Set(shown.map((d) => d.id));
    for (const [id, refs] of rows) {
      if (!ids.has(id)) {
        refs.row.remove();
        rows.delete(id);
      }
    }
    let prev: HTMLElement | null = null;
    for (const d of shown) {
      let refs = rows.get(d.id);
      if (!refs) {
        refs = newRow(d);
        rows.set(d.id, refs);
      }
      fillRow(d, refs);
      const want: Element | null = prev ? prev.nextElementSibling : list.firstElementChild;
      if (want !== refs.row) list.insertBefore(refs.row, want);
      prev = refs.row;
    }
    empty.classList.toggle("hidden", shown.length > 0);
    const done = all.filter((d) => d.status === "completed" && d.filePresent);
    const active = all.filter((d) => d.status === "downloading" || d.status === "queued").length;
    const bytes = done.reduce((n, d) => n + (d.totalBytes || d.bytesDone), 0);
    summary.textContent =
      `${done.length} downloaded (${formatBytes(bytes)})` + (active > 0 ? ` · ${active} in the queue` : "");
    resumeAllBtn.classList.toggle("hidden", !all.some((d) => d.status === "paused"));
  };

  onDownloadsUpdate(render);
  render();
  void refreshDownloads();
  return panel;
}
