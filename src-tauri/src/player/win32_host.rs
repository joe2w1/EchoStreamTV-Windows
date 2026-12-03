use serde::{Deserialize, Serialize};
use std::sync::Mutex;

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
    use std::sync::Once;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::CreateSolidBrush;
    use windows::Win32::Networking::WinInet::{InternetGetConnectedState, INTERNET_CONNECTION};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, RegisterClassW,
        SetWindowPos, ShowWindowAsync, HWND_BOTTOM, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SW_HIDE,
        SW_SHOWNOACTIVATE, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS,
    };

    static REGISTER_CLASS: Once = Once::new();

    fn class_name() -> Vec<u16> {
        "EchoStreamVideoHost\0".encode_utf16().collect()
    }

    unsafe extern "system" fn host_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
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

    fn create_hidden_child_hwnd(parent_hwnd: isize, x: i32, y: i32, w: i32, h: i32) -> Option<isize> {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cls = class_name();
            let parent = HWND(parent_hwnd as *mut _);
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(cls.as_ptr()),
                PCWSTR::null(),
                WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
                x,
                y,
                w.max(1),
                h.max(1),
                parent,
                None,
                HINSTANCE(hinst.0),
                None,
            )
            .ok()?;
            let _ = SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_NOACTIVATE,
            );
            Some(hwnd.0 as isize)
        }
    }

    pub struct VideoHostPool {
        parent_hwnd: isize,
        primary: Mutex<Option<isize>>,
        tiles: Mutex<[Option<isize>; 4]>,
    }

    impl VideoHostPool {
        /// Must be called on the main UI thread (inside Tauri `setup`).
        /// Eagerly creates all child HWNDs on the UI thread so worker threads
        /// never call `CreateWindowExW` across threads.
        pub fn new(parent_hwnd: isize) -> Self {
            ensure_class_registered();
            let primary = if parent_hwnd != 0 {
                create_hidden_child_hwnd(parent_hwnd, 0, 0, 1440, 860)
            } else {
                None
            };
            let tiles = if parent_hwnd != 0 {
                [
                    create_hidden_child_hwnd(parent_hwnd, 0, 0, 320, 180),
                    create_hidden_child_hwnd(parent_hwnd, 320, 0, 320, 180),
                    create_hidden_child_hwnd(parent_hwnd, 0, 180, 320, 180),
                    create_hidden_child_hwnd(parent_hwnd, 320, 180, 320, 180),
                ]
            } else {
                [None; 4]
            };
            Self {
                parent_hwnd,
                primary: Mutex::new(primary),
                tiles: Mutex::new(tiles),
            }
        }

        pub fn ensure_primary_hwnd(&self) -> Option<isize> {
            *self.primary.lock().unwrap()
        }

        pub fn set_primary_visible(&self, visible: bool) {
            if let Some(h) = *self.primary.lock().unwrap() {
                unsafe {
                    let _ = ShowWindowAsync(
                        HWND(h as *mut _),
                        if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                    );
                }
            }
        }

        pub fn sync_primary_to_parent(&self) {
            let (w, h) = self.parent_client_size();
            if let Some(hwnd_val) = *self.primary.lock().unwrap() {
                unsafe {
                    let _ = SetWindowPos(
                        HWND(hwnd_val as *mut _),
                        HWND_BOTTOM,
                        0,
                        0,
                        w.max(1),
                        h.max(1),
                        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE,
                    );
                }
            }
        }

        pub fn ensure_tile_hwnd(&self, index: usize, rect: VideoRect) -> Option<isize> {
            if index >= 4 {
                return None;
            }
            let tiles = self.tiles.lock().unwrap();
            if let Some(h) = tiles[index] {
                unsafe {
                    let _ = SetWindowPos(
                        HWND(h as *mut _),
                        HWND_BOTTOM,
                        rect.x,
                        rect.y,
                        rect.width.max(1),
                        rect.height.max(1),
                        SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE,
                    );
                    let _ = ShowWindowAsync(HWND(h as *mut _), SW_SHOWNOACTIVATE);
                }
                return Some(h);
            }
            None
        }

        pub fn hide_all_tiles(&self) {
            let tiles = self.tiles.lock().unwrap();
            for h_opt in tiles.iter() {
                if let Some(h) = *h_opt {
                    unsafe {
                        let _ = ShowWindowAsync(HWND(h as *mut _), SW_HIDE);
                    }
                }
            }
        }

        pub fn parent_client_size(&self) -> (i32, i32) {
            unsafe {
                let mut rc = RECT::default();
                if GetClientRect(HWND(self.parent_hwnd as *mut _), &mut rc).is_ok() {
                    ((rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1))
                } else {
                    (1440, 860)
                }
            }
        }
    }

    impl Drop for VideoHostPool {
        fn drop(&mut self) {
            if let Some(h) = self.primary.lock().unwrap().take() {
                unsafe {
                    let _ = DestroyWindow(HWND(h as *mut _));
                }
            }
            let mut tiles = self.tiles.lock().unwrap();
            for slot in tiles.iter_mut() {
                if let Some(h) = slot.take() {
                    unsafe {
                        let _ = DestroyWindow(HWND(h as *mut _));
                    }
                }
            }
        }
    }

    pub fn is_network_connected() -> bool {
        let mut flags = INTERNET_CONNECTION::default();
        unsafe { InternetGetConnectedState(&mut flags, 0).is_ok() }
    }
}

pub use win_impl::{is_network_connected, VideoHostPool};
