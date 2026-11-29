#![allow(clippy::items_after_test_module)]

use crate::capture::{CaptureFrame, CaptureThread, PixelFormat};
use crate::settings::{ScaleFilter, PresentationMode, ImageAdjustments};
use wgpu::util::DeviceExt;
use crate::presentation::{choose_present_mode, swapchain_frame_latency};
use crate::ui::PreparedUi;
use bytemuck::{Pod, Zeroable};
use egui_wgpu::Renderer as EguiRenderer;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use tracing::info;
use wgpu::{CompositeAlphaMode, PresentMode, SurfaceConfiguration, TextureUsages};
use winit::dpi::PhysicalSize;
use winit::window::Window;

#[cfg(all(windows, feature = "rtx-vsr"))]
mod vsr;
mod cleanup;

const CLEAR_COLOR: wgpu::Color = wgpu::Color {
    r: 10.0 / 255.0,
    g: 10.0 / 255.0,
    b: 20.0 / 255.0,
    a: 1.0,
};

pub struct Renderer {
    presentation_modes: Vec<PresentMode>,
    request_super_resolution: bool,
    super_resolution_status: String,
    vsr_failed: bool,
    /// Set when the direct NV12 input to Super Resolution failed at run time.
    vsr_rgb_only: bool,
    frame_serial: u64,
    #[cfg(all(windows, feature = "rtx-vsr"))]
    vsr: Option<vsr::VsrRender>,
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: SurfaceConfiguration,
    size: PhysicalSize<u32>,
    video_pipeline: wgpu::RenderPipeline,
    video_bind_group_layout: wgpu::BindGroupLayout,
    video_samplers: VideoSamplers,
    uniforms: wgpu::Buffer,
    image_uniforms: wgpu::Buffer,
    image_adjustments: ImageAdjustments,
    scale_filter: ScaleFilter,
    video_frame: Option<VideoFrameResources>,
    egui_renderer: EguiRenderer,
    /// Wait for the previous frame's GPU work before starting the next, so
    /// frames never queue up behind each other on the GPU.
    gate_gpu_queue: bool,
    last_submission: Option<wgpu::SubmissionIndex>,
    jpeg_cleanup: cleanup::JpegCleanup,
    /// Splits NVDEC's interleaved chroma into planes; created on first use.
    #[cfg(feature = "gpu-decode")]
    chroma_split: Option<ChromaSplit>,
    /// Whether the frame on screen is the artifact-reduced copy.
    cleanup_active: bool,
    cleanup_status: String,
    latency: crate::latency::GpuCompletion,
    // Shared DX12 buffers for zero-copy GPU decode (None = not available)
    #[cfg(feature = "gpu-decode")]
    shared_gpu_buffers: Option<crate::dx12_interop::SharedGpuBuffers>,
}

