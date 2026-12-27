//! Optional host-wide NVIDIA counters. Never start external programs, create
//! a compute context or sample just because the chat view opened.
#[derive(Clone, Copy)]
pub struct Memory {
    pub free: u64,
    pub used: u64,
}
#[cfg(not(windows))]
pub fn sample() -> Option<Memory> {
    None
}

#[cfg(windows)]
pub fn sample() -> Option<Memory> {
    use libloading::os::windows::{Library, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use std::ffi::c_void;
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        total: u64,
        free: u64,
        used: u64,
    }
    type Init = unsafe extern "C" fn() -> i32;
    type Device = unsafe extern "C" fn(u32, *mut *mut c_void) -> i32;
    type Read = unsafe extern "C" fn(*mut c_void, *mut Counters) -> i32;
    // SAFETY: driver-provided system DLL only. These are the original NVML
    // memory ABI and v2 init/handle calls. Pointers stay within this scope,
    // with a matching shutdown before the library is released.
    unsafe {
        let driver = Library::load_with_flags("nvml.dll", LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let init = driver.get::<Init>("nvmlInit_v2").ok()?;
        let shutdown = driver.get::<Init>("nvmlShutdown").ok()?;
        let device = driver.get::<Device>("nvmlDeviceGetHandleByIndex_v2").ok()?;
        let read = driver.get::<Read>("nvmlDeviceGetMemoryInfo").ok()?;
        if init() != 0 {
            return None;
        }
        let mut handle = std::ptr::null_mut();
        let mut counters = Counters::default();
        let ok =
            device(0, &mut handle) == 0 && !handle.is_null() && read(handle, &mut counters) == 0;
        shutdown();
        (ok && counters.total > 0
            && counters.free <= counters.total
            && counters.used <= counters.total)
            .then_some(Memory {
                free: counters.free,
                used: counters.used,
            })
    }
}
