import { api } from "../api/tauri";
import { store } from "../state/store";
import type { IncomingPairingAccount, PairingSessionInfo, SourceSummary } from "../types";
import { expiryDateText, expiryNoticeTitle } from "../utils/accountExpiry";
import { appendTrustedSvg, clear, el, showToast } from "../utils/dom";

export type AccountModalMode = "xtream" | "m3u" | "qr";

export function openAddAccountModal(initialMode: AccountModalMode = "xtream", onDone?: () => void): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  let mode: AccountModalMode = initialMode;
  let pollTimer: number | null = null;
  let session: PairingSessionInfo | null = null;
  // P3-16: bumped by close, a tab switch and New QR Code. A pairing start or poll that finishes
  // after the bump belongs to a screen that is gone: it cancels its session and stops.
  let pairingGen = 0;

  // Stop polling and drop the Rust-side pairing session the UI no longer polls.
  const stopPairing = () => {
    pairingGen++;
    if (pollTimer !== null) window.clearInterval(pollTimer);
    pollTimer = null;
    if (session) void api.cancelRelayPairing(session.handle).catch(() => {});
    session = null;
  };

  const close = () => {
    stopPairing();
    backdrop.remove();
    store.popModal("account");
  };

  const header = el("div", "panel-header");
  header.append(el("h3", "panel-title", "Add Streaming Account"));
  const closeBtn = el("button", "btn-glass", "✕ Close");
  closeBtn.onclick = close;
  header.appendChild(closeBtn);

  const tabs = el("div", "chip-row");
  const body = el("div");
  body.style.display = "flex";
  body.style.flexDirection = "column";
  body.style.gap = "10px";

  const renderMode = () => {
    stopPairing();
    clear(tabs);
    clear(body);

    const defs: [AccountModalMode, string][] = [
      ["xtream", "Xtream Codes"],
      ["m3u", "M3U + XMLTV"],
      ["qr", "Phone QR Link"],
    ];
    for (const [m, label] of defs) {
      const b = el("button", mode === m ? "chip active" : "chip", label);
      b.onclick = () => {
        mode = m;
        renderMode();
      };
      tabs.appendChild(b);
    }

    if (mode === "xtream") {
      const nameIn = el("input", "input-field") as HTMLInputElement;
      nameIn.placeholder = "Account Name (optional, e.g. Living Room IPTV)";
      const srvIn = el("input", "input-field") as HTMLInputElement;
      srvIn.placeholder = "Server URL (http://provider.example:8080)";
      const usrIn = el("input", "input-field") as HTMLInputElement;
      usrIn.placeholder = "Username";
      const pwdIn = el("input", "input-field") as HTMLInputElement;
      pwdIn.type = "password";
      pwdIn.placeholder = "Password";

      const status = el("p", "panel-subtitle");
      const actions = el("div", "transport-controls");
      const testBtn = el("button", "btn-glass", "Test Connection");
      const saveBtn = el("button", "btn-primary", "Save & Sync");

      testBtn.onclick = async () => {
        status.textContent = "Testing connection...";
        const res = await api.testXtreamConnection(srvIn.value, usrIn.value, pwdIn.value);
        status.textContent = res.summary;
      };

      saveBtn.onclick = async () => {
        saveBtn.disabled = true;
        status.textContent = "Saving securely to Windows Credential Manager...";
        try {
          const src = await api.addXtreamSource(
            nameIn.value,
            srvIn.value,
            usrIn.value,
            pwdIn.value,
            store.get().sources.length === 0
          );
          await store.reloadCatalogData();
          if (src.channelCount === 0 && src.vodCount === 0) {
            showToast("Xtream saved, but 0 items synced. Use ↻ Refresh in Settings to retry.", "warn");
          } else {
            showToast(`Xtream added: ${src.channelCount} live, ${src.vodCount} VOD synced`, "ok");
          }
          close();
          onDone?.();
        } catch (err) {
          status.textContent = String(err);
          saveBtn.disabled = false;
        }
      };

      actions.append(testBtn, saveBtn);
      body.append(nameIn, srvIn, usrIn, pwdIn, status, actions);
    } else if (mode === "m3u") {
      const nameIn = el("input", "input-field") as HTMLInputElement;
      nameIn.placeholder = "Playlist Name (optional)";
      const m3uIn = el("input", "input-field") as HTMLInputElement;
      m3uIn.placeholder = "M3U Playlist URL (http://... or https://...)";
      const epgIn = el("input", "input-field") as HTMLInputElement;
      epgIn.placeholder = "XMLTV EPG URL (optional)";
      const status = el("p", "panel-subtitle");
      const saveBtn = el("button", "btn-primary", "Add M3U Playlist");

      saveBtn.onclick = async () => {
        saveBtn.disabled = true;
        status.textContent = "Downloading and encrypting playlist...";
        try {
          const src = await api.addM3uSource(
            nameIn.value,
            m3uIn.value,
            epgIn.value,
            store.get().sources.length === 0
          );
          await store.reloadCatalogData();
          if (src.channelCount === 0 && src.vodCount === 0) {
            showToast("M3U saved, but 0 channels synced. Use ↻ Refresh in Settings to retry.", "warn");
          } else {
            showToast(`M3U added: ${src.channelCount} live, ${src.vodCount} VOD synced`, "ok");
          }
          close();
          onDone?.();
        } catch (err) {
          status.textContent = String(err);
          saveBtn.disabled = false;
        }
      };
      body.append(nameIn, m3uIn, epgIn, status, saveBtn);
    } else {
      const status = el("p", "panel-subtitle", "Connecting to Cloudflare E2EE Pairing Relay...");
      const qrBox = el("div");
      qrBox.style.width = "210px";
      qrBox.style.height = "210px";
      qrBox.style.margin = "8px auto";
      qrBox.style.borderRadius = "12px";
      qrBox.style.overflow = "hidden";
      qrBox.style.background = "#f8fafc";
      qrBox.style.padding = "6px";

      const linkHint = el("p", "panel-subtitle");
      linkHint.style.wordBreak = "break-all";

      const linkRow = el("div", "transport-controls");
      linkRow.style.justifyContent = "center";
      linkRow.style.flexWrap = "wrap";
      const linkBtn = el("a", "btn-glass", "Open Pairing Link") as HTMLAnchorElement;
      linkBtn.target = "_blank";
      linkBtn.rel = "noopener noreferrer";
      linkBtn.style.textDecoration = "none";
      linkBtn.classList.add("hidden");

      const copyLinkBtn = el("button", "btn-glass", "📋 Copy Link");
      copyLinkBtn.classList.add("hidden");

      const refreshBtn = el("button", "btn-glass", "↻ New QR Code") as HTMLButtonElement;

      const startQr = async () => {
        stopPairing();
        const gen = pairingGen;
        refreshBtn.disabled = true;
        clear(qrBox);
        linkBtn.classList.add("hidden");
        copyLinkBtn.classList.add("hidden");
        status.textContent = "Generating encrypted pairing session...";
        try {
          const started = await api.startRelayPairing();
          if (gen !== pairingGen) {
            // Closed or replaced while the session was being created.
            void api.cancelRelayPairing(started.handle).catch(() => {});
            return;
          }
          session = started;
          appendTrustedSvg(qrBox, session.qrSvg);
          linkHint.textContent = session.linkUrl;
          linkBtn.href = session.linkUrl;
          linkBtn.classList.remove("hidden");
          copyLinkBtn.classList.remove("hidden");
          copyLinkBtn.onclick = async () => {
            if (!session) return;
            try {
              await navigator.clipboard.writeText(session.linkUrl);
              showToast("Pairing link copied to clipboard", "ok");
            } catch {
              showToast("Could not copy link", "warn");
            }
          };
          status.textContent = "Scan QR or open/copy the pairing link above. Waiting for submission...";

          let polling = false;
          pollTimer = window.setInterval(async () => {
            if (gen !== pairingGen || !session || polling) return;
            polling = true;
            try {
              const res = await api.pollRelayPairing(session.handle);
              if (gen !== pairingGen) return; // closed while this poll was in flight
              if (res.status === "received" && res.account) {
                close();
                openConfirmIncomingAccountModal(res.account, onDone);
              } else if (res.status === "expired") {
                if (pollTimer !== null) window.clearInterval(pollTimer);
                pollTimer = null;
                status.textContent = "QR code expired. Click New QR Code.";
              }
            } catch {
              // keep polling on transient errors
            } finally {
              polling = false;
            }
          }, 3000);
        } catch (err) {
          if (gen === pairingGen) status.textContent = `Relay error: ${err}`;
        } finally {
          refreshBtn.disabled = false;
        }
      };

      refreshBtn.onclick = () => void startQr();
      linkRow.append(linkBtn, copyLinkBtn, refreshBtn);
      body.append(qrBox, status, linkHint, linkRow);
      void startQr();
    }
  };

  renderMode();
  card.append(header, tabs, body);
  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) close();
  };
  store.pushModal("account", close);
  document.body.appendChild(backdrop);
}

