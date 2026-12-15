import { api } from "../api/tauri";
import { store } from "../state/store";
import { el, showToast } from "../utils/dom";

/**
 * Asks for the parental PIN when one is set and the scope is not already unlocked. Resolves
 * `false` when the PIN status can't be read (P3-17: it used to hang), so callers fail closed.
 */
export async function promptParentalPin(
  reason: string,
  opts?: { scope?: string; channelId?: string; forcePrompt?: boolean },
): Promise<boolean> {
  let status: Awaited<ReturnType<typeof api.getParentalStatus>>;
  try {
    status = await api.getParentalStatus();
  } catch (err) {
    console.error("Parental PIN status unavailable:", err);
    return false;
  }
  if (!status.isSet) return true;

  if (!opts?.forcePrompt) {
    // An unreadable unlock state shows the prompt rather than letting the content through.
    const unlocked = await api.isParentalUnlocked(opts?.scope, opts?.channelId).catch(() => false);
    if (unlocked) return true;
  }

  return new Promise<boolean>((resolve) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(400px, 92vw)";

    card.appendChild(el("h3", "panel-title", "🔒 Parental PIN Required"));
    card.appendChild(el("p", "panel-subtitle", reason));

    const input = el("input", "input-field") as HTMLInputElement;
    input.type = "password";
    input.maxLength = 8;
    input.placeholder = "Enter Parental PIN";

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
      let res: Awaited<ReturnType<typeof api.verifyParentalPin>>;
      try {
        res = await api.verifyParentalPin(input.value.trim(), opts?.scope, opts?.channelId);
      } catch (err) {
        errEl.textContent = "The PIN could not be checked. Try again.";
        console.error("Parental PIN check failed:", err);
        return;
      }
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
    };

    row.append(cancelBtn, okBtn);
    card.append(input, errEl, row);
    backdrop.appendChild(card);
    store.pushModal("pin", () => close(false));
    document.body.appendChild(backdrop);
    window.setTimeout(() => input.focus(), 30);
    showToast("Enter your 6-digit Parental PIN", "info");
  });
}

export function promptPinEntryModal({
  title,
  description,
  placeholder,
  allowLegacyLength,
}: {
  title: string;
  description: string;
  placeholder?: string;
  allowLegacyLength?: boolean;
}): Promise<string | null> {
  return new Promise((resolve) => {
    const backdrop = el("div", "modal-backdrop");
    const card = el("div", "modal-card glass-panel");
    card.style.width = "min(400px, 92vw)";

    card.appendChild(el("h3", "panel-title", title));
    card.appendChild(el("p", "panel-subtitle", description));

    const input = el("input", "input-field") as HTMLInputElement;
    input.type = "password";
    input.inputMode = "numeric";
    input.maxLength = allowLegacyLength ? 8 : 6;
    input.placeholder =
      placeholder ??
      (allowLegacyLength ? "Enter PIN (4-8 digits)" : "Enter 6-digit numeric PIN");

    const errEl = el("p", "panel-subtitle");
    errEl.style.color = "var(--accent-red)";

    const row = el("div", "transport-controls");
    row.style.justifyContent = "flex-end";
    const cancelBtn = el("button", "btn-glass", "Cancel");
    const okBtn = el("button", "btn-primary", "Confirm");

    const close = (result: string | null) => {
      backdrop.remove();
      store.popModal("pin-entry");
      resolve(result);
    };

    cancelBtn.onclick = () => close(null);
    okBtn.onclick = () => {
      const val = input.value.trim();
      const pattern = allowLegacyLength ? /^\d{4,8}$/ : /^\d{6}$/;
      if (!pattern.test(val)) {
        errEl.textContent = allowLegacyLength
          ? "PIN must be 4 to 8 digits."
          : "PIN must be exactly 6 digits.";
        input.focus();
        return;
      }
      close(val);
    };

    input.onkeydown = (e) => {
      if (e.key === "Enter") okBtn.click();
    };

    row.append(cancelBtn, okBtn);
    card.append(input, errEl, row);
    backdrop.appendChild(card);
    store.pushModal("pin-entry", () => close(null));
    document.body.appendChild(backdrop);
    window.setTimeout(() => input.focus(), 30);
  });
}
