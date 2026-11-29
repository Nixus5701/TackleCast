//! Darkens the monitors TackleCast is not on, and restores them.
//!
//! Two methods:
//!
//! - **Blackout** (default): covers each other monitor with a black,
//!   always-on-top window that never takes focus, and sets the monitor's
//!   brightness to 0 over DDC/CI (saving the old value). The monitor keeps
//!   its signal and its place in the Windows desktop, so nothing can wake it
//!   or rearrange the layout. An OLED shows true black; an LCD's backlight
//!   drops to its minimum.
//! - **Standby**: VESA power mode "DPM off" over DDC/CI (VCP 0xD6 = 4). Real
//!   standby, but many monitors wake straight back up because the PC is
//!   still sending them a picture.
//!
//! Hard power-off (0xD6 = 5) is never used: some monitors then detach from
//! Windows, which moves the primary display and rearranges the desktop.
//!
//! Some monitors (or other monitor-control software) put the brightness back
//! on their own after a while, so while a monitor is blacked out its
//! brightness is checked every few seconds and set back to 0 if it changed.
//!
//! DDC/CI calls take tens of milliseconds, so all of this runs on a worker
//! thread with its own message loop (it owns the black windows). Saved
//! brightness is also written to a file and restored at the next start if
//! TackleCast exits without restoring it.

use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::twinkle_tray::TwinkleTray;

pub use crate::settings::SleepMethod;

/// A monitor as winit reports it: HMONITOR, device name and desktop rectangle
/// in physical pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorId {
    pub handle: isize,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

enum Command {
    /// Monitors, method, and whether to close Twinkle Tray first.
    Sleep(Vec<MonitorId>, SleepMethod, bool),
    WakeAll,
    Quit,
}

const VCP_BRIGHTNESS: u8 = 0x10;
const VCP_POWER_MODE: u8 = 0xD6;
const POWER_ON: u32 = 1;
/// "DPM off": standby with the monitor still attached. Not 5 (hard off).
const POWER_STANDBY: u32 = 4;
/// How often a blacked-out monitor's brightness is checked.
const BRIGHTNESS_CHECK: Duration = Duration::from_secs(5);
/// Brightness resets logged per darkening, so a tug of war with another
/// program doesn't flood the log.
const MAX_LOGGED_RESETS: u32 = 10;

/// Brightness to put back, also persisted in case TackleCast doesn't exit
/// cleanly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedBrightness {
    device: String,
    /// Index among the physical monitors behind the device.
    index: usize,
    value: u32,
}

/// One darkened monitor and how to restore it.
struct Darkened {
    monitor: MonitorId,
    method: SleepMethod,
    window: Option<platform::Blackout>,
}

pub struct MonitorSleeper {
    commands: Sender<Command>,
    status: Receiver<String>,
    worker: Option<JoinHandle<()>>,
}

impl MonitorSleeper {
    /// `restore_file` holds brightness values to put back; any left over from
    /// a previous run are restored immediately.
    pub fn new(restore_file: PathBuf) -> Self {
        let (commands, command_rx) = channel();
        let (status_tx, status) = channel();
        let worker = thread::Builder::new()
            .name("monitor-sleep".into())
            .spawn(move || run(command_rx, status_tx, restore_file))
            .ok();
        Self { commands, status, worker }
    }

    /// Darkens `monitors`. With `close_twinkle_tray`, Twinkle Tray is closed
    /// first (once per session) and started again when TackleCast exits.
    pub fn sleep(&self, monitors: Vec<MonitorId>, method: SleepMethod, close_twinkle_tray: bool) {
        let _ = self.commands.send(Command::Sleep(monitors, method, close_twinkle_tray));
    }

    pub fn wake_all(&self) {
        let _ = self.commands.send(Command::WakeAll);
    }

    /// The latest status message from the worker, if a new one arrived.
    pub fn latest_status(&self) -> Option<String> {
        self.status.try_iter().last()
    }

    /// Restores every darkened monitor and waits (briefly) for it.
    pub fn shutdown(&mut self) {
        let _ = self.commands.send(Command::WakeAll);
        let _ = self.commands.send(Command::Quit);
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if worker.is_finished() {
                let _ = worker.join();
            } else {
                warn!("monitor restore did not finish before exit");
            }
        }
    }
}

