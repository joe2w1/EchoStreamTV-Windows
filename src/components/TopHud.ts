import { api } from "../api/tauri";
import { store } from "../state/store";
import { el } from "../utils/dom";

export function createTopHud(onToggleFullscreen: () => void): HTMLElement {
  const hud = el("header", "top-hud");

  const left = el("div", "hud-pills");
  const healthPill = el("div", "health-pill glass-pill");
  const dot = el("span", "live-dot");
  const statusText = el("span", undefined, "IDLE");
  const codecText = el("span", undefined, "D3D11 · WASAPI");
  codecText.style.color = "var(--text-secondary)";
  healthPill.append(dot, statusText, el("span", undefined, "·"), codecText);
  left.appendChild(healthPill);

  const right = el("div", "hud-pills");

  const safeBtn = el("button", "hud-btn", "Safe-Zone (S)");
  safeBtn.onclick = async () => {
    const cur = store.get().display;
    const next = { ...cur, safeZoneOverlay: !cur.safeZoneOverlay };
    store.set({ display: next });
    await api.saveDisplaySettings(next);
  };

  const fsBtn = el("button", "hud-btn", "Fullscreen (F)");
  fsBtn.onclick = onToggleFullscreen;

  const bug = el("div", "corner-bug glass-pill");
  const bugNum = el("strong", undefined, "—");
  bugNum.style.color = "var(--accent-cyan)";
  const bugName = el("span", undefined, "Ready");
  bug.append(bugNum, bugName);

  right.append(safeBtn, fsBtn, bug);
  hud.append(left, right);

  store.subscribe((s) => {
    const t = s.telemetry;
    dot.className = "live-dot";
    if (t.state === "reconnecting" || t.state === "slot-wait" || t.state === "loading") {
      dot.classList.add("reconnecting");
    } else if (t.state === "error") {
      dot.classList.add("error");
    }

    statusText.textContent = t.state.toUpperCase();
    const parts: string[] = [];
    if (t.formatLabel) parts.push(t.formatLabel);
    if (t.height > 0) parts.push(`${t.height}p`);
    if (t.videoCodec) parts.push(t.videoCodec.toUpperCase());
    if (t.audioCodec) {
      parts.push(`${t.audioCodec.toUpperCase()}${t.audioChannels ? " " + t.audioChannels : ""}`);
    }
    if (t.hwdec) parts.push(`HW:${t.hwdec}`);
    codecText.textContent = parts.length ? parts.join(" · ") : "D3D11 · WASAPI";

    const ch = s.channels.find((c) => c.id === s.currentChannelId);
    bugNum.textContent = ch && ch.channelNumber > 0 ? String(ch.channelNumber) : "•";
    bugName.textContent = t.title || ch?.displayName || "Ready";
  });

  return hud;
}
