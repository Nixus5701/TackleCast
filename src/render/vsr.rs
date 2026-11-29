//! Render-thread resources for the optional RTX video processor.
use super::*;
use crate::rtx_vsr::{Bridge, Dimensions, InputMode};
use wgpu::util::DeviceExt;

pub(super) struct VsrRender {
    bridge: Bridge,
    pub dimensions: Dimensions,
    pub format: PixelFormat,
    pub color_matrix: u32,
    input: Input,
    enhanced: wgpu::Texture,
    pub bind_group: wgpu::BindGroup,
    pub pipeline: wgpu::RenderPipeline,
    last_serial: Option<u64>,
}

/// How a frame reaches NVIDIA's video processor. Each mode has bind groups
/// for the raw planes and, when artifact reduction exists, the cleaned ones.
enum Input {
    /// Luma and 4:2:0 chroma are packed (studio range) straight into the
    /// bridge's NV12 buffer: no RGB render and no D3D11 RGB→NV12 conversion.
    Nv12 {
        luma: wgpu::Texture,
        chroma: wgpu::Texture,
        raw: wgpu::BindGroup,
        clean: Option<wgpu::BindGroup>,
        luma_pipeline: wgpu::RenderPipeline,
        chroma_pipeline: wgpu::RenderPipeline,
    },
    /// The original path: render RGB, which D3D11 converts to NV12.
    Rgb {
        source: wgpu::Texture,
        raw: wgpu::BindGroup,
        clean: Option<wgpu::BindGroup>,
        pipeline: wgpu::RenderPipeline,
    },
}

impl VsrRender {
    /// Tries the direct NV12 input first (unless `allow_direct` is false after
    /// it failed earlier) and falls back to the RGB path if the driver
    /// refuses it.
    pub fn new(device: &wgpu::Device, queue: &wgpu::Queue, frame: &VideoFrameResources,
               source_layout: &wgpu::BindGroupLayout, samplers: &VideoSamplers,
               image_uniforms: &wgpu::Buffer,
               target_format: wgpu::TextureFormat, dimensions: Dimensions,
               color_matrix: u32, allow_direct: bool) -> Result<Self, String> {
        let dimensions = dimensions.validate().map_err(str::to_owned)?;
        let build = |mode| Self::with_mode(device, queue, frame, source_layout, samplers, image_uniforms,
                                           target_format, dimensions, color_matrix, mode);
        if allow_direct {
            match build(InputMode::DirectNv12 { bt601: color_matrix == 0 }) {
                Ok(vsr) => {
                    tracing::info!("RTX Super Resolution input: direct NV12");
                    return Ok(vsr);
                }
                Err(error) => tracing::warn!("direct NV12 input to Super Resolution unavailable ({error}); using the RGB path"),
            }
        }
        let vsr = build(InputMode::Rgb)?;
        tracing::info!("RTX Super Resolution input: RGB");
        Ok(vsr)
    }

    pub fn is_direct(&self) -> bool {
        matches!(self.input, Input::Nv12 { .. })
    }

