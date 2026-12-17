import { api } from "../api/tauri";
import { store } from "./store";
import type { VodEpisode, VodResumeEntry, VodSeriesDetail, VodTitle } from "../types";
import { clear, el, showToast } from "../utils/dom";

export const MIN_RESUME_SEC = 10;
export const FINISHED_FRACTION = 0.95;
export const FINISHED_TAIL_SEC = 120;
export const SAVE_INTERVAL_MS = 10_000;

export function isVodFinished(positionSec: number, durationSec: number): boolean {
  return (
    durationSec > 0 &&
    (positionSec >= durationSec * FINISHED_FRACTION || durationSec - positionSec <= FINISHED_TAIL_SEC)
  );
}

export function findNextEpisode(
  detail: VodSeriesDetail,
  currentSeason: number,
  currentEpNum: number,
  currentEpId: string,
): { season: number; episode: VodEpisode } | null {
  const ordered: { season: number; episode: VodEpisode }[] = [];
  for (const s of detail.seasons) {
    for (const ep of s.episodes) {
      ordered.push({ season: s.season, episode: ep });
    }
  }
  ordered.sort((a, b) => a.season - b.season || a.episode.num - b.episode.num);

  let idx = ordered.findIndex((item) => item.episode.id === currentEpId);
  if (idx < 0) {
    idx = ordered.findIndex(
      (item) => item.season === currentSeason && item.episode.num === currentEpNum,
    );
  }
  if (idx < 0) return null;
  return ordered[idx + 1] ?? null;
}

interface MovieSession {
  kind: "movie";
  itemKey: string;
  sourceId: string;
  streamId: string;
  ext: string;
  title: string;
  subtitle: string;
  posterUrl: string;
  initialResumeSec: number;
  maxSeenPosSec: number;
  lastDurationSec: number;
  hasPlayed: boolean;
}

interface EpisodeSession {
  kind: "episode";
  itemKey: string;
  sourceId: string;
  seriesId: string;
  seriesTitle: string;
  season: number;
  episode: VodEpisode;
  seriesDetail?: VodSeriesDetail;
  streamId: string;
  ext: string;
  title: string;
  subtitle: string;
  posterUrl: string;
  initialResumeSec: number;
  maxSeenPosSec: number;
  lastDurationSec: number;
  hasPlayed: boolean;
}

type VodSession = MovieSession | EpisodeSession;

class VodContinuityManager {
  private session: VodSession | null = null;
  private saveTimer: number | null = null;
  private upNextTimer: number | null = null;
  private upNextBanner: HTMLElement | null = null;
  private unsubTelemetry: (() => void) | null = null;
  private handlingEnd = false;
  private listeners = new Set<() => void>();

  subscribe(fn: () => void): () => void {
    this.listeners.add(fn);
    return () => this.listeners.delete(fn);
  }

  private notify(): void {
    for (const fn of this.listeners) {
      fn();
    }
  }

  isActive(): boolean {
    return this.session !== null;
  }

  getActiveSession(): VodSession | null {
    return this.session;
  }

  init(overlayHost: HTMLElement): void {
    if (this.unsubTelemetry) {
      this.unsubTelemetry();
      this.unsubTelemetry = null;
    }
    if (this.upNextBanner) {
      this.upNextBanner.remove();
      this.upNextBanner = null;
    }

    const banner = el("div", "vod-upnext-banner hidden");
    overlayHost.appendChild(banner);
    this.upNextBanner = banner;

    this.unsubTelemetry = store.subscribe((s) => {
      const active = this.session;
      if (!active) return;

      const t = s.telemetry;
      if (t.state === "playing" || t.state === "paused") {
        active.hasPlayed = true;
        if (t.timePos > active.maxSeenPosSec) {
          active.maxSeenPosSec = t.timePos;
        }
        if (t.duration > 0) {
          active.lastDurationSec = t.duration;
        }
        return;
      }

      if (t.state === "ended" && !this.handlingEnd) {
        this.handlingEnd = true;
        void this.handlePlaybackEnded(active, t.timePos, t.duration).finally(() => {
          this.handlingEnd = false;
        });
        return;
      }

      if (active.hasPlayed && (t.state === "idle" || t.state === "error")) {
        void this.flushAndClear();
      }
    }, ["telemetry"]);
  }

