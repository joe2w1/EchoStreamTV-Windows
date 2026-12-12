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

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvEventEndFile {
    pub reason: c_int,
    pub error: c_int,
    pub playlist_entry_id: i64,
    pub playlist_insert_id: i64,
    pub playlist_insert_num_entries: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvEventLogMessage {
    pub prefix: *const c_char,
    pub level: *const c_char,
    pub text: *const c_char,
    pub log_level: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MpvEventProperty {
    pub name: *const c_char,
    pub format: c_int,
    pub data: *mut c_void,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub union MpvNodeUnion {
    pub string: *mut c_char,
    pub flag: c_int,
    pub int64: i64,
    pub double_: f64,
    pub list: *mut MpvNodeList,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct MpvNode {
    pub u: MpvNodeUnion,
    pub format: c_int,
}

#[repr(C)]
pub struct MpvNodeList {
    pub num: c_int,
    pub values: *mut MpvNode,
    pub keys: *mut *mut c_char,
}

pub const MPV_EVENT_NONE: c_int = 0;
pub const MPV_EVENT_SHUTDOWN: c_int = 1;
pub const MPV_EVENT_LOG_MESSAGE: c_int = 2;
pub const MPV_EVENT_START_FILE: c_int = 6;
pub const MPV_EVENT_END_FILE: c_int = 7;
pub const MPV_EVENT_FILE_LOADED: c_int = 8;
pub const MPV_EVENT_IDLE: c_int = 11;
pub const MPV_EVENT_VIDEO_RECONFIG: c_int = 17;
pub const MPV_EVENT_AUDIO_RECONFIG: c_int = 18;
pub const MPV_EVENT_SEEK: c_int = 20;
pub const MPV_EVENT_PLAYBACK_RESTART: c_int = 21;
pub const MPV_EVENT_PROPERTY_CHANGE: c_int = 22;

pub const MPV_FORMAT_NONE: c_int = 0;
pub const MPV_FORMAT_STRING: c_int = 1;
pub const MPV_FORMAT_FLAG: c_int = 3;
pub const MPV_FORMAT_INT64: c_int = 4;
pub const MPV_FORMAT_DOUBLE: c_int = 5;
pub const MPV_FORMAT_NODE: c_int = 6;
pub const MPV_FORMAT_NODE_ARRAY: c_int = 7;

pub const MPV_END_FILE_REASON_EOF: c_int = 0;
pub const MPV_END_FILE_REASON_STOP: c_int = 2;
pub const MPV_END_FILE_REASON_QUIT: c_int = 3;
pub const MPV_END_FILE_REASON_ERROR: c_int = 4;
pub const MPV_END_FILE_REASON_REDIRECT: c_int = 5;

#[derive(Debug, Clone, Copy)]
pub struct EndFileInfo {
    pub reason: c_int,
    pub error: c_int,
}

#[derive(Debug, Clone)]
pub struct LogMessageInfo {
    pub prefix: String,
    pub level: String,
    pub text: String,
    pub log_level: c_int,
}

#[derive(Debug, Clone)]
pub enum PropertyChangeValue {
    None,
    String(String),
    Flag(bool),
    Int64(i64),
    Double(f64),
}

#[derive(Debug, Clone)]
pub struct PropertyChangeInfo {
    pub name: String,
    pub value: PropertyChangeValue,
}

pub fn parse_end_file(ev: &MpvEvent) -> Option<EndFileInfo> {
    if ev.event_id != MPV_EVENT_END_FILE || ev.data.is_null() {
        return None;
    }
    let data = unsafe { &*(ev.data as *const MpvEventEndFile) };
    Some(EndFileInfo {
        reason: data.reason,
        error: data.error,
    })
}

pub fn parse_log_message(ev: &MpvEvent) -> Option<LogMessageInfo> {
    if ev.event_id != MPV_EVENT_LOG_MESSAGE || ev.data.is_null() {
        return None;
    }
    let data = unsafe { &*(ev.data as *const MpvEventLogMessage) };
    let prefix = if data.prefix.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(data.prefix).to_string_lossy().into_owned() }
    };
    let level = if data.level.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(data.level).to_string_lossy().into_owned() }
    };
    let text = if data.text.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(data.text).to_string_lossy().into_owned() }
    };
    Some(LogMessageInfo {
        prefix,
        level,
        text,
        log_level: data.log_level,
    })
}