    #[allow(clippy::too_many_arguments)]
    fn with_mode(device: &wgpu::Device, queue: &wgpu::Queue, frame: &VideoFrameResources,
                 source_layout: &wgpu::BindGroupLayout, samplers: &VideoSamplers,
                 image_uniforms: &wgpu::Buffer,
                 target_format: wgpu::TextureFormat, dimensions: Dimensions,
                 color_matrix: u32, mode: InputMode) -> Result<Self, String> {
        let bridge = Bridge::new(device, queue, dimensions, mode)?;
        let input = match mode {
            InputMode::DirectNv12 { .. } => nv12_input(device, frame, samplers, dimensions),
            InputMode::Rgb => rgb_input(device, frame, source_layout, samplers, dimensions, color_matrix),
        };
        let enhanced = texture(device, dimensions.output_width, dimensions.output_height,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST);
        let output_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("rtx-vsr-display-layout"),
            entries: &[
                image_uniform_layout_entry(2),
                texture_layout_entry(0),
                wgpu::BindGroupLayoutEntry {
                    binding: 1, visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None,
                },
            ],
        });
        let enhanced_view = enhanced.create_view(&Default::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rtx-vsr-display-bind-group"), layout: &output_layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 2, resource: image_uniforms.as_entire_binding() },
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&enhanced_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&samplers.filtering) },
            ],
        });
        let pipeline = pipeline(device, &output_layout, DISPLAY_SHADER, target_format);
        Ok(Self { bridge, dimensions, format: frame.format, color_matrix, input, enhanced,
                  bind_group, pipeline, last_serial: None })
    }

    pub fn process(&mut self, device: &wgpu::Device, queue: &wgpu::Queue,
                   encoder: &mut wgpu::CommandEncoder, serial: u64,
                   cleaned: bool) -> Result<bool, String> {
        if self.last_serial == Some(serial) { return Ok(true); }
        let d = self.dimensions;
        let mut prepass = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("rtx-vsr-input"),
        });
        let pick = |raw, clean: &Option<wgpu::BindGroup>| match (clean, cleaned) {
            (Some(clean), true) => clean.clone(),
            _ => wgpu::BindGroup::clone(raw),
        };
        match &self.input {
            Input::Nv12 { luma, chroma, raw, clean, luma_pipeline, chroma_pipeline } => {
                let bind_group = pick(raw, clean);
                for (target, pipeline) in [(luma, luma_pipeline), (chroma, chroma_pipeline)] {
                    let view = target.create_view(&Default::default());
                    let mut pass = begin_color_pass(&mut prepass, "rtx-vsr-nv12-pack", &view);
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &bind_group, &[]);
                    pass.draw(0..3, 0..1);
                }
                prepass.copy_texture_to_buffer(
                    image_copy(luma),
                    wgpu::TexelCopyBufferInfo { buffer: &self.bridge.input_buffer,
                        layout: wgpu::TexelCopyBufferLayout { offset: 0,
                            bytes_per_row: Some(d.nv12_luma_pitch()), rows_per_image: Some(d.input_height) } },
                    extent(d.input_width, d.input_height));
                prepass.copy_texture_to_buffer(
                    image_copy(chroma),
                    wgpu::TexelCopyBufferInfo { buffer: &self.bridge.input_buffer,
                        layout: wgpu::TexelCopyBufferLayout { offset: u64::from(d.nv12_chroma_offset()),
                            bytes_per_row: Some(d.nv12_chroma_pitch()), rows_per_image: Some(d.input_height / 2) } },
                    extent(d.input_width / 2, d.input_height / 2));
            }
            Input::Rgb { source, raw, clean, pipeline } => {
                let view = source.create_view(&Default::default());
                {
                    let mut pass = begin_color_pass(&mut prepass, "rtx-vsr-source-rgb", &view);
                    pass.set_pipeline(pipeline);
                    pass.set_bind_group(0, &pick(raw, clean), &[]);
                    pass.draw(0..6, 0..1);
                }
                prepass.copy_texture_to_buffer(
                    image_copy(source),
                    wgpu::TexelCopyBufferInfo { buffer: &self.bridge.input_buffer,
                        layout: wgpu::TexelCopyBufferLayout { offset: 0,
                            bytes_per_row: Some(d.input_pitch()), rows_per_image: Some(d.input_height) } },
                    extent(d.input_width, d.input_height));
            }
        }
        queue.submit([prepass.finish()]);
        if !self.bridge.process()? {
            // Display the current original frame when the GPU is saturated.
            // Never freeze on an earlier enhanced frame or wait on the CPU.
            return Ok(false);
        }
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo { buffer: &self.bridge.output_buffer,
                layout: wgpu::TexelCopyBufferLayout { offset: 0,
                    bytes_per_row: Some(d.output_pitch()), rows_per_image: Some(d.output_height) } },
            image_copy(&self.enhanced), extent(d.output_width, d.output_height));
        self.last_serial = Some(serial);
        Ok(true)
    }
}

/// Begins a single-target render pass that clears `view`.
fn begin_color_pass<'e>(encoder: &'e mut wgpu::CommandEncoder, label: &str,
                        view: &wgpu::TextureView) -> wgpu::RenderPass<'e> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some(label),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view, resolve_target: None,
            ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
        })],
        depth_stencil_attachment: None, timestamp_writes: None, occlusion_query_set: None,
    })
}

