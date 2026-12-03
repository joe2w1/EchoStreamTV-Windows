import { api } from "../api/tauri";
import { store } from "../state/store";
import { clear, el, formatDurationSec, showToast } from "../utils/dom";

export function createBottomBanner(onTuneChannel: (id: string) => void): HTMLElement {
  const banner = el("footer", "bottom-banner glass-panel");

  const infoCol = el("div");
  infoCol.style.flex = "1";
  infoCol.style.minWidth = "0";

  const titleEl = el("div", "ch-name", "Select a channel to start streaming");
  const subEl = el("div", "ch-sub", "D3D11 hardware acceleration & WASAPI audio");
  const track = el("div", "progress-track");
  track.style.marginTop = "6px";
  const fill = el("div", "progress-fill");
  fill.style.width = "0%";
  track.appendChild(fill);
  infoCol.append(titleEl, subEl, track);

  track.onclick = (e) => {
    const t = store.get().telemetry;
    if (t.duration <= 0) return;
    const rect = track.getBoundingClientRect();
    const frac = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    api.seekAbsolute(frac * t.duration);
  };

  const controls = el("div", "transport-controls");

  const rewBtn = el("button", "btn-glass", "↺ 10s");
  rewBtn.onclick = () => api.seekRelative(-10);

  const playBtn = el("button", "btn-primary", "⏯");
  playBtn.onclick = () => api.togglePause();

  const fwdBtn = el("button", "btn-glass", "10s ↻");
  fwdBtn.onclick = () => api.seekRelative(10);

  const muteBtn = el("button", "btn-glass", "🔊");
  muteBtn.onclick = () => api.toggleMute();

  const volRange = el("input") as HTMLInputElement;
  volRange.type = "range";
  volRange.min = "0";
  volRange.max = "150";
  volRange.value = "100";
  volRange.style.width = "80px";
  volRange.oninput = () => api.setVolume(Number(volRange.value));

  const tracksBtn = el("button", "btn-glass", "Tracks");
  tracksBtn.onclick = () => openTrackPickerModal();

  const lastBtn = el("button", "btn-glass", "Last (L)");
  lastBtn.onclick = () => {
    const prev = store.get().prevChannelId;
    if (prev) onTuneChannel(prev);
    else showToast("No previous channel yet", "info");
  };

  const qgBtn = el("button", "btn-glass", "Guide (G)");
  qgBtn.onclick = () => {
    const cur = store.get().activeView;
    store.set({ activeView: cur === "quick-guide" ? "live" : "quick-guide", drawerOpen: false });
  };

  controls.append(rewBtn, playBtn, fwdBtn, muteBtn, volRange, tracksBtn, lastBtn, qgBtn);
  banner.append(infoCol, controls);

  store.subscribe((s) => {
    const t = s.telemetry;
    titleEl.textContent = t.title || "EchoStreamTV Ready";
    if (t.errorMessage) {
      subEl.textContent = t.errorMessage;
    } else if (t.duration > 0) {
      subEl.textContent = `${formatDurationSec(t.timePos)} / ${formatDurationSec(t.duration)}`;
    } else if (t.state === "playing") {
      subEl.textContent = "Live Stream";
    } else {
      subEl.textContent = "D3D11 hardware acceleration & WASAPI audio";
    }

    const pct = t.duration > 0 ? Math.min(100, (t.timePos / t.duration) * 100) : 0;
    fill.style.width = `${pct}%`;
    playBtn.textContent = t.paused ? "▶" : "⏸";
    muteBtn.textContent = t.muted ? "🔇" : "🔊";
    volRange.value = String(t.volume);
  });

  return banner;
}

function openTrackPickerModal(): void {
  const tracks = store.get().telemetry.tracks;
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  const header = el("div", "panel-header");
  header.append(el("h3", "panel-title", "Audio & Subtitle Tracks"));
  const close = el("button", "btn-glass", "✕ Close");
  close.onclick = () => {
    backdrop.remove();
    store.popModal("tracks");
  };
  header.appendChild(close);
  card.appendChild(header);

  if (!tracks.length) {
    card.appendChild(el("p", "panel-subtitle", "No selectable tracks reported for this stream."));
  } else {
    const subOff = el("button", "btn-glass", "Disable Subtitles");
    subOff.onclick = async () => {
      await api.selectTrack("sub", 0);
      showToast("Subtitles disabled", "info");
    };
    card.appendChild(subOff);

    for (const tr of tracks) {
      const label = `[${tr.kind.toUpperCase()}] ${tr.title || tr.lang || `Track ${tr.id}`} ${tr.codec ? `(${tr.codec})` : ""}`;
      const btn = el("button", tr.selected ? "btn-primary" : "btn-glass", label);
      btn.onclick = async () => {
        await api.selectTrack(tr.kind, tr.id);
        clear(card);
        backdrop.remove();
        store.popModal("tracks");
      };
      card.appendChild(btn);
    }
  }

  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) {
      backdrop.remove();
      store.popModal("tracks");
    }
  };
  store.pushModal("tracks");
  document.body.appendChild(backdrop);
}
