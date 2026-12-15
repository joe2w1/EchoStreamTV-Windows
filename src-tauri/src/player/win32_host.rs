use serde::{Deserialize, Serialize};
use parking_lot::Mutex;

pub const MAX_MULTIVIEW_TILES: usize = 9;

/// A Multi-View tile's area in CSS pixels (DIPs) of the window's client area, unrounded (P3-11).
/// It is converted to physical pixels with the window's DPI each time the video windows are
/// placed, so a move to a display with another scale keeps tiles on their cutouts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl VideoRect {
    /// Physical `(x, y, width, height)` at `scale` (DPI / 96). Edges are scaled and rounded
    /// once, then the size is taken from them, so tiles that share a CSS edge share a pixel
    /// edge (IPTVnator `toNativeViewBounds`).
    pub fn to_physical(&self, scale: f64) -> (i32, i32, i32, i32) {
        let scale = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
        let fin = |v: f64| if v.is_finite() { v } else { 0.0 };
        let (x, y) = (fin(self.x), fin(self.y));
        let (w, h) = (fin(self.width).max(0.0), fin(self.height).max(0.0));
        let left = (x * scale).round() as i32;
        let top = (y * scale).round() as i32;
        let right = ((x + w) * scale).round() as i32;
        let bottom = ((y + h) * scale).round() as i32;
        (left, top, (right - left).max(1), (bottom - top).max(1))
    }
}

/// Where a video window is on screen (debug test hook, `debug_video_windows`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostWindowInfo {
    /// Tile index, or -1 for the primary player's window.
    pub index: i32,
    pub visible: bool,
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HostSnapshot {
    /// The main window's handle, so a test can restore it the way the taskbar does.
    pub main_hwnd: i64,
    pub dpi: u32,
    pub client_left: i32,
    pub client_top: i32,
    pub windows: Vec<HostWindowInfo>,
}

#[cfg(test)]
mod tests {
    use super::VideoRect;

    fn r(x: f64, y: f64, width: f64, height: f64) -> VideoRect {
        VideoRect { x, y, width, height }
    }

    #[test]
    fn to_physical_at_100_percent_rounds_edges() {
        assert_eq!(r(10.0, 20.0, 300.0, 200.0).to_physical(1.0), (10, 20, 300, 200));
        assert_eq!(r(10.4, 20.6, 300.3, 199.8).to_physical(1.0), (10, 21, 301, 199));
    }

    #[test]
    fn to_physical_scales_edges_not_sizes() {
        // 150%: 10.5 → 15.75 → 16; right edge (10.5 + 101.25) * 1.5 = 167.625 → 168.
        assert_eq!(r(10.5, 0.0, 101.25, 50.0).to_physical(1.5), (16, 0, 152, 75));
        assert_eq!(r(0.0, 0.0, 640.0, 360.0).to_physical(1.25), (0, 0, 800, 450));
        assert_eq!(r(0.0, 0.0, 640.0, 360.0).to_physical(1.75), (0, 0, 1120, 630));
    }

    #[test]
    fn every_edge_lands_on_its_scaled_css_edge() {
        // Each physical edge is the rounded scaled CSS edge, the same place the WebView draws
        // the tile's cutout edge, so neighbours never open a seam or overlap by a pixel.
        // Rounding x and width separately (the old JS path) misses in some of these cases.
        let mut per_field_misses = 0;
        for &scale in &[1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            for k in 0..60 {
                let x = 20.2 + k as f64 * 0.29;
                let w = 333.333 + k as f64 * 0.37;
                let (px, _, pw, _) = r(x, 40.0, w, 187.5).to_physical(scale);
                assert_eq!(px, (x * scale).round() as i32, "left, scale {scale}, k {k}");
                assert_eq!(px + pw, ((x + w) * scale).round() as i32, "right, scale {scale}, k {k}");
                let per_field_right = (x * scale).round() as i32 + (w * scale).round() as i32;
                if per_field_right != px + pw {
                    per_field_misses += 1;
                }
            }
        }
        assert!(per_field_misses > 0, "the cases should include ones that per-field rounding gets wrong");
    }

