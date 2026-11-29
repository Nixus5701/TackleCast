# Auto-reconnect, GPU priority and Launch in Fullscreen

## Automatic capture reconnect

If the capture ends, TackleCast restarts it every 3 seconds until it works again. Causes include the card being unplugged, a driver error, or another program (OBS, a browser) holding the device. Audio passthrough restarts with it. If TackleCast starts with no capture device connected, it shows the test pattern and checks for a device every 3 seconds, switching to it as soon as one appears.

While retrying, the overlay shows "Reconnecting to <device>…", or the last error with "(retrying every 3 s)". The log records `capture ended (...); reconnecting` and `capture reconnected`.

A card coming back sometimes briefly accepts only a lower mode. A fallback mode found during an automatic retry is used but never saved, so your chosen resolution and frame rate stay as they were. A console that is simply switched off doesn't end the capture; the stream resumes on its own when the signal returns.

## High GPU Priority (Display menu, on by default)

TackleCast asks Windows to put its process in the High GPU scheduling class (`D3DKMTSetProcessSchedulingPriorityClass`, a documented `gdi32` function loaded from the system folder). Windows then schedules TackleCast's GPU work (decode, artifact reduction, Super Resolution, drawing) ahead of normal-priority GPU work from other programs such as browser video, Discord, OBS or a game on the same PC.

It doesn't speed up TackleCast when nothing else uses the GPU. "Realtime" is never requested, because it needs special privileges and can starve the desktop. The class is applied when the renderer starts and confirmed once capture is running; the log shows `GPU priority: scheduling class 2 -> 4 (High)`.

## Launch in Fullscreen (Video menu, next to Ultra Low Latency)

Starts TackleCast in fullscreen. F11 still switches between fullscreen and windowed.