impl Renderer {
    /// `scale_filter` is the filter from saved settings. Taken as a constructor
    /// argument rather than defaulted, so a renderer can't come up disagreeing
    /// with the settings the menu is showing.
    pub async fn new(
        window: Arc<Window>,
        scale_filter: ScaleFilter,
        request_super_resolution: bool,
        presentation_mode: PresentationMode,
        image_adjustments: ImageAdjustments,
    ) -> Result<Self, RenderError> {
        let size = window.inner_size();
        // Prefer DX12 on Windows so that CUDA ↔ DX12 zero-copy interop works.
        // Fall back to all backends if DX12 isn't available.
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: if cfg!(windows) {
                wgpu::Backends::DX12
            } else {
                wgpu::Backends::all()
            },
            ..Default::default()
        });
        let surface = instance
            .create_surface(window.clone())
            .map_err(RenderError::CreateSurface)?;

        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::HighPerformance,
                compatible_surface: Some(&surface),
                force_fallback_adapter: false,
            })
            .await
            .ok_or(RenderError::AdapterUnavailable)?;

        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("tacklecast-device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::default(),
                memory_hints: wgpu::MemoryHints::Performance,
            }, None)
            .await
            .map_err(RenderError::RequestDevice)?;

        let caps = surface.get_capabilities(&adapter);
        let surface_format = caps
            .formats
            .iter()
            .copied()
            .find(|format| *format == wgpu::TextureFormat::Bgra8Unorm)
            .or_else(|| caps.formats.first().copied())
            .ok_or(RenderError::SurfaceFormatUnavailable)?;

        let present_mode = choose_present_mode(presentation_mode, &caps.present_modes);
        let config = SurfaceConfiguration {
            usage: TextureUsages::RENDER_ATTACHMENT,
            format: surface_format,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode,
            alpha_mode: caps
                .alpha_modes
                .iter()
                .copied()
                .find(|mode| *mode == CompositeAlphaMode::Opaque)
                .unwrap_or(CompositeAlphaMode::Auto),
            view_formats: vec![],
            desired_maximum_frame_latency: swapchain_frame_latency(presentation_mode, present_mode),
        };

        info!("presentation requested={:?} active={:?} maximum_frame_latency={} gpu_queue_gate={}",
              presentation_mode, config.present_mode, config.desired_maximum_frame_latency,
              presentation_mode.gates_gpu_queue());
        surface.configure(&device, &config);

        let video_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("tacklecast-video-bind-group-layout"),
                entries: &[
                    image_uniform_layout_entry(6),
                    texture_layout_entry(0),
                    texture_layout_entry(1),
                    texture_layout_entry(2),
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 5,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let uniforms = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("tacklecast-video-uniforms"),
            size: std::mem::size_of::<VideoUniforms>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let image_adjustments = image_adjustments.sanitized();
        let image_uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("image-adjustments"),
            contents: bytemuck::cast_slice(&image_adjustments.uniforms()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tacklecast-video-shader"),
            source: wgpu::ShaderSource::Wgsl(image_shader_source(VIDEO_SHADER).into()),
        });

        let video_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("tacklecast-video-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("tacklecast-nearest-sampler"),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tacklecast-video-pipeline-layout"),
            bind_group_layouts: &[&video_bind_group_layout],
            push_constant_ranges: &[],
        });

        let video_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tacklecast-video-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: config.format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        let egui_renderer = EguiRenderer::new(&device, surface_format, None, 1, false);
        let jpeg_cleanup = cleanup::JpegCleanup::new(&device);
        let latency = crate::latency::GpuCompletion::new(device.clone());

        Ok(Self {
            presentation_modes: caps.present_modes.clone(),
            request_super_resolution,
            super_resolution_status: if request_super_resolution { "Waiting for video" } else { "Off" }.to_owned(),
            vsr_failed: false,
            vsr_rgb_only: false,
            frame_serial: 0,
            #[cfg(all(windows, feature = "rtx-vsr"))]
            vsr: None,
            window,
            surface,
            device,
            queue,
            config,
            size,
            video_pipeline,
            video_bind_group_layout,
            video_samplers: VideoSamplers {
                filtering: video_sampler,
                nearest: nearest_sampler,
            },
            uniforms,
            image_uniforms,
            image_adjustments,
            scale_filter,
            video_frame: None,
            egui_renderer,
            gate_gpu_queue: presentation_mode.gates_gpu_queue(),
            last_submission: None,
            jpeg_cleanup,
            #[cfg(feature = "gpu-decode")]
            chroma_split: None,
            cleanup_active: false,
            cleanup_status: "Waiting for video".to_owned(),
            latency,
            #[cfg(feature = "gpu-decode")]
            shared_gpu_buffers: None,
        })
    }

    pub fn max_texture_side(&self) -> usize {
        self.device.limits().max_texture_dimension_2d as usize
    }

    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        if size.width == 0 || size.height == 0 {
            self.size = size;
            return;
        }

        self.size = size;
        self.config.width = size.width;
        self.config.height = size.height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn set_scale_filter(&mut self, filter: ScaleFilter) {
        self.scale_filter = filter;
    }

    /// Rolling average of this PC's share of the latency, for the overlay.
    pub fn latency_report(&self) -> Option<crate::latency::LatencySample> {
        self.latency.report()
    }

    fn record_latency(&mut self, timing: crate::latency::FrameTiming, picked_at: std::time::Instant) {
        use crate::latency::{millis, LatencySample};
        let (Some(captured), Some(decoded), Some(submission)) =
            (timing.captured, timing.decoded, self.last_submission.clone())
        else {
            return;
        };
        let presented = std::time::Instant::now();
        let sample = LatencySample {
            decode: millis(captured, decoded),
            queue: millis(decoded, picked_at),
            render: millis(picked_at, presented),
            ..Default::default()
        };
        // The GPU and vblank stages are filled in once the GPU is done.
        self.latency.submit(submission, presented, sample);
    }

    pub fn artifact_reduction_status(&self) -> &str {
        &self.cleanup_status
    }

    pub fn super_resolution_status(&self) -> &str {
        &self.super_resolution_status
    }

    pub fn set_super_resolution(&mut self, enabled: bool) {
        self.request_super_resolution = enabled;
        self.vsr_failed = false;
        #[cfg(all(windows, feature = "rtx-vsr"))]
        { self.vsr = None; }
        self.super_resolution_status = if enabled { "Waiting for video" } else { "Off" }.to_owned();
    }

    fn prepare_super_resolution(&mut self, encoder: &mut wgpu::CommandEncoder,
                                viewport: Option<Viewport>) -> bool {
        if !self.request_super_resolution || self.vsr_failed { return false; }
        #[cfg(all(windows, feature = "rtx-vsr"))]
        {
            let (Some(frame), Some(viewport)) = (&self.video_frame, viewport) else {
                self.super_resolution_status = "Waiting for video".to_owned();
                return false;
            };
            let dimensions = crate::rtx_vsr::Dimensions {
                input_width: frame.width, input_height: frame.height,
                output_width: viewport.width.round() as u32,
                output_height: viewport.height.round() as u32,
            };
            if let Err(message) = dimensions.validate() {
                self.super_resolution_status = message.to_owned();
                return false;
            }
            let color_matrix = self.color_matrix_mode();
            let rebuild = self.vsr.as_ref().map_or(true, |v|
                v.dimensions != dimensions || v.format != frame.format || v.color_matrix != color_matrix);
            if rebuild {
                // Tear down the old bridge before allocating its replacement.
                self.vsr = None;
                match vsr::VsrRender::new(&self.device, &self.queue, frame,
                    &self.video_bind_group_layout, &self.video_samplers, &self.image_uniforms, self.config.format, dimensions,
                    color_matrix, !self.vsr_rgb_only) {
                    Ok(v) => { self.vsr = Some(v); }
                    Err(error) => {
                        tracing::warn!("RTX Super Resolution unavailable: {error}");
                        self.super_resolution_status = format!("Unavailable: {error}");
                        self.vsr_failed = true;
                        return false;
                    }
                }
            }
            let result = self.vsr.as_mut().expect("VSR initialized").process(
                &self.device, &self.queue, encoder, self.frame_serial, self.cleanup_active);
            match result {
                Ok(true) => {
                    self.super_resolution_status = "Request submitted — verify in NVIDIA App".to_owned();
                    true
                }
                Ok(false) => {
                    self.super_resolution_status = "GPU busy — showing original frame".to_owned();
                    false
                }
                Err(error) if self.vsr.as_ref().is_some_and(|v| v.is_direct()) => {
                    // The direct NV12 input failed at run time: rebuild on the
                    // original RGB path next frame instead of giving up.
                    tracing::warn!("direct NV12 Super Resolution input failed ({error}); switching to the RGB path");
                    self.vsr_rgb_only = true;
                    self.vsr = None;
                    self.super_resolution_status = "Retrying with RGB input".to_owned();
                    false
                }
                Err(error) => {
                    tracing::warn!("RTX Super Resolution disabled after failure: {error}");
                    self.super_resolution_status = format!("Unavailable: {error}");
                    self.vsr_failed = true;
                    self.vsr = None;
                    false
                }
            }
        }
        #[cfg(not(all(windows, feature = "rtx-vsr")))]
        {
            let _ = (encoder, viewport);
            self.super_resolution_status = "This build has no RTX Super Resolution support".to_owned();
            false
        }
    }

    pub fn set_image_adjustments(&mut self, adjustments: ImageAdjustments) {
        let adjustments = adjustments.sanitized();
        if self.image_adjustments != adjustments {
            self.image_adjustments = adjustments;
            self.queue.write_buffer(&self.image_uniforms, 0, bytemuck::cast_slice(&adjustments.uniforms()));
            self.write_color_matrix();
        }
    }

    pub fn set_presentation_mode(&mut self, mode: PresentationMode) {
        self.config.present_mode = choose_present_mode(mode, &self.presentation_modes);
        self.config.desired_maximum_frame_latency =
            swapchain_frame_latency(mode, self.config.present_mode);
        self.gate_gpu_queue = mode.gates_gpu_queue();
        info!("presentation requested={:?} active={:?} maximum_frame_latency={} gpu_queue_gate={}", mode,
              self.config.present_mode, self.config.desired_maximum_frame_latency, self.gate_gpu_queue);
        if self.size.width > 0 && self.size.height > 0 {
            self.surface.configure(&self.device, &self.config);
        }
    }

    pub fn poll_gpu(&self) {
        self.device.poll(wgpu::Maintain::Poll);
    }

    pub fn upload_frame(&mut self, frame: &CaptureFrame) {
        self.frame_serial = self.frame_serial.wrapping_add(1);
        match frame {
            CaptureFrame::Cpu {
                width,
                height,
                format,
                y_data,
                u_data,
                v_data,
                ..
            } => self.upload_cpu_frame(*width, *height, *format, y_data, u_data, v_data),
            #[cfg(feature = "gpu-decode")]
            CaptureFrame::Gpu {
                width,
                height,
                buffer_index,
                lease,
                layout,
                ..
            } => self.upload_gpu_frame(*width, *height, *buffer_index, lease.clone(), *layout),
        }
        self.reduce_artifacts(frame.quant());
        self.write_color_matrix();
    }

    /// The matrix mode for the current frame, from the setting and its height.
    fn color_matrix_mode(&self) -> u32 {
        let height = self.video_frame.as_ref().map_or(1080, |frame| frame.height);
        self.image_adjustments.color_matrix.shader_mode(height)
    }

    fn write_color_matrix(&self) {
        // Offset 16: past format_mode, filter_mode and viewport_size.
        self.queue.write_buffer(&self.uniforms, 16, bytemuck::bytes_of(&self.color_matrix_mode()));
    }

    /// Runs MJPEG artifact reduction on the frame just uploaded, submitting
    /// it ahead of the frame's render (and RTX Super Resolution's input pass).
    fn reduce_artifacts(&mut self, quant: Option<&crate::jpeg_quant::JpegQuant>) {
        let strength = if self.image_adjustments.artifact_reduction_enabled {
            self.image_adjustments.artifact_reduction.round() as u32
        } else {
            0
        };
        self.cleanup_active = false;
        let Some(video_frame) = self.video_frame.as_mut() else {
            return;
        };
        let (Some(quant), Some(targets)) = (quant, video_frame.cleanup.as_mut()) else {
            self.cleanup_status = "Inactive: capture is not MJPEG, so there are no JPEG artifacts".to_owned();
            return;
        };
        if strength == 0 {
            self.cleanup_status = format!("Off (stream JPEG quality ≈ {})", quant.estimated_quality());
            return;
        }
        let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("tacklecast-jpeg-cleanup-encoder"),
        });
        self.jpeg_cleanup.encode(&self.queue, &mut encoder, targets, quant, strength);
        self.queue.submit(std::iter::once(encoder.finish()));
        self.cleanup_active = true;
        self.cleanup_status = format!("Active (stream JPEG quality ≈ {})", quant.estimated_quality());
    }

    fn upload_cpu_frame(
        &mut self,
        width: u32,
        height: u32,
        format: PixelFormat,
        y_data: &[u8],
        u_data: &[u8],
        v_data: &[u8],
    ) {
        let needs_rebuild = self
            .video_frame
            .as_ref()
            .map(|video_frame| {
                video_frame.width != width
                    || video_frame.height != height
                    || video_frame.format != format
            })
            .unwrap_or(true);

        if needs_rebuild {
            self.video_frame = Some(VideoFrameResources::new(
                &self.device,
                &self.jpeg_cleanup,
                &self.video_bind_group_layout,
                &self.video_samplers,
                &self.uniforms,
                &self.image_uniforms,
                width,
                height,
                format,
            ));
        }

        let Some(video_frame) = &self.video_frame else {
            return;
        };

        self.queue.write_buffer(
            &self.uniforms,
            0,
            bytemuck::bytes_of(&VideoUniforms::format_mode_for(format)),
        );

        // write_texture stages the data itself and accepts unaligned rows, so
        // the planes go straight from the capture buffers with no CPU repack.
        upload_plane(&self.queue, &video_frame.y_texture, width, height, 1, y_data);

        match format {
            PixelFormat::Nv12 => {
                // The interleaved UV plane is uploaded as one RG texture,
                // bound as both chroma inputs; the shader reads U from red
                // and V from green.
                upload_plane(&self.queue, &video_frame.u_texture, width / 2, height / 2, 2, u_data);
            }
            PixelFormat::Nv16 => {
                upload_plane(&self.queue, &video_frame.u_texture, width / 2, height, 2, u_data);
            }
            PixelFormat::Yuvj422p | PixelFormat::Yuvj420p => {
                let rows = if format == PixelFormat::Yuvj420p { height / 2 } else { height };
                upload_plane(&self.queue, &video_frame.u_texture, width / 2, rows, 1, u_data);
                upload_plane(&self.queue, &video_frame.v_texture, width / 2, rows, 1, v_data);
            }
        }
    }

    /// Try to initialize shared DX12 ↔ CUDA buffers for zero-copy.
    /// Returns import handles for the CUDA side if successful.
    /// The handles are ephemeral — CUDA imports them and they're closed on drop.
    #[cfg(feature = "gpu-decode")]
    pub fn try_init_shared_buffers(
        &mut self,
        width: u32,
        height: u32,
    ) -> Option<crate::dx12_interop::ImportHandles> {
        let (shared, import_handles) =
            crate::dx12_interop::SharedGpuBuffers::try_new(&self.device, width, height)?;
        self.shared_gpu_buffers = Some(shared);
        Some(import_handles)
    }

    #[cfg(feature = "gpu-decode")]
    fn upload_gpu_frame(&mut self, width: u32, height: u32, buffer_index: usize, lease: Arc<()>,
                        layout: crate::capture::GpuLayout) {
        if layout != crate::capture::GpuLayout::Planar422 {
            let rows = if layout.pixel_format() == PixelFormat::Yuvj420p { height / 2 } else { height };
            self.ensure_chroma_split(width / 2, rows);
        }
        let Some(shared) = &self.shared_gpu_buffers else {
            tracing::warn!("GPU frame received but no shared buffers initialized");
            return;
        };

        if buffer_index >= shared.0.len() {
            tracing::warn!("GPU frame buffer_index {buffer_index} out of range");
            return;
        }

        let format = layout.pixel_format();

        // Rebuild textures if dimensions changed
        let needs_rebuild = self
            .video_frame
            .as_ref()
            .map(|vf| vf.width != width || vf.height != height || vf.format != format)
            .unwrap_or(true);

        if needs_rebuild {
            self.video_frame = Some(VideoFrameResources::new(
                &self.device,
                &self.jpeg_cleanup,
                &self.video_bind_group_layout,
                &self.video_samplers,
                &self.uniforms,
                &self.image_uniforms,
                width,
                height,
                format,
            ));
        }

        let Some(video_frame) = &self.video_frame else {
            return;
        };

        self.queue.write_buffer(
            &self.uniforms,
            0,
            bytemuck::bytes_of(&VideoUniforms::format_mode_for(format)),
        );

        let buf_set = &shared.0[buffer_index];
        let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

        // GPU-side copy: shared buffer → Y texture
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("tacklecast-gpu-copy-encoder"),
            });

        let y_bytes_per_row = align_up(width, alignment);
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &buf_set.y_buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(y_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: &video_frame.y_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );

        let chroma_width = width / 2;
        if layout == crate::capture::GpuLayout::Planar422 {
            // GPU-side copies: shared U and V buffers → U and V textures.
            let uv_bytes_per_row = align_up(chroma_width, alignment);
            for (buffer, texture) in [(&buf_set.u_buffer, &video_frame.u_texture), (&buf_set.v_buffer, &video_frame.v_texture)] {
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(uv_bytes_per_row),
                            rows_per_image: Some(height),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d { width: chroma_width, height, depth_or_array_layers: 1 },
                );
            }
        } else if let Some(split) = &self.chroma_split {
            // NVDEC: the interleaved UV plane (in the U buffer, at the luma
            // pitch) goes to an RG texture, then a draw splits it into the
            // U and V planes, so everything downstream is unchanged.
            let rows = video_frame.u_texture.height();
            if let Some(staging) = &split.staging {
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &buf_set.u_buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(y_bytes_per_row),
                            rows_per_image: Some(rows),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &staging.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d { width: chroma_width, height: rows, depth_or_array_layers: 1 },
                );
                let u_view = video_frame.u_texture.create_view(&Default::default());
                let v_view = video_frame.v_texture.create_view(&Default::default());
                let target = |view| Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                });
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("tacklecast-chroma-split"),
                    color_attachments: &[target(&u_view), target(&v_view)],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                pass.set_pipeline(&split.pipeline);
                pass.set_bind_group(0, &staging.bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.on_submitted_work_done(move || drop(lease));
    }

    #[cfg(feature = "gpu-decode")]
    fn ensure_chroma_split(&mut self, width: u32, height: u32) {
        let device = &self.device;
        let split = self.chroma_split.get_or_insert_with(|| ChromaSplit::new(device));
        if split.staging.as_ref().is_some_and(|s| s.texture.width() == width && s.texture.height() == height) {
            return;
        }
        let texture = create_plane_texture(device, width, height, wgpu::TextureFormat::Rg8Unorm, "nvdec-uv");
        let view = texture.create_view(&Default::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tacklecast-chroma-split"),
            layout: &split.layout,
            entries: &[wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) }],
        });
        split.staging = Some(SplitStaging { texture, bind_group });
    }

    pub fn render(&mut self, ui: Option<PreparedUi>, capture: Option<&mut CaptureThread>) -> Result<bool, RenderError> {
        if self.size.width == 0 || self.size.height == 0 {
            return Ok(false);
        }

        // Tear-free low latency: the swapchain has a spare buffer so a Mailbox
        // present never waits for vblank, and this wait keeps the GPU from
        // queueing frames instead. When the GPU is the bottleneck, each frame
        // starts as soon as the previous one has finished, rendering whatever
        // capture is newest at that moment rather than one already waiting in
        // line. Usually the previous frame finished long ago and this returns
        // at once.
        if self.gate_gpu_queue {
            if let Some(index) = self.last_submission.take() {
                let _ = self.device.poll(wgpu::Maintain::WaitForSubmissionIndex(index));
            }
        }

        let frame = match self.surface.get_current_texture() {
            Ok(frame) => frame,
            Err(wgpu::SurfaceError::Lost | wgpu::SurfaceError::Outdated) => {
                self.surface.configure(&self.device, &self.config);
                // Flush any staged write_texture/write_buffer calls so they
                // don't accumulate when we can't present.
                self.queue.submit(std::iter::empty());
                return Ok(false);
            }
            Err(wgpu::SurfaceError::Timeout) => {
                self.queue.submit(std::iter::empty());
                return Ok(false);
            }
            Err(wgpu::SurfaceError::OutOfMemory) => return Err(RenderError::OutOfMemory),
            Err(error) => return Err(RenderError::Surface(error)),
        };

        self.poll_gpu();
        // Surface acquisition may block. Read the newest capture only after it finishes.
        let picked_at = std::time::Instant::now();
        let uploaded_timing = if let Some(latest) = capture.and_then(|capture| capture.latest_frame()) {
            let timing = latest.timing();
            self.upload_frame(latest);
            Some(timing)
        } else { None };
        let uploaded = uploaded_timing.is_some();

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("tacklecast-clear-encoder"),
            });

        let mut ui_texture_free = Vec::new();
        let mut ui_user_command_buffers = Vec::new();

        if let Some(ui) = ui.as_ref() {
            for (texture_id, image_delta) in &ui.textures_delta.set {
                self.egui_renderer
                    .update_texture(&self.device, &self.queue, *texture_id, image_delta);
            }

            ui_user_command_buffers = self.egui_renderer.update_buffers(
                &self.device,
                &self.queue,
                &mut encoder,
                &ui.paint_jobs,
                &ui.screen_descriptor,
            );

            ui_texture_free.extend(ui.textures_delta.free.iter().copied());
        }

        // Where the letterboxed video lands on screen. The shader needs this to
        // work out the upscale ratio, so write it (and the filter selection)
        // before opening the pass — queue writes are applied ahead of submitted
        // commands regardless, but writing here keeps the ordering plain.
        let video_viewport = self.video_frame.as_ref().map(|video_frame| {
            calculate_video_viewport(
                self.size.width as f32,
                self.size.height as f32,
                video_frame.width as f32,
                video_frame.height as f32,
            )
        });

        if let Some(viewport) = video_viewport {
            #[repr(C)]
            #[derive(Clone, Copy, Pod, Zeroable)]
            struct FilterAndViewport {
                filter_mode: u32,
                viewport_size: [f32; 2],
            }

            self.queue.write_buffer(
                &self.uniforms,
                4, // past format_mode, which upload_frame() owns
                bytemuck::bytes_of(&FilterAndViewport {
                    filter_mode: self.scale_filter.as_u32(),
                    viewport_size: [viewport.width, viewport.height],
                }),
            );
        }

        let use_super_resolution = self.prepare_super_resolution(&mut encoder, video_viewport);
        // Used only in feature-enabled builds; keep other builds warning-free.
        let _ = use_super_resolution;
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tacklecast-clear-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(CLEAR_COLOR),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            if let (Some(video_frame), Some(viewport)) = (&self.video_frame, video_viewport) {
                pass.set_pipeline(&self.video_pipeline);
                pass.set_bind_group(0, video_frame.bind_group(self.cleanup_active), &[]);
                #[cfg(all(windows, feature = "rtx-vsr"))]
                if use_super_resolution {
                    if let Some(vsr) = &self.vsr {
                        pass.set_pipeline(&vsr.pipeline);
                        pass.set_bind_group(0, &vsr.bind_group, &[]);
                    }
                }
                pass.set_viewport(
                    viewport.x,
                    viewport.y,
                    viewport.width.max(1.0),
                    viewport.height.max(1.0),
                    0.0,
                    1.0,
                );
                pass.draw(0..6, 0..1);
            }
        }

        if let Some(ui) = ui.as_ref() {
            let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("tacklecast-egui-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            let mut pass = pass.forget_lifetime();
            self.egui_renderer
                .render(&mut pass, &ui.paint_jobs, &ui.screen_descriptor);
        }

        self.last_submission = Some(self.queue
            .submit(ui_user_command_buffers.into_iter().chain(std::iter::once(encoder.finish()))));

        for texture_id in ui_texture_free {
            self.egui_renderer.free_texture(&texture_id);
        }

        self.window.pre_present_notify();
        frame.present();
        if let Some(timing) = uploaded_timing {
            self.record_latency(timing, picked_at);
        }
        Ok(uploaded)
    }
}

