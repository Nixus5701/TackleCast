//! Optional GPU-accelerated MJPEG decode via NVIDIA nvJPEG (CUDA).
//!
//! Dynamically loads nvcuda.dll and nvjpeg64_12.dll at runtime.
//! Returns None/falls back gracefully when CUDA or nvJPEG is unavailable.

#![cfg(feature = "gpu-decode")]

use crate::capture::{CaptureFrame, PixelFormat};
use crate::jpeg_quant::JpegQuant;
use std::borrow::Cow;
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use tracing::{debug, info, trace, warn};

// ---------------------------------------------------------------------------
// DHT (Huffman table) injection for UVC MJPEG streams
// ---------------------------------------------------------------------------
//
// Per the USB Video Class spec, UVC devices emit MJPEG frames that omit the
// DHT (Define Huffman Table) segment — the decoder is expected to use the
// standard JPEG Huffman tables. NVIDIA nvJPEG *may* handle this on some
// driver/CUDA versions (e.g. CUDA 13.2 + ShadowCast 3), but other capture
// cards (Elgato, AVerMedia, cheap USB dongles) will fail.
//
// Fix: scan the JPEG for a DHT marker (0xFF 0xC4) before the SOS marker
// (0xFF 0xDA). If absent, splice in the standard tables right before SOS.
// This is a ~420-byte memcpy with negligible overhead.

/// Standard JPEG Huffman tables (2 DC + 2 AC) as a single DHT segment.
/// This is the canonical set from the JPEG specification (ITU-T T.81, Annex K).
#[rustfmt::skip]
static STANDARD_DHT_SEGMENT: &[u8] = &[
    0xFF, 0xC4, // DHT marker
    0x01, 0xA2, // Length = 418 bytes (including this 2-byte length field)

    // --- DC luminance (table 0, class 0) ---
    0x00, // table class 0 (DC), table id 0
    // Number of codes of each length 1..16:
    0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    // Values:
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
    0x08, 0x09, 0x0A, 0x0B,

    // --- DC chrominance (table 1, class 0) ---
    0x01, // table class 0 (DC), table id 1
    0x00, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01,
    0x01, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
    0x08, 0x09, 0x0A, 0x0B,

    // --- AC luminance (table 0, class 1) ---
    0x10, // table class 1 (AC), table id 0
    0x00, 0x02, 0x01, 0x03, 0x03, 0x02, 0x04, 0x03,
    0x05, 0x05, 0x04, 0x04, 0x00, 0x00, 0x01, 0x7D,
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12,
    0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xA1, 0x08,
    0x23, 0x42, 0xB1, 0xC1, 0x15, 0x52, 0xD1, 0xF0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0A, 0x16,
    0x17, 0x18, 0x19, 0x1A, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2A, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39,
    0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79,
    0x7A, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8A, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98,
    0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5, 0xA6, 0xA7,
    0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6,
    0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3, 0xC4, 0xC5,
    0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2, 0xD3, 0xD4,
    0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xE1, 0xE2,
    0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA,
    0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,

    // --- AC chrominance (table 1, class 1) ---
    0x11, // table class 1 (AC), table id 1
    0x00, 0x02, 0x01, 0x02, 0x04, 0x04, 0x03, 0x04,
    0x07, 0x05, 0x04, 0x04, 0x00, 0x01, 0x02, 0x77,
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21,
    0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91,
    0xA1, 0xB1, 0xC1, 0x09, 0x23, 0x33, 0x52, 0xF0,
    0x15, 0x62, 0x72, 0xD1, 0x0A, 0x16, 0x24, 0x34,
    0xE1, 0x25, 0xF1, 0x17, 0x18, 0x19, 0x1A, 0x26,
    0x27, 0x28, 0x29, 0x2A, 0x35, 0x36, 0x37, 0x38,
    0x39, 0x3A, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4A, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
    0x59, 0x5A, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6A, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78,
    0x79, 0x7A, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8A, 0x92, 0x93, 0x94, 0x95, 0x96,
    0x97, 0x98, 0x99, 0x9A, 0xA2, 0xA3, 0xA4, 0xA5,
    0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xB2, 0xB3, 0xB4,
    0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xC2, 0xC3,
    0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xD2,
    0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA,
    0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9,
    0xEA, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8,
    0xF9, 0xFA,
];

/// Ensure JPEG data contains a DHT segment. If missing, inject the standard
/// Huffman tables before the SOS marker. Returns `Cow::Borrowed` when no
/// injection is needed (zero-copy fast path).
fn ensure_dht(jpeg_data: &[u8]) -> Cow<'_, [u8]> {
    // Walk JPEG markers looking for DHT (0xFFC4) or SOS (0xFFDA).
    // We skip the 2-byte SOI and scan marker-by-marker.
    let len = jpeg_data.len();
    if len < 4 {
        return Cow::Borrowed(jpeg_data);
    }

    let mut pos = 2; // skip SOI (FF D8)

    while pos + 1 < len {
        if jpeg_data[pos] != 0xFF {
            // Not at a marker — shouldn't happen in valid JPEG, bail out
            return Cow::Borrowed(jpeg_data);
        }

        let marker = jpeg_data[pos + 1];

        // Found DHT — no injection needed
        if marker == 0xC4 {
            return Cow::Borrowed(jpeg_data);
        }

        // Found SOS without having seen DHT — inject now
        if marker == 0xDA {
            trace!("MJPEG frame missing DHT — injecting standard Huffman tables");
            let mut patched = Vec::with_capacity(jpeg_data.len() + STANDARD_DHT_SEGMENT.len());
            patched.extend_from_slice(&jpeg_data[..pos]);
            patched.extend_from_slice(STANDARD_DHT_SEGMENT);
            patched.extend_from_slice(&jpeg_data[pos..]);
            return Cow::Owned(patched);
        }

        // Skip over this marker's payload.
        // Markers without a length field:
        if marker == 0xD8 || marker == 0xD9 || (0xD0..=0xD7).contains(&marker) {
            pos += 2;
            continue;
        }

        // Read 2-byte big-endian length (includes the length field itself)
        if pos + 3 >= len {
            break;
        }
        let seg_len = ((jpeg_data[pos + 2] as usize) << 8) | (jpeg_data[pos + 3] as usize);
        pos += 2 + seg_len;
    }

    // Couldn't find SOS — return as-is and let nvJPEG deal with it
    Cow::Borrowed(jpeg_data)
}

// ---------------------------------------------------------------------------
// CUDA Driver API — FFI types and constants
// ---------------------------------------------------------------------------

type CUresult = i32;
type CUdevice = i32;
type CUcontext = *mut c_void;
type CUstream = *mut c_void;
type CUdeviceptr = u64;
type CUexternalMemory = *mut c_void;

const CUDA_SUCCESS: CUresult = 0;

// External memory handle types for CUDA ↔ DX12 interop
const CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE: i32 = 0x02;
const CUDA_EXTERNAL_MEMORY_DEDICATED: u32 = 0x01;

/// Descriptor for importing external memory (DX12 shared handle → CUDA).
#[repr(C)]
struct CudaExternalMemoryHandleDesc {
    typ: i32,
    handle_win32_handle: *mut c_void, // NT handle
    handle_win32_name: *mut c_void,   // must be null when handle is set
    size: u64,
    flags: u32,
    reserved: [u32; 16],
}

/// CUDA_MEMCPY2D (cuda.h), for device-to-device copies of pitched planes.
#[repr(C)]
#[derive(Default)]
struct CudaMemcpy2D {
    src_x_in_bytes: usize,
    src_y: usize,
    src_memory_type: u32,
    src_host: usize,
    src_device: CUdeviceptr,
    src_array: usize,
    src_pitch: usize,
    dst_x_in_bytes: usize,
    dst_y: usize,
    dst_memory_type: u32,
    dst_host: usize,
    dst_device: CUdeviceptr,
    dst_array: usize,
    dst_pitch: usize,
    width_in_bytes: usize,
    height: usize,
}

const CU_MEMORYTYPE_DEVICE: u32 = 2;