  startMovie(params: {
    sourceId: string;
    vodId: string;
    title: string;
    ext: string;
    posterUrl: string;
    resumeSec?: number;
  }): void {
    this.cancelUpNext();
    this.stopSaveTimer();
    this.session = {
      kind: "movie",
      itemKey: `movie:${params.sourceId}:${params.vodId}`,
      sourceId: params.sourceId,
      streamId: params.vodId,
      ext: params.ext || "mp4",
      title: params.title,
      subtitle: "",
      posterUrl: params.posterUrl,
      initialResumeSec: params.resumeSec ?? 0,
      maxSeenPosSec: 0,
      lastDurationSec: 0,
      hasPlayed: false,
    };
    this.startSaveTimer();
    this.notify();
  }

  /**
   * P4-21: the movie playing now comes from another source's copy (its preferred one, or a
   * fallback): its progress is saved under that copy from here on.
   */
  switchMovieSource(sourceId: string, vodId: string): void {
    const s = this.session;
    if (!s || s.kind !== "movie" || (s.sourceId === sourceId && s.streamId === vodId)) return;
    s.sourceId = sourceId;
    s.streamId = vodId;
    s.itemKey = `movie:${sourceId}:${vodId}`;
    this.notify();
  }

  /** The active session's item key, for a check that a switch took (P4-21). */
  activeItemKey(): string | null {
    return this.session?.itemKey ?? null;
  }

  startEpisode(params: {
    sourceId: string;
    seriesId: string;
    seriesTitle: string;
    season: number;
    episode: VodEpisode;
    seriesDetail?: VodSeriesDetail;
    posterUrl: string;
    resumeSec?: number;
  }): void {
    this.cancelUpNext();
    this.stopSaveTimer();
    this.session = {
      kind: "episode",
      itemKey: `episode:${params.sourceId}:${params.episode.id}`,
      sourceId: params.sourceId,
      seriesId: params.seriesId,
      seriesTitle: params.seriesTitle,
      season: params.season,
      episode: params.episode,
      seriesDetail: params.seriesDetail,
      streamId: params.episode.id,
      ext: params.episode.ext || "mp4",
      title: `${params.seriesTitle} S${params.season}E${params.episode.num} · ${params.episode.title}`,
      subtitle: `S${params.season}E${params.episode.num} · ${params.episode.title}`,
      posterUrl: params.posterUrl,
      initialResumeSec: params.resumeSec ?? 0,
      maxSeenPosSec: 0,
      lastDurationSec: params.episode.durationSecs || 0,
      hasPlayed: false,
    };
    this.startSaveTimer();
    this.notify();
  }

  /**
   * The active title's resume entry at its current position, for a handoff to an external
   * player (P4-10). Ends the session here: from now on the backend keeps the entry up to date
   * from the external player's position.
   */
  handoffEntry(): VodResumeEntry | null {
    this.cancelUpNext();
    this.stopSaveTimer();
    const active = this.session;
    this.session = null;
    this.notify();
    if (!active) return null;
    const t = store.get().telemetry;
    const pos = t.timePos >= 1 ? t.timePos : Math.max(active.maxSeenPosSec, active.initialResumeSec);
    const dur = t.duration > 0 ? t.duration : active.lastDurationSec;
    return this.buildEntry(active, pos, dur, false);
  }

  async flushAndClear(): Promise<void> {
    this.cancelUpNext();
    this.stopSaveTimer();

    const active = this.session;
    this.session = null;
    this.notify();
    if (!active) return;

    const t = store.get().telemetry;
    const pos = t.timePos >= MIN_RESUME_SEC ? t.timePos : active.maxSeenPosSec;
    const dur = t.duration > 0 ? t.duration : active.lastDurationSec;

    if (this.shouldSkipEarlyDrop(active, pos)) return;
    if (pos < MIN_RESUME_SEC) return;

    const finished = dur > 0 ? isVodFinished(pos, dur) : false;
    await this.persistSession(active, pos, dur, finished);
  }