fn rgb_input(device: &wgpu::Device, frame: &VideoFrameResources, source_layout: &wgpu::BindGroupLayout,
             samplers: &VideoSamplers, dimensions: Dimensions, color_matrix: u32) -> Input {
    let source = texture(device, dimensions.input_width, dimensions.input_height,
        wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC);
    let uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("rtx-vsr-source-uniforms"),
        contents: bytemuck::bytes_of(&VideoUniforms {
            format_mode: VideoUniforms::format_mode_for(frame.format),
            filter_mode: 0,
            viewport_size: [dimensions.input_width as f32, dimensions.input_height as f32],
            color_matrix,
            _padding: [0; 3],
        }),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    // Keep the NVIDIA input neutral; apply user adjustments only once, at display.
    let neutral_image_uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("rtx-vsr-neutral-image-controls"),
        contents: bytemuck::cast_slice(&ImageAdjustments::default().uniforms()),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let raw = video_bind_group(device, source_layout, samplers, &uniforms, &neutral_image_uniforms,
        &frame.y_texture, &frame.u_texture, &frame.v_texture);
    // Same source, after MJPEG artifact reduction, so VSR enhances the cleaned frame.
    let clean = frame.cleanup.as_ref().map(|targets| {
        let [y, u, v] = targets.outputs();
        video_bind_group(device, source_layout, samplers, &uniforms, &neutral_image_uniforms, y, u, v)
    });
    let pipeline = pipeline(device, source_layout, VIDEO_SHADER, wgpu::TextureFormat::Bgra8Unorm);
    Input::Rgb { source, raw, clean, pipeline }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct PackParams {
    full_range: u32,
    interleaved: u32,
    _padding: [u32; 2],
}

fn nv12_input(device: &wgpu::Device, frame: &VideoFrameResources, samplers: &VideoSamplers,
              dimensions: Dimensions) -> Input {
    let plane = |format, width, height| device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rtx-vsr-nv12-plane"), size: extent(width, height), mip_level_count: 1,
        sample_count: 1, dimension: wgpu::TextureDimension::D2, format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC, view_formats: &[],
    });
    let luma = plane(wgpu::TextureFormat::R8Unorm, dimensions.input_width, dimensions.input_height);
    let chroma = plane(wgpu::TextureFormat::Rg8Unorm, dimensions.input_width / 2, dimensions.input_height / 2);
    let params = PackParams {
        full_range: u32::from(matches!(frame.format, PixelFormat::Yuvj422p | PixelFormat::Yuvj420p)),
        interleaved: u32::from(matches!(frame.format, PixelFormat::Nv12 | PixelFormat::Nv16)),
        _padding: [0; 2],
    };
    let uniforms = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
        label: Some("rtx-vsr-nv12-pack-params"), contents: bytemuck::bytes_of(&params),
        usage: wgpu::BufferUsages::UNIFORM,
    });
    let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
        binding, visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture { multisampled: false,
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2 },
        count: None,
    };
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("rtx-vsr-nv12-pack"),
        entries: &[
            texture_entry(0), texture_entry(1), texture_entry(2),
            wgpu::BindGroupLayoutEntry { binding: 3, visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering), count: None },
            wgpu::BindGroupLayoutEntry { binding: 4, visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false, min_binding_size: None }, count: None },
        ],
    });
    let bind = |y: &wgpu::Texture, u: &wgpu::Texture, v: &wgpu::Texture| {
        let (y, u, v) = (y.create_view(&Default::default()), u.create_view(&Default::default()),
                         v.create_view(&Default::default()));
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("rtx-vsr-nv12-pack"), layout: &layout,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&y) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::TextureView(&u) },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::TextureView(&v) },
                wgpu::BindGroupEntry { binding: 3, resource: wgpu::BindingResource::Sampler(&samplers.filtering) },
                wgpu::BindGroupEntry { binding: 4, resource: uniforms.as_entire_binding() },
            ],
        })
    };
    let raw = bind(&frame.y_texture, &frame.u_texture, &frame.v_texture);
    // Cleaned planes are always planar and full range, like the raw MJPEG ones.
    let clean = frame.cleanup.as_ref().map(|targets| {
        let [y, u, v] = targets.outputs();
        bind(y, u, v)
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rtx-vsr-nv12-pack"), source: wgpu::ShaderSource::Wgsl(NV12_PACK_SHADER.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("rtx-vsr-nv12-pack"), bind_group_layouts: &[&layout], push_constant_ranges: &[],
    });
    let pack = |entry_point, format| device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(entry_point), layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState { module: &module, entry_point: Some("vs_main"), buffers: &[],
            compilation_options: Default::default() },
        fragment: Some(wgpu::FragmentState { module: &module, entry_point: Some(entry_point),
            targets: &[Some(wgpu::ColorTargetState { format, blend: None, write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default() }),
        primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
        multiview: None, cache: None,
    });
    Input::Nv12 {
        luma_pipeline: pack("fs_luma", wgpu::TextureFormat::R8Unorm),
        chroma_pipeline: pack("fs_chroma", wgpu::TextureFormat::Rg8Unorm),
        luma, chroma, raw, clean,
    }
}

/// Packs the video planes into NV12, studio range (the format the video
/// processor was always given): full-resolution luma, and chroma averaged to
/// 4:2:0 by sampling between source rows.
const NV12_PACK_SHADER: &str = r#"
struct PackParams {
    full_range: u32,
    interleaved: u32,
    _padding0: u32,
    _padding1: u32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var u_tex: texture_2d<f32>;
@group(0) @binding(2) var v_tex: texture_2d<f32>;
@group(0) @binding(3) var chroma_sampler: sampler;
@group(0) @binding(4) var<uniform> params: PackParams;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let p = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(p * 2.0 - 1.0, 0.0, 1.0);
}

