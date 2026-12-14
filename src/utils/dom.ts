export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className?: string,
  text?: string
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

export function clear(node: HTMLElement): void {
  while (node.firstChild) {
    node.removeChild(node.firstChild);
  }
}

/** Parses locally generated Rust QR SVG without using innerHTML. */
export function appendTrustedSvg(container: HTMLElement, svgString: string): void {
  clear(container);
  const doc = new DOMParser().parseFromString(svgString, "image/svg+xml");
  const svgEl = doc.documentElement;
  if (svgEl && svgEl.nodeName.toLowerCase() === "svg") {
    container.appendChild(document.importNode(svgEl, true));
  }
}

/** One formatter for every time label (P3-06): `toLocaleTimeString` builds one per call. */
const timeFormat = new Intl.DateTimeFormat([], { hour: "2-digit", minute: "2-digit" });

export function formatTime(ms: number): string {
  return timeFormat.format(ms);
}

export function formatDurationSec(sec: number): string {
  const s = Math.max(0, Math.floor(sec));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const rem = s % 60;
  const pad = (n: number) => (n < 10 ? `0${n}` : `${n}`);
  return h > 0 ? `${h}:${pad(m)}:${pad(rem)}` : `${m}:${pad(rem)}`;
}

let toastTimer: number | null = null;
export function showToast(message: string, kind: "info" | "ok" | "warn" | "error" = "info"): void {
  const box = document.getElementById("toast");
  if (!box) return;
  box.textContent = message;
  box.className = `toast glass-pill toast-${kind}`;
  if (toastTimer !== null) window.clearTimeout(toastTimer);
  toastTimer = window.setTimeout(() => {
    box.classList.add("hidden");
  }, 3400);
}