export function openConfirmIncomingAccountModal(
  acc: IncomingPairingAccount,
  onDone?: () => void
): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  card.appendChild(el("h3", "panel-title", "📲 Confirm Linked Account"));
  const desc = el(
    "p",
    "panel-subtitle",
    acc.kind === "xtream"
      ? `Server: ${acc.server} · Username: ${acc.username}. Only accept if you just sent this from your phone.`
      : `M3U Playlist received. Only accept if you just sent this from your phone.`
  );

  const row = el("div", "transport-controls");
  // Security rule: Discard is focused first so accidental Enter/Space never accepts an untrusted account
  const discardBtn = el("button", "btn-danger", "✖ Discard");
  const addExtraBtn = el("button", "btn-glass", "+ Add Alongside");
  const primaryBtn = el("button", "btn-primary", "✅ Set as Primary");

  const close = () => {
    backdrop.remove();
    store.popModal("confirm-account");
  };

  discardBtn.onclick = close;

  const saveAccount = async (makePrimary: boolean) => {
    discardBtn.disabled = true;
    addExtraBtn.disabled = true;
    primaryBtn.disabled = true;
    try {
      const src =
        acc.kind === "xtream"
          ? await api.addXtreamSource("", acc.server, acc.username, acc.password, makePrimary)
          : await api.addM3uSource("", acc.playlistUrl, "", makePrimary);
      await store.reloadCatalogData();
      if (src.channelCount === 0 && src.vodCount === 0) {
        showToast("Account saved, but 0 items synced. Use ↻ Refresh in Settings to retry.", "warn");
      } else {
        showToast(`Account saved: ${src.channelCount} live, ${src.vodCount} VOD synced`, "ok");
      }
      close();
      onDone?.();
    } catch (err) {
      showToast(`Failed to save account: ${err}`, "error");
      close();
    }
  };

  addExtraBtn.onclick = () => saveAccount(false);
  primaryBtn.onclick = () => saveAccount(true);

  row.append(discardBtn, addExtraBtn, primaryBtn);
  card.append(desc, row);
  backdrop.appendChild(card);
  store.pushModal("confirm-account", close);
  document.body.appendChild(backdrop);
  window.setTimeout(() => discardBtn.focus(), 20);
}

