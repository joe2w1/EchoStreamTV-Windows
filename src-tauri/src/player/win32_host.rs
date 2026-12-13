use serde::{Deserialize, Serialize};
use parking_lot::Mutex;

pub const MAX_MULTIVIEW_TILES: usize = 9;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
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
    use windows::Win32::Graphics::Gdi::{
        ClientToScreen, CreateSolidBrush, GetMonitorInfoW, MonitorFromWindow, MONITORINFO,
        MONITOR_DEFAULTTONEAREST,
    };
    use windows::Win32::Networking::WinInet::{InternetGetConnectedState, INTERNET_CONNECTION};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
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

    unsafe fn position_underlay_behind_main(
        u_hwnd: HWND,
        main: HWND,
        main_topmost: bool,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    ) {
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
        let _ = SetWindowPos(
            u_hwnd,
            main,
            x,
            y,
            w.max(1),
            h.max(1),
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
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

            if let Some(p) = primary_opt {
                let p_hwnd = HWND(p as *mut _);
                if state.primary_visible.load(Ordering::SeqCst) {
                    let (px, py, pw, ph) = if is_window_fullscreen(main, state) {
                        (pt.x, pt.y, w, h)
                    } else {
                        let dpi = GetDpiForWindow(main).max(96);
                        let titlebar_px = ((36 * dpi + 48) / 96) as i32;
                        (pt.x, pt.y + titlebar_px, w, (h - titlebar_px).max(1))
                    };
                    position_underlay_behind_main(p_hwnd, main, main_topmost, px, py, pw, ph);
                } else {
                    let _ = ShowWindow(p_hwnd, SW_HIDE);
                }
            }

            let rects = *state.tile_rects.lock();
            for (i, h_opt) in tiles_copy.iter().enumerate() {
                if let Some(t) = *h_opt {
                    let t_hwnd = HWND(t as *mut _);
                    if state.tile_visible[i].load(Ordering::SeqCst) {
                        let rect = rects[i];
                        position_underlay_behind_main(
                            t_hwnd,
                            main,
                            main_topmost,
                            pt.x + rect.x,
                            pt.y + rect.y,
                            rect.width.max(1),
                            rect.height.max(1),
                        );
                    } else {
                        let _ = ShowWindow(t_hwnd, SW_HIDE);
                    }
                }
            }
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

        let res = DefSubclassProc(hwnd, msg, wparam, lparam);

        if let Some(state) = state_opt {
            match msg {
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
                x: 0,
                y: 0,
                width: 320,
                height: 180,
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

pub use win_impl::{is_network_connected, VideoHostPool};
