//! Raises this process's GPU scheduling priority class.
//!
//! Windows schedules GPU work from different processes by class. At "High",
//! TackleCast's decode, artifact reduction, Super Resolution and drawing are
//! scheduled ahead of normal-priority GPU work from other programs (browser
//! video, Discord, OBS, a game on the same PC). It does not make TackleCast's
//! own work faster when nothing else uses the GPU. "Realtime" needs special
//! privileges and can starve the desktop, so it is not used.
//!
//! The class is per process; Windows only keeps it once the process has a GPU
//! context, so it is applied after the renderer exists and again once capture
//! (and nvJPEG's CUDA context) is running.

use tracing::{info, warn};

/// D3DKMT_SCHEDULINGPRIORITYCLASS values (d3dkmthk.h).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum GpuPriority {
    Normal = 2,
    High = 4,
}

#[cfg(windows)]
pub fn apply(priority: GpuPriority) {
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use windows::Win32::System::Threading::GetCurrentProcess;

    type GetClass = unsafe extern "system" fn(windows::Win32::Foundation::HANDLE, *mut i32) -> i32;
    type SetClass = unsafe extern "system" fn(windows::Win32::Foundation::HANDLE, i32) -> i32;

    unsafe {
        // Documented gdi32 exports, loaded from the system directory only.
        let Ok(gdi32) = LoadLibraryExW(w!("gdi32.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            warn!("GPU priority: gdi32 unavailable");
            return;
        };
        let (Some(get), Some(set)) = (
            GetProcAddress(gdi32, s!("D3DKMTGetProcessSchedulingPriorityClass")),
            GetProcAddress(gdi32, s!("D3DKMTSetProcessSchedulingPriorityClass")),
        ) else {
            warn!("GPU priority: scheduling-class functions unavailable");
            return;
        };
        let get: GetClass = std::mem::transmute(get);
        let set: SetClass = std::mem::transmute(set);
        let process = GetCurrentProcess();
        let mut before = -1;
        let status = get(process, &mut before);
        if status < 0 {
            // No GPU context yet (STATUS_INVALID_PARAMETER); retried later.
            info!("GPU priority: not applied yet (status 0x{:08X})", status as u32);
            return;
        }
        if before == priority as i32 {
            return;
        }
        let status = set(process, priority as i32);
        let mut after = -1;
        let _ = get(process, &mut after);
        if status >= 0 && after == priority as i32 {
            info!("GPU priority: scheduling class {before} -> {after} ({priority:?})");
        } else {
            warn!("GPU priority: request for {priority:?} refused (status 0x{:08X}, class {after})", status as u32);
        }
    }
}

#[cfg(not(windows))]
pub fn apply(_: GpuPriority) {}
