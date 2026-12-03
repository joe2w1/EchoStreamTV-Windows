import { api } from "../api/tauri";
import { store } from "../state/store";
import { el } from "../utils/dom";

export function createTitleBar(onToggleFullscreen: () => void): HTMLElement {
  const bar = el("header", "titlebar");
  bar.setAttribute("data-tauri-drag-region", "");

  const left = el("div", "titlebar-left");
  left.setAttribute("data-tauri-drag-region", "");
  const dot = el("span", "brand-dot");
  const title = el("span");
  title.append("EchoStream", el("span", "brand-accent", "TV"));
  const badge = el("span", "titlebar-source-badge", "No source");
  left.append(dot, title, badge);

  const controls = el("div", "titlebar-controls");
  const fsBtn = el("button", "win-btn", "⛶");
  fsBtn.title = "Fullscreen (F)";
  fsBtn.onclick = onToggleFullscreen;

  const minBtn = el("button", "win-btn", "—");
  minBtn.title = "Minimize";
  minBtn.onclick = () => api.win().minimize();

  const maxBtn = el("button", "win-btn", "□");
  maxBtn.title = "Maximize / Restore";
  maxBtn.onclick = () => api.win().toggleMaximize();

  const closeBtn = el("button", "win-btn win-btn-close", "✕");
  closeBtn.title = "Close";
  closeBtn.onclick = () => api.win().close();

  controls.append(fsBtn, minBtn, maxBtn, closeBtn);
  bar.append(left, controls);

  bar.addEventListener("dblclick", (e) => {
    if ((e.target as HTMLElement).closest(".win-btn")) return;
    api.win().toggleMaximize();
  });

  store.subscribe((s) => {
    const activeCount = s.sources.filter((x) => x.isActive).length;
    const primary = s.sources.find((x) => x.isPrimary) ?? s.sources[0];
    if (s.installerSetupMode) {
      badge.textContent = "Installer Setup";
    } else if (!primary) {
      badge.textContent = "No accounts linked";
    } else if (activeCount > 1) {
      badge.textContent = `${primary.name} + ${activeCount - 1} more`;
    } else {
      badge.textContent = primary.name;
    }
  });

  return bar;
}
