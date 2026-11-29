//! Closes Twinkle Tray while TackleCast darkens the other monitors, and
//! starts it again when TackleCast exits.
//!
//! Twinkle Tray re-applies its own brightness (time adjustments, idle
//! dimming, display changes), which turns a blacked-out monitor back up.
//! It has no way for another program to pause it, so it is closed instead.
//!
//! How to start it again is saved to a file as soon as it is closed, so the
//! next TackleCast start relaunches it if TackleCast didn't exit cleanly.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// How to start Twinkle Tray again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Relaunch {
    /// Installed from GitHub: the path of its exe.
    Exe(String),
    /// Installed from the Microsoft Store: its AppUserModelID, started
    /// through `shell:AppsFolder` (a packaged exe can't be run directly).
    Package(String),
}

/// Whether a process image name is Twinkle Tray's ("Twinkle Tray.exe").
pub fn is_twinkle_tray(exe_name: &str) -> bool {
    let file = exe_name.rsplit(['\\', '/']).next().unwrap_or(exe_name).to_ascii_lowercase();
    let stem = file.strip_suffix(".exe").unwrap_or(&file);
    stem.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>() == "twinkletray"
}

pub struct TwinkleTray {
    restore_file: PathBuf,
    closed: Option<Relaunch>,
    /// Closing already tried this session (it isn't retried, so a Twinkle
    /// Tray the user starts again by hand is left running).
    tried: bool,
}

impl TwinkleTray {
    /// Relaunches a Twinkle Tray left closed by a previous run that didn't
    /// exit cleanly.
    pub fn new(restore_file: PathBuf) -> Self {
        if let Ok(text) = std::fs::read_to_string(&restore_file) {
            let _ = std::fs::remove_file(&restore_file);
            if let Ok(relaunch) = serde_json::from_str::<Relaunch>(&text) {
                if !platform::running() {
                    match platform::launch(&relaunch) {
                        Ok(()) => info!("started Twinkle Tray again (left closed by a previous run)"),
                        Err(error) => warn!("could not start Twinkle Tray again: {error}"),
                    }
                }
            }
        }
        Self { restore_file, closed: None, tried: false }
    }

    /// Closes Twinkle Tray if it is running. Returns a note for the status
    /// line.
    pub fn close(&mut self) -> Option<String> {
        if self.tried {
            return None;
        }
        self.tried = true;
        match platform::close_all() {
            Ok(Closed::NotRunning) => None,
            Ok(Closed::Closed(Some(relaunch))) => {
                info!("closed Twinkle Tray until TackleCast exits ({relaunch:?})");
                if let Ok(json) = serde_json::to_string(&relaunch) {
                    let _ = std::fs::write(&self.restore_file, json);
                }
                self.closed = Some(relaunch);
                Some("Twinkle Tray closed until TackleCast exits".to_owned())
            }
            Ok(Closed::Closed(None)) => {
                warn!("closed Twinkle Tray but could not find how to start it again");
                Some("Twinkle Tray closed (start it again yourself after exiting)".to_owned())
            }
            Err(error) => {
                warn!("could not close Twinkle Tray: {error}");
                Some(format!("could not close Twinkle Tray: {error}"))
            }
        }
    }

    /// Starts Twinkle Tray again if `close` closed it.
    pub fn relaunch(&mut self) {
        let Some(relaunch) = self.closed.take() else { return };
        let _ = std::fs::remove_file(&self.restore_file);
        if platform::running() {
            return; // started again by hand
        }
        match platform::launch(&relaunch) {
            Ok(()) => info!("started Twinkle Tray again"),
            Err(error) => warn!("could not start Twinkle Tray again: {error}"),
        }
    }
}

pub enum Closed {
    NotRunning,
    /// Closed; how to start it again, if that could be found.
    Closed(Option<Relaunch>),
}

