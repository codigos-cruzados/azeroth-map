//! Headless wgpu renderer of the impostor atlas (port of the moderngl part of `bake_species_atlas`).
//!
//! One device serves every rayon worker. Recording, submission and read-back run under one gate, so GPU submits are
//! serialised while the CPU work around them (mesh assembly, mips, AO, encoding) runs in parallel. Views are recorded
//! into one command encoder: each view clears the targets, draws the mesh and copies both colour targets into its
//! layer of the read-back buffers, which are mapped once.
//!
//! API: wgpu 31 (`Instance::new(InstanceDescriptor)`, `PollType::wait_indefinitely`, `TexelCopyTextureInfo`).

use std::sync::Mutex;
use std::sync::mpsc;

use bakers::foliage::impostor_math::{card_basis, hemi_decode, look_at, ortho};

use crate::error::{ImpostorError, Result};
use crate::math::{Mat4, gl_to_wgpu_depth, mat4_mul, to_column_major};
use crate::mesh::SpeciesMesh;

/// Alpha cutoff used by the bake and the viewer (`ALPHA_CLAMP` in Python).
pub const ALPHA_CLAMP: f32 = 0.5;

/// WGSL source of the impostor pass (`impostor.wgsl`, a port of the GLSL in `impostor.py`).
const SHADER: &str = include_str!("impostor.wgsl");

/// Bytes per interleaved vertex: 13 `f32` (position 3, uv 2, normal 3, colour 3, AO 1, cell 1).
const VERTEX_STRIDE: u64 = 52;

/// Number of `f32` values in the uniform block (`Params` in WGSL, 144 bytes).
const PARAM_FLOATS: usize = 36;

/// Colour format of both targets (moderngl's default `f1` textures).
const COLOR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// Depth format (moderngl's default 24-bit depth renderbuffer).
const DEPTH_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Depth24Plus;

/// The read-back RGBA8 layers of one species, layer-major, top row first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RenderedViews {
    /// Albedo layers, `views * views * size * size * 4` bytes.
    pub(crate) albedo: Vec<u8>,
    /// Surface layers, `views * views * size * size * 4` bytes.
    pub(crate) surface: Vec<u8>,
}

/// Owns the wgpu device, the impostor pipeline and the submit gate.
pub(crate) struct Renderer {
    /// Device shared by every worker.
    device: wgpu::Device,
    /// Queue of `device`.
    queue: wgpu::Queue,
    /// The two-target impostor pipeline.
    pipeline: wgpu::RenderPipeline,
    /// Layout of the per-view uniform block (group 0).
    params_layout: wgpu::BindGroupLayout,
    /// Layout of the atlas texture and sampler (group 1).
    texture_layout: wgpu::BindGroupLayout,
    /// Serialises recording, submission and read-back.
    gate: Mutex<()>,
}

