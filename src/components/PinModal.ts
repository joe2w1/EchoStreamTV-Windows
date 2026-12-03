import { api } from "../api/tauri";
import { store } from "../state/store";
import { el, showToast } from "../utils/dom";

export function promptParentalPin(reason: string): Promise<boolean> {
  return new Promise(async (resolve) => {
    const status = await api.getParentalStatus();
    if (!status.isSet) {
      resolve(true);
      return;
    }

    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(400px, 92vw)";

    card.appendChild(el("h3", "panel-title", "🔒 Parental PIN Required"));
    card.appendChild(el("p", "panel-subtitle", reason));

    const input = el("input", "input-field") as HTMLInputElement;
    input.type = "password";
    input.maxLength = 6;
    input.placeholder = "Enter 6-digit PIN";

    const errEl = el("p", "panel-subtitle");
    errEl.style.color = "var(--accent-red)";
    if (status.remainingLockoutSec > 0) {
      errEl.textContent = `Locked for ${status.remainingLockoutSec}s due to failed attempts.`;
    }

    const row = el("div", "transport-controls");
    row.style.justifyContent = "flex-end";
    const cancelBtn = el("button", "btn-glass", "Cancel");
    const okBtn = el("button", "btn-primary", "Unlock");

    const close = (result: boolean) => {
      backdrop.remove();
      store.popModal("pin");
      resolve(result);
    };

    cancelBtn.onclick = () => close(false);
    okBtn.onclick = async () => {
      const res = await api.verifyParentalPin(input.value.trim());
      if (res.ok) {
        close(true);
      } else if (res.lockedOut) {
        errEl.textContent = `Too many wrong tries. Locked for ${res.remainingLockoutSec}s.`;
      } else {
        errEl.textContent = `Incorrect PIN (${res.remainingTries} tries remaining).`;
        input.value = "";
        input.focus();
      }
    };

    input.onkeydown = (e) => {
      if (e.key === "Enter") okBtn.click();
      if (e.key === "Escape") cancelBtn.click();
    };

    row.append(cancelBtn, okBtn);
    card.append(input, errEl, row);
    backdrop.appendChild(card);
    store.pushModal("pin");
    document.body.appendChild(backdrop);
    window.setTimeout(() => input.focus(), 30);
    showToast("Enter your 6-digit Parental PIN", "info");
  });
}