pub fn parse_property_change(ev: &MpvEvent) -> Option<PropertyChangeInfo> {
    if ev.event_id != MPV_EVENT_PROPERTY_CHANGE || ev.data.is_null() {
        return None;
    }
    let prop = unsafe { &*(ev.data as *const MpvEventProperty) };
    if prop.name.is_null() {
        return None;
    }
    let name = unsafe { CStr::from_ptr(prop.name).to_string_lossy().into_owned() };
    let value = if prop.data.is_null() || prop.format == MPV_FORMAT_NONE {
        PropertyChangeValue::None
    } else {
        match prop.format {
            MPV_FORMAT_STRING => {
                let str_ptr = unsafe { *(prop.data as *const *const c_char) };
                if str_ptr.is_null() {
                    PropertyChangeValue::None
                } else {
                    let s = unsafe { CStr::from_ptr(str_ptr).to_string_lossy().into_owned() };
                    PropertyChangeValue::String(s)
                }
            }
            MPV_FORMAT_FLAG => {
                let v = unsafe { *(prop.data as *const c_int) };
                PropertyChangeValue::Flag(v != 0)
            }
            MPV_FORMAT_INT64 => {
                let v = unsafe { *(prop.data as *const i64) };
                PropertyChangeValue::Int64(v)
            }
            MPV_FORMAT_DOUBLE => {
                let v = unsafe { *(prop.data as *const f64) };
                PropertyChangeValue::Double(v)
            }
            _ => PropertyChangeValue::None,
        }
    };
    Some(PropertyChangeInfo { name, value })
}

type FnMpvCreate = unsafe extern "C" fn() -> *mut MpvHandle;
type FnMpvInitialize = unsafe extern "C" fn(*mut MpvHandle) -> c_int;
type FnMpvTerminateDestroy = unsafe extern "C" fn(*mut MpvHandle);
type FnMpvSetOption = unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvSetOptionString = unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvSetProperty = unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvSetPropertyString = unsafe extern "C" fn(*mut MpvHandle, *const c_char, *const c_char) -> c_int;
type FnMpvGetProperty = unsafe extern "C" fn(*mut MpvHandle, *const c_char, c_int, *mut c_void) -> c_int;
type FnMpvGetPropertyString = unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> *mut c_char;
type FnMpvFree = unsafe extern "C" fn(*mut c_void);
type FnMpvCommand = unsafe extern "C" fn(*mut MpvHandle, *const *const c_char) -> c_int;
type FnMpvCommandAsync = unsafe extern "C" fn(*mut MpvHandle, u64, *const *const c_char) -> c_int;
type FnMpvObserveProperty = unsafe extern "C" fn(*mut MpvHandle, u64, *const c_char, c_int) -> c_int;
type FnMpvWaitEvent = unsafe extern "C" fn(*mut MpvHandle, f64) -> *mut MpvEvent;
type FnMpvWakeup = unsafe extern "C" fn(*mut MpvHandle);
type FnMpvRequestLogMessages = unsafe extern "C" fn(*mut MpvHandle, *const c_char) -> c_int;