impl Drop for MonitorSleeper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(commands: Receiver<Command>, status: Sender<String>, restore_file: PathBuf) {
    restore_leftovers(&restore_file);
    let mut twinkle_tray = TwinkleTray::new(restore_file.with_file_name("tacklecast_twinkle_restore.json"));
    let mut darkened: Vec<Darkened> = Vec::new();
    let mut saved: Vec<SavedBrightness> = Vec::new();
    let mut next_check = Instant::now() + BRIGHTNESS_CHECK;
    let mut resets_logged = 0_u32;
    loop {
        // Short timeout so the black windows' messages keep being pumped.
        let command = match commands.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => Some(command),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Command::Quit),
        };
        platform::pump_messages();
        if Instant::now() >= next_check {
            keep_dimmed(&darkened, &saved, &mut resets_logged);
            next_check = Instant::now() + BRIGHTNESS_CHECK;
        }
        match command {
            None => {}
            Some(Command::Sleep(monitors, method, close_twinkle_tray)) => {
                resets_logged = 0;
                next_check = Instant::now() + BRIGHTNESS_CHECK;
                let mut done = 0;
                let mut notes = Vec::new();
                // Before dimming, so it can't turn the brightness back up.
                if close_twinkle_tray {
                    notes.extend(twinkle_tray.close());
                }
                for monitor in monitors {
                    match darken(&monitor, method, &mut saved) {
                        Ok((window, note)) => {
                            done += 1;
                            if let Some(note) = note {
                                notes.push(format!("{}: {note}", monitor.name));
                            }
                            darkened.push(Darkened { monitor, method, window });
                        }
                        Err(error) => {
                            warn!("could not darken monitor {}: {error}", monitor.name);
                            notes.push(format!("{}: {error}", monitor.name));
                        }
                    }
                }
                write_restore_file(&restore_file, &saved);
                let verb = match method {
                    SleepMethod::Blackout => "blacked out",
                    SleepMethod::Standby => "in standby",
                };
                let mut message = match done {
                    0 => String::new(),
                    1 => format!("1 other monitor {verb}"),
                    n => format!("{n} other monitors {verb}"),
                };
                if !notes.is_empty() {
                    if !message.is_empty() {
                        message.push_str(". ");
                    }
                    message.push_str(&notes.join("; "));
                }
                let _ = status.send(message);
            }
            Some(Command::WakeAll) => {
                if darkened.is_empty() {
                    continue;
                }
                for entry in darkened.drain(..) {
                    if entry.method == SleepMethod::Standby {
                        if let Err(error) = platform::set_vcp_all(&entry.monitor, VCP_POWER_MODE, POWER_ON) {
                            warn!("could not wake monitor {}: {error}", entry.monitor.name);
                        }
                    }
                    for value in saved.iter().filter(|s| s.device == entry.monitor.name) {
                        if let Err(error) = platform::set_vcp(&entry.monitor.name, value.index, VCP_BRIGHTNESS, value.value) {
                            warn!("could not restore brightness of {}: {error}", entry.monitor.name);
                        }
                    }
                    saved.retain(|s| s.device != entry.monitor.name);
                    drop(entry.window);
                    info!("monitor {} restored", entry.monitor.name);
                }
                write_restore_file(&restore_file, &saved);
                let _ = status.send("Other monitors restored".to_owned());
            }
            Some(Command::Quit) => break,
        }
    }
    // After the brightness was restored (WakeAll comes before Quit).
    twinkle_tray.relaunch();
}

/// Darkens one monitor. Returns the black window (blackout) and an optional
/// note for the status line.
fn darken(
    monitor: &MonitorId,
    method: SleepMethod,
    saved: &mut Vec<SavedBrightness>,
) -> Result<(Option<platform::Blackout>, Option<String>), String> {
    match method {
        SleepMethod::Standby => {
            platform::set_vcp_all(monitor, VCP_POWER_MODE, POWER_STANDBY)?;
            info!("monitor {} put in standby over DDC/CI", monitor.name);
            Ok((None, None))
        }
        SleepMethod::Blackout => {
            let window = platform::Blackout::cover(monitor)?;
            // Dimming is best-effort: the black window works without it.
            let note = match platform::get_vcp_all(monitor, VCP_BRIGHTNESS) {
                Ok(values) if !values.is_empty() => {
                    for (index, value) in values {
                        saved.retain(|s| !(s.device == monitor.name && s.index == index));
                        saved.push(SavedBrightness { device: monitor.name.clone(), index, value });
                        if let Err(error) = platform::set_vcp(&monitor.name, index, VCP_BRIGHTNESS, 0) {
                            warn!("could not dim {}: {error}", monitor.name);
                        }
                    }
                    None
                }
                _ => Some("no DDC/CI brightness control, so the backlight stays on (enable DDC/CI in the monitor's menu)".to_owned()),
            };
            info!("monitor {} blacked out", monitor.name);
            Ok((Some(window), note))
        }
    }
}