/// Descriptor for mapping a buffer region within imported external memory.
#[repr(C)]
struct CudaExternalMemoryBufferDesc {
    offset: u64,
    size: u64,
    flags: u32,
    reserved: [u32; 16],
}

// ---------------------------------------------------------------------------
// nvJPEG API — FFI types and constants
// ---------------------------------------------------------------------------

type NvjpegStatus = i32;
type NvjpegHandle = *mut c_void;
type NvjpegJpegState = *mut c_void;

const NVJPEG_STATUS_SUCCESS: NvjpegStatus = 0;

#[allow(dead_code)]
const NVJPEG_OUTPUT_UNCHANGED: i32 = 0;
const NVJPEG_OUTPUT_YUV: i32 = 1;

const NVJPEG_MAX_COMPONENT: usize = 4;

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum NvjpegChromaSubsampling {
    Css444 = 0,
    Css422 = 1,
    Css420 = 2,
    Css440 = 3,
    Css411 = 4,
    Css410 = 5,
    CssGray = 6,
    CssUnknown = -1,
}

#[repr(C)]
struct NvjpegImage {
    channel: [*mut u8; NVJPEG_MAX_COMPONENT],
    pitch: [usize; NVJPEG_MAX_COMPONENT],
}

// ---------------------------------------------------------------------------
// Dynamic library wrappers
// ---------------------------------------------------------------------------

struct CudaLib {
    _lib: libloading::Library,
    cu_init: unsafe extern "system" fn(u32) -> CUresult,
    cu_device_get: unsafe extern "system" fn(*mut CUdevice, i32) -> CUresult,
    cu_ctx_create: unsafe extern "system" fn(*mut CUcontext, u32, CUdevice) -> CUresult,
    cu_ctx_destroy: unsafe extern "system" fn(CUcontext) -> CUresult,
    cu_stream_create: unsafe extern "system" fn(*mut CUstream, u32) -> CUresult,
    cu_stream_destroy: unsafe extern "system" fn(CUstream) -> CUresult,
    cu_stream_synchronize: unsafe extern "system" fn(CUstream) -> CUresult,
    cu_mem_alloc: unsafe extern "system" fn(*mut CUdeviceptr, usize) -> CUresult,
    cu_mem_free: unsafe extern "system" fn(CUdeviceptr) -> CUresult,
    cu_memcpy_dtoh: unsafe extern "system" fn(*mut c_void, CUdeviceptr, usize) -> CUresult,
    cu_memcpy_2d_async: Option<unsafe extern "system" fn(*const CudaMemcpy2D, CUstream) -> CUresult>,
    // External memory APIs for DX12 ↔ CUDA zero-copy interop (optional — may not exist on older drivers)
    cu_import_external_memory:
        Option<unsafe extern "system" fn(*mut CUexternalMemory, *const CudaExternalMemoryHandleDesc) -> CUresult>,
    cu_external_memory_get_mapped_buffer:
        Option<unsafe extern "system" fn(*mut CUdeviceptr, CUexternalMemory, *const CudaExternalMemoryBufferDesc) -> CUresult>,
    cu_destroy_external_memory:
        Option<unsafe extern "system" fn(CUexternalMemory) -> CUresult>,
}

impl CudaLib {
    fn try_load() -> Option<Self> {
        let lib = unsafe { libloading::Library::new("nvcuda.dll") }.ok()?;
        unsafe {
            // CUDA driver API uses versioned symbols (e.g. cuCtxCreate_v2)
            let cu_init = *lib.get(b"cuInit\0").ok()?;
            let cu_device_get = *lib.get(b"cuDeviceGet\0").ok()?;
            let cu_ctx_create = *lib.get(b"cuCtxCreate_v2\0").ok()?;
            let cu_ctx_destroy = *lib.get(b"cuCtxDestroy_v2\0").ok()?;
            let cu_stream_create = *lib.get(b"cuStreamCreate\0").ok()?;
            let cu_stream_destroy = *lib.get(b"cuStreamDestroy_v2\0").ok()?;
            let cu_stream_synchronize = *lib.get(b"cuStreamSynchronize\0").ok()?;
            let cu_mem_alloc = *lib.get(b"cuMemAlloc_v2\0").ok()?;
            let cu_mem_free = *lib.get(b"cuMemFree_v2\0").ok()?;
            let cu_memcpy_dtoh = *lib.get(b"cuMemcpyDtoH_v2\0").ok()?;
            let cu_memcpy_2d_async = lib.get(b"cuMemcpy2DAsync_v2\0").ok().map(|sym| *sym);

            // Optional external memory APIs (require CUDA 10+ / recent drivers)
            let cu_import_external_memory = lib
                .get(b"cuImportExternalMemory\0")
                .ok()
                .map(|sym| *sym);
            let cu_external_memory_get_mapped_buffer = lib
                .get(b"cuExternalMemoryGetMappedBuffer\0")
                .ok()
                .map(|sym| *sym);
            let cu_destroy_external_memory = lib
                .get(b"cuDestroyExternalMemory\0")
                .ok()
                .map(|sym| *sym);

            let has_ext_mem = cu_import_external_memory.is_some()
                && cu_external_memory_get_mapped_buffer.is_some()
                && cu_destroy_external_memory.is_some();
            if has_ext_mem {
                debug!("CUDA external memory APIs available (zero-copy eligible)");
            } else {
                debug!("CUDA external memory APIs not found (zero-copy not available)");
            }

            Some(Self {
                _lib: lib,
                cu_init,
                cu_device_get,
                cu_ctx_create,
                cu_ctx_destroy,
                cu_stream_create,
                cu_stream_destroy,
                cu_stream_synchronize,
                cu_mem_alloc,
                cu_mem_free,
                cu_memcpy_dtoh,
                cu_memcpy_2d_async,
                cu_import_external_memory,
                cu_external_memory_get_mapped_buffer,
                cu_destroy_external_memory,
            })
        }
    }

    /// Returns true if CUDA external memory APIs are available for zero-copy.
    fn has_external_memory_support(&self) -> bool {
        self.cu_import_external_memory.is_some()
            && self.cu_external_memory_get_mapped_buffer.is_some()
            && self.cu_destroy_external_memory.is_some()
    }
}

struct NvjpegLib {
    _lib: libloading::Library,
    create_simple: unsafe extern "system" fn(*mut NvjpegHandle) -> NvjpegStatus,
    destroy: unsafe extern "system" fn(NvjpegHandle) -> NvjpegStatus,
    state_create: unsafe extern "system" fn(NvjpegHandle, *mut NvjpegJpegState) -> NvjpegStatus,
    state_destroy: unsafe extern "system" fn(NvjpegJpegState) -> NvjpegStatus,
    get_image_info: unsafe extern "system" fn(
        NvjpegHandle,
        *const u8,
        usize,
        *mut i32,
        *mut i32,
        *mut [i32; NVJPEG_MAX_COMPONENT],
        *mut [i32; NVJPEG_MAX_COMPONENT],
    ) -> NvjpegStatus,
    decode: unsafe extern "system" fn(
        NvjpegHandle,
        NvjpegJpegState,
        *const u8,
        usize,
        i32, // output_format
        *mut NvjpegImage,
        CUstream,
    ) -> NvjpegStatus,
    /// The decoupled decode API, needed for the GPU-Huffman backend. Absent
    /// from very old nvJPEG builds.
    decoupled: Option<DecoupledApi>,
}

type Opaque = *mut c_void;
type Status = NvjpegStatus;

