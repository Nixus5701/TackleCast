# Darken other monitors

**Esc → Display → Darken Other Monitors.** After the chosen delay (5, 10 or 15 s), every monitor except the one TackleCast is on is darkened. With **Only While Fullscreen** ticked (the default), this happens only while TackleCast is fullscreen (F11).

The other monitors come back when you:
- leave fullscreen, if "Only While Fullscreen" is on;
- turn the option off;
- minimize TackleCast;
- exit TackleCast.

If TackleCast moves to a different monitor, everything is restored and the timer starts again.

## Methods

**Black screen + dim backlight** (default). This method never changes the monitor's power state, so the monitor can't wake back up, and Windows keeps the desktop layout and primary monitor.

- A black, borderless, always-on-top window covers the monitor. It is hidden from the taskbar and Alt-Tab, and it never takes focus from TackleCast.
- Over DDC/CI, TackleCast saves the monitor's brightness and sets it to 0. On an LCD that turns the backlight down to its minimum; on an OLED, black pixels are off. If the monitor doesn't accept DDC/CI brightness, only the black window is used, and the status line says so.
- Some monitors put their brightness back up on their own after a while, and some monitor-control programs (Twinkle Tray, Monitorian, Dell Display Manager, LG OnScreen Control and the like) reapply their own brightness on a schedule. So while a monitor is darkened, TackleCast checks its brightness every 5 seconds and sets it back to 0 if it changed. Each time it does, the log says `brightness of \\.\DISPLAYn went back up to N … dimmed it again` (the first 10 times per darkening). Because of this, a brightness change made in the monitor's own menu while it is darkened is undone too.
- **Close Twinkle Tray** (on by default). Twinkle Tray re-applies its own brightness and has no way for another program to pause it. So the first time TackleCast darkens the other monitors, it closes every Twinkle Tray process, and starts Twinkle Tray again when TackleCast exits, after the brightness has been restored. Both the GitHub and the Microsoft Store versions are handled: the Store version is started through `shell:AppsFolder`. How to start it again is saved in `tacklecast_twinkle_restore.json`, so if TackleCast doesn't exit cleanly, the next start relaunches Twinkle Tray. If you start Twinkle Tray again yourself while TackleCast is running, TackleCast leaves it alone. Nothing happens if Twinkle Tray isn't running.
- On restore, the window is removed and the exact saved brightness is set again.
- The saved brightness is also written to `tacklecast_monitor_restore.json` next to the settings. If TackleCast doesn't exit cleanly, the next start restores the brightness and deletes the file.

**DDC/CI standby.** This sends VESA power mode "DPM off" (VCP 0xD6 = 4), the standby state Windows uses when it sleeps the displays. It is real standby, but many monitors wake themselves within a second because the PC is still sending them a picture. Windows has no public way to stop the signal to one monitor without detaching it.

The hard power-off command (0xD6 = 5) is never sent, because some monitors then detach from Windows, which moves the primary display and rearranges the desktop.

## Notes

- **DDC/CI** must be enabled in the monitor's on-screen menu for the brightness dimming (and for standby).
- **Built-in laptop screens** have no DDC/CI, so they only get the black window.
- **Mouse:** the pointer can still move onto a darkened monitor, but clicks there don't reach the desktop underneath.