struct MpvApi {
    _lib: Library,
    create: FnMpvCreate,
    initialize: FnMpvInitialize,
    terminate_destroy: FnMpvTerminateDestroy,
    set_option: FnMpvSetOption,
    set_option_string: FnMpvSetOptionString,
    set_property: FnMpvSetProperty,
    set_property_string: FnMpvSetPropertyString,
    get_property: FnMpvGetProperty,
    get_property_string: FnMpvGetPropertyString,
    free: FnMpvFree,
    command: FnMpvCommand,
    command_async: FnMpvCommandAsync,
    observe_property: FnMpvObserveProperty,
    wait_event: FnMpvWaitEvent,
    wakeup: FnMpvWakeup,
    request_log_messages: FnMpvRequestLogMessages,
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
                    let set_option = *lib.get::<FnMpvSetOption>(b"mpv_set_option\0").map_err(|e| e.to_string())?;
                    let set_option_string = *lib.get::<FnMpvSetOptionString>(b"mpv_set_option_string\0").map_err(|e| e.to_string())?;
                    let set_property = *lib.get::<FnMpvSetProperty>(b"mpv_set_property\0").map_err(|e| e.to_string())?;
                    let set_property_string = *lib.get::<FnMpvSetPropertyString>(b"mpv_set_property_string\0").map_err(|e| e.to_string())?;
                    let get_property = *lib.get::<FnMpvGetProperty>(b"mpv_get_property\0").map_err(|e| e.to_string())?;
                    let get_property_string = *lib.get::<FnMpvGetPropertyString>(b"mpv_get_property_string\0").map_err(|e| e.to_string())?;
                    let free = *lib.get::<FnMpvFree>(b"mpv_free\0").map_err(|e| e.to_string())?;
                    let command = *lib.get::<FnMpvCommand>(b"mpv_command\0").map_err(|e| e.to_string())?;
                    let command_async = *lib.get::<FnMpvCommandAsync>(b"mpv_command_async\0").map_err(|e| e.to_string())?;
                    let observe_property = *lib.get::<FnMpvObserveProperty>(b"mpv_observe_property\0").map_err(|e| e.to_string())?;
                    let wait_event = *lib.get::<FnMpvWaitEvent>(b"mpv_wait_event\0").map_err(|e| e.to_string())?;
                    let wakeup = *lib.get::<FnMpvWakeup>(b"mpv_wakeup\0").map_err(|e| e.to_string())?;
                    let request_log_messages = *lib.get::<FnMpvRequestLogMessages>(b"mpv_request_log_messages\0").map_err(|e| e.to_string())?;
                    return Ok(MpvApi {
                        _lib: lib,
                        create,
                        initialize,
                        terminate_destroy,
                        set_option,
                        set_option_string,
                        set_property,
                        set_property_string,
                        get_property,
                        get_property_string,
                        free,
                        command,
                        command_async,
                        observe_property,
                        wait_event,
                        wakeup,
                        request_log_messages,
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

    pub fn set_option_i64(&self, name: &str, value: i64) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let mut v = value;
        let rc = unsafe {
            (self.api.set_option)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_INT64,
                &mut v as *mut i64 as *mut c_void,
            )
        };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_set_option({name}) failed ({rc})")));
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

    pub fn set_property_flag(&self, name: &str, value: bool) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let mut flag: c_int = if value { 1 } else { 0 };
        let rc = unsafe {
            (self.api.set_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut flag as *mut c_int as *mut c_void,
            )
        };
        if rc < 0 {
            return Err(AppError::Player(format!("mpv_set_property({name}, FLAG) failed ({rc})")));
        }
        Ok(())
    }

