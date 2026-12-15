import { api } from "../api/tauri";
import { store } from "../state/store";
import { el } from "../utils/dom";

function openStreamInfoModal(): void {
  const t = store.get().telemetry;
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  const close = () => {
    backdrop.remove();
    store.popModal("stream-info");
  };

  const header = el("div", "panel-header");
  header.append(el("h3", "panel-title", "Stream Info"));
  const closeBtn = el("button", "btn-glass", "✕ Close");
  closeBtn.onclick = close;
  header.appendChild(closeBtn);
  card.appendChild(header);

  if (t.streamInfoLines.length) {
    for (const line of t.streamInfoLines) {
      card.appendChild(el("p", "panel-subtitle", line));
    }
  } else {
    card.appendChild(el("p", "panel-subtitle", "No active stream info reported yet."));
  }

  if (t.activeVo || t.voConfigured || t.hwdec) {
    const voParts = [
      t.activeVo ? `VO: ${t.activeVo}` : "",
      t.voConfigured ? "VO Ready" : "",
      t.hwdec ? `HW: ${t.hwdec}` : "",
    ].filter(Boolean);
    card.appendChild(el("p", "ch-sub", voParts.join(" · ")));
  }

  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) close();
  };
  store.pushModal("stream-info", close);
  document.body.appendChild(backdrop);
}

export function createTopHud(onToggleFullscreen: () => void): HTMLElement {
  const hud = el("header", "top-hud");

  const left = el("div", "hud-pills hud-pills-left");
  const healthPill = el("div", "health-pill glass-pill");
  healthPill.style.cursor = "pointer";
  healthPill.title = "Click for Stream Info";
  healthPill.onclick = () => openStreamInfoModal();
  const dot = el("span", "live-dot");
  const statusText = el("span", "hud-pill-status", "IDLE");
  const sep = el("span", "hud-pill-sep", "·");
  const codecText = el("span", "hud-pill-text", "D3D11 · WASAPI");
  codecText.style.color = "var(--text-secondary)";
  healthPill.append(dot, statusText, sep, codecText);
  left.appendChild(healthPill);

  const right = el("div", "hud-pills hud-pills-right");

  const safeBtn = el("button", "hud-btn", "Safe-Zone (S)");
  safeBtn.onclick = async () => {
    const cur = store.get().display;
    const next = { ...cur, safeZoneOverlay: !cur.safeZoneOverlay };
    store.set({ display: next });
    await api.saveDisplaySettings(next);
  };

  const fsBtn = el("button", "hud-btn", "Fullscreen (F)");
  fsBtn.setAttribute("aria-pressed", "false");
  fsBtn.onclick = onToggleFullscreen;
  store.subscribe((s) => {
    const label = s.fullscreen ? "Exit Fullscreen (F)" : "Fullscreen (F)";
    if (fsBtn.textContent !== label) fsBtn.textContent = label;
    fsBtn.setAttribute("aria-pressed", String(s.fullscreen));
  }, ["fullscreen"]);

  const bug = el("div", "corner-bug glass-pill");
  const bugNum = el("strong", "hud-bug-num", "—");
  bugNum.style.color = "var(--accent-cyan)";
  const bugName = el("span", "hud-pill-text", "Ready");
  bug.append(bugNum, bugName);

  right.append(safeBtn, fsBtn, bug);
  hud.append(left, right);

  // P3-12: telemetry arrives several times a second; write the DOM only when a value changes.
  const setText = (node: HTMLElement, text: string) => {
    if (node.textContent !== text) node.textContent = text;
  };

  store.subscribe((s) => {
    const t = s.telemetry;
    const dotClass =
      t.state === "reconnecting" || t.state === "slot-wait" || t.state === "loading"
        ? "live-dot reconnecting"
        : t.state === "error"
          ? "live-dot error"
          : "live-dot";
    if (dot.className !== dotClass) dot.className = dotClass;

    setText(
      statusText,
      t.state === "reconnecting" && t.reconnectAttempt > 0
        ? `RECONNECTING… ATTEMPT ${t.reconnectAttempt} OF ${t.reconnectMax}`
        : t.state.toUpperCase()
    );
    if (t.state === "error" && t.problemHintShort) {
      setText(codecText, t.problemHintShort);
    } else {
      const parts: string[] = [];
      if (t.formatLabel) parts.push(t.formatLabel);
      if (t.height > 0) parts.push(`${t.height}p`);
      if (t.videoCodec) parts.push(t.videoCodec.toUpperCase());
      if (t.audioCodec) {
        parts.push(`${t.audioCodec.toUpperCase()}${t.audioChannels ? " " + t.audioChannels : ""}`);
      }
      if (t.hwdec) parts.push(`HW:${t.hwdec}`);
      if (t.activeVo) parts.push(`VO:${t.activeVo}`);
      setText(codecText, parts.length ? parts.join(" · ") : "D3D11 · WASAPI");
    }

    const ch = store.getChannelById(s.currentChannelId);
    setText(bugNum, ch && ch.channelNumber > 0 ? String(ch.channelNumber) : "•");
    setText(bugName, t.title || ch?.displayName || "Ready");
  }, ["telemetry", "currentChannelId", "channels"]);

  return hud;
}
