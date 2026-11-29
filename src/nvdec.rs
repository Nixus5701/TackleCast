//! MJPEG decoding on the GPU's fixed-function video decoder (NVDEC), through
//! FFmpeg's `mjpeg` decoder with the CUDA hardware accelerator.
//!
//! nvJPEG still does entropy (Huffman) decoding on the CPU for a single
//! frame; NVDEC does the whole decode in hardware. The decoder shares the
//! CUDA context and stream of the nvJPEG decoder, so its output can be copied
//! GPU-to-GPU into the shared DX12 buffers the renderer reads.

#![cfg(feature = "gpu-decode")]

use std::ffi::c_void;
use std::ptr;

use ffmpeg_next::ffi::*;

/// FFmpeg's `AVCUDADeviceContext` (libavutil/hwcontext_cuda.h), not in the
/// generated bindings because that header needs cuda.h.
#[repr(C)]
struct AvCudaDeviceContext {
    cuda_ctx: *mut c_void,
    stream: *mut c_void,
    internal: *mut c_void,
}

/// A decoded frame in CUDA memory, valid only inside `NvdecDecoder::decode`'s
/// callback.
pub struct CudaFrame {
    pub width: u32,
    pub height: u32,
    pub luma: u64,
    pub luma_pitch: usize,
    /// Interleaved U/V plane.
    pub chroma: u64,
    pub chroma_pitch: usize,
    /// Chroma rows: `height` for 4:2:2, `height / 2` for 4:2:0.
    pub chroma_rows: u32,
}

pub struct NvdecDecoder {
    context: *mut AVCodecContext,
    device: *mut AVBufferRef,
    frame: *mut AVFrame,
    packet: *mut AVPacket,
}

unsafe extern "C" fn pick_cuda(_: *mut AVCodecContext, formats: *const AVPixelFormat) -> AVPixelFormat {
    // Offered when the hardware accelerator is usable; otherwise FFmpeg asks
    // again without it and the first (software) format is taken, which
    // `decode` then reports as unsupported.
    let mut format = formats;
    unsafe {
        while *format != AVPixelFormat::AV_PIX_FMT_NONE {
            if *format == AVPixelFormat::AV_PIX_FMT_CUDA {
                return *format;
            }
            format = format.add(1);
        }
        *formats
    }
}

impl NvdecDecoder {
    /// Opens an NVDEC MJPEG decoder on `cuda_ctx`/`stream` (CUcontext and
    /// CUstream owned by the caller, which must outlive this decoder).
    pub unsafe fn new(cuda_ctx: *mut c_void, stream: *mut c_void) -> Result<Self, String> {
        unsafe {
            let codec = avcodec_find_decoder(AVCodecID::AV_CODEC_ID_MJPEG);
            if codec.is_null() {
                return Err("FFmpeg has no MJPEG decoder".into());
            }
            let device = av_hwdevice_ctx_alloc(AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA);
            if device.is_null() {
                return Err("FFmpeg was built without CUDA support".into());
            }
            let hw = (*device).data as *mut AVHWDeviceContext;
            let cuda = (*hw).hwctx as *mut AvCudaDeviceContext;
            (*cuda).cuda_ctx = cuda_ctx;
            (*cuda).stream = stream;
            let mut decoder = Self { context: ptr::null_mut(), device, frame: ptr::null_mut(), packet: ptr::null_mut() };
            if av_hwdevice_ctx_init(device) < 0 {
                return Err("could not attach FFmpeg to the CUDA context".into());
            }
            decoder.context = avcodec_alloc_context3(codec);
            decoder.frame = av_frame_alloc();
            decoder.packet = av_packet_alloc();
            if decoder.context.is_null() || decoder.frame.is_null() || decoder.packet.is_null() {
                return Err("out of memory".into());
            }
            (*decoder.context).hw_device_ctx = av_buffer_ref(device);
            (*decoder.context).get_format = Some(pick_cuda);
            (*decoder.context).thread_count = 1;
            (*decoder.context).flags |= AV_CODEC_FLAG_LOW_DELAY as i32;
            if avcodec_open2(decoder.context, codec, ptr::null_mut()) < 0 {
                return Err("could not open the MJPEG decoder".into());
            }
            Ok(decoder)
        }
    }

    /// Decodes one JPEG and passes the CUDA frame to `use_frame` before
    /// releasing it. Fails if NVDEC can't handle this stream (FFmpeg then
    /// decodes in software, which is reported as an error so the caller can
    /// stop using this backend).
    pub fn decode<T>(&mut self, jpeg: &[u8], use_frame: impl FnOnce(&CudaFrame) -> Result<T, String>) -> Result<T, String> {
        unsafe {
            // A non-refcounted packet: FFmpeg copies the data it keeps.
            (*self.packet).data = jpeg.as_ptr() as *mut u8;
            (*self.packet).size = jpeg.len() as i32;
            let sent = avcodec_send_packet(self.context, self.packet);
            (*self.packet).data = ptr::null_mut();
            (*self.packet).size = 0;
            if sent < 0 {
                return Err(format!("NVDEC rejected the frame ({sent})"));
            }
            let received = avcodec_receive_frame(self.context, self.frame);
            if received < 0 {
                return Err(format!("NVDEC produced no frame ({received})"));
            }
            let result = self.with_frame(use_frame);
            av_frame_unref(self.frame);
            result
        }
    }

    unsafe fn with_frame<T>(&self, use_frame: impl FnOnce(&CudaFrame) -> Result<T, String>) -> Result<T, String> {
        unsafe {
            let frame = &*self.frame;
            if frame.format != AVPixelFormat::AV_PIX_FMT_CUDA as i32 || frame.hw_frames_ctx.is_null() {
                return Err("NVDEC can't decode this stream on this GPU (FFmpeg fell back to software)".into());
            }
            let frames = (*frame.hw_frames_ctx).data as *const AVHWFramesContext;
            let height = frame.height as u32;
            let chroma_rows = match (*frames).sw_format {
                AVPixelFormat::AV_PIX_FMT_NV16 => height,
                AVPixelFormat::AV_PIX_FMT_NV12 => height.div_ceil(2),
                other => return Err(format!("unsupported NVDEC output format {other:?}")),
            };
            use_frame(&CudaFrame {
                width: frame.width as u32,
                height,
                luma: frame.data[0] as u64,
                luma_pitch: frame.linesize[0] as usize,
                chroma: frame.data[1] as u64,
                chroma_pitch: frame.linesize[1] as usize,
                chroma_rows,
            })
        }
    }
}

impl Drop for NvdecDecoder {
    fn drop(&mut self) {
        unsafe {
            if !self.packet.is_null() {
                av_packet_free(&mut self.packet);
            }
            if !self.frame.is_null() {
                av_frame_free(&mut self.frame);
            }
            if !self.context.is_null() {
                avcodec_free_context(&mut self.context);
            }
            if !self.device.is_null() {
                av_buffer_unref(&mut self.device);
            }
        }
    }
}