#[cfg(windows)]
mod platform {
    use super::{is_twinkle_tray, Closed, Relaunch};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
    use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    };

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    fn process_ids() -> Vec<u32> {
        let mut ids = Vec::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return ids };
            let mut entry = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let end = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                if is_twinkle_tray(&String::from_utf16_lossy(&entry.szExeFile[..end])) {
                    ids.push(entry.th32ProcessID);
                }
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        ids
    }

    pub fn running() -> bool {
        !process_ids().is_empty()
    }

    fn wide(buffer: &[u16]) -> String {
        let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
        String::from_utf16_lossy(&buffer[..end])
    }

    unsafe fn relaunch_for(process: HANDLE) -> Option<Relaunch> {
        let mut buffer = [0_u16; 1024];
        let mut length = buffer.len() as u32;
        if unsafe { GetApplicationUserModelId(process, &mut length, PWSTR(buffer.as_mut_ptr())) } == ERROR_SUCCESS {
            return Some(Relaunch::Package(wide(&buffer)));
        }
        let mut buffer = [0_u16; 1024];
        let mut length = buffer.len() as u32;
        unsafe { QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, PWSTR(buffer.as_mut_ptr()), &mut length) }
            .ok()?;
        Some(Relaunch::Exe(String::from_utf16_lossy(&buffer[..length as usize])))
    }

    pub fn close_all() -> Result<Closed, String> {
        let ids = process_ids();
        if ids.is_empty() {
            return Ok(Closed::NotRunning);
        }
        let mut relaunch = None;
        let mut closed = 0;
        let mut last_error = String::new();
        for id in ids {
            unsafe {
                // Child processes can exit on their own once the main one is
                // gone, so failing to open one is not an error by itself.
                let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
                let Ok(process) = OpenProcess(access, false, id) else {
                    last_error = "access denied (is Twinkle Tray running as administrator?)".to_owned();
                    continue;
                };
                if relaunch.is_none() {
                    relaunch = relaunch_for(process);
                }
                match TerminateProcess(process, 0) {
                    Ok(()) => {
                        closed += 1;
                        let _ = WaitForSingleObject(process, 1000);
                    }
                    Err(error) => last_error = error.to_string(),
                }
                let _ = CloseHandle(process);
            }
        }
        if closed == 0 && running() {
            return Err(last_error);
        }
        Ok(Closed::Closed(relaunch))
    }

    pub fn launch(relaunch: &Relaunch) -> Result<(), String> {
        let mut command = match relaunch {
            Relaunch::Exe(path) => {
                let mut command = Command::new(path);
                if let Some(folder) = std::path::Path::new(path).parent() {
                    command.current_dir(folder);
                }
                command
            }
            Relaunch::Package(id) => {
                let mut command = Command::new("explorer.exe");
                command.arg(format!("shell:AppsFolder\\{id}"));
                command
            }
        };
        command
            .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
}

#[cfg(not(windows))]
mod platform {
    use super::{Closed, Relaunch};
    pub fn running() -> bool {
        false
    }
    pub fn close_all() -> Result<Closed, String> {
        Ok(Closed::NotRunning)
    }
    pub fn launch(_: &Relaunch) -> Result<(), String> {
        Err("only available on Windows".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_twinkle_tray_by_its_exe_name() {
        assert!(is_twinkle_tray("Twinkle Tray.exe"));
        assert!(is_twinkle_tray("twinkle-tray.exe"));
        assert!(is_twinkle_tray(r"C:\Program Files\Twinkle Tray\Twinkle Tray.exe"));
        assert!(!is_twinkle_tray("TackleCast.exe"));
        assert!(!is_twinkle_tray("Twinkle Tray Helper.exe"));
    }

    #[test]
    fn relaunch_info_round_trips() {
        for relaunch in [Relaunch::Exe(r"C:\Twinkle Tray.exe".into()), Relaunch::Package("Pkg_abc!App".into())] {
            let json = serde_json::to_string(&relaunch).unwrap();
            assert_eq!(serde_json::from_str::<Relaunch>(&json).unwrap(), relaunch);
        }
    }
}
