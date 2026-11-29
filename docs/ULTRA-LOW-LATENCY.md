# Latency audit (round 2) and Ultra Low Latency

## What changed for every setting

**NVDEC hardware MJPEG decode.** Both nvJPEG backends measured the same (~4.5 ms) on an RTX 3070 Ti, because for a single frame nvJPEG still does the Huffman (entropy) stage on the CPU. NVDEC, the GPU's fixed-function video decoder, decodes the whole MJPEG frame in hardware.

- **How it runs:** TackleCast drives NVDEC through FFmpeg's `mjpeg` decoder with the CUDA accelerator, on nvJPEG's own CUDA context and stream. The decoded frame is copied GPU-to-GPU into the shared DX12 buffers, so it never passes through system memory.
- **Chroma split:** NVDEC delivers colour as one interleaved UV plane. A small render pass (verified exact on a software GPU) splits it into the separate U and V planes, so artifact reduction, VSR and the colour settings behave exactly as before.
- **Selection:** during the first seconds of capture, TackleCast times every available decoder in rotation (nvJPEG default, nvJPEG GPU-Huffman, NVDEC) and keeps the fastest. The log line reads `MJPEG decoder selected: Nvdec (median decode: Default 4.50 ms, GpuHybrid 4.49 ms, Nvdec …)`.
- **Fallback:** if NVDEC can't handle the stream on a GPU (FFmpeg falls back to software), it is dropped automatically.

**A true GPU stage in the latency overlay.** "render" counts only the CPU recording and submitting a frame. The new **gpu** stage runs from present to the GPU finishing the frame's work, which includes RTX Super Resolution's Direct3D 12 ↔ 11 handoff and NVIDIA's processing, artifact reduction and drawing. A helper thread measures it, so rendering never waits on it. The vblank estimate now starts from that point.

**Not changed, and why:**
- **Presentation:** Mailbox (low latency) never waits for a vblank it doesn't need and never queues frames on the GPU, so it is already the lowest-latency mode without tearing. FIFO (VSync) is only a fallback for systems without Mailbox. Immediate is lower still, but it tears.
- **Capture:** DirectShow/USB delivery, and the card's own MJPEG encoding, happen before the frame reaches TackleCast.

## Ultra Low Latency

**Esc → Video → Ultra Low Latency.** It forces every setting that costs latency to its fastest tear-free value:

| Setting | Forced to | Why |
|---|---|---|
| Presentation mode | Mailbox (low latency) | Lowest tear-free presentation |
| Scaling filter | Bilinear | Bicubic and Lanczos add GPU work per pixel |
| RTX Super Resolution | Off | Adds a Direct3D 12 ↔ 11 round trip and NVIDIA's processing |
| MJPEG artifact reduction | Off | Adds compute passes on every frame |

The locked controls are greyed out and show the forced values. Your own choices stay saved, and they come back when you untick the box. F6/F7 show "Locked by Ultra Low Latency" while it's on. The fastest MJPEG decoder is always selected automatically, with or without this option.

Things software can't force: fullscreen (F11, lowest display latency through independent flip), a VRR (G-Sync/FreeSync) monitor, and the capture card's own encoding delay.