export function openEditSourceModal(src: SourceSummary, onDone: () => void): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  card.appendChild(el("h3", "panel-title", `Edit Source: ${src.name}`));

  const nameIn = el("input", "input-field") as HTMLInputElement;
  nameIn.value = src.name;
  nameIn.placeholder = "Display Name";

  const offsetIn = el("input", "input-field") as HTMLInputElement;
  offsetIn.type = "number";
  offsetIn.value = String(src.epgOffsetMinutes);
  offsetIn.placeholder = "EPG Time Offset (minutes, e.g. -60 or 60)";

  const uaIn = el("input", "input-field") as HTMLInputElement;
  uaIn.value = src.userAgent;
  uaIn.placeholder = "Custom User-Agent (optional)";

  const refIn = el("input", "input-field") as HTMLInputElement;
  refIn.value = src.referrer;
  refIn.placeholder = "Custom HTTP Referrer (optional)";

  // Several guide URLs, one per line (P4-12).
  const epgIn = el("textarea", "input-field") as HTMLTextAreaElement;
  epgIn.rows = 2;
  epgIn.style.resize = "vertical";
  epgIn.placeholder = src.hasEpgUrl
    ? "XMLTV guide URLs (configured — enter new URLs to replace them), one per line"
    : "XMLTV guide URLs (optional, http://... or https://...), one per line";
  let epgTouched = false;
  epgIn.oninput = () => {
    epgTouched = true;
  };

  // Shown only once "Trust anyway" was chosen, so it can be undone here (P1-31).
  const tlsRow = el("label", "panel-subtitle");
  const tlsChk = el("input") as HTMLInputElement;
  tlsChk.type = "checkbox";
  tlsChk.checked = src.allowInsecureTls;
  tlsRow.append(tlsChk, document.createTextNode(" Accept this provider's untrusted certificate (not secure)"));

  const row = el("div", "transport-controls");
  row.style.justifyContent = "flex-end";
  const cancelBtn = el("button", "btn-glass", "Cancel");
  const saveBtn = el("button", "btn-primary", "Save Changes");

  const close = () => {
    backdrop.remove();
    store.popModal("edit-source");
  };

  cancelBtn.onclick = close;
  saveBtn.onclick = async () => {
    saveBtn.disabled = true;
    try {
      await api.updateSource(
        src.id,
        nameIn.value,
        Number(offsetIn.value) || 0,
        uaIn.value,
        refIn.value
      );
      if (epgTouched) {
        await api.updateSourceEpgUrl(src.id, epgIn.value.trim());
      }
      if (tlsChk.checked !== src.allowInsecureTls) {
        await api.setSourceInsecureTls(src.id, tlsChk.checked);
      }
      await store.reloadCatalogData();
      showToast("Source updated", "ok");
      close();
      onDone();
    } catch (err) {
      showToast(`Failed to update source: ${err}`, "error");
      saveBtn.disabled = false;
    }
  };

  row.append(cancelBtn, saveBtn);
  card.append(
    el("label", "panel-subtitle", "Source Name"),
    nameIn,
    el("label", "panel-subtitle", "EPG Time Offset (minutes)"),
    offsetIn,
    el("label", "panel-subtitle", "User-Agent"),
    uaIn,
    el("label", "panel-subtitle", "Referrer"),
    refIn,
    el("label", "panel-subtitle", "XMLTV EPG URLs"),
    epgIn
  );
  if (src.allowInsecureTls) card.appendChild(tlsRow);
  if (src.sourceType === "xtream") {
    const clearEpgBtn = el("button", "btn-glass", "Clear Custom EPG");
    clearEpgBtn.onclick = () => {
      epgIn.value = "";
      epgTouched = true;
    };
    card.appendChild(clearEpgBtn);
  }
  card.appendChild(row);

  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) close();
  };
  store.pushModal("edit-source", close);
  document.body.appendChild(backdrop);
}