/// Sets the brightness of blacked-out monitors back to 0 if something else
/// changed it.
fn keep_dimmed(darkened: &[Darkened], saved: &[SavedBrightness], resets_logged: &mut u32) {
    for entry in darkened.iter().filter(|d| d.method == SleepMethod::Blackout) {
        let name = &entry.monitor.name;
        if !saved.iter().any(|s| &s.device == name) {
            continue; // no DDC/CI brightness on this monitor
        }
        let Ok(current) = platform::get_vcp_all(&entry.monitor, VCP_BRIGHTNESS) else { continue };
        for (index, value) in raised_brightness(name, &current, saved) {
            let result = platform::set_vcp(name, index, VCP_BRIGHTNESS, 0);
            if *resets_logged < MAX_LOGGED_RESETS {
                *resets_logged += 1;
                match &result {
                    Ok(()) => info!("brightness of {name} went back up to {value} (changed by the monitor or another program); dimmed it again"),
                    Err(error) => warn!("brightness of {name} went back up to {value} and could not be dimmed again: {error}"),
                }
                if *resets_logged == MAX_LOGGED_RESETS {
                    info!("further brightness resets of other monitors will not be logged");
                }
            }
        }
    }
}

/// Physical monitors of `device` whose brightness is no longer 0 although
/// TackleCast dimmed them, with their current value.
fn raised_brightness(device: &str, current: &[(usize, u32)], saved: &[SavedBrightness]) -> Vec<(usize, u32)> {
    current
        .iter()
        .copied()
        .filter(|&(index, value)| value != 0 && saved.iter().any(|s| s.device == device && s.index == index))
        .collect()
}

fn restore_leftovers(restore_file: &PathBuf) {
    let Ok(text) = std::fs::read_to_string(restore_file) else { return };
    let leftovers: Vec<SavedBrightness> = serde_json::from_str(&text).unwrap_or_default();
    for entry in &leftovers {
        match platform::set_vcp(&entry.device, entry.index, VCP_BRIGHTNESS, entry.value) {
            Ok(()) => info!("restored brightness {} on {} left from a previous run", entry.value, entry.device),
            Err(error) => warn!("could not restore brightness on {}: {error}", entry.device),
        }
    }
    let _ = std::fs::remove_file(restore_file);
}

fn write_restore_file(restore_file: &PathBuf, saved: &[SavedBrightness]) {
    if saved.is_empty() {
        let _ = std::fs::remove_file(restore_file);
    } else if let Ok(json) = serde_json::to_string_pretty(saved) {
        let _ = std::fs::write(restore_file, json);
    }
}