/// Draw that splits an interleaved UV texture into separate U and V planes.
#[cfg(feature = "gpu-decode")]
struct ChromaSplit {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    staging: Option<SplitStaging>,
}

#[cfg(feature = "gpu-decode")]
struct SplitStaging {
    texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

#[cfg(feature = "gpu-decode")]
const CHROMA_SPLIT_SHADER: &str = r#"
@group(0) @binding(0) var uv: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One triangle covering the target.
    let p = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

struct Planes {
    @location(0) u: vec4<f32>,
    @location(1) v: vec4<f32>,
};

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> Planes {
    let texel = textureLoad(uv, vec2<i32>(position.xy), 0);
    return Planes(vec4<f32>(texel.r), vec4<f32>(texel.g));
}
"#;

#[cfg(feature = "gpu-decode")]
impl ChromaSplit {
    fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("tacklecast-chroma-split"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                },
                count: None,
            }],
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("tacklecast-chroma-split"),
            source: wgpu::ShaderSource::Wgsl(CHROMA_SPLIT_SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("tacklecast-chroma-split"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let target = Some(wgpu::ColorTargetState {
            format: wgpu::TextureFormat::R8Unorm,
            blend: None,
            write_mask: wgpu::ColorWrites::ALL,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("tacklecast-chroma-split"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some("fs_main"),
                targets: &[target.clone(), target],
                compilation_options: Default::default(),
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });
        Self { pipeline, layout, staging: None }
    }
}

#[derive(Debug)]
pub enum RenderError {
    AdapterUnavailable,
    CreateSurface(wgpu::CreateSurfaceError),
    OutOfMemory,
    RequestDevice(wgpu::RequestDeviceError),
    Surface(wgpu::SurfaceError),
    SurfaceFormatUnavailable,
}

impl Display for RenderError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AdapterUnavailable => write!(f, "no suitable GPU adapter found"),
            Self::CreateSurface(error) => write!(f, "failed to create surface: {error}"),
            Self::OutOfMemory => write!(f, "GPU ran out of memory"),
            Self::RequestDevice(error) => write!(f, "failed to request device: {error}"),
            Self::Surface(error) => write!(f, "surface error: {error}"),
            Self::SurfaceFormatUnavailable => write!(f, "surface reported no usable formats"),
        }
    }
}

