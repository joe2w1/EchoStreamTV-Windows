import { ActiveView, store } from "../state/store";
import { el } from "../utils/dom";

interface NavDef {
  id: ActiveView | "settings";
  icon: string;
  label: string;
}

const NAV_ITEMS: NavDef[] = [
  { id: "live", icon: "📺", label: "Live TV" },
  { id: "quick-guide", icon: "☰", label: "Quick Guide" },
  { id: "epg", icon: "▦", label: "Full EPG" },
  { id: "multiview", icon: "⊞", label: "Multi-View" },
  { id: "vod", icon: "▶", label: "On-Demand" },
  { id: "search", icon: "🔍", label: "Search" },
  { id: "settings", icon: "⚙", label: "Settings" },
];

export function createLeftRail(): HTMLElement {
  const rail = el("nav", "left-rail glass-panel");
  rail.setAttribute("aria-label", "Primary Navigation");

  const buttons = new Map<string, HTMLButtonElement>();

  for (const item of NAV_ITEMS) {
    const btn = el("button", "rail-item");
    btn.append(el("span", "rail-icon", item.icon), el("span", "rail-label", item.label));
    btn.onclick = () => {
      if (item.id === "settings") {
        store.set({ drawerOpen: !store.get().drawerOpen });
      } else {
        store.set({ activeView: item.id, drawerOpen: false });
      }
    };
    buttons.set(item.id, btn);
    rail.appendChild(btn);
  }

  store.subscribe((s) => {
    for (const [id, btn] of buttons) {
      const isActive = id === "settings" ? s.drawerOpen : s.activeView === id && !s.drawerOpen;
      btn.classList.toggle("active", isActive);
    }
  });

  return rail;
}
