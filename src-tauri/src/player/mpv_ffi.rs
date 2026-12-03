use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::PathBuf;
use std::sync::OnceLock;

use libloading::Library;

use crate::error::{AppError, AppResult};

#[repr(C)]
pub struct MpvHandle {
    _private: [u8; 0],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvEvent {
    pub event_id: c_int,
    pub error: c_int,
    pub reply_userdata: u64,
    pub data: *mut c_void,
}

pub const MPV_EVENT_NONE: c_int = 0;
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
pub const MPV_EVENT_START_FILE: c_int = 6;
pub const MPV_EVENT_END_FILE: c_int = 7;
pub const MPV_EVENT_FILE_LOADED: c_int = 8;
pub const MPV_EVENT_IDLE: c_int = 11;
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
pub const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

pub const MPV_FORMAT_STRING: c_int = 1;

type FnMpvCreate = unsafe extern "C" fn() -> *mut MpvHandle;
type FnMpvInitialize = unsafe extern "C" fn(*mut MpvHandle) -> c_int;
type FnMpvTerminateDestroy = unsafe extern "C" fn(*mut MpvHandle);
type FnMpvSetOptionString = unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvSetPropertyString = unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvGetPropertyString = unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> *mut c_char;
type FnMpvFree = unsafe extern "C" fn(*mut c_void);
type FnMpvCommand = unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int;
type FnMpvObserveProperty = unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int;
type FnMpvWaitEvent = unsafe extern "C" fn(*mut MpvHandle, f64) -> *mut MpvEvent;
type FnMpvWakeup = unsafe extern "C" fn(*mut MpvHandle);

struct MpvApi {
    _lib: Library,
    create: FnMpvCreate,
    initialize: FnMpvInitialize,
    terminate_destroy: FnMpvTerminateDestroy,
    set_option_string: FnMpvSetOptionString,
    set_property_string: FnMpvSetPropertyString,
    get_property_string: FnMpvGetPropertyString,
    free: FnMpvFree,
    command: FnMpvCommand,
    observe_property: FnMpvObserveProperty,
    wait_event: FnMpvWaitEvent,
    wakeup: FnMpvWakeup,
}

unsafe impl Send for MpvApi {}
unsafe impl Sync for MpvApi {}

fn find_libmpv_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("libmpv-2.dll"));
            candidates.push(dir.join("resources").join("libmpv-2.dll"));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("resources").join("libmpv-2.dll"));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("libmpv-2.dll"));
        candidates.push(cwd.join("src-tauri").join("resources").join("libmpv-2.dll"));
    }
    candidates.push(PathBuf::from("libmpv-2.dll"));
    candidates
}

fn load_api() -> AppResult<&'static MpvApi> {
    static API: OnceLock<Result<MpvApi, String>> = OnceLock::new();
    let res = API.get_or_init(|| {
        let mut last_err = String::from("libmpv-2.dll not found");
        for path in find_libmpv_paths() {
            if path.file_name().is_some() && path.is_absolute() && !path.exists() {
                continue;
            }
            match unsafe { Library::new(&path) } {
                Ok(lib) => unsafe {
                    let create = *lib.get::<FnMpvCreate>(b"mpv_create\0").map_err(|e| e.to_string())?;
                    let initialize = *lib.get::<FnMpvInitialize>(b"mpv_initialize\0").map_err(|e| e.to_string())?;
                    let terminate_destroy = *lib.get::<FnMpvTerminateDestroy>(b"mpv_terminate_destroy\0").map_err(|e| e.to_string())?;
                    let set_option_string = *lib.get::<FnMpvSetOptionString>(b"mpv_set_option_string\0").map_err(|e| e.to_string())?;
                    let set_property_string = *lib.get::<FnMpvSetPropertyString>(b"mpv_set_property_string\0").map_err(|e| e.to_string())?;
                    let get_property_string = *lib.get::<FnMpvGetPropertyString>(b"mpv_get_property_string\0").map_err(|e| e.to_string())?;
                    let free = *lib.get::<FnMpvFree>(b"mpv_free\0").map_err(|e| e.to_string())?;
                    let command = *lib.get::<FnMpvCommand>(b"mpv_command\0").map_err(|e| e.to_string())?;
                    let observe_property = *lib.get::<FnMpvObserveProperty>(b"mpv_observe_property\0").map_err(|e| e.to_string())?;
                    let wait_event = *lib.get::<FnMpvWaitEvent>(b"mpv_wait_event\0").map_err(|e| e.to_string())?;
                    let wakeup = *lib.get::<FnMpvWakeup>(b"mpv_wakeup\0").map_err(|e| e.to_string())?;
                    return Ok(MpvApi {
                        _lib: lib,
                        create,
                        initialize,
                        terminate_destroy,
                        set_option_string,
                        set_property_string,
                        get_property_string,
                        free,
                        command,
                        observe_property,
                        wait_event,
                        wakeup,
                    });
                },
                Err(e) => {
                    last_err = format!("Failed to load {}: {e}", path.display());
                }
            }
        }
        Err(last_err)
    });

    res.as_ref().map_err(|e| AppError::Player(e.clone()))
}

