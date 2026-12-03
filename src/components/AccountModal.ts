import { api } from "../api/tauri";
import { store } from "../state/store";
import type { IncomingPairingAccount, PairingSessionInfo, SourceSummary } from "../types";
import { appendTrustedSvg, clear, el, showToast } from "../utils/dom";

export type AccountModalMode = "xtream" | "m3u" | "qr";

export function openAddAccountModal(initialMode: AccountModalMode = "xtream", onDone?: () => void): void {
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");

  let mode: AccountModalMode = initialMode;
  let pollTimer: number | null = null;
  let session: PairingSessionInfo | null = null;

  const close = () => {
    if (pollTimer !== null) window.clearInterval(pollTimer);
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
    if (pollTimer !== null) {
      window.clearInterval(pollTimer);
      pollTimer = null;
    }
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
          await api.addXtreamSource(
            nameIn.value,
            srvIn.value,
            usrIn.value,
            pwdIn.value,
            store.get().sources.length === 0
          );
          await store.reloadCatalogData();
          showToast("Xtream account added", "ok");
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
          await api.addM3uSource(
            nameIn.value,
            m3uIn.value,
            epgIn.value,
            store.get().sources.length === 0
          );
          await store.reloadCatalogData();
          showToast("M3U playlist added", "ok");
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

      const refreshBtn = el("button", "btn-glass", "↻ New QR Code");

      const startQr = async () => {
        if (pollTimer !== null) window.clearInterval(pollTimer);
        status.textContent = "Generating encrypted pairing session...";
        try {
          session = await api.startRelayPairing();
          appendTrustedSvg(qrBox, session.qrSvg);
          linkHint.textContent = "Scan with your phone camera (encryption key stays in #fragment).";
          status.textContent = "Waiting for phone submission...";

          pollTimer = window.setInterval(async () => {
            if (!session) return;
            try {
              const res = await api.pollRelayPairing(session.baseUrl, session.pairingId, session.key);
              if (res.status === "received" && res.account) {
                if (pollTimer !== null) window.clearInterval(pollTimer);
                close();
                openConfirmIncomingAccountModal(res.account, onDone);
              } else if (res.status === "expired") {
                if (pollTimer !== null) window.clearInterval(pollTimer);
                status.textContent = "QR code expired. Click New QR Code.";
              }
            } catch {
              // keep polling on transient errors
            }
          }, 3000);
        } catch (err) {
          status.textContent = `Relay error: ${err}`;
        }
      };

      refreshBtn.onclick = startQr;
      body.append(qrBox, status, linkHint, refreshBtn);
      void startQr();
    }
  };

  renderMode();
  card.append(header, tabs, body);
  backdrop.appendChild(card);
  store.pushModal("account");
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
      if (acc.kind === "xtream") {
        await api.addXtreamSource("", acc.server, acc.username, acc.password, makePrimary);
      } else {
        await api.addM3uSource("", acc.playlistUrl, "", makePrimary);
      }
      await store.reloadCatalogData();
      showToast("Account saved to Windows Credential Manager", "ok");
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
  store.pushModal("confirm-account");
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
    await api.updateSource(
      src.id,
      nameIn.value,
      Number(offsetIn.value) || 0,
      uaIn.value,
      refIn.value
    );
    await store.reloadCatalogData();
    showToast("Source updated", "ok");
    close();
    onDone();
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
    row
  );

  backdrop.appendChild(card);
  store.pushModal("edit-source");
  document.body.appendChild(backdrop);
}