    pub fn set_property_string_list(&self, name: &str, items: &[String]) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let c_items: Vec<CString> = items
            .iter()
            .map(|s| CString::new(s.as_str()).map_err(|e| AppError::Player(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?;
        let mut nodes: Vec<MpvNode> = c_items
            .iter()
            .map(|c| MpvNode {
                u: MpvNodeUnion {
                    string: c.as_ptr() as *mut c_char,
                },
                format: MPV_FORMAT_STRING,
            })
            .collect();
        let mut list = MpvNodeList {
            num: nodes.len() as c_int,
            values: if nodes.is_empty() {
                std::ptr::null_mut()
            } else {
                nodes.as_mut_ptr()
            },
            keys: std::ptr::null_mut(),
        };
        let mut root = MpvNode {
            u: MpvNodeUnion { list: &mut list },
            format: MPV_FORMAT_NODE_ARRAY,
        };
        let rc = unsafe {
            (self.api.set_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_NODE,
                &mut root as *mut MpvNode as *mut c_void,
            )
        };
        if rc < 0 {
            return Err(AppError::Player(format!(
                "mpv_set_property({name}, NODE_ARRAY) failed ({rc})"
            )));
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

    pub fn get_property_f64(&self, name: &str) -> Option<f64> {
        let n = CString::new(name).ok()?;
        let mut out: f64 = 0.0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_DOUBLE,
                &mut out as *mut f64 as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(out)
        }
    }

    pub fn get_property_i64(&self, name: &str) -> Option<i64> {
        let n = CString::new(name).ok()?;
        let mut out: i64 = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_INT64,
                &mut out as *mut i64 as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(out)
        }
    }

    pub fn get_property_flag(&self, name: &str) -> Option<bool> {
        let n = CString::new(name).ok()?;
        let mut out: c_int = 0;
        let rc = unsafe {
            (self.api.get_property)(
                self.handle,
                n.as_ptr(),
                MPV_FORMAT_FLAG,
                &mut out as *mut c_int as *mut c_void,
            )
        };
        if rc < 0 {
            None
        } else {
            Some(out != 0)
        }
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
            return Err(AppError::Player(format!(
                "mpv_command({:?}) failed ({rc})",
                args.first()
            )));
        }
        Ok(())
    }

    pub fn command_async(&self, reply_userdata: u64, args: &[&str]) -> AppResult<()> {
        let cstrings: Vec<CString> = args
            .iter()
            .map(|a| CString::new(*a).map_err(|e| AppError::Player(e.to_string())))
            .collect::<AppResult<Vec<_>>>()?;
        let mut ptrs: Vec<*const c_char> = cstrings.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let rc = unsafe { (self.api.command_async)(self.handle, reply_userdata, ptrs.as_ptr()) };
        if rc < 0 {
            return Err(AppError::Player(format!(
                "mpv_command_async({:?}) failed ({rc})",
                args.first()
            )));
        }
        Ok(())
    }

    pub fn request_log_messages(&self, min_level: &str) -> AppResult<()> {
        let lvl = CString::new(min_level).map_err(|e| AppError::Player(e.to_string()))?;
        let rc = unsafe { (self.api.request_log_messages)(self.handle, lvl.as_ptr()) };
        if rc < 0 {
            return Err(AppError::Player(format!(
                "mpv_request_log_messages({min_level}) failed ({rc})"
            )));
        }
        Ok(())
    }

    pub fn observe_property(&self, userdata: u64, name: &str, format: c_int) -> AppResult<()> {
        let n = CString::new(name).map_err(|e| AppError::Player(e.to_string()))?;
        let rc = unsafe { (self.api.observe_property)(self.handle, userdata, n.as_ptr(), format) };
        if rc < 0 {
            return Err(AppError::Player(format!(
                "mpv_observe_property({name}) failed ({rc})"
            )));
        }
        Ok(())
    }

    pub fn observe_property_string(&self, userdata: u64, name: &str) -> AppResult<()> {
        self.observe_property(userdata, name, MPV_FORMAT_STRING)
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
        mpv.set_option_i64("wid", 0).expect("set_option_i64 wid");
        if mpv.set_option_string("background", "color").is_ok() {
            let _ = mpv.set_option_string("background-color", "#04070d");
        }
        mpv.request_log_messages("warn").expect("request_log_messages");
        mpv.initialize().expect("initialize");

        let ver = mpv.get_property_string("mpv-version");
        assert!(ver.is_some(), "expected mpv-version");

        mpv.set_property_flag("pause", false)
            .expect("set_property_flag pause");
        mpv.set_property_string_list("http-header-fields", &[])
            .expect("set_property_string_list empty");
        mpv.command_async(1, &["stop"]).expect("command_async stop");
    }
}
