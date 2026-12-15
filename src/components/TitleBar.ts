import { api } from "../api/tauri";
import logoIcon from "../assets/logo-icon.png";
import { openSettingsDrawer } from "../state/navigation";
import { store } from "../state/store";
import { earliestExpiringSource, expiryBadgeText } from "../utils/accountExpiry";
import { el } from "../utils/dom";
import { openAccountExpiryModal } from "./AccountModal";

export function createTitleBar(onToggleFullscreen: () => void): HTMLElement {
  const bar = el("header", "titlebar");
  bar.setAttribute("data-tauri-drag-region", "");

  const left = el("div", "titlebar-left");
  left.setAttribute("data-tauri-drag-region", "");
  const logoImg = el("img", "brand-icon-img") as HTMLImageElement;
  logoImg.src = logoIcon;
  logoImg.alt = "EchoStreamTV";
  logoImg.draggable = false;
  const wordmark = el("span", "brand-wordmark");
  wordmark.append("Echo", el("span", "brand-wordmark-accent", "StreamTV"));
  const badge = el("span", "titlebar-source-badge", "No source");
  const expiryBadge = el("button", "titlebar-source-badge hidden") as HTMLButtonElement;
  expiryBadge.style.background = "rgba(245,158,11,0.18)";
  expiryBadge.style.border = "1px solid rgba(245,158,11,0.55)";
  expiryBadge.style.color = "#fbbf24";
  expiryBadge.style.cursor = "pointer";
  left.append(logoImg, wordmark, badge, expiryBadge);

  const controls = el("div", "titlebar-controls");
  const fsBtn = el("button", "win-btn", "⛶");
  fsBtn.title = "Fullscreen (F)";
  fsBtn.setAttribute("aria-pressed", "false");
  fsBtn.onclick = onToggleFullscreen;

  // P3-19: in fullscreen the bar is not a window-drag area, and the button shows the state.
  let lastFullscreen: boolean | null = null;
  const syncFullscreen = (fullscreen: boolean) => {
    if (fullscreen === lastFullscreen) return;
    lastFullscreen = fullscreen;
    for (const node of [bar, left]) {
      if (fullscreen) node.removeAttribute("data-tauri-drag-region");
      else node.setAttribute("data-tauri-drag-region", "");
    }
    fsBtn.title = fullscreen ? "Exit fullscreen (F / Esc)" : "Fullscreen (F)";
    fsBtn.setAttribute("aria-pressed", String(fullscreen));
  };
  store.subscribe((s) => syncFullscreen(s.fullscreen), ["fullscreen"]);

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

    const expiring = earliestExpiringSource(s.sources);
    if (expiring && expiring.expiryEpoch != null) {
      expiryBadge.textContent = expiryBadgeText(expiring.expiryEpoch);
      expiryBadge.classList.remove("hidden");
      expiryBadge.onclick = () =>
        openAccountExpiryModal(expiring, () => void openSettingsDrawer("account"));
    } else {
      expiryBadge.classList.add("hidden");
      expiryBadge.onclick = null;
    }
  }, ["sources", "installerSetupMode"]);

  return bar;
}