impl std::error::Error for RenderError {}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct VideoUniforms {
    format_mode: u32,
    filter_mode: u32,
    viewport_size: [f32; 2],
    /// 0 = BT.601, 1 = BT.709 (`ColorMatrix::shader_mode`).
    color_matrix: u32,
    // Pads the struct to 32 bytes, matching the WGSL layout.
    _padding: [u32; 3],
}

impl VideoUniforms {
    /// Returns just the format_mode value for a partial buffer write at offset 0.
    fn format_mode_for(format: PixelFormat) -> u32 {
        match format {
            // Limited range, interleaved chroma; the shader reads chroma
            // size from the texture, so 4:2:0 and 4:2:2 share this mode.
            PixelFormat::Nv12 | PixelFormat::Nv16 => 0,
            PixelFormat::Yuvj422p | PixelFormat::Yuvj420p => 1,
        }
    }
}

struct VideoFrameResources {
    width: u32,
    height: u32,
    format: PixelFormat,
    y_texture: wgpu::Texture,
    u_texture: wgpu::Texture,
    v_texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    /// Artifact-reduction storage and the bind group that samples its output.
    /// Only 4:2:2 frames can come from MJPEG, so NV12 has none.
    cleanup: Option<cleanup::CleanupTargets>,
    clean_bind_group: Option<wgpu::BindGroup>,
}

