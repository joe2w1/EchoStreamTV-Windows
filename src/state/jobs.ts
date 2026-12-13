import { api } from "../api/tauri";
import type { JobEvent } from "../types";

// Long-running jobs (P2-12): refreshes, guide syncs and VOD syncs report progress over one
// subscription; the Settings drawer shows a row per job with a Cancel button.

const jobs = new Map<number, JobEvent>();
const cancelRequested = new Set<number>();
const listeners = new Set<() => void>();
let started = false;

/** How long a finished job stays listed with its outcome. */
const KEEP_FINISHED_MS = 4000;

const notify = () => {
  for (const l of [...listeners]) l();
};

const onEvent = (ev: JobEvent) => {
  jobs.set(ev.jobId, ev);
  if (ev.state !== "running") {
    cancelRequested.delete(ev.jobId);
    window.setTimeout(() => {
      if (jobs.get(ev.jobId)?.state !== "running") {
        jobs.delete(ev.jobId);
        notify();
      }
    }, KEEP_FINISHED_MS);
  }
  notify();
};

export async function startJobTracking(): Promise<void> {
  if (started) return;
  started = true;
  try {
    for (const ev of await api.subscribeJobs(onEvent)) {
      if (!jobs.has(ev.jobId)) jobs.set(ev.jobId, ev);
    }
    notify();
  } catch {
    started = false;
  }
}

/** True for the error a cancelled job's command rejects with. */
export function isCancelledError(err: unknown): boolean {
  return String(err).trim() === "Cancelled";
}

export function jobPercent(ev: JobEvent): number | null {
  if (ev.total <= 0) return null;
  return Math.max(0, Math.min(100, Math.floor((ev.current * 100) / ev.total)));
}

const KIND_LABEL: Record<JobEvent["kind"], string> = {
  catalog: "Refresh",
  epg: "TV guide",
  vod: "VOD library",
  index: "Search index",
};

function describe(ev: JobEvent): string {
  const what = `${ev.sourceName || ev.sourceId} \u2014 ${KIND_LABEL[ev.kind] ?? ev.kind}`;
  switch (ev.state) {
    case "completed":
      return `${what}: done`;
    case "cancelled":
      return `${what}: cancelled, previous data kept`;
    case "failed":
      return `${what}: failed${ev.message ? ` (${ev.message})` : ""}`;
    default: {
      const pct = jobPercent(ev);
      return `${what}: ${ev.phase}${pct === null ? "\u2026" : ` ${pct}%`}`;
    }
  }
}

/** A live list of running jobs; stops listening once removed from the page. */
export function renderJobsPanel(): HTMLElement {
  const panel = document.createElement("div");
  panel.className = "jobs-panel";
  panel.style.display = "flex";
  panel.style.flexDirection = "column";
  panel.style.gap = "6px";
  panel.style.margin = "8px 0";

  const draw = () => {
    panel.replaceChildren();
    const list = [...jobs.values()].sort((a, b) => a.jobId - b.jobId);
    panel.style.display = list.length ? "flex" : "none";
    for (const ev of list) {
      const row = document.createElement("div");
      row.className = "job-row";
      row.dataset.jobId = String(ev.jobId);
      row.style.display = "flex";
      row.style.alignItems = "center";
      row.style.gap = "8px";

      const label = document.createElement("span");
      label.className = "job-label";
      label.textContent = describe(ev);
      label.style.flex = "1";
      row.appendChild(label);

      if (ev.state === "running") {
        const bar = document.createElement("progress");
        bar.className = "job-progress";
        bar.max = 100;
        const pct = jobPercent(ev);
        if (pct !== null) bar.value = pct; // no value: indeterminate
        bar.style.width = "120px";
        row.appendChild(bar);

        const cancel = document.createElement("button");
        cancel.className = "btn-glass job-cancel";
        const pending = cancelRequested.has(ev.jobId);
        cancel.textContent = pending ? "Cancelling\u2026" : "Cancel";
        cancel.disabled = pending;
        cancel.onclick = async () => {
          cancelRequested.add(ev.jobId);
          draw();
          try {
            await api.cancelJob(ev.jobId);
          } catch {
            cancelRequested.delete(ev.jobId);
            draw();
          }
        };
        row.appendChild(cancel);
      }
      panel.appendChild(row);
    }
  };

  const listener = () => {
    if (!panel.isConnected && panel.dataset.attached === "1") {
      listeners.delete(listener);
      return;
    }
    if (panel.isConnected) panel.dataset.attached = "1";
    draw();
  };
  listeners.add(listener);
  draw();
  return panel;
}