@fragment
fn fs_luma(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let y = textureLoad(y_tex, vec2<i32>(position.xy), 0).r;
    // Full range (JPEG) 0..255 -> studio 16..235.
    let studio = select(y, (16.0 + y * 219.0) / 255.0, params.full_range == 1u);
    return vec4<f32>(studio, 0.0, 0.0, 1.0);
}

@fragment
fn fs_chroma(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    // The target is half the luma size; for 4:2:2 sources each sample lands
    // between two chroma rows, so the linear sampler averages them.
    let uv = position.xy / (vec2<f32>(textureDimensions(y_tex)) * 0.5);
    var c: vec2<f32>;
    if params.interleaved == 1u {
        c = textureSampleLevel(u_tex, chroma_sampler, uv, 0.0).rg;
    } else {
        c = vec2<f32>(textureSampleLevel(u_tex, chroma_sampler, uv, 0.0).r,
                      textureSampleLevel(v_tex, chroma_sampler, uv, 0.0).r);
    }
    // Full range 0..255 around 128 -> studio 16..240 around 128.
    let studio = select(c, (128.0 + (c * 255.0 - 128.0) * 224.0 / 255.0) / 255.0, params.full_range == 1u);
    return vec4<f32>(studio, 0.0, 1.0);
}
"#;

fn extent(width: u32, height: u32) -> wgpu::Extent3d {
    wgpu::Extent3d { width, height, depth_or_array_layers: 1 }
}
fn image_copy(texture: &wgpu::Texture) -> wgpu::TexelCopyTextureInfo<'_> {
    wgpu::TexelCopyTextureInfo { texture, mip_level: 0, origin: wgpu::Origin3d::ZERO,
                               aspect: wgpu::TextureAspect::All }
}
fn texture(device: &wgpu::Device, width: u32, height: u32, usage: wgpu::TextureUsages) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rtx-vsr-rgb"), size: extent(width, height), mip_level_count: 1,
        sample_count: 1, dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm, usage, view_formats: &[],
    })
}
fn pipeline(device: &wgpu::Device, layout: &wgpu::BindGroupLayout,
            source: &str, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rtx-vsr-shader"), source: wgpu::ShaderSource::Wgsl(image_shader_source(source).into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("rtx-vsr-pipeline-layout"), bind_group_layouts: &[layout], push_constant_ranges: &[],
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rtx-vsr-pipeline"), layout: Some(&layout),
        vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs_main"), buffers: &[],
            compilation_options: Default::default() },
        fragment: Some(wgpu::FragmentState { module: &shader, entry_point: Some("fs_main"),
            targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::REPLACE),
                                                   write_mask: wgpu::ColorWrites::ALL })],
            compilation_options: Default::default() }),
        primitive: Default::default(), depth_stencil: None, multisample: Default::default(),
        multiview: None, cache: None,
    })
}

const DISPLAY_SHADER: &str = r#"
@group(0) @binding(0) var image: texture_2d<f32>;
@group(0) @binding(1) var image_sampler: sampler;
@group(0) @binding(2) var<uniform> image_params: ImageParams;
struct Vertex { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> };
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> Vertex {
    var positions = array<vec2<f32>, 6>(
        vec2(-1.0, -1.0), vec2(1.0, -1.0), vec2(-1.0, 1.0),
        vec2(-1.0, 1.0), vec2(1.0, -1.0), vec2(1.0, 1.0));
    let p = positions[i];
    var v: Vertex;
    v.position = vec4(p, 0.0, 1.0);
    v.uv = vec2((p.x + 1.0) * 0.5, (1.0 - p.y) * 0.5);
    return v;
}
@fragment fn fs_main(v: Vertex) -> @location(0) vec4<f32> {
    var rgb = textureSampleLevel(image, image_sampler, v.uv, 0.0).rgb;
    let amount = image_params.vsr_detail;
    if amount != 0.0 {
        let texel = 1.0 / vec2<f32>(textureDimensions(image));
        // 3x3 Gaussian: soften below midpoint, unsharp mask above midpoint.
        var blur = rgb * 4.0;
        for (var y = -1; y <= 1; y += 1) {
            for (var x = -1; x <= 1; x += 1) {
                if x == 0 && y == 0 { continue; }
                let weight = select(1.0, 2.0, x == 0 || y == 0);
                blur += weight * textureSampleLevel(image, image_sampler,
                    v.uv + vec2<f32>(f32(x), f32(y)) * texel, 0.0).rgb;
            }
        }
        blur /= 16.0;
        rgb = clamp(rgb + amount * (rgb - blur), vec3<f32>(0.0), vec3<f32>(1.0));
    }
    return vec4<f32>(adjust_color(rgb, image_params), 1.0);
}
"#;