impl VideoFrameResources {
    fn bind_group(&self, cleaned: bool) -> &wgpu::BindGroup {
        match (&self.clean_bind_group, cleaned) {
            (Some(clean), true) => clean,
            _ => &self.bind_group,
        }
    }

    fn new(
        device: &wgpu::Device,
        jpeg_cleanup: &cleanup::JpegCleanup,
        layout: &wgpu::BindGroupLayout,
        samplers: &VideoSamplers,
        uniforms: &wgpu::Buffer,
        image_uniforms: &wgpu::Buffer,
        width: u32,
        height: u32,
        format: PixelFormat,
    ) -> Self {
        let y_texture = create_plane_texture(device, width, height, wgpu::TextureFormat::R8Unorm, "y");
        let (u_texture, v_texture) = match format {
            // One interleaved UV texture serves as both chroma bindings.
            PixelFormat::Nv12 | PixelFormat::Nv16 => {
                let chroma_height = if format == PixelFormat::Nv12 { height / 2 } else { height };
                let uv = create_plane_texture(device, width / 2, chroma_height,
                                              wgpu::TextureFormat::Rg8Unorm, "uv");
                (uv.clone(), uv)
            }
            PixelFormat::Yuvj422p | PixelFormat::Yuvj420p => {
                let rows = if format == PixelFormat::Yuvj420p { height / 2 } else { height };
                (
                    create_plane_texture(device, width / 2, rows, wgpu::TextureFormat::R8Unorm, "u"),
                    create_plane_texture(device, width / 2, rows, wgpu::TextureFormat::R8Unorm, "v"),
                )
            }
        };

        let bind_group = video_bind_group(device, layout, samplers, uniforms, image_uniforms,
                                           &y_texture, &u_texture, &v_texture);
        // Only the full-range planar formats come from MJPEG.
        let cleanup = matches!(format, PixelFormat::Yuvj422p | PixelFormat::Yuvj420p)
            .then(|| jpeg_cleanup.create_targets(device, [&y_texture, &u_texture, &v_texture]));
        let clean_bind_group = cleanup.as_ref().map(|targets| {
            let [y, u, v] = targets.outputs();
            video_bind_group(device, layout, samplers, uniforms, image_uniforms, y, u, v)
        });

        Self {
            width,
            height,
            format,
            y_texture,
            u_texture,
            v_texture,
            bind_group,
            cleanup,
            clean_bind_group,
        }
    }
}

