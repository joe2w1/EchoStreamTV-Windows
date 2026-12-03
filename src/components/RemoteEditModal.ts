import { api } from "../api/tauri";
import { store } from "../state/store";
import type { EditSessionInfo } from "../types";
import { appendTrustedSvg, clear, el, showToast } from "../utils/dom";
import { promptParentalPin } from "./PinModal";

export function openRemoteEditModal(onApplied: () => void): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  let session: EditSessionInfo | null = null;
  let pollTimer: number | null = null;
  let lastSeenN = 0;

  const close = async () => {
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
  store.pushModal("remote-edit");
  document.body.appendChild(backdrop);

  const start = async () => {
    try {
      session = await api.startRemoteEditSession();
      codeEl.textContent = session.formattedCode;
      appendTrustedSvg(qrBox, session.qrSvg);
      statusEl.textContent = "Scan QR or open echostream-relay/e and enter this code. Waiting for changes...";

      pollTimer = window.setInterval(async () => {
        if (!session) return;
        try {
          const batches = await api.pollRemoteEditChanges(
            session.baseUrl,
            session.sessionId,
            session.key,
            session.tvToken,
            lastSeenN
          );
          if (!batches.length) return;
          const batch = batches[0];
          lastSeenN = Math.max(lastSeenN, batch.n);
          clear(pendingBox);

          if (!batch.validOps.length) {
            await api.ackRemoteEditChange(
              session.baseUrl,
              session.sessionId,
              session.tvToken,
              batch.n,
              "discarded"
            );
            return;
          }

          const cardAlert = el("div", "setting-card");
          cardAlert.appendChild(el("strong", undefined, "Incoming Changes:"));
          cardAlert.appendChild(el("p", "panel-subtitle", batch.summary));
          const btnRow = el("div", "transport-controls");
          const discardBtn = el("button", "btn-danger", "Discard");
          const applyBtn = el("button", "btn-primary", "Apply Changes");

          discardBtn.onclick = async () => {
            if (!session) return;
            await api.ackRemoteEditChange(
              session.baseUrl,
              session.sessionId,
              session.tvToken,
              batch.n,
              "discarded"
            );
            clear(pendingBox);
            showToast("Remote changes discarded", "info");
          };

          applyBtn.onclick = async () => {
            if (!session) return;
            if (batch.needsPin) {
              const ok = await promptParentalPin("Remote edits touch locked channels or sources.");
              if (!ok) return;
            }
            const count = await api.applyRemoteEditBatch(batch.validOps);
            await api.ackRemoteEditChange(
              session.baseUrl,
              session.sessionId,
              session.tvToken,
              batch.n,
              "applied"
            );
            await store.reloadCatalogData();
            onApplied();
            clear(pendingBox);
            showToast(`Applied ${count} remote edit(s)`, "ok");
          };

          btnRow.append(discardBtn, applyBtn);
          cardAlert.appendChild(btnRow);
          pendingBox.appendChild(cardAlert);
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