    #[test]
    fn to_physical_guards_bad_input() {
        assert_eq!(r(f64::NAN, 5.0, -3.0, 0.0).to_physical(0.0), (0, 5, 1, 1));
        assert_eq!(r(0.0, 0.0, 100.0, 100.0).to_physical(f64::INFINITY), (0, 0, 100, 100));
    }
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Once, OnceLock};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Dwm::{DwmGetCompositionTimingInfo, DWM_TIMING_INFO};
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, CreateSolidBrush, GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::Networking::WinInet::{InternetGetConnectedState, INTERNET_CONNECTION};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos,
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW,
        GetWindowRect, IsIconic, IsWindowVisible, PostMessageW, RegisterClassW,
        SendMessageTimeoutW, SetWindowLongPtrW, SetWindowPos, ShowWindow, GWLP_USERDATA,
        GWL_EXSTYLE, HWND_NOTOPMOST, HWND_TOPMOST, SMTO_ABORTIFHUNG, SMTO_NORMAL, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE, WM_ACTIVATE, WM_ACTIVATEAPP, WM_APP,
        WM_DESTROY, WM_ERASEBKGND, WM_EXITSIZEMOVE, WM_MOUSEACTIVATE, WM_MOVE, WM_NCHITTEST,
        WM_SHOWWINDOW, WM_SIZE, WM_WINDOWPOSCHANGED, WNDCLASSW, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const SYNC_MSG: u32 = WM_APP + 101;
    const WM_DPICHANGED: u32 = 0x02E0;
    const SUBCLASS_ID: usize = 0x4553_5456;
    const MA_NOACTIVATE: isize = 3;

    type PreDestroyHook = Box<dyn Fn() + Send + Sync>;

    static REGISTER_CLASS: Once = Once::new();
    static HOST_MAP: OnceLock<Mutex<HashMap<isize, Arc<HostSyncState>>>> = OnceLock::new();

    fn host_map() -> &'static Mutex<HashMap<isize, Arc<HostSyncState>>> {
        HOST_MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn class_name() -> Vec<u16> {
        "EchoStreamVideoHost\0".encode_utf16().collect()
    }

    struct HostSyncState {
        main_hwnd: isize,
        subclass_installed: AtomicBool,
        is_fullscreen: AtomicBool,
        pre_destroy_hook: Mutex<Option<PreDestroyHook>>,
        primary_hwnd: Mutex<Option<isize>>,
        primary_visible: AtomicBool,
        tile_hwnds: Mutex<[Option<isize>; MAX_MULTIVIEW_TILES]>,
        tile_visible: [AtomicBool; MAX_MULTIVIEW_TILES],
        tile_rects: Mutex<[VideoRect; MAX_MULTIVIEW_TILES]>,
        syncing: AtomicBool,
    }

    struct SyncGuard<'a>(&'a AtomicBool);

    impl Drop for SyncGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    unsafe extern "system" fn host_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE),
            WM_NCHITTEST => LRESULT(-1), // HTTRANSPARENT: pass mouse/wheel/dblclick to WebView2
            WM_ERASEBKGND => {
                if GetWindowLongPtrW(hwnd, GWLP_USERDATA) != 0 {
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    fn ensure_class_registered() {
        REGISTER_CLASS.call_once(|| unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = class_name();
            let brush = CreateSolidBrush(COLORREF(0x000D0704)); // #04070d in BGR
            let wc = WNDCLASSW {
                lpfnWndProc: Some(host_wnd_proc),
                hInstance: HINSTANCE(hinst.0),
                hbrBackground: brush,
                lpszClassName: PCWSTR(cls.as_ptr()),
                ..Default::default()
            };
            RegisterClassW(&wc);
        });
    }

    fn create_hidden_underlay_hwnd(x: i32, y: i32, w: i32, h: i32) -> Option<isize> {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = class_name();
            // hwndParent = None: Win32 forces owned WS_POPUP windows above their owner,
            // whereas transparent WebView2 compositing requires video HWNDs behind main_hwnd.
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT,
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WS_POPUP | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                x,
                y,
                w.max(1),
                h.max(1),
                None,
                None,
                HINSTANCE(hinst.0),
                None,
            )
            .ok()?;
            Some(hwnd.0 as isize)
        }
    }

    fn is_window_fullscreen(main: HWND, state: &HostSyncState) -> bool {
        if state.is_fullscreen.load(Ordering::SeqCst) {
            return true;
        }
        unsafe {
            let mut win_rc = RECT::default();
            if GetWindowRect(main, &mut win_rc).is_err() {
                return false;
            }
            let hmon = MonitorFromWindow(main, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return false;
            }
            let mon = mi.rcMonitor;
            win_rc.left <= mon.left
                && win_rc.top <= mon.top
                && win_rc.right >= mon.right
                && win_rc.bottom >= mon.bottom
        }
    }

    /// Puts an underlay in the main window's topmost band (rare: only when that changes).
    unsafe fn match_topmost_band(u_hwnd: HWND, main_topmost: bool) {
        let u_topmost = (GetWindowLongPtrW(u_hwnd, GWL_EXSTYLE) & (WS_EX_TOPMOST.0 as isize)) != 0;
        if u_topmost != main_topmost {
            let band = if main_topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let _ = SetWindowPos(
                u_hwnd,
                band,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    /// Places every visible underlay just behind the main window. Batched (P4-17), the moves go
    /// through one BeginDeferWindowPos/EndDeferWindowPos, which applies them together; otherwise
    /// one SetWindowPos each. Returns the number of placement calls made.
    unsafe fn place_underlays(main: HWND, main_topmost: bool, places: &[(HWND, i32, i32, i32, i32)]) -> u32 {
        for &(u, ..) in places {
            match_topmost_band(u, main_topmost);
        }
        if places.is_empty() {
            return 0;
        }
        if underlay_sync_batched() {
            if let Ok(mut hdwp) = BeginDeferWindowPos(places.len() as i32) {
                let mut ok = true;
                for &(u, x, y, w, h) in places {
                    match DeferWindowPos(hdwp, u, main, x, y, w.max(1), h.max(1), SWP_NOACTIVATE | SWP_SHOWWINDOW) {
                        Ok(next) => hdwp = next,
                        Err(_) => {
                            // The batch is gone (DeferWindowPos frees it on failure): place the
                            // windows one by one instead.
                            ok = false;
                            break;
                        }
                    }
                }
                if ok && EndDeferWindowPos(hdwp).is_ok() {
                    return 1;
                }
            }
        }
        for &(u, x, y, w, h) in places {
            let _ = SetWindowPos(u, main, x, y, w.max(1), h.max(1), SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        places.len() as u32
    }

    // ---- P4-17: underlay placement mode and the sync probe (debug builds) ----------------------

    /// How the underlays follow a move of the main window (P4-17). 0: one SetWindowPos each,
    /// after the main window's own handling of each message (as before); 1: one batch, same
    /// timing; 2: one batch, once per move, as soon as WM_WINDOWPOSCHANGED arrives (the move is
    /// final then), with no second pass for the WM_MOVE that it generates. WM_SIZE still syncs
    /// again after the window's own handling: a resize also moves the page's cutouts.
    static UNDERLAY_SYNC_MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
    const MODE_SEQUENTIAL: u8 = 0;
    const MODE_EARLY: u8 = 2;

    fn underlay_sync_batched() -> bool {
        UNDERLAY_SYNC_MODE.load(Ordering::Relaxed) != MODE_SEQUENTIAL
    }

    fn underlay_sync_early() -> bool {
        UNDERLAY_SYNC_MODE.load(Ordering::Relaxed) == MODE_EARLY
    }

    fn underlay_sync_mode_name() -> &'static str {
        match UNDERLAY_SYNC_MODE.load(Ordering::Relaxed) {
            MODE_SEQUENTIAL => "sequential",
            MODE_EARLY => "early",
            _ => "batched",
        }
    }

    #[derive(Default)]
    struct SyncProbe {
        active: bool,
        /// QPC when the main window's WM_WINDOWPOSCHANGED arrived, until a sync consumes it.
        pending_entry: Option<i64>,
        gaps_us: Vec<f64>,
        calls: Vec<u32>,
        straddles: u32,
        refresh_hz: f64,
    }

    static SYNC_PROBE: Mutex<Option<SyncProbe>> = Mutex::new(None);

    fn qpc() -> i64 {
        let mut t = 0i64;
        unsafe {
            let _ = QueryPerformanceCounter(&mut t);
        }
        t
    }

    fn probe_note_move() {
        if !cfg!(debug_assertions) {
            return;
        }
        if let Some(p) = SYNC_PROBE.lock().as_mut() {
            if p.active && p.pending_entry.is_none() {
                p.pending_entry = Some(qpc());
            }
        }
    }

    /// After a sync that placed underlays: how long they trailed the main window, and whether a
    /// DWM vblank fell in that gap (a composed frame could show the main window moved and the
    /// video not yet).
    fn probe_note_synced(calls: u32) {
        if !cfg!(debug_assertions) || calls == 0 {
            return;
        }
        let end = qpc();
        let mut guard = SYNC_PROBE.lock();
        let Some(p) = guard.as_mut() else { return };
        let Some(entry) = p.pending_entry.take() else { return };
        let mut freq = 0i64;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut freq);
        }
        let mut ti = DWM_TIMING_INFO { cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32, ..Default::default() };
        if unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut ti) }.is_ok() && ti.qpcRefreshPeriod > 0 {
            let period = ti.qpcRefreshPeriod as i64;
            let vblank = ti.qpcVBlank as i64;
            // The last vblank at or before `end`.
            let last = vblank + (end - vblank).div_euclid(period) * period;
            if last > entry {
                p.straddles += 1;
            }
            p.refresh_hz = freq as f64 / period as f64;
        }
        p.gaps_us.push((end - entry) as f64 * 1e6 / freq.max(1) as f64);
        p.calls.push(calls);
    }

    /// Debug builds: starts (`start`), or stops and reports (`stop`), the sync probe; `early`,
    /// `batched` or `sequential` picks the placement mode for the next syncs.
    pub fn debug_underlay_sync(action: &str) -> Result<serde_json::Value, String> {
        if !cfg!(debug_assertions) {
            return Err("debug builds only".into());
        }
        match action {
            "sequential" => UNDERLAY_SYNC_MODE.store(MODE_SEQUENTIAL, Ordering::Relaxed),
            "batched" => UNDERLAY_SYNC_MODE.store(1, Ordering::Relaxed),
            "early" => UNDERLAY_SYNC_MODE.store(MODE_EARLY, Ordering::Relaxed),
            "start" => *SYNC_PROBE.lock() = Some(SyncProbe { active: true, ..Default::default() }),
            "stop" => {
                let p = SYNC_PROBE.lock().take().unwrap_or_default();
                let mut g = p.gaps_us.clone();
                g.sort_by(|a, b| a.total_cmp(b));
                let pct = |q: f64| if g.is_empty() { 0.0 } else { g[((q * g.len() as f64).ceil() as usize).clamp(1, g.len()) - 1] };
                let n = g.len();
                return Ok(serde_json::json!({
                    "mode": underlay_sync_mode_name(),
                    "samples": n,
                    "gapUsP50": pct(0.5), "gapUsP95": pct(0.95), "gapUsMax": g.last().copied().unwrap_or(0.0),
                    "straddles": p.straddles,
                    "straddlePct": if n > 0 { p.straddles as f64 * 100.0 / n as f64 } else { 0.0 },
                    "callsPerSync": if n > 0 { p.calls.iter().sum::<u32>() as f64 / n as f64 } else { 0.0 },
                    "refreshHz": p.refresh_hz,
                }));
            }
            _ => return Err(format!("unknown action {action}")),
        }
        Ok(serde_json::json!({ "mode": underlay_sync_mode_name() }))
    }

    /// Where the primary video window belongs: the client area below the 36 px title bar, or
    /// all of it in fullscreen. None while the main window is minimized or hidden.
    unsafe fn primary_target_rect(main: HWND, state: &HostSyncState) -> Option<(i32, i32, i32, i32)> {
        if IsIconic(main).as_bool() || !IsWindowVisible(main).as_bool() {
            return None;
        }
        let mut rc = RECT::default();
        GetClientRect(main, &mut rc).ok()?;
        let mut pt = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(main, &mut pt);
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        Some(if is_window_fullscreen(main, state) {
            (pt.x, pt.y, w, h)
        } else {
            let dpi = GetDpiForWindow(main).max(96);
            let titlebar_px = ((36 * dpi + 48) / 96) as i32;
            (pt.x, pt.y + titlebar_px, w, (h - titlebar_px).max(1))
        })
    }

    fn sync_all_on_ui_thread(state: &HostSyncState) {
        if state
            .syncing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let _guard = SyncGuard(&state.syncing);

        let main = HWND(state.main_hwnd as *mut _);
        let primary_opt = *state.primary_hwnd.lock();
        let tiles_copy = *state.tile_hwnds.lock();

        unsafe {
            if IsIconic(main).as_bool() || !IsWindowVisible(main).as_bool() {
                if let Some(p) = primary_opt {
                    let _ = ShowWindow(HWND(p as *mut _), SW_HIDE);
                }
                for h_opt in tiles_copy.iter() {
                    if let Some(h) = *h_opt {
                        let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
                    }
                }
                return;
            }

            let mut rc = RECT::default();
            if GetClientRect(main, &mut rc).is_err() {
                return;
            }
            let mut pt = POINT { x: 0, y: 0 };
            let _ = ClientToScreen(main, &mut pt);
            let w = (rc.right - rc.left).max(1);
            let h = (rc.bottom - rc.top).max(1);

            let main_topmost =
                (GetWindowLongPtrW(main, GWL_EXSTYLE) & (WS_EX_TOPMOST.0 as isize)) != 0;
            let mut places: Vec<(HWND, i32, i32, i32, i32)> = Vec::with_capacity(1 + MAX_MULTIVIEW_TILES);

            if let Some(p) = primary_opt {
                let p_hwnd = HWND(p as *mut _);
                if state.primary_visible.load(Ordering::SeqCst) {
                    let (px, py, pw, ph) = primary_target_rect(main, state).unwrap_or((pt.x, pt.y, w, h));
                    places.push((p_hwnd, px, py, pw, ph));
                } else {
                    let _ = ShowWindow(p_hwnd, SW_HIDE);
                }
            }

            let rects = *state.tile_rects.lock();
            // P3-11: tile rects are DIPs; scale with the window's DPI now, so a sync after
            // WM_DPICHANGED places the tiles for the new display before the page resyncs.
            let tile_scale = GetDpiForWindow(main).max(1) as f64 / 96.0;
            for (i, h_opt) in tiles_copy.iter().enumerate() {
                if let Some(t) = *h_opt {
                    let t_hwnd = HWND(t as *mut _);
                    if state.tile_visible[i].load(Ordering::SeqCst) {
                        let (rx, ry, rw, rh) = rects[i].to_physical(tile_scale);
                        places.push((t_hwnd, pt.x + rx, pt.y + ry, rw, rh));
                    } else {
                        let _ = ShowWindow(t_hwnd, SW_HIDE);
                    }
                }
            }
            let calls = place_underlays(main, main_topmost, &places);
            probe_note_synced(calls);
        }
    }

    fn destroy_host_windows(state: &HostSyncState) {
        if let Some(h) = state.primary_hwnd.lock().take() {
            unsafe {
                let _ = DestroyWindow(HWND(h as *mut _));
            }
        }
        let mut tiles = state.tile_hwnds.lock();
        for slot in tiles.iter_mut() {
            if let Some(h) = slot.take() {
                unsafe {
                    let _ = DestroyWindow(HWND(h as *mut _));
                }
            }
        }
    }

    unsafe extern "system" fn main_subclass_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _uid_subclass: usize,
        _dw_ref_data: usize,
    ) -> LRESULT {
        let key = hwnd.0 as isize;
        let state_opt = host_map().lock().get(&key).cloned();

        if msg == WM_DESTROY {
            if let Some(state) = state_opt {
                if let Some(hook) = state.pre_destroy_hook.lock().take() {
                    hook();
                }
                destroy_host_windows(&state);
                if state.subclass_installed.swap(false, Ordering::SeqCst) {
                    let _ = RemoveWindowSubclass(hwnd, Some(main_subclass_proc), SUBCLASS_ID);
                }
                host_map().lock().remove(&key);
            }
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }

        let early = underlay_sync_early();
        if msg == WM_WINDOWPOSCHANGED {
            if let Some(state) = state_opt.as_ref() {
                probe_note_move();
                // The main window's move is final when WM_WINDOWPOSCHANGED arrives: place the
                // video windows now, before the window's own handling (WebView2 and the WM_MOVE
                // and WM_SIZE it sends), so they trail it by as little as possible (P4-17).
                if early {
                    sync_all_on_ui_thread(state);
                }
            }
        }
        let res = DefSubclassProc(hwnd, msg, wparam, lparam);

        if let Some(state) = state_opt {
            match msg {
                // Already placed above, for the move these come from.
                WM_WINDOWPOSCHANGED | WM_MOVE if early => {}
                WM_WINDOWPOSCHANGED
                | WM_MOVE
                | WM_SIZE
                | WM_SHOWWINDOW
                | WM_ACTIVATE
                | WM_ACTIVATEAPP
                | WM_EXITSIZEMOVE
                | WM_DPICHANGED
                | SYNC_MSG => {
                    sync_all_on_ui_thread(&state);
                }
                _ => {}
            }
        }

        res
    }

    pub struct VideoHostPool {
        state: Arc<HostSyncState>,
    }

    impl VideoHostPool {
        /// Must be called on the main UI thread (inside Tauri `setup`).
        /// Eagerly creates all top-level underlay HWNDs on the UI thread and
        /// subclasses `parent_hwnd` so DWM Z-order and bounds stay synchronized.
        pub fn new(parent_hwnd: isize) -> Self {
            ensure_class_registered();
            let primary = if parent_hwnd != 0 {
                create_hidden_underlay_hwnd(0, 0, 1440, 860)
            } else {
                None
            };
            let tiles: [Option<isize>; MAX_MULTIVIEW_TILES] = if parent_hwnd != 0 {
                std::array::from_fn(|i| {
                    let col = (i % 3) as i32;
                    let row = (i / 3) as i32;
                    create_hidden_underlay_hwnd(col * 320, row * 180, 320, 180)
                })
            } else {
                [None; MAX_MULTIVIEW_TILES]
            };

            let default_rect = VideoRect {
                x: 0.0,
                y: 0.0,
                width: 320.0,
                height: 180.0,
            };

            let state = Arc::new(HostSyncState {
                main_hwnd: parent_hwnd,
                subclass_installed: AtomicBool::new(false),
                is_fullscreen: AtomicBool::new(false),
                pre_destroy_hook: Mutex::new(None),
                primary_hwnd: Mutex::new(primary),
                primary_visible: AtomicBool::new(false),
                tile_hwnds: Mutex::new(tiles),
                tile_visible: std::array::from_fn(|_| AtomicBool::new(false)),
                tile_rects: Mutex::new([default_rect; MAX_MULTIVIEW_TILES]),
                syncing: AtomicBool::new(false),
            });

            if parent_hwnd != 0 {
                host_map()
                    .lock()
                    .insert(parent_hwnd, Arc::clone(&state));
                unsafe {
                    if SetWindowSubclass(
                        HWND(parent_hwnd as *mut _),
                        Some(main_subclass_proc),
                        SUBCLASS_ID,
                        0,
                    )
                    .as_bool()
                    {
                        state.subclass_installed.store(true, Ordering::SeqCst);
                    }
                }
            }

            Self { state }
        }

        pub fn set_pre_destroy_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
            *self.state.pre_destroy_hook.lock() = Some(Box::new(hook));
        }

        fn post_sync(&self) {
            if self.state.main_hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(
                        HWND(self.state.main_hwnd as *mut _),
                        SYNC_MSG,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }

        pub fn ensure_primary_hwnd(&self) -> Option<isize> {
            *self.state.primary_hwnd.lock()
        }

        pub fn set_primary_visible(&self, visible: bool) {
            self.state.primary_visible.store(visible, Ordering::SeqCst);
            self.post_sync();
        }

        pub fn set_primary_rendering_active(&self, active: bool) {
            if let Some(h) = *self.state.primary_hwnd.lock() {
                unsafe {
                    SetWindowLongPtrW(HWND(h as *mut _), GWLP_USERDATA, if active { 1 } else { 0 });
                }
            }
        }

        pub fn sync_primary_to_parent(&self) {
            self.post_sync();
        }

        pub fn sync_primary_now(&self) {
            if self.state.main_hwnd != 0 {
                unsafe {
                    let _ = SendMessageTimeoutW(
                        HWND(self.state.main_hwnd as *mut _),
                        SYNC_MSG,
                        WPARAM(0),
                        LPARAM(0),
                        SMTO_ABORTIFHUNG | SMTO_NORMAL,
                        500,
                        None,
                    );
                }
            }
        }

        /// Places the primary video window for a new stream (P3-23). A zap while the window is
        /// already shown where it belongs needs nothing; if only its place changed, the
        /// asynchronous sync is enough. Only the first show waits for the UI thread, which can
        /// be busy for hundreds of ms (large IPC replies during a catalog refresh). Returns how
        /// it was done: "skip", "post" or "wait".
        pub fn sync_primary_for_play(&self) -> &'static str {
            if self.state.main_hwnd == 0 {
                return "none";
            }
            let main = HWND(self.state.main_hwnd as *mut _);
            if let Some(p) = *self.state.primary_hwnd.lock() {
                let p_hwnd = HWND(p as *mut _);
                unsafe {
                    if IsWindowVisible(p_hwnd).as_bool() {
                        if let Some((x, y, w, h)) = primary_target_rect(main, &self.state) {
                            let mut rc = RECT::default();
                            if GetWindowRect(p_hwnd, &mut rc).is_ok()
                                && (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top) == (x, y, w, h)
                            {
                                return "skip";
                            }
                        }
                        self.post_sync();
                        return "post";
                    }
                }
            }
            self.sync_primary_now();
            "wait"
        }

        pub fn set_fullscreen(&self, fullscreen: bool) {
            self.state.is_fullscreen.store(fullscreen, Ordering::SeqCst);
            self.post_sync();
        }

        pub fn ensure_tile_hwnd(&self, index: usize, rect: VideoRect) -> Option<isize> {
            if index >= MAX_MULTIVIEW_TILES {
                return None;
            }
            {
                let mut rects = self.state.tile_rects.lock();
                rects[index] = rect;
            }
            self.state.tile_visible[index].store(true, Ordering::SeqCst);
            self.post_sync();
            self.state.tile_hwnds.lock()[index]
        }

        pub fn update_tile_rect_if_visible(&self, index: usize, rect: VideoRect) {
            if index >= MAX_MULTIVIEW_TILES {
                return;
            }
            {
                let mut rects = self.state.tile_rects.lock();
                rects[index] = rect;
            }
            self.post_sync();
        }

        pub fn tile_visible(&self, index: usize) -> bool {
            index < MAX_MULTIVIEW_TILES && self.state.tile_visible[index].load(Ordering::SeqCst)
        }

        pub fn hide_tile(&self, index: usize) {
            if index >= MAX_MULTIVIEW_TILES {
                return;
            }
            self.state.tile_visible[index].store(false, Ordering::SeqCst);
            if let Some(h) = self.state.tile_hwnds.lock()[index] {
                unsafe {
                    SetWindowLongPtrW(HWND(h as *mut _), GWLP_USERDATA, 0);
                }
            }
            self.sync_primary_now();
        }

        pub fn hide_tiles_from(&self, active_count: usize) {
            if active_count >= MAX_MULTIVIEW_TILES {
                return;
            }
            let hwnds = *self.state.tile_hwnds.lock();
            for i in active_count..MAX_MULTIVIEW_TILES {
                self.state.tile_visible[i].store(false, Ordering::SeqCst);
                if let Some(h) = hwnds[i] {
                    unsafe {
                        SetWindowLongPtrW(HWND(h as *mut _), GWLP_USERDATA, 0);
                    }
                }
            }
            self.sync_primary_now();
        }

        pub fn set_tile_rendering_active(&self, index: usize, active: bool) {
            if index >= MAX_MULTIVIEW_TILES {
                return;
            }
            if let Some(h) = self.state.tile_hwnds.lock()[index] {
                unsafe {
                    SetWindowLongPtrW(HWND(h as *mut _), GWLP_USERDATA, if active { 1 } else { 0 });
                }
            }
        }

        pub fn hide_all_tiles(&self) {
            self.hide_tiles_from(0);
        }

        pub fn destroy_all_host_windows(&self) {
            destroy_host_windows(&self.state);
        }

        /// Hides every video window at once. They are unowned popups, so hiding the main window
        /// does not hide them (P1-21). UI thread only.
        pub fn hide_all_host_windows(&self) {
            let primary = *self.state.primary_hwnd.lock();
            let tiles = *self.state.tile_hwnds.lock();
            unsafe {
                for h in primary.into_iter().chain(tiles.into_iter().flatten()) {
                    let _ = ShowWindow(HWND(h as *mut _), SW_HIDE);
                }
            }
        }

        /// Debug test hook: each video window's visibility and screen rect, with the main
        /// window's DPI and client origin.
        pub fn debug_snapshot(&self) -> super::HostSnapshot {
            let main = HWND(self.state.main_hwnd as *mut _);
            let primary = *self.state.primary_hwnd.lock();
            let tiles = *self.state.tile_hwnds.lock();
            let info = |index: i32, h: isize| unsafe {
                let hwnd = HWND(h as *mut _);
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                super::HostWindowInfo {
                    index,
                    visible: IsWindowVisible(hwnd).as_bool(),
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                }
            };
            let mut windows = Vec::new();
            if let Some(p) = primary {
                windows.push(info(-1, p));
            }
            for (i, h) in tiles.iter().enumerate() {
                if let Some(h) = *h {
                    windows.push(info(i as i32, h));
                }
            }
            let mut pt = POINT { x: 0, y: 0 };
            unsafe {
                let _ = ClientToScreen(main, &mut pt);
            }
            super::HostSnapshot {
                main_hwnd: self.state.main_hwnd as i64,
                dpi: unsafe { GetDpiForWindow(main) },
                client_left: pt.x,
                client_top: pt.y,
                windows,
            }
        }

        pub fn parent_client_size(&self) -> (i32, i32) {
            unsafe {
                let mut rc = RECT::default();
                if GetClientRect(HWND(self.state.main_hwnd as *mut _), &mut rc).is_ok() {
                    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
                } else {
                    (1440, 860)
                }
            }
        }
    }

    impl Drop for VideoHostPool {
        fn drop(&mut self) {
            let key = self.state.main_hwnd;
            if key != 0 {
                host_map().lock().remove(&key);
                if self.state.subclass_installed.swap(false, Ordering::SeqCst) {
                    unsafe {
                        let _ = RemoveWindowSubclass(
                            HWND(key as *mut _),
                            Some(main_subclass_proc),
                            SUBCLASS_ID,
                        );
                    }
                }
            }
            destroy_host_windows(&self.state);
        }
    }

    pub fn is_network_connected() -> bool {
        let mut flags = INTERNET_CONNECTION::default();
        unsafe { InternetGetConnectedState(&mut flags, 0).is_ok() }
    }
}

pub use win_impl::{debug_underlay_sync, is_network_connected, VideoHostPool};