fn video_bind_group(device: &wgpu::Device, layout: &wgpu::BindGroupLayout,
                    samplers: &VideoSamplers, uniforms: &wgpu::Buffer, image_uniforms: &wgpu::Buffer,
                    y_texture: &wgpu::Texture, u_texture: &wgpu::Texture,
                    v_texture: &wgpu::Texture) -> wgpu::BindGroup {
        let y_view = y_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let u_view = u_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let v_view = v_texture.create_view(&wgpu::TextureViewDescriptor::default());

        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("tacklecast-video-bind-group"),
            layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 6, resource: image_uniforms.as_entire_binding() },
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&u_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&v_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&samplers.filtering),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: uniforms.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::Sampler(&samplers.nearest),
                }
            ],
        })
}

/// Align a byte count up to the next multiple of `alignment`.
fn align_up(value: u32, alignment: u32) -> u32 {
    (value + alignment - 1) & !(alignment - 1)
}

fn texture_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            multisampled: false,
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

fn create_plane_texture(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    label: &str,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(&format!("tacklecast-{label}-plane")),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        // RENDER_ATTACHMENT: the chroma split pass writes U and V planes.
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    })
}

/// Uploads one tightly packed plane of `bytes_per_texel`-byte texels.
fn upload_plane(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    width: u32,
    height: u32,
    bytes_per_texel: u32,
    data: &[u8],
) {
    if width == 0 || height == 0 {
        return;
    }
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        data,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width * bytes_per_texel),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_letterboxes_wider_surface() {
        let viewport = calculate_video_viewport(1920.0, 1080.0, 4.0, 3.0);
        assert!(viewport.width < 1920.0);
        assert_eq!(viewport.height, 1080.0);
    }
}