/// The database key in Windows Credential Manager could not be read (P1-22). Nothing has been
/// overwritten; the user chooses whether to replace the key and refresh every source.
export function openVaultKeyModal(reason: string, onReset: () => Promise<void>): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");
  const close = () => {
    backdrop.remove();
    store.popModal("vault-key");
  };
  card.append(
    el("h3", "panel-title", "Saved stream addresses can't be opened"),
    el(
      "p",
      "panel-subtitle",
      "The encryption key EchoStreamTV keeps in Windows Credential Manager could not be read, so channels and movies will not play. Nothing has been changed."
    ),
    el(
      "p",
      "panel-subtitle",
      "Create a new key to fix it: your accounts are kept, every source is downloaded again, and the old key is saved in a backup file."
    ),
    el("p", "panel-subtitle", `Details: ${reason}`)
  );
  const row = el("div", "transport-controls");
  row.style.justifyContent = "flex-end";
  const laterBtn = el("button", "btn-glass", "Not now");
  const resetBtn = el("button", "btn-primary", "Create a new key");
  laterBtn.onclick = close;
  resetBtn.onclick = async () => {
    resetBtn.disabled = true;
    laterBtn.disabled = true;
    try {
      await onReset();
      close();
    } catch (err) {
      resetBtn.disabled = false;
      laterBtn.disabled = false;
      showToast(`Could not create a new key: ${err}`, "error");
    }
  };
  row.append(laterBtn, resetBtn);
  card.appendChild(row);
  backdrop.appendChild(card);
  store.pushModal("vault-key", close);
  document.body.appendChild(backdrop);
}

export function openAccountExpiryModal(
  src: SourceSummary,
  onManageAccounts: () => void
): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  const close = () => {
    backdrop.remove();
    store.popModal("account-expiry");
  };

  const title =
    src.expiryEpoch != null ? expiryNoticeTitle(src.expiryEpoch) : "Account Expiring";
  const dateStr =
    src.expiryEpoch != null ? expiryDateText(src.expiryEpoch) : "Unknown";

  card.append(
    el("h3", "panel-title", title),
    el("p", "panel-subtitle", `Source: ${src.name}`),
    el("p", "panel-subtitle", `Expiry date: ${dateStr}`)
  );

  const row = el("div", "transport-controls");
  row.style.justifyContent = "flex-end";
  const manageBtn = el("button", "btn-glass", "Manage Accounts");
  const okBtn = el("button", "btn-primary", "OK");

  manageBtn.onclick = () => {
    close();
    onManageAccounts();
  };
  okBtn.onclick = close;

  row.append(manageBtn, okBtn);
  card.appendChild(row);

  backdrop.appendChild(card);
  backdrop.onclick = (e) => {
    if (e.target === backdrop) close();
  };
  store.pushModal("account-expiry", close);
  document.body.appendChild(backdrop);
}