  async getNextEpisodeInfo(): Promise<{
    season: number;
    episode: VodEpisode;
    detail: VodSeriesDetail;
  } | null> {
    const active = this.session;
    if (!active || active.kind !== "episode") return null;

    let detail = active.seriesDetail;
    if (!detail && active.seriesId) {
      try {
        detail = await api.fetchSeriesDetail(active.sourceId, active.seriesId);
        if (this.session === active) {
          active.seriesDetail = detail;
        }
      } catch {
        return null;
      }
    }
    if (!detail) return null;

    const next = findNextEpisode(
      detail,
      active.season,
      active.episode.num,
      active.episode.id,
    );
    if (!next) return null;
    return { season: next.season, episode: next.episode, detail };
  }

  async playNextEpisode(): Promise<boolean> {
    const active = this.session;
    if (!active || active.kind !== "episode") return false;
    const nextInfo = await this.getNextEpisodeInfo();
    if (!nextInfo) return false;

    const { season: nextSeason, episode: nextEp, detail } = nextInfo;
    await this.flushAndClear();
    const title = `${active.seriesTitle} S${nextSeason}E${nextEp.num} · ${nextEp.title}`;
    const ext = nextEp.ext || "mp4";
    this.startEpisode({
      sourceId: active.sourceId,
      seriesId: active.seriesId,
      seriesTitle: active.seriesTitle,
      season: nextSeason,
      episode: nextEp,
      seriesDetail: detail,
      posterUrl: active.posterUrl,
      resumeSec: 0,
    });
    await api.playVodEpisode(active.sourceId, nextEp.id, title, ext, 0, active.seriesId || undefined);
    return true;
  }

  async stopAndReturnToDetail(): Promise<{ sourceId: string; item: VodTitle } | null> {
    const active = this.session;
    let detailTarget: { sourceId: string; item: VodTitle } | null = null;
    if (active) {
      if (active.kind === "movie") {
        detailTarget = {
          sourceId: active.sourceId,
          item: {
            id: active.streamId,
            name: active.title,
            poster: active.posterUrl,
            rating: "",
            year: "",
            ext: active.ext || "mp4",
            plot: "",
            isSeries: false,
          },
        };
      } else {
        detailTarget = {
          sourceId: active.sourceId,
          item: {
            id: active.seriesId,
            name: active.seriesTitle,
            poster: active.posterUrl,
            rating: "",
            year: "",
            ext: active.ext || "mp4",
            plot: "",
            isSeries: true,
          },
        };
      }
    }
    await this.flushAndClear();
    await api.stopPlayback();
    return detailTarget;
  }

  private startSaveTimer(): void {
    this.stopSaveTimer();
    this.saveTimer = window.setInterval(() => {
      const active = this.session;
      if (!active) return;
      const t = store.get().telemetry;
      if ((t.state === "playing" || t.state === "paused") && t.timePos >= MIN_RESUME_SEC) {
        if (t.timePos > active.maxSeenPosSec) {
          active.maxSeenPosSec = t.timePos;
        }
        const dur = t.duration > 0 ? t.duration : active.lastDurationSec;
        if (t.duration > 0) {
          active.lastDurationSec = t.duration;
        }
        const finished = dur > 0 ? isVodFinished(t.timePos, dur) : false;
        void this.persistSession(active, t.timePos, dur, finished);
      }
    }, SAVE_INTERVAL_MS);
  }

  private stopSaveTimer(): void {
    if (this.saveTimer !== null) {
      window.clearInterval(this.saveTimer);
      this.saveTimer = null;
    }
  }

  private shouldSkipEarlyDrop(active: VodSession, pos: number): boolean {
    return pos < MIN_RESUME_SEC && active.initialResumeSec >= MIN_RESUME_SEC;
  }

  private async handlePlaybackEnded(
    active: VodSession,
    telemetryPos: number,
    telemetryDur: number,
  ): Promise<void> {
    // Only handle if this session is still the active one
    if (this.session !== active) return;

    this.stopSaveTimer();
    this.session = null;
    this.notify();

    const pos = telemetryPos >= MIN_RESUME_SEC ? telemetryPos : active.maxSeenPosSec;
    const dur = telemetryDur > 0 ? telemetryDur : active.lastDurationSec;

    if (this.shouldSkipEarlyDrop(active, pos)) {
      return;
    }

    const finished =
      dur > 0 ? isVodFinished(pos, dur) : pos >= MIN_RESUME_SEC;

    if (pos >= MIN_RESUME_SEC || finished) {
      await this.persistSession(active, pos, dur, finished);
    }

    if (finished && active.kind === "episode") {
      await this.triggerUpNext(active);
    }
  }

