import { api } from "../api/tauri";
import type { StartupStatus } from "../types";
import { el } from "../utils/dom";

/**
 * Resolves once the back end is ready (P2-24). While the library database is updated after an
 * upgrade, shows "Updating your library…" with the step running; the rest of the start-up waits,
 * because its commands need the open database. If the update fails, stays on this screen with
 * the error.
 */
export async function waitForStartup(root: HTMLElement): Promise<void> {
  // No answer means a back end without this gate: start as before it.
  const first = await api.startupStatus().catch(() => null);
  if (!first || first.state === "ready") return;

  document.querySelector(".boot-splash")?.remove();
  const screen = el("div", "startup-screen");
  screen.setAttribute("role", "status");
  screen.setAttribute("aria-live", "polite");
  const card = el("div", "startup-card");
  const title = el("h1", "startup-title", "Updating your library…");
  const detail = el("p", "startup-detail", "Preparing…");
  const bar = el("div", "startup-bar");
  bar.appendChild(el("div", "startup-bar-fill"));
  const note = el(
    "p",
    "startup-note",
    "This happens once after an update and can take a minute on a large library. Your channels, guide, VOD and recordings are kept."
  );
  card.append(title, detail, bar, note);
  screen.appendChild(card);
  root.appendChild(screen);
  // The title bar's source badge reads "No source" until the store loads: hide it meanwhile.
  document.body.classList.add("starting-up");

  let poll = 0;
  let resolveReady!: () => void;
  const ready = new Promise<void>((resolve) => (resolveReady = resolve));
  let settled = false;
  const show = (s: StartupStatus) => {
    if (settled) return;
    if (s.state === "ready") {
      settled = true;
      resolveReady();
      return;
    }
    if (s.state === "failed") {
      settled = true;
      window.clearInterval(poll);
      title.textContent = "Your library could not be updated";
      detail.textContent = s.error ?? "Unknown error";
      note.textContent = "Close EchoStreamTV and start it again: the update carries on from the last finished step.";
      bar.classList.add("hidden");
      return;
    }
    if (s.stepVersion > 0) {
      detail.textContent = `Step ${Math.max(1, s.stepIndex)} of ${s.stepsTotal}: ${s.stepName}`;
    }
  };
  show(first);
  const unlisten = await api.onStartupProgress(show);
  // An event can fall between the first query and `listen`: poll as well.
  poll = window.setInterval(() => {
    api.startupStatus().then(show).catch(() => {});
  }, 500);
  await ready;
  window.clearInterval(poll);
  unlisten();
  screen.remove();
  document.body.classList.remove("starting-up");
}
