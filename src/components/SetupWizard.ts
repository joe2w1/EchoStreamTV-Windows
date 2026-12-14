import { api } from "../api/tauri";
import logoHorizontal from "../assets/logo-horizontal.png";
import logoIcon from "../assets/logo-icon.png";
import { store } from "../state/store";
import type { PairingSessionInfo } from "../types";
import { appendTrustedSvg, clear, el, showToast } from "../utils/dom";

export function createSetupWizard(
  isInstallerMode: boolean,
  onComplete: () => void
): HTMLElement {
  const wrap = el("div", "setup-wizard");
  const card = el("div", "setup-card glass-panel");

  let tab: "xtream" | "m3u" | "qr" = "xtream";
  let pollTimer: number | null = null;
  let session: PairingSessionInfo | null = null;
  // P3-16: bumped by finish, a tab switch and New Code. A pairing start or poll that finishes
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

  const wizardBrand = el("div", "setup-brand");
  const iconImg = el("img", "setup-icon-img") as HTMLImageElement;
  iconImg.src = logoIcon;
  iconImg.alt = "";
  iconImg.draggable = false;
  const logoImg = el("img", "setup-logo-img") as HTMLImageElement;
  logoImg.src = logoHorizontal;
  logoImg.alt = "EchoStreamTV";
  logoImg.draggable = false;
  wizardBrand.append(iconImg, logoImg);

  const title = el("h2", "panel-title", "Welcome to EchoStreamTV");
  const subtitle = el(
    "p",
    "panel-subtitle",
    isInstallerMode
      ? "Optional: link your initial streaming account now. Credentials are encrypted directly into Windows Credential Manager (DPAPI)."
      : "Link your first streaming source to load your live channels, TV guide, and on-demand library."
  );

  const tabs = el("div", "chip-row");
  const body = el("div");
  body.style.display = "flex";
  body.style.flexDirection = "column";
  body.style.gap = "10px";

  const finish = async () => {
    stopPairing();
    if (isInstallerMode) {
      await api.finishInstallerSetup();
    } else {
      wrap.remove();
      await store.reloadCatalogData();
      onComplete();
    }
  };

  const renderBody = () => {
    stopPairing();
    clear(tabs);
    clear(body);

    const defs: ["xtream" | "m3u" | "qr", string][] = [
      ["xtream", "Xtream Codes"],
      ["m3u", "M3U + XMLTV EPG"],
      ["qr", "Cloudflare Phone QR"],
    ];

    for (const [id, label] of defs) {
      const b = el("button", tab === id ? "chip active" : "chip", label);
      b.onclick = () => {
        tab = id;
        renderBody();
      };
      tabs.appendChild(b);
    }

    if (tab === "xtream") {
      const nameIn = el("input", "input-field") as HTMLInputElement;
      nameIn.placeholder = "Account Label (e.g. Home IPTV)";
      const srvIn = el("input", "input-field") as HTMLInputElement;
      srvIn.placeholder = "Server URL (http://provider.example:8080)";
      const usrIn = el("input", "input-field") as HTMLInputElement;
      usrIn.placeholder = "Username";
      const pwdIn = el("input", "input-field") as HTMLInputElement;
      pwdIn.type = "password";
      pwdIn.placeholder = "Password";
      const status = el("p", "panel-subtitle");

      const row = el("div", "transport-controls");
      const testBtn = el("button", "btn-glass", "Test Connection");
      const saveBtn = el("button", "btn-primary", isInstallerMode ? "Save & Finish Install" : "Connect & Load Guide");
      const skipBtn = el("button", "btn-glass", "Skip for Now");

      testBtn.onclick = async () => {
        status.textContent = "Checking server...";
        const res = await api.testXtreamConnection(srvIn.value, usrIn.value, pwdIn.value);
        status.textContent = res.summary;
      };

      saveBtn.onclick = async () => {
        saveBtn.disabled = true;
        status.textContent = "Encrypting credentials into Windows Credential Manager...";
        try {
          await api.addXtreamSource(nameIn.value, srvIn.value, usrIn.value, pwdIn.value, true);
          showToast("Account saved securely", "ok");
          await finish();
        } catch (err) {
          status.textContent = String(err);
          saveBtn.disabled = false;
        }
      };

      skipBtn.onclick = finish;
      row.append(testBtn, saveBtn, skipBtn);
      body.append(nameIn, srvIn, usrIn, pwdIn, status, row);
    } else if (tab === "m3u") {
      const nameIn = el("input", "input-field") as HTMLInputElement;
      nameIn.placeholder = "Playlist Label (optional)";
      const m3uIn = el("input", "input-field") as HTMLInputElement;
      m3uIn.placeholder = "M3U Playlist URL (http://... or https://...)";
      const epgIn = el("input", "input-field") as HTMLInputElement;
      epgIn.placeholder = "XMLTV Guide URL (optional)";
      const status = el("p", "panel-subtitle");

      const row = el("div", "transport-controls");
      const saveBtn = el("button", "btn-primary", isInstallerMode ? "Save & Finish Install" : "Load Playlist");
      const skipBtn = el("button", "btn-glass", "Skip for Now");

      saveBtn.onclick = async () => {
        saveBtn.disabled = true;
        status.textContent = "Saving securely...";
        try {
          await api.addM3uSource(nameIn.value, m3uIn.value, epgIn.value, true);
          await finish();
        } catch (err) {
          status.textContent = String(err);
          saveBtn.disabled = false;
        }
      };
      skipBtn.onclick = finish;
      row.append(saveBtn, skipBtn);
      body.append(nameIn, m3uIn, epgIn, status, row);
    } else {
      const status = el("p", "panel-subtitle", "Connecting to Cloudflare Worker E2EE relay...");
      const qrBox = el("div");
      qrBox.style.width = "200px";
      qrBox.style.height = "200px";
      qrBox.style.margin = "4px auto";
      qrBox.style.background = "#f8fafc";
      qrBox.style.borderRadius = "12px";
      qrBox.style.padding = "6px";

      const row = el("div", "transport-controls");
      const newBtn = el("button", "btn-glass", "↻ New Code") as HTMLButtonElement;
      const skipBtn = el("button", "btn-glass", "Skip for Now");

      const startQr = async () => {
        stopPairing();
        const gen = pairingGen;
        newBtn.disabled = true;
        clear(qrBox);
        status.textContent = "Generating encrypted pairing session...";
        try {
          const started = await api.startRelayPairing();
          if (gen !== pairingGen) {
            // Left this tab or finished while the session was being created.
            void api.cancelRelayPairing(started.handle).catch(() => {});
            return;
          }
          session = started;
          appendTrustedSvg(qrBox, session.qrSvg);
          status.textContent = "Scan with your phone to send credentials end-to-end encrypted.";
          let polling = false;
          pollTimer = window.setInterval(async () => {
            if (gen !== pairingGen || !session || polling) return;
            polling = true;
            try {
              const res = await api.pollRelayPairing(session.handle);
              if (gen !== pairingGen) return; // left the tab while this poll was in flight
              if (res.status === "received" && res.account) {
                if (pollTimer !== null) window.clearInterval(pollTimer);
                pollTimer = null;
                const acc = res.account;
                clear(body);
                body.appendChild(
                  el(
                    "p",
                    "panel-subtitle",
                    `Received ${acc.kind === "xtream" ? acc.server : "M3U playlist"} from phone. Confirm saving it?`
                  )
                );
                const cRow = el("div", "transport-controls");
                const discardBtn = el("button", "btn-danger", "Discard");
                const acceptBtn = el("button", "btn-primary", "Save & Continue");
                discardBtn.onclick = () => renderBody();
                acceptBtn.onclick = async () => {
                  if (acc.kind === "xtream") {
                    await api.addXtreamSource("", acc.server, acc.username, acc.password, true);
                  } else {
                    await api.addM3uSource("", acc.playlistUrl, "", true);
                  }
                  await finish();
                };
                cRow.append(discardBtn, acceptBtn);
                body.appendChild(cRow);
                discardBtn.focus();
              } else if (res.status === "expired") {
                if (pollTimer !== null) window.clearInterval(pollTimer);
                pollTimer = null;
                status.textContent = "QR code expired. Click ↻ New Code.";
              }
            } catch {
              // ignore transient
            } finally {
              polling = false;
            }
          }, 3000);
        } catch (err) {
          if (gen === pairingGen) status.textContent = `Could not reach relay: ${err}`;
        } finally {
          newBtn.disabled = false;
        }
      };

      newBtn.onclick = () => void startQr();
      skipBtn.onclick = finish;
      row.append(newBtn, skipBtn);
      body.append(qrBox, status, row);
      void startQr();
    }
  };

  renderBody();
  card.append(wizardBrand, title, subtitle, tabs, body);
  wrap.appendChild(card);
  return wrap;
}