#[cfg(windows)]
mod platform {
    use super::MonitorId;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Devices::Display::{
        DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
        GetPhysicalMonitorsFromHMONITOR, GetVCPFeatureAndVCPFeatureReply, SetVCPFeature,
        PHYSICAL_MONITOR,
    };
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, GetStockObject, BLACK_BRUSH, HBRUSH, HDC,
        HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, LoadCursorW,
        PeekMessageW, RegisterClassW, ShowWindow, TranslateMessage, IDC_ARROW, MSG,
        PM_REMOVE, SW_SHOWNOACTIVATE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };

    const CLASS_NAME: PCWSTR = w!("TackleCastMonitorBlackout");

    /// A black, topmost, never-activated window covering one monitor.
    pub struct Blackout(HWND);

    unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // The class's black brush paints the background; nothing else to do.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    impl Blackout {
        pub fn cover(monitor: &MonitorId) -> Result<Self, String> {
            unsafe {
                let instance = GetModuleHandleW(None).map_err(|e| e.to_string())?;
                let class = WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                    lpszClassName: CLASS_NAME,
                    ..Default::default()
                };
                // Fails harmlessly once the class exists.
                RegisterClassW(&class);
                let hwnd = CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    CLASS_NAME,
                    w!("TackleCast monitor blackout"),
                    WS_POPUP,
                    monitor.x,
                    monitor.y,
                    monitor.width as i32,
                    monitor.height as i32,
                    None,
                    None,
                    instance,
                    None,
                )
                .map_err(|e| format!("could not create blackout window ({e})"))?;
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                Ok(Self(hwnd))
            }
        }
    }

    impl Drop for Blackout {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.0);
            }
        }
    }

    pub fn pump_messages() {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    /// Runs `f` on each physical monitor behind the device named `name`.
    fn with_physical<T>(name: &str, f: impl Fn(usize, &PHYSICAL_MONITOR) -> T) -> Result<Vec<T>, String> {
        let handle = find_by_name(name).ok_or_else(|| "monitor is no longer connected".to_owned())?;
        unsafe {
            let mut count = 0_u32;
            GetNumberOfPhysicalMonitorsFromHMONITOR(handle, &mut count)
                .map_err(|e| format!("no DDC/CI access ({e})"))?;
            if count == 0 {
                return Err("no DDC/CI access".to_owned());
            }
            let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
            GetPhysicalMonitorsFromHMONITOR(handle, &mut physical)
                .map_err(|e| format!("no DDC/CI access ({e})"))?;
            let results = physical.iter().enumerate().map(|(i, p)| f(i, p)).collect();
            let _ = DestroyPhysicalMonitors(&physical);
            Ok(results)
        }
    }

    pub fn set_vcp(name: &str, index: usize, code: u8, value: u32) -> Result<(), String> {
        let results = with_physical(name, |i, p| {
            i == index && unsafe { SetVCPFeature(p.hPhysicalMonitor, code, value) } != 0
        })?;
        if results.contains(&true) { Ok(()) } else { Err("DDC/CI command refused".to_owned()) }
    }

    pub fn set_vcp_all(monitor: &MonitorId, code: u8, value: u32) -> Result<(), String> {
        let results = with_physical(&monitor.name, |_, p| unsafe { SetVCPFeature(p.hPhysicalMonitor, code, value) } != 0)?;
        if results.contains(&true) { Ok(()) } else { Err("DDC/CI command not supported".to_owned()) }
    }

    /// Current values of a VCP code, per physical monitor that answered.
    pub fn get_vcp_all(monitor: &MonitorId, code: u8) -> Result<Vec<(usize, u32)>, String> {
        let results = with_physical(&monitor.name, |i, p| {
            let (mut current, mut maximum) = (0_u32, 0_u32);
            let ok = unsafe {
                GetVCPFeatureAndVCPFeatureReply(p.hPhysicalMonitor, code, None, &mut current, Some(&mut maximum))
            } != 0;
            ok.then_some((i, current))
        })?;
        Ok(results.into_iter().flatten().collect())
    }

    fn device_name(handle: HMONITOR) -> Option<String> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let ok = unsafe { GetMonitorInfoW(handle, &mut info as *mut MONITORINFOEXW as *mut MONITORINFO) };
        if !ok.as_bool() {
            return None;
        }
        let end = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
        Some(String::from_utf16_lossy(&info.szDevice[..end]))
    }

    fn find_by_name(name: &str) -> Option<HMONITOR> {
        let mut handles: Vec<HMONITOR> = Vec::new();
        unsafe extern "system" fn collect(monitor: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            let handles = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
            handles.push(monitor);
            BOOL(1)
        }
        unsafe {
            let _ = EnumDisplayMonitors(HDC::default(), None, Some(collect), LPARAM(&mut handles as *mut _ as isize));
        }
        handles.into_iter().find(|&h| device_name(h).as_deref() == Some(name))
    }
}

#[cfg(not(windows))]
mod platform {
    use super::MonitorId;
    const UNSUPPORTED: &str = "only available on Windows";
    pub struct Blackout;
    impl Blackout {
        pub fn cover(_: &MonitorId) -> Result<Self, String> {
            Err(UNSUPPORTED.to_owned())
        }
    }
    pub fn pump_messages() {}
    pub fn set_vcp(_: &str, _: usize, _: u8, _: u32) -> Result<(), String> {
        Err(UNSUPPORTED.to_owned())
    }
    pub fn set_vcp_all(_: &MonitorId, _: u8, _: u32) -> Result<(), String> {
        Err(UNSUPPORTED.to_owned())
    }
    pub fn get_vcp_all(_: &MonitorId, _: u8) -> Result<Vec<(usize, u32)>, String> {
        Err(UNSUPPORTED.to_owned())
    }
}

