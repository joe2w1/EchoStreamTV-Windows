import { api } from "../api/tauri";
import { formatKeyCode } from "../state/shortcuts";
import { cachedFallback, onFallback, wantFallbacks } from "../state/epgFallbackQueue";
import { externalPlayerName, handOffToExternal, onExternalPlayersChanged } from "../state/externalPlayer";
import { guideKeys, programsByKey } from "../state/epgMappings";
import { onGuideChanged } from "../state/guideChanges";
import { store, type AppStoreState } from "../state/store";
import { vodContinuity } from "../state/vodContinuity";
import type { ChannelItem, EpgProgram } from "../types";
import { clear, el, formatDurationSec, formatTime, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

const LANGUAGE_NAMES: Record<string, string> = {
  eng: "English",
  en: "English",
  spa: "Spanish",
  es: "Spanish",
  fre: "French",
  fra: "French",
  fr: "French",
  ger: "German",
  deu: "German",
  de: "German",
  ita: "Italian",
  it: "Italian",
  por: "Portuguese",
  pt: "Portuguese",
  ara: "Arabic",
  ar: "Arabic",
  hin: "Hindi",
  hi: "Hindi",
  chi: "Chinese",
  zho: "Chinese",
  zh: "Chinese",
  jpn: "Japanese",
  ja: "Japanese",
  kor: "Korean",
  ko: "Korean",
  rus: "Russian",
  ru: "Russian",
  dut: "Dutch",
  nld: "Dutch",
  nl: "Dutch",
  pol: "Polish",
  pl: "Polish",
  tur: "Turkish",
  tr: "Turkish",
  gre: "Greek",
  ell: "Greek",
  el: "Greek",
  swe: "Swedish",
  sv: "Swedish",
  urd: "Urdu",
  ur: "Urdu",
  per: "Persian",
  fas: "Persian",
  fa: "Persian",
  heb: "Hebrew",
  he: "Hebrew",
  vie: "Vietnamese",
  vi: "Vietnamese",
  cze: "Czech",
  ces: "Czech",
  cs: "Czech",
  hrv: "Croatian",
  hr: "Croatian",
  dan: "Danish",
  da: "Danish",
  rum: "Romanian",
  ron: "Romanian",
  ro: "Romanian",
  bul: "Bulgarian",
  bg: "Bulgarian",
  nor: "Norwegian",
  nob: "Norwegian",
  nb: "Norwegian",
  no: "Norwegian",
  ukr: "Ukrainian",
  uk: "Ukrainian",
  ind: "Indonesian",
  id: "Indonesian",
  tha: "Thai",
  th: "Thai",
  tgl: "Tagalog",
  tl: "Tagalog",
  fil: "Filipino",
  fin: "Finnish",
  fi: "Finnish",
  hun: "Hungarian",
  hu: "Hungarian",
  slo: "Slovak",
  slk: "Slovak",
  sk: "Slovak",
  slv: "Slovenian",
  sl: "Slovenian",
  srp: "Serbian",
  sr: "Serbian",
  may: "Malay",
  msa: "Malay",
  ms: "Malay",
  ben: "Bengali",
  bn: "Bengali",
  tam: "Tamil",
  ta: "Tamil",
  tel: "Telugu",
  te: "Telugu",
  cat: "Catalan",
  ca: "Catalan",
  est: "Estonian",
  et: "Estonian",
  lav: "Latvian",
  lv: "Latvian",
  lit: "Lithuanian",
  lt: "Lithuanian",
  ice: "Icelandic",
  isl: "Icelandic",
  is: "Icelandic",
  qaa: "Original",
  mul: "Multiple",
};

export function formatLanguageName(code: string): string {
  const cleaned = (code || "").trim().toLowerCase();
  if (!cleaned) return "";
  const base = cleaned.split(/[-_]/)[0];
  if (!base || base === "und" || base === "unk" || base === "mis" || base === "zxx") {
    return "";
  }
  return LANGUAGE_NAMES[base] ?? base.toUpperCase();
}

function ensureRecPulseStyle(): void {
  if (document.getElementById("echostream-rec-pulse-style")) return;
  const style = document.createElement("style");
  style.id = "echostream-rec-pulse-style";
  style.textContent = `
    /* P3-20: opacity only (a box-shadow animation repaints every frame); the glow is static. */
    @keyframes echoRecPulse {
      0%, 100% { opacity: 1; }
      50% { opacity: 0.6; }
    }
    .rec-pill-pulse {
      box-shadow: 0 0 6px rgba(255, 69, 88, 0.45);
      animation: echoRecPulse 1.5s ease-in-out infinite;
    }
  `;
  document.head.appendChild(style);
}

export function createBottomBanner(
  onTuneChannel: (id: string) => void,
  onStopVod?: () => void
): HTMLElement {
  ensureRecPulseStyle();
  const banner = el("footer", "bottom-banner glass-panel");

  const infoCol = el("div");
  infoCol.style.flex = "1";
  infoCol.style.minWidth = "0";

  const titleRow = el("div");
  titleRow.style.display = "flex";
  titleRow.style.alignItems = "center";
  titleRow.style.gap = "8px";
  titleRow.style.minWidth = "0";

  const titleEl = el("div", "ch-name", "Select a channel to start streaming");
  titleEl.style.flex = "1";
  titleEl.style.minWidth = "0";

  const recBadge = el("span", "search-badge rec-pill-pulse hidden", "⏺ REC");
  recBadge.style.background = "rgba(255, 69, 88, 0.22)";
  recBadge.style.borderColor = "rgba(255, 69, 88, 0.7)";
  recBadge.style.color = "#ff8a96";

  const timeshiftBadge = el("span", "search-badge hidden", "");
  timeshiftBadge.style.background = "rgba(251, 191, 36, 0.18)";
  timeshiftBadge.style.borderColor = "rgba(251, 191, 36, 0.55)";
  timeshiftBadge.style.color = "var(--accent-amber)";

  titleRow.append(titleEl, recBadge, timeshiftBadge);

  const subEl = el("div", "ch-sub", "D3D11 hardware acceleration & WASAPI audio");
  const track = el("div", "progress-track");
  track.style.marginTop = "6px";
  const fill = el("div", "progress-fill");
  // P3-12/P3-20: progress is drawn with transform: scaleX (composited, no layout).
  fill.style.transform = "scaleX(0)";
  track.appendChild(fill);
  infoCol.append(titleRow, subEl, track);

  track.onclick = (e) => {
    const t = store.get().telemetry;
    if (t.duration <= 0) return;
    const rect = track.getBoundingClientRect();
    const frac = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
    api.seekAbsolute(frac * t.duration);
  };

  const controls = el("div", "transport-controls");

  const backToLiveBtn = el("button", "btn-primary hidden", "● Back to Live");

  // Shown after a playback error the player will not retry by itself (P1-12).
  const retryBtn = el("button", "btn-primary hidden", "↻ Retry");
  retryBtn.title = "Try this stream again";
  retryBtn.onclick = () => {
    retryBtn.disabled = true;
    api
      .retryPlayback()
      .catch((e) => showToast(`Retry failed: ${e}`, "error"))
      .finally(() => (retryBtn.disabled = false));
  };

  // A playback report to paste into a support message, credentials removed (P4-13).
  const reportBtn = el("button", "btn-glass hidden", "Copy report");
  reportBtn.title = "Copy a playback report (no passwords) to paste into a support message";
  reportBtn.onclick = async () => {
    reportBtn.disabled = true;
    try {
      await navigator.clipboard.writeText(await api.getPlaybackReport());
      showToast("Playback report copied", "ok");
    } catch (e) {
      showToast(`Could not copy the report: ${e}`, "error");
    } finally {
      reportBtn.disabled = false;
    }
  };

  // Hand the stream to mpv or VLC (P4-10): offered while playing, and after a failure the app
  // cannot play (another player may).
  const externalBtn = el("button", "btn-glass hidden", "Open in player");
  externalBtn.onclick = async () => {
    externalBtn.disabled = true;
    try {
      await handOffToExternal();
    } finally {
      externalBtn.disabled = false;
    }
  };

  // Untrusted certificate (P1-31): trust this provider only after a clear warning.
  const trustBtn = el("button", "btn-glass hidden", "Trust anyway…");
  trustBtn.title = "This provider's certificate is not trusted";
  let trustSourceId = "";
  trustBtn.onclick = () => {
    const sourceId = trustSourceId;
    if (!sourceId) return;
    const name = store.get().sources.find((s) => s.id === sourceId)?.name || "this provider";
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.setAttribute("role", "alertdialog");
    card.appendChild(el("h3", "panel-title", "This server's certificate is not trusted"));
    card.appendChild(
      el(
        "p",
        "panel-subtitle",
        `EchoStreamTV can't confirm that streams from ${name} really come from that server. ` +
          "If you trust it anyway, anyone on the network between you and the server could see or change what you watch from it. " +
          "Only do this for a provider you trust. You can undo it in Settings → Account & URLs → Edit.",
      ),
    );
    const row = el("div", "transport-controls");
    row.style.justifyContent = "flex-end";
    const cancel = el("button", "btn-primary", "Cancel");
    const trust = el("button", "btn-danger", `Trust ${name}`);
    const close = () => {
      backdrop.remove();
      store.popModal("trust-cert");
    };
    cancel.onclick = close;
    trust.onclick = async () => {
      trust.disabled = true;
      try {
        if (store.get().display.parentalLockSettings) {
          const ok = await promptParentalPin("Confirm Parental PIN to change provider security.", { scope: "settings" });
          if (!ok) {
            trust.disabled = false;
            return;
          }
        }
        await api.setSourceInsecureTls(sourceId, true);
        await store.reloadCatalogData();
        close();
        showToast(`Certificate checks are off for ${name}`, "warn");
        await api.retryPlayback();
      } catch (e) {
        showToast(`Could not trust ${name}: ${e}`, "error");
        trust.disabled = false;
      }
    };
    row.append(cancel, trust);
    card.appendChild(row);
    backdrop.appendChild(card);
    document.body.appendChild(backdrop);
    store.pushModal("trust-cert", close);
    window.setTimeout(() => cancel.focus(), 20);
  };

  const stopVodBtn = el("button", "btn-danger hidden", "⏹ Stop");
  stopVodBtn.onclick = () => onStopVod?.();

  const nextEpBtn = el("button", "btn-primary hidden", "⏭ Next Episode");
  nextEpBtn.onclick = () => {
    void vodContinuity.playNextEpisode().catch((err) => {
      showToast(`Failed to play next episode: ${err}`, "error");
    });
  };

  const rewBtn = el("button", "btn-glass", "↺ 10s");
  rewBtn.onclick = () => api.seekRelative(-10);

  const playBtn = el("button", "btn-primary", "⏯");
  playBtn.onclick = () => api.togglePause().catch((err) => showToast(String(err).replace(/^Invalid input: /, ""), "warn"));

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
  // P3-12: telemetry never moves the slider while the user holds or focuses it.
  let volDragging = false;
  volRange.addEventListener("pointerdown", () => {
    volDragging = true;
  });
  window.addEventListener("pointerup", () => {
    volDragging = false;
  });
  window.addEventListener("pointercancel", () => {
    volDragging = false;
  });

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

  controls.append(retryBtn, reportBtn, externalBtn, trustBtn, backToLiveBtn, stopVodBtn, nextEpBtn, rewBtn, playBtn, fwdBtn, muteBtn, volRange, tracksBtn, lastBtn, qgBtn);
  banner.append(infoCol, controls);

  let epgChannelId: string | null = null;
  let liveNowProg: EpgProgram | null = null;
  let liveNowStartMs = 0;
  let liveNowStopMs = 0;
  let liveNextProg: EpgProgram | null = null;
  let liveNextStartMs = 0;
  let epgFetchSeq = 0;

  const getChannelOffsetMs = (ch: ChannelItem): number => {
    const s = store.get();
    const globalOffsetMin = (s.display as { globalEpgOffsetMinutes?: number }).globalEpgOffsetMinutes ?? 0;
    const src = s.sources.find((x) => x.id === ch.sourceId);
    const sourceOffsetMin = src?.epgOffsetMinutes || 0;
    return (sourceOffsetMin + globalOffsetMin + (ch.tvgShiftMinutes || 0)) * 60_000;
  };

  let lastVodEpisodeKey = "";
  let cachedNextEpLabel: string | null = null;
  let nextEpSeq = 0;

  const syncVodButtons = () => {
    const session = vodContinuity.getActiveSession();
    const isVod = session !== null;
    stopVodBtn.classList.toggle("hidden", !isVod);
    if (isVod) {
      const key = formatKeyCode(store.get().keybindings.stopVod);
      stopVodBtn.textContent = `⏹ Stop (${key})`;
      stopVodBtn.title = `Stop VOD and return to details (Esc / ${key})`;
    }

    if (!session || session.kind !== "episode") {
      lastVodEpisodeKey = "";
      cachedNextEpLabel = null;
      nextEpBtn.classList.add("hidden");
      return;
    }

    if (session.itemKey === lastVodEpisodeKey) {
      if (cachedNextEpLabel) {
        nextEpBtn.textContent = cachedNextEpLabel;
        nextEpBtn.classList.remove("hidden");
      } else {
        nextEpBtn.classList.add("hidden");
      }
      return;
    }

    lastVodEpisodeKey = session.itemKey;
    cachedNextEpLabel = null;
    nextEpBtn.classList.add("hidden");
    const seq = ++nextEpSeq;
    void vodContinuity.getNextEpisodeInfo().then((info) => {
      if (seq !== nextEpSeq) return;
      const cur = vodContinuity.getActiveSession();
      if (!cur || cur.itemKey !== session.itemKey) return;
      if (info) {
        cachedNextEpLabel = `⏭ Next: S${info.season}E${info.episode.num}`;
        nextEpBtn.textContent = cachedNextEpLabel;
        nextEpBtn.classList.remove("hidden");
      } else {
        cachedNextEpLabel = null;
        nextEpBtn.classList.add("hidden");
      }
    });
  };

  vodContinuity.subscribe(() => {
    syncVodButtons();
  });

  // P3-12: telemetry arrives several times a second; the DOM is written only when a value changes.
  const setText = (node: HTMLElement, text: string) => {
    if (node.textContent !== text) node.textContent = text;
  };
  let lastFillScale = -1;
  let lastVolume = -1;

  const renderBanner = () => {
    syncVodButtons();
    const s = store.get();
    const t = s.telemetry;
    const nowMs = Date.now();

    setText(titleEl, t.title || "EchoStreamTV Ready");
    recBadge.classList.toggle("hidden", !t.isRecordingChannel);

    if (t.timeshiftActive && !t.isCatchup) {
      setText(timeshiftBadge, `⏸ Timeshift (-${formatDurationSec(t.timeshiftBehindLiveSec)})`);
      timeshiftBadge.classList.remove("hidden");
    } else {
      timeshiftBadge.classList.add("hidden");
    }

    if (t.isCatchup) {
      backToLiveBtn.classList.remove("hidden");
      backToLiveBtn.onclick = () => {
        if (t.catchupChannelId) onTuneChannel(t.catchupChannelId);
      };
    } else if (t.timeshiftActive) {
      backToLiveBtn.classList.remove("hidden");
      backToLiveBtn.onclick = () => {
        void api.timeshiftBackToLive();
      };
    } else {
      backToLiveBtn.classList.add("hidden");
    }

    retryBtn.classList.toggle("hidden", !(t.state === "error" && t.canRetry));
    reportBtn.classList.toggle("hidden", !(t.state === "error" || t.state === "reconnecting"));
    trustSourceId = t.state === "error" && t.problemKind === "certUntrusted" ? t.problemSourceId : "";
    trustBtn.classList.toggle("hidden", !trustSourceId);
    const extName = externalPlayerName();
    const handable =
      !!extName &&
      !t.timeshiftActive &&
      (t.state === "playing" || t.state === "paused" || t.state === "error" || t.state === "reconnecting");
    externalBtn.classList.toggle("hidden", !handable);
    if (handable) {
      setText(externalBtn, `⧉ Open in ${extName}`);
      externalBtn.title =
        t.state === "error" ? `This stream may still play in ${extName}` : `Continue in ${extName} from here`;
    }

    let pct = 0;
    if (t.errorMessage) {
      // The backend already appends the long hint to errorMessage (with_problem_hint), so only
      // add it here for messages that lack it, or it shows twice.
      const needsHint = t.problemHint && !t.errorMessage.includes(t.problemHint);
      setText(subEl, `${t.errorMessage}${needsHint ? " — " + t.problemHint : ""}`);
      pct = t.duration > 0 ? Math.min(100, (t.timePos / t.duration) * 100) : 0;
    } else if (t.isCatchup) {
      const totalDur =
        t.catchupStopMs > t.catchupStartMs
          ? (t.catchupStopMs - t.catchupStartMs) / 1000
          : Math.max(1, t.duration);
      setText(subEl, `↺ Catch-Up · ${formatDurationSec(t.catchupOffsetSec)} / ${formatDurationSec(totalDur)}`);
      pct = totalDur > 0 ? Math.max(0, Math.min(100, (t.catchupOffsetSec / totalDur) * 100)) : 0;
    } else if (t.timeshiftActive) {
      const buf = Math.max(0, t.timeshiftBufferedSec);
      const posInBuf = Math.max(0, buf - t.timeshiftBehindLiveSec);
      setText(subEl, `Timeshift · Buffered ${formatDurationSec(buf)} (${formatDurationSec(t.timeshiftBehindLiveSec)} behind live)`);
      pct = buf > 0 ? Math.max(0, Math.min(100, (posInBuf / buf) * 100)) : 0;
    } else if (t.duration > 0 && !liveNowProg && !liveNextProg) {
      // A live HLS channel reports its sliding window as a duration: with a programme known
      // it shows the programme, as any live channel does (found with P4-12).
      setText(subEl, `${formatDurationSec(t.timePos)} / ${formatDurationSec(t.duration)}`);
      pct = Math.min(100, (t.timePos / t.duration) * 100);
    } else if (t.state === "playing" || t.state === "paused") {
      if (liveNowProg) {
        setText(
          subEl,
          `${liveNowProg.title} (${formatTime(liveNowStartMs)}–${formatTime(liveNowStopMs)})${
            liveNextProg ? ` · Next: ${liveNextProg.title} (${formatTime(liveNextStartMs)})` : ""
          }`
        );
        const dur = Math.max(1, liveNowStopMs - liveNowStartMs);
        pct = Math.max(0, Math.min(100, ((nowMs - liveNowStartMs) / dur) * 100));
      } else if (liveNextProg) {
        setText(subEl, `Live Stream · Next: ${liveNextProg.title} (${formatTime(liveNextStartMs)})`);
      } else {
        setText(subEl, "Live Stream");
      }
    } else {
      setText(subEl, "D3D11 hardware acceleration & WASAPI audio");
    }

    // 0.1% steps: finer changes are not visible on a 5 px bar.
    const scale = Math.round(pct * 10) / 1000;
    if (scale !== lastFillScale) {
      lastFillScale = scale;
      fill.style.transform = `scaleX(${scale})`;
    }
    setText(playBtn, t.paused ? "▶" : "⏸");
    setText(muteBtn, t.muted ? "🔇" : "🔊");
    if (t.volume !== lastVolume && !volDragging && document.activeElement !== volRange) {
      lastVolume = t.volume;
      volRange.value = String(t.volume);
    }
  };

  const refreshLiveChannelEpg = async () => {
    const s = store.get();
    const chId = s.telemetry.channelId || s.currentChannelId;
    if (!chId) {
      liveNowProg = null;
      liveNextProg = null;
      epgChannelId = null;
      renderBanner();
      return;
    }
    const ch = store.getChannelById(chId);
    if (!ch) {
      liveNowProg = null;
      liveNextProg = null;
      renderBanner();
      return;
    }

    const seq = ++epgFetchSeq;
    const nowMs = Date.now();
    const offsetMs = getChannelOffsetMs(ch);
    const tvgIds = guideKeys(ch);

    let progs: EpgProgram[] = [];
    if (tvgIds.length > 0) {
      try {
        progs = await api.queryEpgWindow(
          tvgIds,
          nowMs - 3600_000,
          nowMs + 6 * 3600_000,
          Math.abs(offsetMs) + 60_000
        );
      } catch {
        progs = [];
      }
    }
    if (seq !== epgFetchSeq) return;
    // One guide channel's programmes: a guide channel matched by hand first (P4-12), then the
    // channel's own keys in order, as the guide views pick them.
    if (progs.length > 0) {
      const byKey = new Map<string, EpgProgram[]>();
      for (const p of progs) {
        const key = p.channelTvgId.trim().toLowerCase();
        byKey.set(key, [...(byKey.get(key) ?? []), p]);
      }
      progs = programsByKey(ch, byKey) ?? [];
    }

    if (progs.length === 0) {
      const src = s.sources.find((x) => x.id === ch.sourceId);
      if (src?.sourceType === "xtream") {
        // P3-13: through P3-08's queue (shared answers and limits with the guide views).
        const req = { channelId: ch.id, mode: "short" as const };
        const cached = cachedFallback(req);
        if (cached === undefined) {
          wantFallbacks("banner", [req]);
          return; // the answer arrives through onFallback("banner")
        }
        progs = cached;
      }
    }
    applyLivePrograms(ch, progs);
  };

  const applyLivePrograms = (ch: ChannelItem, progs: EpgProgram[]) => {
    const offsetMs = getChannelOffsetMs(ch);
    let foundNow: EpgProgram | null = null;
    let foundNowStart = 0;
    let foundNowStop = 0;
    let foundNext: EpgProgram | null = null;
    let foundNextStart = Number.MAX_SAFE_INTEGER;
    const tNow = Date.now();

    for (const p of progs) {
      const adjStart = p.startUtcMs + offsetMs;
      const adjStop = p.stopUtcMs + offsetMs;
      if (adjStart <= tNow && tNow < adjStop) {
        foundNow = p;
        foundNowStart = adjStart;
        foundNowStop = adjStop;
      } else if (adjStart >= tNow && adjStart < foundNextStart) {
        foundNext = p;
        foundNextStart = adjStart;
      }
    }

    epgChannelId = ch.id;
    liveNowProg = foundNow;
    liveNowStartMs = foundNowStart;
    liveNowStopMs = foundNowStop;
    liveNextProg = foundNext;
    liveNextStartMs = foundNext ? foundNextStart : 0;
    renderBanner();
  };

  onFallback("banner", (req, programs) => {
    const s = store.get();
    const chId = s.telemetry.channelId || s.currentChannelId;
    if (req.channelId !== chId || !liveEpgWanted(s)) return;
    const ch = store.getChannelById(chId);
    if (ch) applyLivePrograms(ch, programs ?? []);
  });

  // P3-13: the now/next line is only on screen during live playback, so it is only kept fresh
  // then: the 30 s poll runs while the live view plays a channel (not VOD, not catch-up), and
  // stops when playback stops or another view or VOD takes over.
  const liveEpgWanted = (s: AppStoreState) =>
    s.activeView === "live" &&
    !vodContinuity.isActive() &&
    !s.telemetry.isCatchup &&
    (s.telemetry.state === "playing" || s.telemetry.state === "paused");
  let epgPoll: number | null = null;
  const syncLiveEpg = (s: AppStoreState, channelChanged: boolean) => {
    if (liveEpgWanted(s)) {
      const starting = epgPoll === null;
      if (starting) epgPoll = window.setInterval(() => void refreshLiveChannelEpg(), 30_000);
      if (starting || channelChanged) void refreshLiveChannelEpg();
    } else if (epgPoll !== null) {
      window.clearInterval(epgPoll);
      epgPoll = null;
      epgFetchSeq++; // drop an answer still on its way
      wantFallbacks("banner", []);
    }
  };

  store.subscribe((s) => {
    const chId = s.telemetry.channelId || s.currentChannelId;
    const channelChanged = chId !== epgChannelId;
    if (channelChanged) {
      epgChannelId = chId;
      liveNowProg = null;
      liveNextProg = null;
    }
    syncLiveEpg(s, channelChanged);
    renderBanner();
  }, ["telemetry", "prevChannelId", "currentChannelId", "display", "activeView"]);
  vodContinuity.subscribe(() => syncLiveEpg(store.get(), false));
  // A guide import or a match change: the live channel's now and next again (P4-12).
  onExternalPlayersChanged(() => renderBanner());
  onGuideChanged(() => {
    if (liveEpgWanted(store.get())) void refreshLiveChannelEpg();
  });

  return banner;
}

function openTrackPickerModal(): void {
  const telemetry = store.get().telemetry;
  const tracks = telemetry.tracks;
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  const closeModal = () => {
    backdrop.remove();
    store.popModal("tracks");
  };

  const header = el("div", "panel-header");
  header.append(el("h3", "panel-title", "Audio & Subtitle Tracks"));
  const close = el("button", "btn-glass", "✕ Close");
  close.onclick = closeModal;
  header.appendChild(close);
  card.appendChild(header);

  if (telemetry.streamInfoLines.length) {
    const infoBox = el("div", "setting-card");
    infoBox.appendChild(el("strong", undefined, "Stream Info"));
    for (const line of telemetry.streamInfoLines) {
      infoBox.appendChild(el("div", "ch-sub", line));
    }
    card.appendChild(infoBox);
  }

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
      const langName = formatLanguageName(tr.lang);
      const displayName = tr.title || langName || `Track ${tr.id}`;
      const codecPart = tr.codec ? ` (${tr.codec.toUpperCase()})` : "";
      const label = `[${tr.kind.toUpperCase()}] ${displayName}${codecPart}`;
      const btn = el("button", tr.selected ? "btn-primary" : "btn-glass", label);
      btn.onclick = async () => {
        await api.selectTrack(tr.kind, tr.id);
        clear(card);
        closeModal();
      };
      card.appendChild(btn);
    }
  }

  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) closeModal();
  };
  store.pushModal("tracks", closeModal);
  document.body.appendChild(backdrop);
}
