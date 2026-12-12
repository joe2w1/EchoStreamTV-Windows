import { api } from "../api/tauri";
import { store } from "../state/store";
import type { EditSessionInfo, ParsedEditBatch } from "../types";
import { appendTrustedSvg, clear, el, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

export function openRemoteEditModal(onApplied: () => void): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  let session: EditSessionInfo | null = null;
  let pollTimer: number | null = null;
  let lastSeenN = 0;
  let currentRev = 1;
  let closed = false;
  const pendingQueue: ParsedEditBatch[] = [];
  const seenNs = new Set<number>();
  let activeBatch: ParsedEditBatch | null = null;

  const close = async () => {
    if (closed) return;
    closed = true;
    if (pollTimer !== null) window.clearInterval(pollTimer);
    if (session) {
      try {
        await api.endRemoteEditSession(session.baseUrl, session.sessionId, session.tvToken);
      } catch {
        // ignore
      }
    }
    backdrop.remove();
    store.popModal("remote-edit");
  };

  const header = el("div", "panel-header");
  header.append(el("h3", "panel-title", "📱 Edit from Phone or Computer"));
  const closeBtn = el("button", "btn-glass", "✕ End Session");
  closeBtn.onclick = close;
  header.appendChild(closeBtn);

  const statusEl = el("p", "panel-subtitle", "Opening encrypted Cloudflare Relay edit session...");
  const codeEl = el("div");
  codeEl.style.fontSize = "22px";
  codeEl.style.fontWeight = "800";
  codeEl.style.letterSpacing = "2px";
  codeEl.style.color = "var(--accent-cyan)";
  codeEl.style.textAlign = "center";

  const qrBox = el("div");
  qrBox.style.width = "200px";
  qrBox.style.height = "200px";
  qrBox.style.margin = "6px auto";
  qrBox.style.background = "#f8fafc";
  qrBox.style.borderRadius = "12px";
  qrBox.style.padding = "6px";

  const pendingBox = el("div");
  pendingBox.style.display = "flex";
  pendingBox.style.flexDirection = "column";
  pendingBox.style.gap = "8px";

  card.append(header, statusEl, codeEl, qrBox, pendingBox);
  backdrop.appendChild(card);
  store.pushModal("remote-edit", () => void close());
  document.body.appendChild(backdrop);

  const renderPendingQueue = () => {
    if (closed) return;
    if (!activeBatch && pendingQueue.length > 0) {
      activeBatch = pendingQueue.shift() ?? null;
    }
    clear(pendingBox);
    if (!activeBatch) return;

    const batch = activeBatch;
    const cardAlert = el("div", "setting-card");
    const titleRow = el("div");
    titleRow.style.display = "flex";
    titleRow.style.alignItems = "center";
    titleRow.style.justifyContent = "space-between";
    titleRow.style.gap = "8px";
    titleRow.appendChild(el("strong", undefined, "Incoming Changes:"));
    if (pendingQueue.length > 0) {
      const badge = el("span", "badge", `+${pendingQueue.length} more queued`);
      titleRow.appendChild(badge);
    }
    cardAlert.appendChild(titleRow);
    cardAlert.appendChild(el("p", "panel-subtitle", batch.summary));

    const btnRow = el("div", "transport-controls");
    const discardBtn = el("button", "btn-danger", "Discard") as HTMLButtonElement;
    const applyBtn = el("button", "btn-primary", "Apply Changes") as HTMLButtonElement;

    const setBusy = (busy: boolean) => {
      discardBtn.disabled = busy;
      applyBtn.disabled = busy;
    };

    discardBtn.onclick = async () => {
      if (!session) return;
      setBusy(true);
      try {
        await api.ackRemoteEditChange(
          session.baseUrl,
          session.sessionId,
          session.tvToken,
          batch.n,
          "discarded"
        );
      } catch {
        // ignore ack failure on discard
      }
      activeBatch = null;
      renderPendingQueue();
      showToast("Remote changes discarded", "info");
    };

    applyBtn.onclick = async () => {
      if (!session) return;
      setBusy(true);
      try {
        if (batch.needsPin || store.get().display.parentalLockSettings) {
          const ok = await promptParentalPin(
            "Confirm Parental PIN to apply remote changes.",
            { scope: "remote_edit" }
          );
          if (!ok) {
            setBusy(false);
            return;
          }
        }
        const count = await api.applyRemoteEditBatch(batch.validOps);
        currentRev += 1;
        await api.uploadRemoteEditSnapshot(
          session.baseUrl,
          session.sessionId,
          session.key,
          session.tvToken,
          currentRev
        );
        await api.ackRemoteEditChange(
          session.baseUrl,
          session.sessionId,
          session.tvToken,
          batch.n,
          "applied"
        );
        await store.reloadCatalogData();
        onApplied();
        activeBatch = null;
        renderPendingQueue();
        showToast(`Applied ${count} remote edit(s)`, "ok");
      } catch (err) {
        setBusy(false);
        showToast(`Failed to apply remote changes: ${err}`, "error");
      }
    };

    btnRow.append(discardBtn, applyBtn);
    cardAlert.appendChild(btnRow);
    pendingBox.appendChild(cardAlert);
    window.setTimeout(() => discardBtn.focus(), 20);
  };

  const start = async () => {
    try {
      session = await api.startRemoteEditSession();
      if (closed) return;
      currentRev = session.rev || 1;
      codeEl.textContent = session.formattedCode;
      appendTrustedSvg(qrBox, session.qrSvg);
      statusEl.textContent = "Scan QR or open echostream-relay/e and enter this code. Waiting for changes...";

      pollTimer = window.setInterval(async () => {
        if (!session || closed) return;
        try {
          const batches = await api.pollRemoteEditChanges(
            session.baseUrl,
            session.sessionId,
            session.key,
            session.tvToken,
            lastSeenN
          );
          if (!batches.length || closed) return;

          for (const b of batches) {
            lastSeenN = Math.max(lastSeenN, b.n);
            if (seenNs.has(b.n)) continue;
            seenNs.add(b.n);

            if (!b.validOps.length) {
              try {
                await api.ackRemoteEditChange(
                  session.baseUrl,
                  session.sessionId,
                  session.tvToken,
                  b.n,
                  "discarded"
                );
              } catch {
                // ignore
              }
              continue;
            }
            pendingQueue.push(b);
          }

          renderPendingQueue();
        } catch {
          // transient poll failure
        }
      }, 3000);
    } catch (err) {
      statusEl.textContent = `Failed to start remote edit session: ${err}`;
    }
  };

  void start();
}
