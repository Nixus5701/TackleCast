//! Puts the monitors TackleCast is not on into standby, and wakes them again.
//!
//! Uses DDC/CI (the monitor's control channel over the video cable) to set
//! VESA power mode "DPM off" (VCP 0xD6 = 4): the same low-power state a
//! monitor enters when Windows sleeps the displays. The monitor stays
//! attached to Windows, so the desktop layout and primary monitor never
//! change. Hard power-off (0xD6 = 5) can make Windows drop the monitor and
//! rearrange the desktop, so it is never used.
//!
//! DDC/CI calls take tens of milliseconds each, so they run on a worker
//! thread and never stall rendering.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{info, warn};

/// A monitor as winit identifies it: its HMONITOR and device name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorId {
    pub handle: isize,
    pub name: String,
}

enum Command {
    Sleep(Vec<MonitorId>),
    WakeAll,
    Quit,
}

/// VCP code for the VESA power mode.
const VCP_POWER_MODE: u8 = 0xD6;
const POWER_ON: u32 = 1;
/// "DPM off": standby with the monitor still attached. Not 5 (hard off).
const POWER_SLEEP: u32 = 4;

pub struct MonitorSleeper {
    commands: Sender<Command>,
    status: Receiver<String>,
    worker: Option<JoinHandle<()>>,
}

impl MonitorSleeper {
    pub fn new() -> Self {
        let (commands, command_rx) = channel();
        let (status_tx, status) = channel();
        let worker = thread::Builder::new()
            .name("monitor-sleep".into())
            .spawn(move || run(command_rx, status_tx))
            .ok();
        Self { commands, status, worker }
    }

    pub fn sleep(&self, monitors: Vec<MonitorId>) {
        let _ = self.commands.send(Command::Sleep(monitors));
    }

    pub fn wake_all(&self) {
        let _ = self.commands.send(Command::WakeAll);
    }

    /// The latest status message from the worker, if a new one arrived.
    pub fn latest_status(&self) -> Option<String> {
        self.status.try_iter().last()
    }

    /// Wakes every monitor this put to sleep and waits (briefly) for it.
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
                warn!("monitor wake did not finish before exit");
            }
        }
    }
}

impl Drop for MonitorSleeper {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(commands: Receiver<Command>, status: Sender<String>) {
    let mut asleep: Vec<MonitorId> = Vec::new();
    while let Ok(command) = commands.recv() {
        match command {
            Command::Sleep(monitors) => {
                let mut slept = 0;
                let mut failures = Vec::new();
                for monitor in monitors {
                    match ddc::set_power(&monitor, POWER_SLEEP) {
                        Ok(()) => {
                            info!("monitor {} put to sleep over DDC/CI", monitor.name);
                            slept += 1;
                            asleep.push(monitor);
                        }
                        Err(error) => {
                            warn!("could not sleep monitor {}: {error}", monitor.name);
                            failures.push(format!("{}: {error}", monitor.name));
                        }
                    }
                }
                let mut message = match slept {
                    0 => String::new(),
                    1 => "1 other monitor asleep".to_owned(),
                    n => format!("{n} other monitors asleep"),
                };
                if !failures.is_empty() {
                    if !message.is_empty() {
                        message.push_str(". ");
                    }
                    message.push_str(&format!(
                        "Not supported by {}. Enable DDC/CI in that monitor's on-screen menu; built-in laptop screens can't be slept this way.",
                        failures.join(", ")
                    ));
                }
                let _ = status.send(message);
            }
            Command::WakeAll => {
                if asleep.is_empty() {
                    continue;
                }
                for monitor in asleep.drain(..) {
                    match ddc::set_power(&monitor, POWER_ON) {
                        Ok(()) => info!("monitor {} woken over DDC/CI", monitor.name),
                        Err(error) => warn!("could not wake monitor {}: {error}", monitor.name),
                    }
                }
                let _ = status.send("Other monitors awake".to_owned());
            }
            Command::Quit => break,
        }
    }
}

#[cfg(windows)]
mod ddc {
    use super::{MonitorId, VCP_POWER_MODE};
    use windows::Win32::Devices::Display::{
        DestroyPhysicalMonitors, GetNumberOfPhysicalMonitorsFromHMONITOR,
        GetPhysicalMonitorsFromHMONITOR, SetVCPFeature, PHYSICAL_MONITOR,
    };
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };

    /// Sets the VESA power mode on every physical monitor behind `monitor`.
    pub fn set_power(monitor: &MonitorId, value: u32) -> Result<(), String> {
        // Prefer the HMONITOR winit gave us; if the display layout changed
        // since, find the monitor again by device name.
        let handle = if device_name(HMONITOR(monitor.handle as _)).as_deref() == Some(monitor.name.as_str()) {
            HMONITOR(monitor.handle as _)
        } else {
            find_by_name(&monitor.name).ok_or_else(|| "monitor is no longer connected".to_owned())?
        };
        unsafe {
            let mut count = 0_u32;
            GetNumberOfPhysicalMonitorsFromHMONITOR(handle, &mut count)
                .map_err(|e| format!("no physical monitor ({e})"))?;
            if count == 0 {
                return Err("no physical monitor".to_owned());
            }
            let mut physical = vec![PHYSICAL_MONITOR::default(); count as usize];
            GetPhysicalMonitorsFromHMONITOR(handle, &mut physical)
                .map_err(|e| format!("no physical monitor ({e})"))?;
            let mut any = false;
            for entry in &physical {
                // Returns nonzero on success.
                if SetVCPFeature(entry.hPhysicalMonitor, VCP_POWER_MODE, value) != 0 {
                    any = true;
                }
            }
            let _ = DestroyPhysicalMonitors(&physical);
            if any { Ok(()) } else { Err("DDC/CI power control not supported".to_owned()) }
        }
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
mod ddc {
    use super::MonitorId;
    pub fn set_power(_: &MonitorId, _: u32) -> Result<(), String> {
        Err("monitor sleep is only available on Windows".to_owned())
    }
}

/// Decides when to sleep and wake the other monitors. Pure state, so the
/// rules can be tested without monitors.
#[derive(Debug, Default)]
pub struct SleepTimer {
    armed_at: Option<Instant>,
    asleep_for: Option<isize>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SleepAction {
    None,
    /// Sleep every monitor except this one (TackleCast's HMONITOR).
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
            // TackleCast moved to another monitor: wake everything and start over.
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
        // Leaving fullscreen (or disabling) wakes them at once.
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
}