/// The two samplers the video pipeline binds. `filtering` serves the hardware
/// bilinear path; `nearest` gives the manual filter kernels unblended texels,
/// which is the whole point of weighting the taps ourselves.
struct VideoSamplers {
    filtering: wgpu::Sampler,
    nearest: wgpu::Sampler,
}

#[derive(Clone, Copy)]
struct Viewport {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

fn calculate_video_viewport(
    surface_width: f32,
    surface_height: f32,
    video_width: f32,
    video_height: f32,
) -> Viewport {
    let surface_aspect = surface_width / surface_height;
    let video_aspect = video_width / video_height;

    if surface_aspect > video_aspect {
        let width = surface_height * video_aspect;
        Viewport {
            x: (surface_width - width) * 0.5,
            y: 0.0,
            width,
            height: surface_height,
        }
    } else {
        let height = surface_width / video_aspect;
        Viewport {
            x: 0.0,
            y: (surface_height - height) * 0.5,
            width: surface_width,
            height,
        }
    }
}

const IMAGE_ADJUSTMENT_SHADER: &str = include_str!("render/image_adjustments.wgsl");
fn image_shader_source(body: &str) -> String {
    format!("{IMAGE_ADJUSTMENT_SHADER}\n{body}")
}
fn image_uniform_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding, visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false, min_binding_size: wgpu::BufferSize::new(32) },
        count: None,
    }
}

const VIDEO_SHADER: &str = r#"
struct VideoUniforms {
    format_mode: u32,
    filter_mode: u32,
    viewport_size: vec2<f32>,
    color_matrix: u32,
    _padding0: u32,
    _padding1: u32,
    _padding2: u32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var tex_sampler: sampler;
@group(0) @binding(4) var<uniform> uniforms: VideoUniforms;
@group(0) @binding(5) var nearest_sampler: sampler;
@group(0) @binding(6) var<uniform> image_params: ImageParams;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) vertex_index: u32) -> VertexOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(-1.0, 1.0),
        vec2<f32>(1.0, -1.0),
        vec2<f32>(1.0, 1.0),
    );

    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(1.0, 0.0),
    );

    var out: VertexOut;
    out.position = vec4<f32>(positions[vertex_index], 0.0, 1.0);
    out.uv = uvs[vertex_index];
    return out;
}

// ---------------------------------------------------------------------------
// Filter kernel math
// ---------------------------------------------------------------------------

fn cubic_weight(x: f32) -> f32 {
    // Catmull-Rom (a = -0.5): good balance of sharpness and ringing
    let a = -0.5;
    let ax = abs(x);
    if ax <= 1.0 {
        return (a + 2.0) * ax * ax * ax - (a + 3.0) * ax * ax + 1.0;
    } else if ax < 2.0 {
        return a * ax * ax * ax - 5.0 * a * ax * ax + 8.0 * a * ax - 4.0 * a;
    }
    return 0.0;
}

fn sinc(x: f32) -> f32 {
    if abs(x) < 1e-5 { return 1.0; }
    let px = 3.14159265 * x;
    return sin(px) / px;
}

fn lanczos_weight(x: f32, a: f32) -> f32 {
    if abs(x) >= a { return 0.0; }
    return sinc(x) * sinc(x / a);
}

// ---------------------------------------------------------------------------
// Separable kernels.
//
// All three filters below are separable: the 2D weight for tap (i,j) is just
// wx[i] * wy[j]. So the per-axis weights are computed once into small arrays
// rather than re-evaluated inside the tap loop — for Lanczos-3 that is 12
// weight evaluations instead of 72, per plane, per pixel.
//
// Normalization follows from separability too: the sum of all 2D weights is
// (sum of wx) * (sum of wy), so the two axis sums are all that's needed.
// ---------------------------------------------------------------------------

// Bicubic: 4x4 taps, Catmull-Rom.
fn sample_bicubic(tex: texture_2d<f32>, uv: vec2<f32>) -> vec2<f32> {
    let dims = vec2<f32>(textureDimensions(tex));
    let texel = uv * dims - 0.5;
    let base = floor(texel);
    let frac = texel - base;

    var wx: array<f32, 4>;
    var wy: array<f32, 4>;
    var wx_sum = 0.0;
    var wy_sum = 0.0;
    for (var k = 0; k < 4; k = k + 1) {
        let offset = f32(k - 1);
        wx[k] = cubic_weight(offset - frac.x);
        wy[k] = cubic_weight(offset - frac.y);
        wx_sum = wx_sum + wx[k];
        wy_sum = wy_sum + wy[k];
    }

    var sum = vec2<f32>(0.0);
    for (var j = 0; j < 4; j = j + 1) {
        var row = vec2<f32>(0.0);
        for (var i = 0; i < 4; i = i + 1) {
            let pos = (base + vec2<f32>(f32(i - 1), f32(j - 1)) + 0.5) / dims;
            row = row + textureSample(tex, nearest_sampler, pos).rg * wx[i];
        }
        sum = sum + row * wy[j];
    }
    return sum / max(wx_sum * wy_sum, 1e-5);
}

// Lanczos, 2-lobe: 4x4 taps, for moderate upscale ratios.
fn sample_lanczos2(tex: texture_2d<f32>, uv: vec2<f32>) -> vec2<f32> {
    let a = 2.0;
    let dims = vec2<f32>(textureDimensions(tex));
    let texel = uv * dims - 0.5;
    let base = floor(texel);
    let frac = texel - base;

    var wx: array<f32, 4>;
    var wy: array<f32, 4>;
    var wx_sum = 0.0;
    var wy_sum = 0.0;
    for (var k = 0; k < 4; k = k + 1) {
        let offset = f32(k - 1);
        wx[k] = lanczos_weight(offset - frac.x, a);
        wy[k] = lanczos_weight(offset - frac.y, a);
        wx_sum = wx_sum + wx[k];
        wy_sum = wy_sum + wy[k];
    }

    var sum = vec2<f32>(0.0);
    for (var j = 0; j < 4; j = j + 1) {
        var row = vec2<f32>(0.0);
        for (var i = 0; i < 4; i = i + 1) {
            let pos = (base + vec2<f32>(f32(i - 1), f32(j - 1)) + 0.5) / dims;
            row = row + textureSample(tex, nearest_sampler, pos).rg * wx[i];
        }
        sum = sum + row * wy[j];
    }
    return sum / max(wx_sum * wy_sum, 1e-5);
}