/// Entry points of nvJPEG's decoupled API (nvjpeg.h, "Decoder helper
/// functions" onwards).
struct DecoupledApi {
    decoder_create: unsafe extern "system" fn(NvjpegHandle, i32, *mut Opaque) -> Status,
    decoder_destroy: unsafe extern "system" fn(Opaque) -> Status,
    decoder_state_create: unsafe extern "system" fn(NvjpegHandle, Opaque, *mut NvjpegJpegState) -> Status,
    decoder_jpeg_supported: unsafe extern "system" fn(Opaque, Opaque, Opaque, *mut i32) -> Status,
    stream_create: unsafe extern "system" fn(NvjpegHandle, *mut Opaque) -> Status,
    stream_destroy: unsafe extern "system" fn(Opaque) -> Status,
    stream_parse: unsafe extern "system" fn(NvjpegHandle, *const u8, usize, i32, i32, Opaque) -> Status,
    params_create: unsafe extern "system" fn(NvjpegHandle, *mut Opaque) -> Status,
    params_destroy: unsafe extern "system" fn(Opaque) -> Status,
    params_set_output_format: unsafe extern "system" fn(Opaque, i32) -> Status,
    pinned_create: unsafe extern "system" fn(NvjpegHandle, *mut c_void, *mut Opaque) -> Status,
    pinned_destroy: unsafe extern "system" fn(Opaque) -> Status,
    device_create: unsafe extern "system" fn(NvjpegHandle, *mut c_void, *mut Opaque) -> Status,
    device_destroy: unsafe extern "system" fn(Opaque) -> Status,
    attach_pinned: unsafe extern "system" fn(NvjpegJpegState, Opaque) -> Status,
    attach_device: unsafe extern "system" fn(NvjpegJpegState, Opaque) -> Status,
    decode_jpeg: unsafe extern "system" fn(
        NvjpegHandle, Opaque, NvjpegJpegState, Opaque, *mut NvjpegImage, Opaque, CUstream,
    ) -> Status,
}

impl DecoupledApi {
    unsafe fn load(lib: &libloading::Library) -> Option<Self> {
        unsafe {
            Some(Self {
                decoder_create: *lib.get(b"nvjpegDecoderCreate\0").ok()?,
                decoder_destroy: *lib.get(b"nvjpegDecoderDestroy\0").ok()?,
                decoder_state_create: *lib.get(b"nvjpegDecoderStateCreate\0").ok()?,
                decoder_jpeg_supported: *lib.get(b"nvjpegDecoderJpegSupported\0").ok()?,
                stream_create: *lib.get(b"nvjpegJpegStreamCreate\0").ok()?,
                stream_destroy: *lib.get(b"nvjpegJpegStreamDestroy\0").ok()?,
                stream_parse: *lib.get(b"nvjpegJpegStreamParse\0").ok()?,
                params_create: *lib.get(b"nvjpegDecodeParamsCreate\0").ok()?,
                params_destroy: *lib.get(b"nvjpegDecodeParamsDestroy\0").ok()?,
                params_set_output_format: *lib.get(b"nvjpegDecodeParamsSetOutputFormat\0").ok()?,
                pinned_create: *lib.get(b"nvjpegBufferPinnedCreate\0").ok()?,
                pinned_destroy: *lib.get(b"nvjpegBufferPinnedDestroy\0").ok()?,
                device_create: *lib.get(b"nvjpegBufferDeviceCreate\0").ok()?,
                device_destroy: *lib.get(b"nvjpegBufferDeviceDestroy\0").ok()?,
                attach_pinned: *lib.get(b"nvjpegStateAttachPinnedBuffer\0").ok()?,
                attach_device: *lib.get(b"nvjpegStateAttachDeviceBuffer\0").ok()?,
                decode_jpeg: *lib.get(b"nvjpegDecodeJpeg\0").ok()?,
            })
        }
    }
}

/// nvJPEG's GPU-assisted Huffman backend (NVJPEG_BACKEND_GPU_HYBRID), which
/// moves entropy decoding from the CPU onto the GPU. Whether that is faster
/// for one 1080p frame depends on the GPU and CPU, so `BackendSelector`
/// measures it against the default backend before committing.
struct GpuHybrid {
    decoder: Opaque,
    state: NvjpegJpegState,
    stream: Opaque,
    params: Opaque,
    pinned: Opaque,
    device: Opaque,
}

const NVJPEG_BACKEND_GPU_HYBRID: i32 = 2;

impl GpuHybrid {
    /// Creates every object up front; on any failure, releases what was made.
    unsafe fn new(lib: &NvjpegLib, handle: NvjpegHandle) -> Option<Self> {
        let api = lib.decoupled.as_ref()?;
        let mut hybrid = Self {
            decoder: ptr::null_mut(),
            state: ptr::null_mut(),
            stream: ptr::null_mut(),
            params: ptr::null_mut(),
            pinned: ptr::null_mut(),
            device: ptr::null_mut(),
        };
        let ok = unsafe {
            (api.decoder_create)(handle, NVJPEG_BACKEND_GPU_HYBRID, &mut hybrid.decoder) == NVJPEG_STATUS_SUCCESS
                && (api.decoder_state_create)(handle, hybrid.decoder, &mut hybrid.state) == NVJPEG_STATUS_SUCCESS
                && (api.stream_create)(handle, &mut hybrid.stream) == NVJPEG_STATUS_SUCCESS
                && (api.params_create)(handle, &mut hybrid.params) == NVJPEG_STATUS_SUCCESS
                && (api.params_set_output_format)(hybrid.params, NVJPEG_OUTPUT_YUV) == NVJPEG_STATUS_SUCCESS
                && (api.pinned_create)(handle, ptr::null_mut(), &mut hybrid.pinned) == NVJPEG_STATUS_SUCCESS
                && (api.device_create)(handle, ptr::null_mut(), &mut hybrid.device) == NVJPEG_STATUS_SUCCESS
                && (api.attach_pinned)(hybrid.state, hybrid.pinned) == NVJPEG_STATUS_SUCCESS
                && (api.attach_device)(hybrid.state, hybrid.device) == NVJPEG_STATUS_SUCCESS
        };
        if ok {
            Some(hybrid)
        } else {
            unsafe { hybrid.destroy(lib) };
            None
        }
    }

    /// Decodes into `image` on `cuda_stream`. `Ok(false)` means this backend
    /// can't handle the stream and the caller should use the default one.
    unsafe fn decode(
        &self,
        lib: &NvjpegLib,
        handle: NvjpegHandle,
        data: &[u8],
        image: &mut NvjpegImage,
        cuda_stream: CUstream,
    ) -> Result<bool, GpuDecodeError> {
        let api = lib.decoupled.as_ref().expect("GpuHybrid requires the decoupled API");
        unsafe {
            let res = (api.stream_parse)(handle, data.as_ptr(), data.len(), 0, 0, self.stream);
            if res != NVJPEG_STATUS_SUCCESS {
                return Err(GpuDecodeError::Nvjpeg("nvjpegJpegStreamParse", res));
            }
            // 0 means supported.
            let mut unsupported = 1;
            let res = (api.decoder_jpeg_supported)(self.decoder, self.stream, self.params, &mut unsupported);
            if res != NVJPEG_STATUS_SUCCESS || unsupported != 0 {
                return Ok(false);
            }
            let res = (api.decode_jpeg)(handle, self.decoder, self.state, self.stream, image, self.params, cuda_stream);
            if res != NVJPEG_STATUS_SUCCESS {
                return Err(GpuDecodeError::Nvjpeg("nvjpegDecodeJpeg", res));
            }
        }
        Ok(true)
    }

