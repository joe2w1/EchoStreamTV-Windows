import { navigateToView, toggleSettingsDrawer } from "../state/navigation";
import { ActiveView, store } from "../state/store";
import { appendTrustedSvg, el } from "../utils/dom";

interface NavDef {
  id: ActiveView | "settings";
  svg: string;
  label: string;
}

function svgIcon(paths: string, extraClass?: string): string {
  const cls = extraClass ? ` class="${extraClass}"` : "";
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" stroke-width="1.85" stroke-linecap="round" stroke-linejoin="round"${cls}>${paths}</svg>`;
}

const CHEVRON_SVG = svgIcon('<polyline points="9 18 15 12 9 6"/>', "rail-toggle-chevron");

const NAV_ITEMS: NavDef[] = [
  {
    id: "live",
    svg: svgIcon('<rect x="2" y="7" width="20" height="15" rx="2" ry="2"/><polyline points="17 2 12 7 7 2"/>'),
    label: "Live TV",
  },
  {
    id: "quick-guide",
    svg: svgIcon(
      '<line x1="8" y1="6" x2="21" y2="6"/><line x1="8" y1="12" x2="21" y2="12"/><line x1="8" y1="18" x2="21" y2="18"/><line x1="3" y1="6" x2="3.01" y2="6"/><line x1="3" y1="12" x2="3.01" y2="12"/><line x1="3" y1="18" x2="3.01" y2="18"/>'
    ),
    label: "Quick Guide",
  },
  {
    id: "epg",
    svg: svgIcon(
      '<rect x="3" y="4" width="18" height="18" rx="2" ry="2"/><line x1="16" y1="2" x2="16" y2="6"/><line x1="8" y1="2" x2="8" y2="6"/><line x1="3" y1="10" x2="21" y2="10"/><line x1="9" y1="10" x2="9" y2="22"/>'
    ),
    label: "Full EPG",
  },
  {
    id: "multiview",
    svg: svgIcon(
      '<rect x="3" y="3" width="7" height="7" rx="1"/><rect x="14" y="3" width="7" height="7" rx="1"/><rect x="14" y="14" width="7" height="7" rx="1"/><rect x="3" y="14" width="7" height="7" rx="1"/>'
    ),
    label: "Multi-View",
  },
  {
    id: "vod",
    svg: svgIcon('<polygon points="5 3 19 12 5 21 5 3"/>'),
    label: "On-Demand",
  },
  {
    id: "downloads",
    svg: svgIcon('<path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/>'),
    label: "Downloads",
  },
  {
    id: "search",
    svg: svgIcon('<circle cx="11" cy="11" r="8"/><line x1="21" y1="21" x2="16.65" y2="16.65"/>'),
    label: "Search",
  },
  {
    id: "settings",
    svg: svgIcon(
      '<circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/>'
    ),
    label: "Settings",
  },
];

export function createLeftRail(onReturnToLive?: () => void): HTMLElement {
  const rail = el("nav", "left-rail glass-panel");
  rail.setAttribute("aria-label", "Primary Navigation");

  let expanded = false;

  const toggleBtn = el("button", "rail-item rail-toggle") as HTMLButtonElement;
  toggleBtn.setAttribute("aria-expanded", "false");
  toggleBtn.setAttribute("aria-label", "Toggle navigation sidebar");
  const toggleIcon = el("span", "rail-icon");
  appendTrustedSvg(toggleIcon, CHEVRON_SVG);
  toggleBtn.append(toggleIcon, el("span", "rail-label", "Collapse"));
  toggleBtn.onclick = () => {
    expanded = !expanded;
    rail.classList.toggle("expanded", expanded);
    toggleBtn.setAttribute("aria-expanded", String(expanded));
    toggleBtn.blur();
  };
  rail.appendChild(toggleBtn);

  const buttons = new Map<string, HTMLButtonElement>();

  for (const item of NAV_ITEMS) {
    const btn = el("button", "rail-item") as HTMLButtonElement;
    btn.title = item.label;
    btn.setAttribute("aria-label", item.label);
    const iconSpan = el("span", "rail-icon");
    appendTrustedSvg(iconSpan, item.svg);
    btn.append(iconSpan, el("span", "rail-label", item.label));
    btn.onclick = () => {
      if (item.id === "settings") {
        toggleSettingsDrawer();
      } else if (item.id === "live") {
        while (store.closeTopModal()) {}
        if (onReturnToLive) {
          onReturnToLive();
        } else {
          store.set({ activeView: "live", drawerOpen: false });
        }
      } else {
        void navigateToView(item.id);
      }
      expanded = false;
      rail.classList.remove("expanded");
      toggleBtn.setAttribute("aria-expanded", "false");
      btn.blur();
    };
    buttons.set(item.id, btn);
    rail.appendChild(btn);
  }

  store.subscribe((s) => {
    for (const [id, btn] of buttons) {
      const isActive = id === "settings" ? s.drawerOpen : s.activeView === id && !s.drawerOpen;
      btn.classList.toggle("active", isActive);
    }
  }, ["activeView", "drawerOpen"]);

  store.subscribe((s) => {
    const hudHidden = !s.hudVisible && s.activeView === "live" && !s.drawerOpen;
    if (hudHidden) {
      expanded = false;
      rail.classList.remove("expanded");
      toggleBtn.setAttribute("aria-expanded", "false");
    }
    rail.setAttribute("aria-hidden", hudHidden ? "true" : "false");
  }, ["hudVisible", "activeView", "drawerOpen"]);

  return rail;
}
