import { promptParentalPin } from "../components/PinModal";
import { store, type ActiveView, type SettingsTab } from "./store";

// P3-15: the parental PIN is asked for before the view changes or the settings open, so VOD and
// Settings never render (or fetch) behind the prompt. The backend checks (P1-27, P1-28) remain the
// real enforcement; this keeps the UI from starting work it would then have to hide.

let promptOpen = false;

async function pinAllows(reason: string, scope: string): Promise<boolean> {
  if (promptOpen) return false; // one prompt at a time; a second click while it is open does nothing
  promptOpen = true;
  try {
    return await promptParentalPin(reason, { scope });
  } finally {
    promptOpen = false;
  }
}

/** Switches to `view` (closing the settings), after the PIN when VOD is locked. */
export async function navigateToView(view: ActiveView): Promise<boolean> {
  const s = store.get();
  // Downloads hold On-Demand titles: the same PIN (P4-11).
  if ((view === "vod" || view === "downloads") && s.activeView !== view && s.display.parentalLockVod) {
    if (!(await pinAllows("On-Demand (VOD) is locked behind Parental PIN.", "vod"))) return false;
  }
  store.set({ activeView: view, drawerOpen: false });
  return true;
}

/** Opens the settings (on `tab` if given), after the PIN when Settings are locked. */
export async function openSettingsDrawer(tab?: SettingsTab): Promise<boolean> {
  const s = store.get();
  if (!s.drawerOpen && s.display.parentalLockSettings) {
    if (!(await pinAllows("Settings are locked behind Parental PIN.", "settings"))) return false;
  }
  store.set(tab ? { drawerOpen: true, settingsTab: tab } : { drawerOpen: true });
  return true;
}

export function toggleSettingsDrawer(): void {
  if (store.get().drawerOpen) store.set({ drawerOpen: false });
  else void openSettingsDrawer();
}