pub struct MpvInstance {
    api: &'static MpvApi,
    handle: *mut MpvHandle,
}

unsafe impl Send for MpvInstance {}
unsafe impl Sync for MpvInstance {}

impl MpvInstance {
    pub fn create_uninit() -> AppResult<Self> {
        let api = load_api()?;
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            return Err(AppError::Player("mpv_create returned null".into()));
        }
        Ok(Self { api, handle })
    }

    pub fn initialize(&self) -> AppResult<()> {
        let rc = unsafe { (self.api.initialize)(self.handle) };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_initialize failed ({rc})")));
        }
        Ok(())
    }

    pub fn set_option_string(&self, name: &str, value: &str) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let v = CString::new(value).map_err(|e| AppError::Player(e.to_string()))?;
        let rc = unsafe { (self.api.set_option_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_set_option_string({name}) failed ({rc})")));
        }
        Ok(())
    }

    pub fn set_property_string(&self, name: &str, value: &str) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let v = CString::new(value).map_err(|e| AppError::Player(e.to_string()))?;
        let rc = unsafe { (self.api.set_property_string)(self.handle, n.as_ptr(), v.as_ptr()) };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_set_property_string({name}) failed ({rc})")));
        }
        Ok(())
    }

    pub fn get_property_string(&self, name: &str) -> Option<String> {
        let n = CString::new(name).ok()?;
        let ptr = unsafe { (self.api.get_property_string)(self.handle, n.as_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() };
        unsafe { (self.api.free)(ptr as *mut c_void) };
        Some(s)
    }

    pub fn command(&self, args: &[&str]) -> AppResult<()> {
        let cstrings: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|e| AppError::Player(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?;
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let rc = unsafe { (self.api.command)(self.handle, ptrs.as_ptr()) };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_command({:?}) failed ({rc})", args.first())));
        }
        Ok(())
    }

    pub fn observe_property_string(&self, userdata: u64, name: &str) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let rc = unsafe { (self.api.observe_property)(self.handle, userdata, n.as_ptr(), MPV_FORMAT_STRING) };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_observe_property({name}) failed ({rc})")));
        }
        Ok(())
    }

    pub fn wait_event(&self, timeout_sec: f64) -> MpvEvent {
        let ev_ptr = unsafe { (self.api.wait_event)(self.handle, timeout_sec) };
        if ev_ptr.is_null() {
            MpvEvent {
                event_id: MPV_EVENT_NONE,
                error: 0,
                reply_userdata: 0,
                data: std::ptr::null_mut(),
            }
        } else {
            unsafe { *ev_ptr }
        }
    }

    pub fn wakeup(&self) {
        unsafe { (self.api.wakeup)(self.handle) };
    }
}

impl Drop for MpvInstance {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { (self.api.terminate_destroy)(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libmpv_loads_initializes_and_destroys() {
        let mpv = MpvInstance::create_uninit().expect("create_uninit");
        mpv.set_option_string("vo", "null").expect("set vo=null");
        mpv.set_option_string("ao", "null").expect("set ao=null");
        mpv.initialize().expect("initialize");
        let ver = mpv.get_property_string("mpv-version");
        assert!(ver.is_some(), "expected mpv-version");
    }
}