    unsafe fn destroy(&mut self, lib: &NvjpegLib) {
        let Some(api) = lib.decoupled.as_ref() else { return };
        unsafe {
            if !self.state.is_null() { (lib.state_destroy)(self.state); }
            if !self.pinned.is_null() { (api.pinned_destroy)(self.pinned); }
            if !self.device.is_null() { (api.device_destroy)(self.device); }
            if !self.params.is_null() { (api.params_destroy)(self.params); }
            if !self.stream.is_null() { (api.stream_destroy)(self.stream); }
            if !self.decoder.is_null() { (api.decoder_destroy)(self.decoder); }
        }
        *self = Self {
            decoder: ptr::null_mut(),
            state: ptr::null_mut(),
            stream: ptr::null_mut(),
            params: ptr::null_mut(),
            pinned: ptr::null_mut(),
            device: ptr::null_mut(),
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    /// nvjpegDecode on the default (CPU-assisted Huffman) backend.
    Default,
    GpuHybrid,
    /// The GPU's fixed-function video decoder, through FFmpeg.
    Nvdec,
}

/// Times every available backend on the live stream, round-robin so all see
/// the same content, then keeps the fastest by median decode time.
struct BackendSelector {
    available: Vec<Backend>,
    chosen: Option<Backend>,
    frame: u32,
    /// Per backend: frames seen (for warm-up) and kept timings.
    samples: Vec<(Backend, u32, Vec<f32>)>,
}

/// Frames per backend before deciding.
const TRIAL_FRAMES: usize = 40;
/// First frames per backend ignored as warm-up (allocations, clocks).
const WARMUP_FRAMES: u32 = 4;

impl BackendSelector {
    /// `available` must start with `Backend::Default`, which never goes away.
    fn new(available: Vec<Backend>) -> Self {
        let chosen = (available.len() == 1).then_some(available[0]);
        let samples = available.iter().map(|b| (*b, 0, Vec::new())).collect();
        Self { available, chosen, frame: 0, samples }
    }

    fn next(&self) -> Backend {
        self.chosen.unwrap_or(self.available[self.frame as usize % self.available.len()])
    }

    /// Stops trying a backend (unsupported stream, or an error).
    fn reject(&mut self, backend: Backend) {
        if backend == Backend::Default {
            return;
        }
        self.available.retain(|b| *b != backend);
        self.samples.retain(|(b, _, _)| *b != backend);
        if self.chosen == Some(backend) || self.available.len() == 1 {
            self.chosen = Some(Backend::Default);
        }
    }

    /// Records one decode; returns the decision and every median once made.
    fn record(&mut self, backend: Backend, millis: f32) -> Option<(Backend, Vec<(Backend, f32)>)> {
        if self.chosen.is_some() {
            return None;
        }
        if let Some((_, seen, values)) = self.samples.iter_mut().find(|(b, _, _)| *b == backend) {
            *seen += 1;
            if *seen > WARMUP_FRAMES {
                values.push(millis);
            }
        }
        self.frame += 1;
        if self.samples.iter().any(|(_, _, v)| v.len() < TRIAL_FRAMES) {
            return None;
        }
        let medians: Vec<(Backend, f32)> = self
            .samples
            .iter_mut()
            .map(|(b, _, values)| {
                values.sort_by(f32::total_cmp);
                (*b, values[values.len() / 2])
            })
            .collect();
        let choice = medians.iter().min_by(|a, b| a.1.total_cmp(&b.1)).map(|m| m.0).unwrap_or(Backend::Default);
        self.chosen = Some(choice);
        Some((choice, medians))
    }
}

fn available_backends(gpu_hybrid: bool, nvdec: bool) -> Vec<Backend> {
    let mut backends = vec![Backend::Default];
    if gpu_hybrid {
        backends.push(Backend::GpuHybrid);
    }
    if nvdec {
        backends.push(Backend::Nvdec);
    }
    backends
}

impl NvjpegLib {
    fn try_load() -> Option<Self> {
        // Try loading from PATH first (handles bundled DLLs next to exe),
        // then search common CUDA Toolkit install paths.
        let dll_names = ["nvjpeg64_13.dll", "nvjpeg64_12.dll", "nvjpeg64_11.dll"];
        let lib = Self::find_library(&dll_names)?;
        unsafe {
            let create_simple = *lib.get(b"nvjpegCreateSimple\0").ok()?;
            let destroy = *lib.get(b"nvjpegDestroy\0").ok()?;
            let state_create = *lib.get(b"nvjpegJpegStateCreate\0").ok()?;
            let state_destroy = *lib.get(b"nvjpegJpegStateDestroy\0").ok()?;
            let get_image_info = *lib.get(b"nvjpegGetImageInfo\0").ok()?;
            let decode = *lib.get(b"nvjpegDecode\0").ok()?;
            let decoupled = DecoupledApi::load(&lib);
            Some(Self {
                _lib: lib,
                create_simple,
                destroy,
                state_create,
                state_destroy,
                get_image_info,
                decode,
                decoupled,
            })
        }
    }

    /// Search for nvJPEG DLL by name on PATH, then in common CUDA install directories.
    fn find_library(dll_names: &[&str]) -> Option<libloading::Library> {
        // First try the default search order (exe dir, system dirs, PATH)
        for name in dll_names {
            if let Ok(lib) = unsafe { libloading::Library::new(*name) } {
                info!("loaded {name} from default search path");
                return Some(lib);
            }
        }

        // Search common CUDA Toolkit install locations
        let cuda_base = std::path::Path::new(
            r"C:\Program Files\NVIDIA GPU Computing Toolkit\CUDA",
        );
        if let Ok(entries) = std::fs::read_dir(cuda_base) {
            // Collect and sort version dirs in reverse so newest is tried first
            let mut versions: Vec<_> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .collect();
            versions.sort_by_key(|b| std::cmp::Reverse(b.file_name()));

            for version_dir in versions {
                // Check both bin/x64/ and bin/ subdirectories
                for sub in &["bin/x64", "bin"] {
                    let bin_dir = version_dir.path().join(sub);
                    for name in dll_names {
                        let full_path = bin_dir.join(name);
                        if full_path.exists() {
                            if let Ok(lib) = unsafe { libloading::Library::new(&full_path) } {
                                info!("loaded {name} from {}", full_path.display());
                                return Some(lib);
                            }
                        }
                    }
                }
            }
        }

        debug!("nvJPEG DLL not found in any searched location");
        None
    }
}

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum GpuDecodeError {
    Busy,
    Cuda(&'static str, CUresult),
    Nvjpeg(&'static str, NvjpegStatus),
    InvalidData(String),
    /// The stream can't be decoded into the renderer's 4:2:2 layout (other
    /// chroma subsampling, or larger than the shared allocation). Retrying
    /// later frames won't help; the caller should switch to software decode.
    Unsupported(String),
}

impl std::fmt::Display for GpuDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("shared GPU buffers are still in use"),
            Self::Cuda(op, code) => write!(f, "CUDA {op} failed (error {code})"),
            Self::Nvjpeg(op, code) => write!(f, "nvJPEG {op} failed (error {code})"),
            Self::InvalidData(msg) => write!(f, "invalid JPEG data: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported for GPU decode: {msg}"),
        }
    }
}

// ---------------------------------------------------------------------------
// GPU device memory helper
// ---------------------------------------------------------------------------

struct DeviceBuffer {
    ptr: CUdeviceptr,
}

// ---------------------------------------------------------------------------
// NvjpegDecoder — the public API
// ---------------------------------------------------------------------------

/// Imported DX12 shared buffer mapped into CUDA address space.
struct ImportedSharedBuffer {
    ext_mem: CUexternalMemory,
    device_ptr: CUdeviceptr,
}

/// One double-buffer set of imported shared plane buffers.
struct SharedPlaneSet {
    y: ImportedSharedBuffer,
    u: ImportedSharedBuffer,
    v: ImportedSharedBuffer,
    /// Row pitch for Y plane (aligned to wgpu's COPY_BYTES_PER_ROW_ALIGNMENT).
    y_pitch: u32,
    /// Row pitch for U/V planes (aligned).
    uv_pitch: u32,
}

/// Decode mode determines where decoded frames end up.
enum DecodeMode {
    /// CUDA-owned device buffers + double-buffered host readback (fallback).
    /// Two sets of host buffers: decode into one, move the other into CaptureFrame.
    Owned {
        d_y: DeviceBuffer,
        d_u: DeviceBuffer,
        d_v: DeviceBuffer,
        host_bufs: [HostPlaneSet; 2],
        host_index: usize,
    },
    /// DX12 shared buffers imported into CUDA (zero-copy path).
    Shared {
        sets: Vec<SharedPlaneSet>,
        current_index: usize,
        leases: Vec<Arc<()>>,
    },
}

/// One set of host-side plane buffers for readback.
struct HostPlaneSet {
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

pub struct NvjpegDecoder {
    cuda: CudaLib,
    nvjpeg: NvjpegLib,
    ctx: CUcontext,
    stream: CUstream,
    handle: NvjpegHandle,
    state: NvjpegJpegState,
    mode: DecodeMode,
    // Current allocation dimensions
    alloc_width: u32,
    alloc_height: u32,
    // Whether first frame has been validated
    validated: bool,
    gpu_hybrid: Option<GpuHybrid>,
    /// Hardware decode; zero-copy mode only.
    nvdec: Option<crate::nvdec::NvdecDecoder>,
    backend: BackendSelector,
}

/// Returns true if this decoder is using zero-copy shared buffers.
impl NvjpegDecoder {
    pub fn is_zero_copy(&self) -> bool {
        matches!(self.mode, DecodeMode::Shared { .. })
    }
}

impl NvjpegDecoder {
    /// Attempt to initialize CUDA + nvJPEG. Returns None if unavailable.
    pub fn try_new() -> Option<Self> {
        let cuda = CudaLib::try_load().or_else(|| {
            debug!("nvcuda.dll not found — GPU decode unavailable");
            None
        })?;

        let nvjpeg = NvjpegLib::try_load().or_else(|| {
            debug!("nvjpeg DLL not found — GPU decode unavailable");
            None
        })?;

        unsafe {
            // Initialize CUDA driver
            let res = (cuda.cu_init)(0);
            if res != CUDA_SUCCESS {
                debug!("cuInit failed (error {res})");
                return None;
            }

            // Get device 0
            let mut device: CUdevice = 0;
            let res = (cuda.cu_device_get)(&mut device, 0);
            if res != CUDA_SUCCESS {
                debug!("cuDeviceGet failed (error {res})");
                return None;
            }

            // Create context (flags=0 for default scheduling)
            let mut ctx: CUcontext = ptr::null_mut();
            let res = (cuda.cu_ctx_create)(&mut ctx, 0, device);
            if res != CUDA_SUCCESS {
                debug!("cuCtxCreate failed (error {res})");
                return None;
            }

            // Create stream (flags=0 for default)
            let mut stream: CUstream = ptr::null_mut();
            let res = (cuda.cu_stream_create)(&mut stream, 0);
            if res != CUDA_SUCCESS {
                debug!("cuStreamCreate failed (error {res})");
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            // Create nvJPEG handle and state
            let mut handle: NvjpegHandle = ptr::null_mut();
            let res = (nvjpeg.create_simple)(&mut handle);
            if res != NVJPEG_STATUS_SUCCESS {
                debug!("nvjpegCreateSimple failed (error {res})");
                (cuda.cu_stream_destroy)(stream);
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            let mut state: NvjpegJpegState = ptr::null_mut();
            let res = (nvjpeg.state_create)(handle, &mut state);
            if res != NVJPEG_STATUS_SUCCESS {
                debug!("nvjpegJpegStateCreate failed (error {res})");
                (nvjpeg.destroy)(handle);
                (cuda.cu_stream_destroy)(stream);
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            // Pre-allocate buffers for 2560x1440 YUV 4:2:2
            let w = 2560_u32;
            let h = 1440_u32;
            let y_size = (w * h) as usize;
            let uv_size = ((w / 2) * h) as usize;

            let alloc_buf = |size: usize| -> Option<DeviceBuffer> {
                let mut ptr: CUdeviceptr = 0;
                let res = (cuda.cu_mem_alloc)(&mut ptr, size);
                if res != CUDA_SUCCESS {
                    debug!("cuMemAlloc failed for {size} bytes (error {res})");
                    None
                } else {
                    Some(DeviceBuffer { ptr })
                }
            };

            let Some(d_y) = alloc_buf(y_size) else {
                (nvjpeg.state_destroy)(state);
                (nvjpeg.destroy)(handle);
                (cuda.cu_stream_destroy)(stream);
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            };
            let d_u = match alloc_buf(uv_size) {
                Some(buf) => buf,
                None => {
                    (cuda.cu_mem_free)(d_y.ptr);
                    (nvjpeg.state_destroy)(state);
                    (nvjpeg.destroy)(handle);
                    (cuda.cu_stream_destroy)(stream);
                    (cuda.cu_ctx_destroy)(ctx);
                    return None;
                }
            };
            let d_v = match alloc_buf(uv_size) {
                Some(buf) => buf,
                None => {
                    (cuda.cu_mem_free)(d_u.ptr);
                    (cuda.cu_mem_free)(d_y.ptr);
                    (nvjpeg.state_destroy)(state);
                    (nvjpeg.destroy)(handle);
                    (cuda.cu_stream_destroy)(stream);
                    (cuda.cu_ctx_destroy)(ctx);
                    return None;
                }
            };

            let gpu_hybrid = GpuHybrid::new(&nvjpeg, handle);
            info!(
                "nvJPEG GPU decoder initialized in owned mode (pre-allocated for {}x{} YUV 4:2:2)",
                w, h
            );

            Some(Self {
                cuda,
                nvjpeg,
                ctx,
                stream,
                handle,
                state,
                mode: DecodeMode::Owned {
                    d_y,
                    d_u,
                    d_v,
                    host_bufs: [
                        HostPlaneSet {
                            y: vec![0u8; y_size],
                            u: vec![0u8; uv_size],
                            v: vec![0u8; uv_size],
                        },
                        HostPlaneSet {
                            y: vec![0u8; y_size],
                            u: vec![0u8; uv_size],
                            v: vec![0u8; uv_size],
                        },
                    ],
                    host_index: 0,
                },
                alloc_width: w,
                alloc_height: h,
                validated: false,
                backend: BackendSelector::new(available_backends(gpu_hybrid.is_some(), false)),
                gpu_hybrid,
                nvdec: None,
            })
        }
    }

    /// Initialize with DX12 shared buffers for zero-copy decode.
    /// `import_handles` contains NT handles + sizes for each double-buffer set.
    /// The handles are consumed (imported into CUDA, then closed via Drop).
    pub fn try_new_shared(
        mut import_handles: crate::dx12_interop::ImportHandles,
    ) -> Option<Self> {
        let cuda = CudaLib::try_load().or_else(|| {
            debug!("nvcuda.dll not found — GPU decode unavailable");
            None
        })?;

        if !cuda.has_external_memory_support() {
            debug!("CUDA external memory APIs not available — falling back to owned mode");
            return None;
        }

        let nvjpeg = NvjpegLib::try_load().or_else(|| {
            debug!("nvjpeg DLL not found — GPU decode unavailable");
            None
        })?;

        unsafe {
            let res = (cuda.cu_init)(0);
            if res != CUDA_SUCCESS {
                debug!("cuInit failed (error {res})");
                return None;
            }

            let mut device: CUdevice = 0;
            let res = (cuda.cu_device_get)(&mut device, 0);
            if res != CUDA_SUCCESS {
                debug!("cuDeviceGet failed (error {res})");
                return None;
            }

            let mut ctx: CUcontext = ptr::null_mut();
            let res = (cuda.cu_ctx_create)(&mut ctx, 0, device);
            if res != CUDA_SUCCESS {
                debug!("cuCtxCreate failed (error {res})");
                return None;
            }

            let mut stream: CUstream = ptr::null_mut();
            let res = (cuda.cu_stream_create)(&mut stream, 0);
            if res != CUDA_SUCCESS {
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            let mut nvjpeg_handle: NvjpegHandle = ptr::null_mut();
            let res = (nvjpeg.create_simple)(&mut nvjpeg_handle);
            if res != NVJPEG_STATUS_SUCCESS {
                (cuda.cu_stream_destroy)(stream);
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            let mut nvjpeg_state: NvjpegJpegState = ptr::null_mut();
            let res = (nvjpeg.state_create)(nvjpeg_handle, &mut nvjpeg_state);
            if res != NVJPEG_STATUS_SUCCESS {
                (nvjpeg.destroy)(nvjpeg_handle);
                (cuda.cu_stream_destroy)(stream);
                (cuda.cu_ctx_destroy)(ctx);
                return None;
            }

            // Import each shared buffer set from DX12 handles
            let cu_import = cuda.cu_import_external_memory.unwrap();
            let cu_map = cuda.cu_external_memory_get_mapped_buffer.unwrap();

            let import_buffer =
                |handle: *mut c_void, size: u64| -> Option<ImportedSharedBuffer> {
                    let desc = CudaExternalMemoryHandleDesc {
                        typ: CU_EXTERNAL_MEMORY_HANDLE_TYPE_D3D12_RESOURCE,
                        handle_win32_handle: handle,
                        handle_win32_name: ptr::null_mut(),
                        size,
                        flags: CUDA_EXTERNAL_MEMORY_DEDICATED,
                        reserved: [0; 16],
                    };

                    let mut ext_mem: CUexternalMemory = ptr::null_mut();
                    let res = cu_import(&mut ext_mem, &desc);
                    if res != CUDA_SUCCESS {
                        warn!("cuImportExternalMemory failed (error {res})");
                        return None;
                    }

                    let buf_desc = CudaExternalMemoryBufferDesc {
                        offset: 0,
                        size,
                        flags: 0,
                        reserved: [0; 16],
                    };

                    let mut device_ptr: CUdeviceptr = 0;
                    let res = cu_map(&mut device_ptr, ext_mem, &buf_desc);
                    if res != CUDA_SUCCESS {
                        warn!("cuExternalMemoryGetMappedBuffer failed (error {res})");
                        let cu_destroy = cuda.cu_destroy_external_memory.unwrap();
                        cu_destroy(ext_mem);
                        return None;
                    }

                    Some(ImportedSharedBuffer {
                        ext_mem,
                        device_ptr,
                    })
                };

            let mut sets = Vec::with_capacity(import_handles.sets.len());
            for (i, handle_set) in import_handles.sets.iter_mut().enumerate() {
                let y = match import_buffer(handle_set.y_handle, handle_set.y_size) {
                    Some(b) => b,
                    None => {
                        warn!("failed to import Y shared buffer for set {i}");
                        // Cleanup already-imported sets
                        cleanup_shared_sets(&cuda, &mut sets);
                        (nvjpeg.state_destroy)(nvjpeg_state);
                        (nvjpeg.destroy)(nvjpeg_handle);
                        (cuda.cu_stream_destroy)(stream);
                        (cuda.cu_ctx_destroy)(ctx);
                        return None;
                    }
                };
                // Handle was consumed by CUDA — null it so Drop won't close it
                handle_set.take_y_handle();

                let u = match import_buffer(handle_set.u_handle, handle_set.u_size) {
                    Some(b) => b,
                    None => {
                        warn!("failed to import U shared buffer for set {i}");
                        let cu_destroy = cuda.cu_destroy_external_memory.unwrap();
                        cu_destroy(y.ext_mem);
                        cleanup_shared_sets(&cuda, &mut sets);
                        (nvjpeg.state_destroy)(nvjpeg_state);
                        (nvjpeg.destroy)(nvjpeg_handle);
                        (cuda.cu_stream_destroy)(stream);
                        (cuda.cu_ctx_destroy)(ctx);
                        return None;
                    }
                };
                handle_set.take_u_handle();

                let v = match import_buffer(handle_set.v_handle, handle_set.v_size) {
                    Some(b) => b,
                    None => {
                        warn!("failed to import V shared buffer for set {i}");
                        let cu_destroy = cuda.cu_destroy_external_memory.unwrap();
                        cu_destroy(u.ext_mem);
                        cu_destroy(y.ext_mem);
                        cleanup_shared_sets(&cuda, &mut sets);
                        (nvjpeg.state_destroy)(nvjpeg_state);
                        (nvjpeg.destroy)(nvjpeg_handle);
                        (cuda.cu_stream_destroy)(stream);
                        (cuda.cu_ctx_destroy)(ctx);
                        return None;
                    }
                };
                handle_set.take_v_handle();

                debug!("imported DX12 shared buffer set {i} into CUDA");
                sets.push(SharedPlaneSet {
                    y,
                    u,
                    v,
                    y_pitch: import_handles.layout.y_pitch,
                    uv_pitch: import_handles.layout.uv_pitch,
                });
            }

            // import_handles is dropped here — any handles that weren't
            // successfully imported (nulled via take_*_handle) are closed by
            // ImportHandleSet::drop(). Successfully imported ones were nulled
            // so Drop is a no-op for them.

            let alloc_width = import_handles.layout.width;
            let alloc_height = import_handles.layout.height;

            let gpu_hybrid = GpuHybrid::new(&nvjpeg, nvjpeg_handle);
            let nvdec = if cuda.cu_memcpy_2d_async.is_some() {
                match crate::nvdec::NvdecDecoder::new(ctx, stream) {
                    Ok(decoder) => Some(decoder),
                    Err(error) => {
                        info!("NVDEC hardware MJPEG decode unavailable: {error}");
                        None
                    }
                }
            } else {
                None
            };
            info!(
                "nvJPEG GPU decoder initialized in zero-copy mode ({} buffer sets, Y={}B UV={}B)",
                sets.len(),
                import_handles.layout.y_size,
                import_handles.layout.uv_size,
            );

            Some(Self {
                cuda,
                nvjpeg,
                ctx,
                stream,
                handle: nvjpeg_handle,
                state: nvjpeg_state,
                mode: DecodeMode::Shared {
                    leases: (0..sets.len()).map(|_| Arc::new(())).collect(),
                    sets,
                    current_index: 0,
                },
                alloc_width,
                alloc_height,
                validated: false,
                backend: BackendSelector::new(available_backends(gpu_hybrid.is_some(), nvdec.is_some())),
                gpu_hybrid,
                nvdec,
            })
        }
    }

    /// Decode a raw JPEG frame on the GPU, writing the result into `out`.
    ///
    /// In zero-copy mode `out` becomes a `CaptureFrame::Gpu` naming the shared
    /// DX12 buffer set the decode landed in. In owned mode the decoded planes
    /// are copied into `out`'s `Cpu` plane buffers, reusing whatever capacity
    /// they already have — so a frame recycled from the triple buffer decodes
    /// without touching the allocator.
    ///
    /// `out` is left alone on error, so the caller can decode into it again.
    pub fn decode_into(
        &mut self,
        jpeg_data: &[u8],
        out: &mut CaptureFrame,
    ) -> Result<(), GpuDecodeError> {
        if jpeg_data.len() < 2 || jpeg_data[0] != 0xFF || jpeg_data[1] != 0xD8 {
            return Err(GpuDecodeError::InvalidData(
                "data does not start with JPEG SOI marker (FF D8)".into(),
            ));
        }

        // Inject standard Huffman tables if the UVC device omitted them.
        let jpeg_data = ensure_dht(jpeg_data);

        // Read the header of every frame, not just the first: nvJPEG writes
        // whatever geometry the JPEG declares, so a frame larger than the
        // allocation, or with other chroma subsampling, would write past the
        // end of the plane buffers. This is a CPU-side header parse.
        let (width, height, subsampling, components) = self.get_image_info(&jpeg_data)?;
        if !self.validated {
            info!(
                "nvJPEG first frame: {}x{}, subsampling={:?}, components={}",
                width, height, subsampling, components
            );
        }
        // The planes are sized, and the shader samples them, as 4:2:2. 4:4:4
        // would overflow the chroma buffers; 4:2:0 would render garbage.
        if subsampling != NvjpegChromaSubsampling::Css422 || components != 3 {
            return Err(GpuDecodeError::Unsupported(format!(
                "{subsampling:?} with {components} components (only 3-component 4:2:2 is supported)"
            )));
        }
        if width == 0 || height == 0 || width % 2 != 0 {
            return Err(GpuDecodeError::InvalidData(format!("unusable dimensions {width}x{height}")));
        }

        // Reallocate if dimensions changed (owned mode only)
        self.ensure_buffers(width, height)?;
        self.validated = true;

        // Release the producer's old slot, then claim storage with no CPU/GPU readers.
        if let DecodeMode::Shared { leases, current_index, .. } = &mut self.mode {
            *out = CaptureFrame::empty();
            *current_index = crate::frame_storage::free_slot(leases)
                .ok_or(GpuDecodeError::Busy)?;
        }

        // Get the device pointers and row pitches for the current decode target.
        // In shared mode, pitches are aligned to wgpu's COPY_BYTES_PER_ROW_ALIGNMENT
        // so that copy_buffer_to_texture works without re-packing.
        let (d_y_ptr, d_u_ptr, d_v_ptr, y_pitch, uv_pitch) = match &self.mode {
            DecodeMode::Owned { d_y, d_u, d_v, .. } => {
                (d_y.ptr, d_u.ptr, d_v.ptr, width as usize, (width / 2) as usize)
            }
            DecodeMode::Shared { sets, current_index, .. } => {
                let set = &sets[*current_index];
                (
                    set.y.device_ptr,
                    set.u.device_ptr,
                    set.v.device_ptr,
                    set.y_pitch as usize,
                    set.uv_pitch as usize,
                )
            }
        };

        let mut output = NvjpegImage {
            channel: [
                d_y_ptr as *mut u8,
                d_u_ptr as *mut u8,
                d_v_ptr as *mut u8,
                ptr::null_mut(),
            ],
            pitch: [y_pitch, uv_pitch, uv_pitch, 0],
        };

        // Decode on GPU (async on CUDA stream), with whichever backend the
        // selector is trying or has chosen.
        let started = std::time::Instant::now();
        let mut backend = self.backend.next();
        let mut layout = crate::capture::GpuLayout::Planar422;
        if backend == Backend::Nvdec {
            match self.decode_nvdec(&jpeg_data, d_y_ptr, d_u_ptr, y_pitch) {
                Ok(nvdec_layout) => layout = nvdec_layout,
                Err(error) => {
                    warn!("NVDEC hardware decode failed ({error}); using nvJPEG");
                    self.backend.reject(Backend::Nvdec);
                    self.nvdec = None;
                    backend = self.backend.next();
                }
            }
        }
        if backend == Backend::GpuHybrid {
            let hybrid = self.gpu_hybrid.as_ref().expect("selector only picks an available backend");
            match unsafe { hybrid.decode(&self.nvjpeg, self.handle, &jpeg_data, &mut output, self.stream) } {
                Ok(true) => {}
                Ok(false) => {
                    info!("nvJPEG GPU-Huffman backend does not support this stream; using the default backend");
                    self.backend.reject(Backend::GpuHybrid);
                    backend = Backend::Default;
                }
                Err(error) => {
                    warn!("nvJPEG GPU-Huffman backend failed ({error}); using the default backend");
                    self.backend.reject(Backend::GpuHybrid);
                    backend = Backend::Default;
                }
            }
        }
        unsafe {
            if backend == Backend::Default {
                let res = (self.nvjpeg.decode)(
                    self.handle,
                    self.state,
                    (*jpeg_data).as_ptr(),
                    (*jpeg_data).len(),
                    NVJPEG_OUTPUT_YUV,
                    &mut output,
                    self.stream,
                );
                if res != NVJPEG_STATUS_SUCCESS {
                    return Err(GpuDecodeError::Nvjpeg("nvjpegDecode", res));
                }
            }

            // Synchronize — wait for GPU decode to finish
            let res = (self.cuda.cu_stream_synchronize)(self.stream);
            if res != CUDA_SUCCESS {
                return Err(GpuDecodeError::Cuda("cuStreamSynchronize", res));
            }
        }
        let millis = started.elapsed().as_secs_f32() * 1000.0;
        if let Some((choice, medians)) = self.backend.record(backend, millis) {
            let timings: Vec<String> = medians.iter().map(|(b, ms)| format!("{b:?} {ms:.2} ms")).collect();
            info!("MJPEG decoder selected: {choice:?} (median decode: {})", timings.join(", "));
            if choice != Backend::Nvdec {
                // Free the hardware decoder's surfaces if it lost.
                self.nvdec = None;
            }
        }

        match &mut self.mode {
            DecodeMode::Shared { current_index, leases, .. } => {
                // Zero-copy: the data is already in the shared DX12 buffer, so
                // the frame just names the set and advances the index.
                let buffer_index = *current_index;
                let lease = leases[buffer_index].clone();
                *out = CaptureFrame::Gpu {
                    width,
                    height,
                    buffer_index,
                    lease,
                    layout,
                    quant: JpegQuant::parse(&jpeg_data),
                    timing: Default::default(),
                };
                Ok(())
            }
            DecodeMode::Owned {
                d_y,
                d_u,
                d_v,
                host_bufs,
                host_index,
            } => {
                // Fallback: copy the decoded planes device → host staging
                // buffers → `out`. The host_bufs are fixed staging memory for
                // cuMemcpyDtoH, sized by ensure_buffers().
                let y_size = (width * height) as usize;
                let uv_size = ((width / 2) * height) as usize;

                let idx = *host_index;
                let len = host_bufs.len();
                let buf = &mut host_bufs[idx];

                unsafe {
                    let res = (self.cuda.cu_memcpy_dtoh)(
                        buf.y.as_mut_ptr() as *mut c_void,
                        d_y.ptr,
                        y_size,
                    );
                    if res != CUDA_SUCCESS {
                        return Err(GpuDecodeError::Cuda("cuMemcpyDtoH (Y)", res));
                    }

                    let res = (self.cuda.cu_memcpy_dtoh)(
                        buf.u.as_mut_ptr() as *mut c_void,
                        d_u.ptr,
                        uv_size,
                    );
                    if res != CUDA_SUCCESS {
                        return Err(GpuDecodeError::Cuda("cuMemcpyDtoH (U)", res));
                    }

                    let res = (self.cuda.cu_memcpy_dtoh)(
                        buf.v.as_mut_ptr() as *mut c_void,
                        d_v.ptr,
                        uv_size,
                    );
                    if res != CUDA_SUCCESS {
                        return Err(GpuDecodeError::Cuda("cuMemcpyDtoH (V)", res));
                    }
                }

                // Advance to the other host buffer set for next decode
                *host_index = (idx + 1) % len;

                // Copy staging → out, reusing out's existing plane capacity.
                let (y_data, u_data, v_data) =
                    out.reshape_cpu(width, height, PixelFormat::Yuvj422p, y_size, uv_size, uv_size);
                y_data.copy_from_slice(&buf.y[..y_size]);
                u_data.copy_from_slice(&buf.u[..uv_size]);
                v_data.copy_from_slice(&buf.v[..uv_size]);
                out.set_quant(JpegQuant::parse(&jpeg_data));

                Ok(())
            }
        }
    }

    /// Decodes with NVDEC and copies the result into the claimed shared set:
    /// luma to the Y buffer, interleaved chroma to the U buffer (sized for
    /// it). Returns the layout the renderer should read.
    fn decode_nvdec(
        &mut self,
        jpeg: &[u8],
        luma_dst: CUdeviceptr,
        chroma_dst: CUdeviceptr,
        dst_pitch: usize,
    ) -> Result<crate::capture::GpuLayout, String> {
        let copy = self.cuda.cu_memcpy_2d_async.ok_or("cuMemcpy2DAsync unavailable")?;
        let stream = self.stream;
        let (alloc_width, alloc_height) = (self.alloc_width, self.alloc_height);
        let nvdec = self.nvdec.as_mut().ok_or("NVDEC decoder not initialised")?;
        nvdec.decode(jpeg, |frame| {
            if frame.width != alloc_width || frame.height != alloc_height {
                return Err(format!("{}x{} frame does not match the shared allocation", frame.width, frame.height));
            }
            let plane = |src, src_pitch, dst, rows| CudaMemcpy2D {
                src_memory_type: CU_MEMORYTYPE_DEVICE,
                src_device: src,
                src_pitch,
                dst_memory_type: CU_MEMORYTYPE_DEVICE,
                dst_device: dst,
                dst_pitch,
                width_in_bytes: frame.width as usize,
                height: rows as usize,
                ..Default::default()
            };
            for (name, description) in [
                ("luma", plane(frame.luma, frame.luma_pitch, luma_dst, frame.height)),
                ("chroma", plane(frame.chroma, frame.chroma_pitch, chroma_dst, frame.chroma_rows)),
            ] {
                let res = unsafe { copy(&description, stream) };
                if res != CUDA_SUCCESS {
                    return Err(format!("cuMemcpy2DAsync ({name}) failed (error {res})"));
                }
            }
            Ok(if frame.chroma_rows == frame.height {
                crate::capture::GpuLayout::Interleaved422
            } else {
                crate::capture::GpuLayout::Interleaved420
            })
        })
    }

    /// Query JPEG dimensions and subsampling from compressed data.
    fn get_image_info(
        &self,
        jpeg_data: &[u8],
    ) -> Result<(u32, u32, NvjpegChromaSubsampling, i32), GpuDecodeError> {
        let mut n_components: i32 = 0;
        let mut subsampling: i32 = -1;
        let mut widths = [0i32; NVJPEG_MAX_COMPONENT];
        let mut heights = [0i32; NVJPEG_MAX_COMPONENT];

        unsafe {
            let res = (self.nvjpeg.get_image_info)(
                self.handle,
                jpeg_data.as_ptr(),
                jpeg_data.len(),
                &mut n_components,
                &mut subsampling,
                &mut widths,
                &mut heights,
            );
            if res != NVJPEG_STATUS_SUCCESS {
                return Err(GpuDecodeError::Nvjpeg("nvjpegGetImageInfo", res));
            }
        }

        let css = match subsampling {
            0 => NvjpegChromaSubsampling::Css444,
            1 => NvjpegChromaSubsampling::Css422,
            2 => NvjpegChromaSubsampling::Css420,
            3 => NvjpegChromaSubsampling::Css440,
            4 => NvjpegChromaSubsampling::Css411,
            5 => NvjpegChromaSubsampling::Css410,
            6 => NvjpegChromaSubsampling::CssGray,
            _ => NvjpegChromaSubsampling::CssUnknown,
        };

        Ok((widths[0] as u32, heights[0] as u32, css, n_components))
    }

    /// Reallocate device and host buffers if dimensions changed (owned mode only).
    /// In shared mode, buffers are pre-allocated by the DX12 interop layer.
    fn ensure_buffers(&mut self, width: u32, height: u32) -> Result<(), GpuDecodeError> {
        if width == self.alloc_width && height == self.alloc_height {
            return Ok(());
        }

        match &mut self.mode {
            DecodeMode::Shared { .. } => {
                // Renderer and CUDA must agree on the allocation's row pitch and size.
                Err(GpuDecodeError::Unsupported(format!(
                    "{width}x{height} frame does not match the {}x{} shared allocation",
                    self.alloc_width, self.alloc_height
                )))
            }
            DecodeMode::Owned {
                d_y,
                d_u,
                d_v,
                host_bufs,
                ..
            } => {
                info!(
                    "nvJPEG reallocating owned buffers: {}x{} -> {}x{}",
                    self.alloc_width, self.alloc_height, width, height
                );

                let y_size = (width * height) as usize;
                let uv_size = ((width / 2) * height) as usize;

                // Free old device buffers. Zero the pointers straight away so
                // a failed allocation below can't leave Drop to free them a
                // second time.
                unsafe {
                    for buffer in [&mut *d_y, &mut *d_u, &mut *d_v] {
                        (self.cuda.cu_mem_free)(buffer.ptr);
                        buffer.ptr = 0;
                    }
                }

                // Allocate new device buffers
                let alloc =
                    |cuda: &CudaLib, size: usize, name: &'static str| -> Result<DeviceBuffer, GpuDecodeError> {
                        let mut ptr: CUdeviceptr = 0;
                        let res = unsafe { (cuda.cu_mem_alloc)(&mut ptr, size) };
                        if res != CUDA_SUCCESS {
                            Err(GpuDecodeError::Cuda(name, res))
                        } else {
                            Ok(DeviceBuffer { ptr })
                        }
                    };

                *d_y = alloc(&self.cuda, y_size, "cuMemAlloc (Y)")?;
                *d_u = alloc(&self.cuda, uv_size, "cuMemAlloc (U)")?;
                *d_v = alloc(&self.cuda, uv_size, "cuMemAlloc (V)")?;

                // Resize both host buffer sets
                for buf in host_bufs.iter_mut() {
                    buf.y.resize(y_size, 0);
                    buf.u.resize(uv_size, 0);
                    buf.v.resize(uv_size, 0);
                }

                self.alloc_width = width;
                self.alloc_height = height;

                Ok(())
            }
        }
    }
}

/// Clean up imported shared buffer sets on error during initialization.
unsafe fn cleanup_shared_sets(cuda: &CudaLib, sets: &mut Vec<SharedPlaneSet>) {
    if let Some(cu_destroy) = cuda.cu_destroy_external_memory {
        for set in sets.drain(..) {
            cu_destroy(set.y.ext_mem);
            cu_destroy(set.u.ext_mem);
            cu_destroy(set.v.ext_mem);
        }
    }
}

impl Drop for NvjpegDecoder {
    fn drop(&mut self) {
        unsafe {
            // Free mode-specific resources
            match &mut self.mode {
                DecodeMode::Owned {
                    d_y, d_u, d_v, ..
                } => {
                    for buffer in [d_y, d_u, d_v] {
                        if buffer.ptr != 0 {
                            (self.cuda.cu_mem_free)(buffer.ptr);
                        }
                    }
                }
                DecodeMode::Shared { sets, .. } => {
                    cleanup_shared_sets(&self.cuda, sets);
                }
            }

            // Destroy nvJPEG resources
            // FFmpeg's decoder uses this CUDA context; release it first.
            self.nvdec = None;
            if let Some(mut hybrid) = self.gpu_hybrid.take() {
                hybrid.destroy(&self.nvjpeg);
            }
            (self.nvjpeg.state_destroy)(self.state);
            (self.nvjpeg.destroy)(self.handle);

            // Destroy CUDA resources
            (self.cuda.cu_stream_destroy)(self.stream);
            (self.cuda.cu_ctx_destroy)(self.ctx);
        }
        info!("nvJPEG GPU decoder destroyed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selector_tries_every_backend_then_keeps_the_fastest() {
        let mut selector = BackendSelector::new(vec![Backend::Default, Backend::GpuHybrid, Backend::Nvdec]);
        let mut decision = None;
        let mut frames = 0;
        while decision.is_none() {
            let backend = selector.next();
            // NVDEC is fastest in this run; the first frames are slow warm-up.
            let millis = match (backend, frames) {
                (_, 0..=2) => 50.0,
                (Backend::Default, _) => 4.5,
                (Backend::GpuHybrid, _) => 4.4,
                (Backend::Nvdec, _) => 1.2,
            };
            decision = selector.record(backend, millis);
            frames += 1;
        }
        let (choice, medians) = decision.unwrap();
        assert_eq!(choice, Backend::Nvdec);
        assert_eq!(medians, vec![(Backend::Default, 4.5), (Backend::GpuHybrid, 4.4), (Backend::Nvdec, 1.2)]);
        assert_eq!(frames, 3 * (TRIAL_FRAMES + WARMUP_FRAMES as usize));
        assert_eq!(selector.next(), Backend::Nvdec);
    }

    #[test]
    fn rejected_backends_drop_out_and_default_remains() {
        assert_eq!(BackendSelector::new(vec![Backend::Default]).next(), Backend::Default);
        let mut selector = BackendSelector::new(vec![Backend::Default, Backend::GpuHybrid, Backend::Nvdec]);
        selector.record(Backend::Default, 3.0);
        assert_eq!(selector.next(), Backend::GpuHybrid);
        selector.reject(Backend::Nvdec);
        selector.record(Backend::GpuHybrid, 3.0);
        assert_eq!(selector.next(), Backend::Default);
        selector.reject(Backend::GpuHybrid);
        assert_eq!(selector.next(), Backend::Default);
        assert_eq!(selector.record(Backend::Default, 3.0), None);
    }
}