/// Decides when to darken and restore the other monitors. Pure state, so
/// the rules can be tested without monitors.
#[derive(Debug, Default)]
pub struct SleepTimer {
    armed_at: Option<Instant>,
    asleep_for: Option<isize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SleepAction {
    None,
    /// Darken every monitor except this one (TackleCast's HMONITOR).
    SleepOthers(isize),
    WakeAll,
}

impl SleepTimer {
    /// `wanted`: the feature is on and its conditions hold (fullscreen if
    /// required, window not minimized). `own_monitor`: TackleCast's monitor.
    pub fn update(&mut self, now: Instant, wanted: bool, own_monitor: Option<isize>, delay: Duration) -> SleepAction {
        let Some(own) = own_monitor.filter(|_| wanted) else {
            self.armed_at = None;
            return if self.asleep_for.take().is_some() { SleepAction::WakeAll } else { SleepAction::None };
        };
        if let Some(asleep_for) = self.asleep_for {
            if asleep_for == own {
                return SleepAction::None;
            }
            // TackleCast moved to another monitor: restore everything and start over.
            self.asleep_for = None;
            self.armed_at = Some(now);
            return SleepAction::WakeAll;
        }
        let armed_at = *self.armed_at.get_or_insert(now);
        if now.duration_since(armed_at) >= delay {
            self.asleep_for = Some(own);
            return SleepAction::SleepOthers(own);
        }
        SleepAction::None
    }

    /// Forgets the current state so the next update re-arms the timer (used
    /// when the method changes while monitors are darkened).
    pub fn reset(&mut self) -> bool {
        self.armed_at = None;
        self.asleep_for.take().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleeps_after_the_delay_and_wakes_when_no_longer_wanted() {
        let mut timer = SleepTimer::default();
        let start = Instant::now();
        let delay = Duration::from_secs(10);
        assert_eq!(timer.update(start, true, Some(1), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(9), true, Some(1), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(10), true, Some(1), delay), SleepAction::SleepOthers(1));
        assert_eq!(timer.update(start + Duration::from_secs(20), true, Some(1), delay), SleepAction::None);
        // Leaving fullscreen (or disabling) restores them at once.
        assert_eq!(timer.update(start + Duration::from_secs(21), false, Some(1), delay), SleepAction::WakeAll);
        assert_eq!(timer.update(start + Duration::from_secs(22), false, Some(1), delay), SleepAction::None);
    }

    #[test]
    fn leaving_before_the_delay_cancels_and_restarts_the_timer() {
        let mut timer = SleepTimer::default();
        let start = Instant::now();
        let delay = Duration::from_secs(5);
        timer.update(start, true, Some(1), delay);
        assert_eq!(timer.update(start + Duration::from_secs(3), false, Some(1), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(4), true, Some(1), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(8), true, Some(1), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(9), true, Some(1), delay), SleepAction::SleepOthers(1));
    }

    #[test]
    fn moving_to_another_monitor_wakes_and_rearms() {
        let mut timer = SleepTimer::default();
        let start = Instant::now();
        let delay = Duration::from_secs(5);
        timer.update(start, true, Some(1), delay);
        assert_eq!(timer.update(start + Duration::from_secs(5), true, Some(1), delay), SleepAction::SleepOthers(1));
        assert_eq!(timer.update(start + Duration::from_secs(6), true, Some(2), delay), SleepAction::WakeAll);
        assert_eq!(timer.update(start + Duration::from_secs(10), true, Some(2), delay), SleepAction::None);
        assert_eq!(timer.update(start + Duration::from_secs(11), true, Some(2), delay), SleepAction::SleepOthers(2));
    }

    #[test]
    fn only_dimmed_monitors_that_went_back_up_are_redimmed() {
        let saved = vec![
            SavedBrightness { device: "A".into(), index: 0, value: 80 },
            SavedBrightness { device: "A".into(), index: 1, value: 60 },
        ];
        assert_eq!(raised_brightness("A", &[(0, 0), (1, 100)], &saved), vec![(1, 100)]);
        assert_eq!(raised_brightness("A", &[(0, 0), (1, 0)], &saved), vec![]);
        // Never dimmed by us (no saved value): left alone.
        assert_eq!(raised_brightness("A", &[(2, 100)], &saved), vec![]);
        assert_eq!(raised_brightness("B", &[(0, 100)], &saved), vec![]);
    }

    #[test]
    fn restore_file_round_trips_and_is_removed_when_empty() {
        let dir = std::env::temp_dir().join(format!("tacklecast-restore-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("restore.json");
        let saved = vec![SavedBrightness { device: r"\\.\DISPLAY2".into(), index: 0, value: 75 }];
        write_restore_file(&file, &saved);
        let read: Vec<SavedBrightness> = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(read, saved);
        write_restore_file(&file, &[]);
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