  private async persistSession(
    active: VodSession,
    positionSec: number,
    durationSec: number,
    finished: boolean,
  ): Promise<void> {
    try {
      await api.saveVodResume(this.buildEntry(active, positionSec, durationSec, finished));
    } catch {
      // ignore background save errors
    }
  }

  private buildEntry(
    active: VodSession,
    positionSec: number,
    durationSec: number,
    finished: boolean,
  ): VodResumeEntry {
    return {
      itemKey: active.itemKey,
      sourceId: active.sourceId,
      kind: active.kind,
      streamId: active.streamId,
      ext: active.ext,
      title: active.kind === "episode" ? active.seriesTitle : active.title,
      subtitle: active.subtitle,
      posterUrl: active.posterUrl,
      positionSec,
      durationSec,
      finished,
      seriesId: active.kind === "episode" ? active.seriesId : "",
      season: active.kind === "episode" ? active.season : 0,
      episode: active.kind === "episode" ? active.episode.num : 0,
      updatedAtMs: Date.now(),
    };
  }

  private async triggerUpNext(active: EpisodeSession): Promise<void> {
    let detail = active.seriesDetail;
    if (!detail && active.seriesId) {
      try {
        detail = await api.fetchSeriesDetail(active.sourceId, active.seriesId);
      } catch {
        return;
      }
    }
    if (!detail) return;

    const next = findNextEpisode(
      detail,
      active.season,
      active.episode.num,
      active.episode.id,
    );
    if (!next || !this.upNextBanner) return;

    this.showUpNextBanner(active, detail, next.season, next.episode);
  }

  private showUpNextBanner(
    active: EpisodeSession,
    detail: VodSeriesDetail,
    nextSeason: number,
    nextEp: VodEpisode,
  ): void {
    const banner = this.upNextBanner;
    if (!banner) return;

    this.cancelUpNext();
    let remaining = 5;

    const label = el(
      "div",
      "ch-name",
      `Up Next in ${remaining}s: S${nextSeason}E${nextEp.num} · ${nextEp.title}`,
    );
    const sub = el("div", "ch-sub", active.seriesTitle);
    const btnRow = el("div", "transport-controls");
    const playNowBtn = el("button", "btn-primary", "▶ Play Now");
    const cancelBtn = el("button", "btn-glass", "✕ Cancel");

    const playNext = async () => {
      this.cancelUpNext();
      const title = `${active.seriesTitle} S${nextSeason}E${nextEp.num} · ${nextEp.title}`;
      const ext = nextEp.ext || "mp4";
      try {
        this.startEpisode({
          sourceId: active.sourceId,
          seriesId: active.seriesId,
          seriesTitle: active.seriesTitle,
          season: nextSeason,
          episode: nextEp,
          seriesDetail: detail,
          posterUrl: active.posterUrl,
          resumeSec: 0,
        });
        await api.playVodEpisode(active.sourceId, nextEp.id, title, ext, 0, active.seriesId || undefined);
      } catch (err) {
        showToast(`Failed to play next episode: ${err}`, "error");
      }
    };

    playNowBtn.onclick = () => void playNext();
    cancelBtn.onclick = () => this.cancelUpNext();

    clear(banner);
    btnRow.append(playNowBtn, cancelBtn);
    banner.append(label, sub, btnRow);
    banner.classList.remove("hidden");

    this.upNextTimer = window.setInterval(() => {
      remaining -= 1;
      if (remaining <= 0) {
        void playNext();
      } else {
        label.textContent = `Up Next in ${remaining}s: S${nextSeason}E${nextEp.num} · ${nextEp.title}`;
      }
    }, 1000);
  }

  private cancelUpNext(): void {
    if (this.upNextTimer !== null) {
      window.clearInterval(this.upNextTimer);
      this.upNextTimer = null;
    }
    if (this.upNextBanner) {
      this.upNextBanner.classList.add("hidden");
      clear(this.upNextBanner);
    }
  }
}

export const vodContinuity = new VodContinuityManager();
