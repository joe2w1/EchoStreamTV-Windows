/**
 * Dialog accessibility (P3-22): every open dialog is a WAI-ARIA modal dialog. Tab and Shift+Tab
 * cycle inside the top-most dialog, focus that wanders outside it is pulled back, and closing
 * a dialog returns focus to the control that opened it.
 *
 * `installDialogA11y()` applies this to every `.modal-backdrop` added to `<body>`, which is how
 * all of the app's dialogs open, so each dialog doesn't need its own wiring.
 */

const FOCUSABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([type="hidden"]), select:not([disabled]), ' +
  'textarea:not([disabled]), [tabindex]:not([tabindex="-1"]), [contenteditable="true"]';

interface Trap {
  root: HTMLElement;
  dialog: HTMLElement;
  returnTo: HTMLElement | null;
}

const stack: Trap[] = [];
// The last few focused elements, so a dialog that moves focus into itself before it is
// registered still knows which control opened it.
const recentFocus: HTMLElement[] = [];
let titleSeq = 0;
let installed = false;

function focusables(root: HTMLElement): HTMLElement[] {
  return [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((e) => e.getClientRects().length > 0);
}

function top(): Trap | undefined {
  return stack[stack.length - 1];
}

/** Makes `dialog` (inside `root`) a modal dialog until the returned function is called. */
export function trapFocus(root: HTMLElement, dialog: HTMLElement = root): () => void {
  installGlobalHandlers();
  const active = document.activeElement as HTMLElement | null;
  const opener =
    active && active !== document.body && !root.contains(active)
      ? active
      : [...recentFocus].reverse().find((e) => !root.contains(e) && e.isConnected) ?? null;
  const trap: Trap = { root, dialog, returnTo: opener };

  if (!dialog.getAttribute("role")) dialog.setAttribute("role", "dialog");
  dialog.setAttribute("aria-modal", "true");
  if (!dialog.hasAttribute("aria-label") && !dialog.hasAttribute("aria-labelledby")) {
    const title = dialog.querySelector<HTMLElement>("h1, h2, h3, .panel-title");
    if (title) {
      if (!title.id) title.id = `dialog-title-${++titleSeq}`;
      dialog.setAttribute("aria-labelledby", title.id);
    }
  }
  if (!dialog.hasAttribute("tabindex")) dialog.tabIndex = -1;
  stack.push(trap);

  // Dialogs usually focus their own first field; if none did, focus the first control.
  window.setTimeout(() => {
    if (top() === trap && root.isConnected && !root.contains(document.activeElement)) {
      (focusables(root)[0] ?? dialog).focus({ preventScroll: true });
    }
  }, 60);

  return () => {
    const i = stack.indexOf(trap);
    if (i < 0) return;
    const wasTop = i === stack.length - 1;
    stack.splice(i, 1);
    const target = trap.returnTo;
    if (wasTop && target && target.isConnected && !target.closest(".hidden")) {
      target.focus({ preventScroll: true });
    }
  };
}

function installGlobalHandlers(): void {
  if (installed) return;
  installed = true;

  document.addEventListener(
    "keydown",
    (e) => {
      const t = top();
      if (!t || e.key !== "Tab" || !t.root.isConnected) return;
      const items = focusables(t.root);
      const active = document.activeElement as HTMLElement | null;
      if (items.length === 0) {
        e.preventDefault();
        t.dialog.focus({ preventScroll: true });
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (!active || !t.root.contains(active)) {
        e.preventDefault();
        (e.shiftKey ? last : first).focus();
      } else if (e.shiftKey && (active === first || active === t.dialog)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && active === last) {
        e.preventDefault();
        first.focus();
      }
    },
    true
  );

  document.addEventListener(
    "focusin",
    (e) => {
      const target = e.target as HTMLElement;
      recentFocus.push(target);
      if (recentFocus.length > 10) recentFocus.shift();
      const t = top();
      if (!t || !t.root.isConnected || t.root.contains(target)) return;
      // Focus left the top dialog (a click on the page behind it, or a script): bring it back.
      (focusables(t.root)[0] ?? t.dialog).focus({ preventScroll: true });
    },
    true
  );
}

/** Applies `trapFocus` to every `.modal-backdrop` added to `<body>` while it is open. */
export function installDialogA11y(): void {
  installGlobalHandlers();
  const releases = new WeakMap<Element, () => void>();
  new MutationObserver((records) => {
    for (const r of records) {
      r.addedNodes.forEach((n) => {
        if (n instanceof HTMLElement && n.classList.contains("modal-backdrop") && !releases.has(n)) {
          releases.set(n, trapFocus(n, n.querySelector<HTMLElement>(".modal-card") ?? n));
        }
      });
      r.removedNodes.forEach((n) => {
        if (!(n instanceof HTMLElement)) return;
        const release = releases.get(n);
        if (release) {
          releases.delete(n);
          release();
        }
      });
    }
  }).observe(document.body, { childList: true });
}
