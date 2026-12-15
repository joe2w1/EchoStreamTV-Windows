import { api } from "../api/tauri";
import type { RecordingProgress } from "../types";
import { formatDurationSec } from "../utils/dom";
import { store } from "./store";

/**
 * P4-06: running recordings' size and time, from the back end's once-a-second event. Rows show
 * it in elements marked `data-rec-progress="<id>"`, which are updated in place so the Settings
 * drawer is not redrawn every second; a recording that starts or ends refreshes the list once.
 */
const latest = new Map<string, RecordingProgress>();

export function recordingProgressText(p: RecordingProgress): string {
  return `● REC ${formatDurationSec(p.elapsedMs / 1000)} · ${(p.bytesWritten / (1024 * 1024)).toFixed(1)} MB`;
}

export function latestRecordingProgress(id: string): RecordingProgress | undefined {
  return latest.get(id);
}

function paint(): void {
  for (const node of document.querySelectorAll<HTMLElement>("[data-rec-progress]")) {
    const p = latest.get(node.dataset.recProgress ?? "");
    if (p) node.textContent = recordingProgressText(p);
  }
}

export async function startRecordingProgress(): Promise<void> {
  await api.onRecordingProgress((list) => {
    const ids = new Set(list.map((p) => p.id));
    const ended = [...latest.keys()].some((id) => !ids.has(id));
    const recs = store.get().recordings;
    const started = list.some((p) => recs.find((r) => r.id === p.id)?.state !== "recording");
    latest.clear();
    for (const p of list) latest.set(p.id, p);
    paint();
    if (started || ended) {
      api.listRecordings().then((r) => store.set({ recordings: r })).catch(() => {});
    }
  });
}