// Lanczos, 3-lobe: 6x6 taps, for large upscale ratios (>2x). The wider kernel
// avoids the aliasing/ringing the 2-lobe version shows at high magnification.
fn sample_lanczos3(tex: texture_2d<f32>, uv: vec2<f32>) -> vec2<f32> {
    let a = 3.0;
    let dims = vec2<f32>(textureDimensions(tex));
    let texel = uv * dims - 0.5;
    let base = floor(texel);
    let frac = texel - base;

    var wx: array<f32, 6>;
    var wy: array<f32, 6>;
    var wx_sum = 0.0;
    var wy_sum = 0.0;
    for (var k = 0; k < 6; k = k + 1) {
        let offset = f32(k - 2);
        wx[k] = lanczos_weight(offset - frac.x, a);
        wy[k] = lanczos_weight(offset - frac.y, a);
        wx_sum = wx_sum + wx[k];
        wy_sum = wy_sum + wy[k];
    }

    var sum = vec2<f32>(0.0);
    for (var j = 0; j < 6; j = j + 1) {
        var row = vec2<f32>(0.0);
        for (var i = 0; i < 6; i = i + 1) {
            let pos = (base + vec2<f32>(f32(i - 2), f32(j - 2)) + 0.5) / dims;
            row = row + textureSample(tex, nearest_sampler, pos).rg * wx[i];
        }
        sum = sum + row * wy[j];
    }
    return sum / max(wx_sum * wy_sum, 1e-5);
}

// ---------------------------------------------------------------------------
// Filter dispatch — selects the algorithm from the filter_mode uniform and
// adapts kernel width to the viewport-to-source scale ratio.
//
// When the viewport is no larger than the source texture (downscaling or 1:1),
// the custom kernels are bypassed for hardware bilinear — an upscale kernel
// applied to minification undersamples the source and aliases.
//
// The ratio is per plane, deliberately. Each plane has its own sampling
// density: for 4:2:2 the chroma planes are half-width, so they are being
// magnified 2x horizontally even when the luma plane maps 1:1 to the screen,
// and they take the filtered path while luma takes the bilinear bypass. That
// is the correct reading of the ratio — chroma really is upscaled there, and
// filtering it properly is what keeps colour edges from bleeding. It does mean
// the bypass rarely applies to chroma.
//
// Every path returns the red and green channels: single-channel planes use
// red, and NV12's interleaved chroma plane carries U in red and V in green, so
// both chroma components come from one set of taps.
// ---------------------------------------------------------------------------

fn sample_plane(tex: texture_2d<f32>, uv: vec2<f32>) -> vec2<f32> {
    let src_dims = vec2<f32>(textureDimensions(tex));
    let scale = uniforms.viewport_size / max(src_dims, vec2<f32>(1.0));
    let max_scale = max(scale.x, scale.y);

    if max_scale <= 1.0 || uniforms.filter_mode == 0u {
        // Bilinear: hardware-accelerated, or forced when downscaling
        return textureSample(tex, tex_sampler, uv).rg;
    }

    if uniforms.filter_mode == 1u {
        return sample_bicubic(tex, uv);
    }

    // filter_mode == 2u: Lanczos with adaptive lobe count
    if max_scale > 2.0 {
        return sample_lanczos3(tex, uv);
    }
    return sample_lanczos2(tex, uv);
}

// ---------------------------------------------------------------------------
// YUV → RGB color conversion
// ---------------------------------------------------------------------------

// Y in [0, 1], U and V centred on 0. The matrix is the one the source was
// encoded with; decoding BT.709 video with BT.601 shifts greens and reds.
fn yuv_to_rgb(y: f32, u: f32, v: f32) -> vec3<f32> {
    if uniforms.color_matrix == 1u {
        // BT.709: Kr = 0.2126, Kb = 0.0722
        return vec3<f32>(
            y + 1.5748 * v,
            y - 0.187324 * u - 0.468124 * v,
            y + 1.8556 * u,
        );
    }
    // BT.601: Kr = 0.299, Kb = 0.114
    return vec3<f32>(
        y + 1.402 * v,
        y - 0.344136 * u - 0.714136 * v,
        y + 1.772 * u,
    );
}

fn sample_yuvj422p(uv: vec2<f32>) -> vec3<f32> {
    let y = sample_plane(y_tex, uv).x;
    let u = sample_plane(u_tex, uv).x - 0.5;
    let v = sample_plane(v_tex, uv).x - 0.5;
    return yuv_to_rgb(y, u, v);
}

fn sample_nv12(uv: vec2<f32>) -> vec3<f32> {
    let y = sample_plane(y_tex, uv).x;
    // u_tex is the interleaved UV plane (also bound as v_tex).
    let chroma = sample_plane(u_tex, uv);
    let u = chroma.x;
    let v = chroma.y;
    let y_limited = clamp((y - (16.0 / 255.0)) * (255.0 / 219.0), 0.0, 1.0);
    let u_limited = (u - (128.0 / 255.0)) * (255.0 / 224.0);
    let v_limited = (v - (128.0 / 255.0)) * (255.0 / 224.0);
    return yuv_to_rgb(y_limited, u_limited, v_limited);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    var rgb: vec3<f32>;
    if uniforms.format_mode == 0u {
        rgb = sample_nv12(in.uv);
    } else {
        rgb = sample_yuvj422p(in.uv);
    }
    return vec4<f32>(adjust_color(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)), image_params), 1.0);
}
"#;

