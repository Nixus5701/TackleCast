# Sleep other monitors

**Esc → Display → Sleep Other Monitors.** After the chosen delay (5, 10 or 15 s), every monitor except the one TackleCast is on goes into standby. With **Only While Fullscreen** ticked (the default), this happens only while TackleCast is fullscreen (F11).

The other monitors wake again when you:
- leave fullscreen, if "Only While Fullscreen" is on;
- turn the option off;
- minimize TackleCast;
- exit TackleCast.

If TackleCast moves to a different monitor, everything wakes and the timer starts again.

## Sleep, not power-off

TackleCast sends each monitor the DDC/CI command for VESA power mode "DPM off" (VCP 0xD6 = 4). DDC/CI is the control channel over the video cable that monitors use for brightness and similar settings, and "DPM off" is the same standby state Windows uses when it sleeps the displays. The monitor stays attached to Windows, so the desktop layout, window positions and primary monitor don't change. TackleCast never sends the hard power-off command (0xD6 = 5), because some monitors then disconnect from Windows, which makes Windows rearrange the desktop and pick a new primary monitor.

## Requirements and limits

- **The monitor must support DDC/CI.** Most external monitors do, but some ship with it turned off; enable "DDC/CI" in the monitor's on-screen menu. If a monitor refuses the command, the status line under the option names it.
- **Built-in laptop screens** have no DDC/CI and can't be slept this way.
- **Some monitors wake themselves** because the PC is still sending them a picture. If a monitor flicks straight back on, it doesn't honour standby while it has a signal, and nothing more can be done from software without disconnecting it from Windows.
- **If TackleCast crashes** while monitors are asleep, they stay asleep until you press their power button or move the mouse onto them, depending on the model. On a normal exit TackleCast always wakes them first.