impl Renderer {
    /// Creates a headless device (no surface) and the impostor pipeline.
    ///
    /// # Returns
    ///
    /// A renderer ready to bake species.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::Gpu`] when no adapter or device is available.
    pub(crate) fn new() -> Result<Self> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: false,
            compatible_surface: None,
            apply_limit_buckets: false,
        }))
        .map_err(|error| ImpostorError::Gpu(format!("no headless adapter: {error}")))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("impostor"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            default_queue: wgpu::QueueDescriptor { label: None },
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|error| ImpostorError::Gpu(format!("device request failed: {error}")))?;

        let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("impostor params"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("impostor atlas"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("impostor.wgsl"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("impostor"),
            bind_group_layouts: &[Some(&params_layout), Some(&texture_layout)],
            immediate_size: 0,
        });
        let vertex_attributes = [
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 0,
                shader_location: 0,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x2,
                offset: 12,
                shader_location: 1,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 20,
                shader_location: 2,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32x3,
                offset: 32,
                shader_location: 3,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32,
                offset: 44,
                shader_location: 4,
            },
            wgpu::VertexAttribute {
                format: wgpu::VertexFormat::Float32,
                offset: 48,
                shader_location: 5,
            },
        ];
        let target = |format| {
            Some(wgpu::ColorTargetState {
                format,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("impostor"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: VERTEX_STRIDE,
                    step_mode: wgpu::VertexStepMode::Vertex,
                    attributes: &vertex_attributes,
                })],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[target(COLOR_FORMAT), target(COLOR_FORMAT)],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleList,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: DEPTH_FORMAT,
                depth_write_enabled: Some(true),
                depth_compare: Some(wgpu::CompareFunction::Less),
                stencil: wgpu::StencilState::default(),
                bias: wgpu::DepthBiasState::default(),
            }),
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });

        Ok(Self {
            device,
            queue,
            pipeline,
            params_layout,
            texture_layout,
            gate: Mutex::new(()),
        })
    }

    /// Renders every view of one species into RGBA8 layers.
    ///
    /// The camera is the hemi-octahedral view grid of the Python baker: view `(ix, iy)` looks at the mesh centre from
    /// `forward * 4 * half_extent`, with an orthographic projection of half size `half_extent`. Both targets are
    /// cleared to transparent black and to depth 1.0 before each view.
    ///
    /// # Arguments
    ///
    /// * `mesh` - The species mesh with its atlas.
    /// * `size` - Tile size in pixels (square tiles).
    /// * `views` - Views per side (at least two).
    ///
    /// # Returns
    ///
    /// The albedo and surface layers, top row first, layer index `iy * views + ix`.
    ///
    /// # Errors
    ///
    /// Returns [`ImpostorError::InvalidInput`] for a zero size, fewer than two views or inconsistent vertex arrays, and
    /// [`ImpostorError::Gpu`] when the submit, the poll or the read-back fails.
    pub(crate) fn render_species(
        &self,
        mesh: &SpeciesMesh,
        size: u32,
        views: u32,
    ) -> Result<RenderedViews> {
        if size == 0 {
            return Err(ImpostorError::InvalidInput(
                "tile size must be at least one pixel".to_owned(),
            ));
        }
        if views < 2 {
            return Err(ImpostorError::InvalidInput(
                "the view grid needs at least two views per side".to_owned(),
            ));
        }
        let vertex_count = mesh.positions.len();
        if vertex_count == 0
            || mesh.uvs.len() != vertex_count
            || mesh.normals.len() != vertex_count
            || mesh.colors.len() != vertex_count
            || mesh.ao.len() != vertex_count
            || mesh.uv_cells.len() != vertex_count
        {
            return Err(ImpostorError::InvalidInput(
                "species mesh arrays have inconsistent lengths".to_owned(),
            ));
        }
        let vertex_count_u32 = u32::try_from(vertex_count).map_err(|_| {
            ImpostorError::InvalidInput("species mesh has too many corners".to_owned())
        })?;

        let _gate = self
            .gate
            .lock()
            .map_err(|_| ImpostorError::Gpu("submit gate poisoned".to_owned()))?;

        let atlas_width = mesh.atlas.width();
        let atlas_height = mesh.atlas.height();
        let atlas_extent = wgpu::Extent3d {
            width: atlas_width,
            height: atlas_height,
            depth_or_array_layers: 1,
        };
        let atlas = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("impostor atlas"),
            size: atlas_extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: COLOR_FORMAT,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &atlas,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            mesh.atlas.as_raw(),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(atlas_width * 4),
                rows_per_image: Some(atlas_height),
            },
            atlas_extent,
        );
        let atlas_view = atlas.create_view(&wgpu::TextureViewDescriptor::default());
        let grid = mesh.atlas_grid.max(1);
        let address_mode = if grid <= 1 {
            wgpu::AddressMode::Repeat
        } else {
            wgpu::AddressMode::ClampToEdge
        };
        let sampler = self.device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("impostor atlas sampler"),
            address_mode_u: address_mode,
            address_mode_v: address_mode,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let texture_bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("impostor atlas"),
            layout: &self.texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&atlas_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });

        let vertex_buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("impostor vertices"),
            size: VERTEX_STRIDE * u64::from(vertex_count_u32),
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut vertex_bytes = Vec::with_capacity(vertex_count * VERTEX_STRIDE as usize);
        for index in 0..vertex_count {
            for value in mesh.positions[index] {
                vertex_bytes.extend_from_slice(&value.to_le_bytes());
            }
            for value in mesh.uvs[index] {
                vertex_bytes.extend_from_slice(&value.to_le_bytes());
            }
            for value in mesh.normals[index] {
                vertex_bytes.extend_from_slice(&value.to_le_bytes());
            }
            for value in mesh.colors[index] {
                vertex_bytes.extend_from_slice(&value.to_le_bytes());
            }
            vertex_bytes.extend_from_slice(&mesh.ao[index].to_le_bytes());
            vertex_bytes.extend_from_slice(&f32::from(mesh.uv_cells[index]).to_le_bytes());
        }
        self.queue.write_buffer(&vertex_buffer, 0, &vertex_bytes);

        let target_extent = wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        };
        let albedo_target = self.create_target("impostor albedo", COLOR_FORMAT, target_extent);
        let surface_target = self.create_target("impostor surface", COLOR_FORMAT, target_extent);
        let depth_target = self.create_target("impostor depth", DEPTH_FORMAT, target_extent);
        let albedo_view = albedo_target.create_view(&wgpu::TextureViewDescriptor::default());
        let surface_view = surface_target.create_view(&wgpu::TextureViewDescriptor::default());
        let depth_view = depth_target.create_view(&wgpu::TextureViewDescriptor::default());

        let row_bytes = size as usize * 4;
        let padded_row = align_up(row_bytes, wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize);
        let layer_bytes = padded_row * size as usize;
        let layers = views as usize * views as usize;
        let readback_size = (layer_bytes * layers) as u64;
        let albedo_readback = self.create_readback("impostor albedo readback", readback_size);
        let surface_readback = self.create_readback("impostor surface readback", readback_size);

        let bounds = mesh.bounds;
        let center = [0.0, 0.0, bounds.center_z];
        let half = bounds.half_extent;
        let far = 10.0f64.max(half * 12.0);
        let projection = gl_to_wgpu_depth(&ortho(half, 0.1, far));
        let denominator = f64::from(views - 1);

        let mut uniform_groups = Vec::with_capacity(layers);
        for iy in 0..views {
            for ix in 0..views {
                let uv = [f64::from(ix) / denominator, f64::from(iy) / denominator];
                let forward = hemi_decode(uv);
                let (right, up) = card_basis(forward);
                let eye = [
                    center[0] + forward[0] * half * 4.0,
                    center[1] + forward[1] * half * 4.0,
                    center[2] + forward[2] * half * 4.0,
                ];
                let mvp: Mat4 = mat4_mul(&projection, &look_at(eye, center, up));
                let mut params = [0.0f32; PARAM_FLOATS];
                params[0..16].copy_from_slice(&to_column_major(&mvp));
                for axis in 0..3 {
                    params[16 + axis] = right[axis] as f32;
                    params[20 + axis] = up[axis] as f32;
                    params[24 + axis] = forward[axis] as f32;
                    params[28 + axis] = center[axis] as f32;
                }
                params[32] = half as f32;
                params[33] = grid as f32;
                params[34] = ALPHA_CLAMP;
                let bytes: Vec<u8> = params
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                let uniform = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("impostor view params"),
                    size: (PARAM_FLOATS * 4) as u64,
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.queue.write_buffer(&uniform, 0, &bytes);
                uniform_groups.push(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("impostor view"),
                    layout: &self.params_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: uniform.as_entire_binding(),
                    }],
                }));
            }
        }

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("impostor views"),
            });
        let clear = wgpu::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 0.0,
        };
        for (layer, group) in uniform_groups.iter().enumerate() {
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("impostor view"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &albedo_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(clear),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &surface_view,
                            depth_slice: None,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(clear),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &depth_view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }),
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, group, &[]);
                pass.set_bind_group(1, &texture_bind_group, &[]);
                pass.set_vertex_buffer(0, vertex_buffer.slice(..));
                pass.draw(0..vertex_count_u32, 0..1);
            }
            let row_offset = (layer * layer_bytes) as u64;
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &albedo_target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &albedo_readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: row_offset,
                        bytes_per_row: Some(padded_row as u32),
                        rows_per_image: Some(size),
                    },
                },
                target_extent,
            );
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &surface_target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &surface_readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: row_offset,
                        bytes_per_row: Some(padded_row as u32),
                        rows_per_image: Some(size),
                    },
                },
                target_extent,
            );
        }
        self.queue.submit(std::iter::once(encoder.finish()));

        let albedo_slice = albedo_readback.slice(..);
        let surface_slice = surface_readback.slice(..);
        let (albedo_sender, albedo_receiver) = mpsc::channel();
        let (surface_sender, surface_receiver) = mpsc::channel();
        albedo_slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = albedo_sender.send(result);
        });
        surface_slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = surface_sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|error| ImpostorError::Gpu(format!("device poll failed: {error}")))?;
        albedo_receiver
            .recv()
            .map_err(|_| ImpostorError::Gpu("albedo map callback was dropped".to_owned()))?
            .map_err(|error| ImpostorError::Gpu(format!("albedo map failed: {error}")))?;
        surface_receiver
            .recv()
            .map_err(|_| ImpostorError::Gpu("surface map callback was dropped".to_owned()))?
            .map_err(|error| ImpostorError::Gpu(format!("surface map failed: {error}")))?;

        let albedo = {
            let mapped = albedo_slice.get_mapped_range().map_err(|error| {
                ImpostorError::Gpu(format!("albedo range unavailable: {error}"))
            })?;
            strip_padding(&mapped, layers, size as usize, padded_row, row_bytes)
        };
        albedo_readback.unmap();
        let surface = {
            let mapped = surface_slice.get_mapped_range().map_err(|error| {
                ImpostorError::Gpu(format!("surface range unavailable: {error}"))
            })?;
            strip_padding(&mapped, layers, size as usize, padded_row, row_bytes)
        };
        surface_readback.unmap();

        Ok(RenderedViews { albedo, surface })
    }

    /// Creates one render target (colour or depth) of the bake.
    ///
    /// # Arguments
    ///
    /// * `label` - Debug label.
    /// * `format` - Texture format.
    /// * `extent` - Size of the target.
    ///
    /// # Returns
    ///
    /// The texture, usable as a render attachment and as a copy source.
    fn create_target(
        &self,
        label: &str,
        format: wgpu::TextureFormat,
        extent: wgpu::Extent3d,
    ) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    }

    /// Creates a mappable read-back buffer.
    ///
    /// # Arguments
    ///
    /// * `label` - Debug label.
    /// * `size` - Buffer size in bytes.
    ///
    /// # Returns
    ///
    /// A buffer that can receive copies and be mapped for reading.
    fn create_readback(&self, label: &str, size: u64) -> wgpu::Buffer {
        self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    }
}

/// Rounds a byte count up to a multiple of `alignment`.
///
/// # Arguments
///
/// * `value` - The byte count.
/// * `alignment` - The alignment (a power of two, at least one).
///
/// # Returns
///
/// The smallest multiple of `alignment` that is at least `value`.
fn align_up(value: usize, alignment: usize) -> usize {
    value.div_ceil(alignment) * alignment
}

/// Removes the row padding of a mapped read-back buffer.
///
/// # Arguments
///
/// * `mapped` - The mapped bytes, `layers * size` rows of `padded_row` bytes each.
/// * `layers` - Number of layers in the buffer.
/// * `size` - Rows per layer.
/// * `padded_row` - Bytes per padded row.
/// * `row_bytes` - Meaningful bytes per row.
///
/// # Returns
///
/// The tightly packed rows, layer-major, top row first.
fn strip_padding(
    mapped: &[u8],
    layers: usize,
    size: usize,
    padded_row: usize,
    row_bytes: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(layers * size * row_bytes);
    for layer in 0..layers {
        for row in 0..size {
            let start = (layer * size + row) * padded_row;
            out.extend_from_slice(&mapped[start..start + row_bytes]);
        }
    }
    out
}
