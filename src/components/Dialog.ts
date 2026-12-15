import { store } from "../state/store";
import { el } from "../utils/dom";

// P3-22: themed replacements for window.prompt / window.confirm. The `.modal-backdrop` they add
// gets role="dialog", aria-modal, the Tab trap and focus restore from utils/focusTrap.ts; Escape
// cancels through the store's modal stack like every other dialog.

let dialogSeq = 0;

export interface DialogButton {
  label: string;
  className?: string;
  onClick: () => void;
}

/** Opens a dialog card; `close()` removes it. `onCancel` runs on Escape and on a backdrop click. */
export function openDialog(opts: {
  title: string;
  content?: HTMLElement[];
  buttons: DialogButton[];
  onCancel: () => void;
  width?: string;
  role?: "dialog" | "alertdialog";
}): { card: HTMLElement; close: () => void } {
  const id = `dialog-${++dialogSeq}`;
  const backdrop = el("div", "modal-backdrop");
  const card = el("div", "modal-card glass-panel");
  card.style.width = opts.width ?? "min(420px, 92vw)";
  if (opts.role) card.setAttribute("role", opts.role);
  card.appendChild(el("h3", "panel-title", opts.title));
  for (const c of opts.content ?? []) card.appendChild(c);
  const row = el("div", "transport-controls");
  row.style.justifyContent = "flex-end";
  for (const b of opts.buttons) {
    const btn = el("button", b.className ?? "btn-glass", b.label) as HTMLButtonElement;
    btn.onclick = b.onClick;
    row.appendChild(btn);
  }
  card.appendChild(row);
  backdrop.appendChild(card);

  let open = true;
  const close = () => {
    if (!open) return;
    open = false;
    store.popModal(id);
    backdrop.remove();
  };
  backdrop.addEventListener("mousedown", (e) => {
    if (e.target === backdrop) {
      close();
      opts.onCancel();
    }
  });
  store.pushModal(id, () => {
    close();
    opts.onCancel();
  });
  document.body.appendChild(backdrop);
  return { card, close };
}

/** A themed `window.confirm`. Resolves true for the confirm button, false otherwise. */
export function confirmDialog(opts: {
  title: string;
  message: string;
  confirmLabel?: string;
  danger?: boolean;
}): Promise<boolean> {
  return new Promise((resolve) => {
    const d = openDialog({
      title: opts.title,
      role: "alertdialog",
      content: [el("p", "panel-subtitle", opts.message)],
      onCancel: () => resolve(false),
      buttons: [
        { label: "Cancel", onClick: () => { d.close(); resolve(false); } },
        {
          label: opts.confirmLabel ?? "OK",
          className: opts.danger ? "btn-danger" : "btn-primary",
          onClick: () => { d.close(); resolve(true); },
        },
      ],
    });
    // The safe choice has focus, as with window.confirm's Cancel for a destructive action.
    window.setTimeout(() => d.card.querySelector<HTMLButtonElement>("button")?.focus(), 0);
  });
}

/** A themed `window.prompt`. Resolves the entered text, or null when cancelled. */
export function promptDialog(opts: {
  title: string;
  label: string;
  value?: string;
  placeholder?: string;
  confirmLabel?: string;
}): Promise<string | null> {
  return new Promise((resolve) => {
    const inputId = `dialog-input-${++dialogSeq}`;
    const label = el("label", "panel-subtitle", opts.label) as HTMLLabelElement;
    label.htmlFor = inputId;
    const input = el("input", "input-field") as HTMLInputElement;
    input.id = inputId;
    input.value = opts.value ?? "";
    if (opts.placeholder) input.placeholder = opts.placeholder;
    const submit = () => { d.close(); resolve(input.value); };
    const d = openDialog({
      title: opts.title,
      content: [label, input],
      onCancel: () => resolve(null),
      buttons: [
        { label: "Cancel", onClick: () => { d.close(); resolve(null); } },
        { label: opts.confirmLabel ?? "Save", className: "btn-primary", onClick: submit },
      ],
    });
    input.addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        e.preventDefault();
        submit();
      }
    });
    window.setTimeout(() => {
      input.focus();
      input.select();
    }, 0);
  });
}
