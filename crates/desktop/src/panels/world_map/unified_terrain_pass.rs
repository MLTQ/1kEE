//! Unified RTC displaced 3D Atlas terrain renderer.
//!
//! Draws overview, 5° GEBCO tiles, SRTM, and fine DEM rasters through a single
//! Reversed-Z pipeline directly into [`UnifiedSceneTarget`] (desktop) or stereo
//! OpenXR eye targets (VR), supporting both Perspective and Orthographic modes.
//!
//! GPU texture uploads are strictly bounded per frame (incremental row strips)
//! so streaming new tiles or forest masks never stalls the main render thread,
//! and already-resident coarser/finer tiles remain displayed seamlessly until
//! their replacements finish uploading.

use super::atlas_forest;
use super::atlas_surface::Raster;
use super::projection::{MapProjection, RtcCameraUniforms, geo_to_ecef, local_enu_basis};
use super::unified_scene_target::{SCENE_COLOR_FORMAT, SCENE_DEPTH_FORMAT, UnifiedSceneTarget};
use eframe::{egui_wgpu, wgpu};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static TERRAIN_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Invalidate resident GPU terrain tiles on explicit cache reset (Cache Blast).
pub fn clear_gpu_cache() {
    TERRAIN_GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Byte-for-byte mirror of `Uniforms` in `unified_terrain.wgsl` (320 bytes).
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub struct UnifiedTerrainUniforms {
    pub cam: RtcCameraUniforms, // 112 bytes
    pub region: [f32; 4],
    pub core: [f32; 4],
    pub tile_east: [f32; 4],
    pub tile_north: [f32; 4],
    pub tile_up: [f32; 4],
    pub grid: [f32; 4],
    pub style: [f32; 4],
    pub appearance: [f32; 4],
    pub light: [f32; 4],
    pub major: [f32; 4],
    pub minor: [f32; 4],
    pub exclude: [f32; 4],
    pub extra: [f32; 4],
}

const _: () = assert!(std::mem::size_of::<UnifiedTerrainUniforms>() == 320);

const UNIFORM_STRIDE: u64 = 512; // 256-aligned stride >= 320
const MAX_TILES_PER_FRAME: usize = 256;
const STRIP_BYTES: usize = 512 * 1024;

struct GpuTile {
    height_tex: wgpu::Texture,
    color_tex: wgpu::Texture,
    forest_tex: wgpu::Texture,
    size: [usize; 2],
    uploaded_rows: usize,
    forest_id: u64,
    forest_size: [usize; 2],
    forest_uploaded_rows: usize,
    bind_group: wgpu::BindGroup,
    last_used: u64,
    bytes: usize,
}

impl GpuTile {
    #[inline]
    fn is_ready(&self) -> bool {
        self.uploaded_rows >= self.size[1]
    }

    #[inline]
    fn is_forest_ready(&self, mask_id: u64) -> bool {
        self.forest_id == mask_id && self.forest_uploaded_rows >= self.forest_size[1]
    }
}

pub struct UnifiedTerrainResources {
    pipeline: wgpu::RenderPipeline,
    source_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    uniform_buf: wgpu::Buffer,
    coverage_tex: wgpu::Texture,
    uniform_bind: wgpu::BindGroup,
    tiles: HashMap<u64, GpuTile>,
    total_bytes: usize,
    budget_bytes: usize,
    upload_budget_bytes: usize,
    generation: u64,
    tick: u64,
}

fn make_source_bind_group(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    height_tex: &wgpu::Texture,
    color_tex: &wgpu::Texture,
    forest_tex: &wgpu::Texture,
) -> wgpu::BindGroup {
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("unified_terrain_source_bg"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &height_tex.create_view(&Default::default()),
                ),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(
                    &color_tex.create_view(&Default::default()),
                ),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(
                    &forest_tex.create_view(&Default::default()),
                ),
            },
        ],
    })
}

impl UnifiedTerrainResources {
    pub fn new(device: &wgpu::Device) -> Self {
        Self::new_for_formats(device, SCENE_COLOR_FORMAT, SCENE_DEPTH_FORMAT)
    }

    pub fn new_for_formats(
        device: &wgpu::Device,
        color_format: wgpu::TextureFormat,
        depth_format: wgpu::TextureFormat,
    ) -> Self {
        let uniforms_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("unified_terrain_uniforms_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<UnifiedTerrainUniforms>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
            ],
        });

        let tex_entry = |binding, filterable| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let source_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("unified_terrain_source_bgl"),
            entries: &[
                tex_entry(0, false),
                tex_entry(1, true),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                tex_entry(3, true),
            ],
        });

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("unified_terrain_shader"),
            source: wgpu::ShaderSource::Wgsl(UNIFIED_TERRAIN_WGSL.into()),
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("unified_terrain_pl"),
            bind_group_layouts: &[&uniforms_layout, &source_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("unified_terrain_pipeline"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_surface"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_surface"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: color_format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: Some(wgpu::DepthStencilState {
                format: depth_format,
                depth_write_enabled: true,
                depth_compare: wgpu::CompareFunction::GreaterEqual,
                stencil: Default::default(),
                bias: Default::default(),
            }),
            multisample: Default::default(),
            multiview: None,
            cache: None,
        });

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("unified_terrain_sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniform_buf = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("unified_terrain_uniforms"),
            size: UNIFORM_STRIDE * MAX_TILES_PER_FRAME as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let coverage_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("unified_terrain_coverage"),
            size: wgpu::Extent3d {
                width: 72,
                height: 36,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Uint,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let coverage_view = coverage_tex.create_view(&Default::default());
        let uniform_bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("unified_terrain_uniform_bg"),
            layout: &uniforms_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &uniform_buf,
                        offset: 0,
                        size: wgpu::BufferSize::new(
                            std::mem::size_of::<UnifiedTerrainUniforms>() as u64,
                        ),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&coverage_view),
                },
            ],
        });

        let gpu = crate::gpu_config::settings();
        Self {
            pipeline,
            source_layout,
            sampler,
            uniform_buf,
            coverage_tex,
            uniform_bind,
            tiles: HashMap::new(),
            total_bytes: 0,
            budget_bytes: gpu.atlas_gpu_bytes.max(512 << 20),
            upload_budget_bytes: gpu.upload_bytes.clamp(2 << 20, 8 << 20),
            generation: TERRAIN_GENERATION.load(Ordering::Relaxed),
            tick: 0,
        }
    }

    fn sync_generation(&mut self) {
        let generation = TERRAIN_GENERATION.load(Ordering::Relaxed);
        if self.generation != generation {
            self.tiles.clear();
            self.total_bytes = 0;
            self.generation = generation;
        }
    }

    /// Allocate GPU textures lazily and advance row-strip uploads within `budget`
    /// bytes. Never re-uploads height/color when only the forest mask changes.
    fn stage_tile(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        raster: &Arc<Raster>,
        forest: Option<&Arc<atlas_forest::Mask>>,
        budget: &mut usize,
    ) -> bool {
        let usage = wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING;
        if !self.tiles.contains_key(&raster.id) {
            let w = raster.size[0] as u32;
            let h = raster.size[1] as u32;
            let height_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("unified_terrain_height"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Float,
                usage,
                view_formats: &[],
            });
            let color_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("unified_terrain_color"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage,
                view_formats: &[],
            });
            let forest_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("unified_terrain_forest_empty"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage,
                view_formats: &[],
            });
            queue.write_texture(
                forest_tex.as_image_copy(),
                &[0u8],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(1),
                    rows_per_image: Some(1),
                },
                wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            let bind_group = make_source_bind_group(
                device,
                &self.source_layout,
                &self.sampler,
                &height_tex,
                &color_tex,
                &forest_tex,
            );
            let bytes = raster.size[0] * raster.size[1] * 8 + 1;
            self.total_bytes += bytes;
            self.tiles.insert(
                raster.id,
                GpuTile {
                    height_tex,
                    color_tex,
                    forest_tex,
                    size: raster.size,
                    uploaded_rows: 0,
                    forest_id: 0,
                    forest_size: [1, 1],
                    forest_uploaded_rows: 1,
                    bind_group,
                    last_used: self.tick,
                    bytes,
                },
            );
        }

        let tile = self.tiles.get_mut(&raster.id).unwrap();
        tile.last_used = self.tick;

        // 1. Incrementally upload height + color in bounded row strips.
        let row_bytes = raster.size[0] * 8;
        while tile.uploaded_rows < raster.size[1] && *budget > 0 {
            let max_rows_by_strip = (STRIP_BYTES / row_bytes.max(1)).max(1);
            let max_rows_by_budget = (*budget / row_bytes.max(1)).max(1);
            let rows = max_rows_by_strip
                .min(max_rows_by_budget)
                .min(raster.size[1] - tile.uploaded_rows);
            let bytes = rows * row_bytes;
            if bytes > *budget && tile.uploaded_rows > 0 {
                break;
            }
            let start = tile.uploaded_rows * raster.size[0];
            let end = start + rows * raster.size[0];
            let layout = wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(raster.size[0] as u32 * 4),
                rows_per_image: Some(rows as u32),
            };
            let extent = wgpu::Extent3d {
                width: raster.size[0] as u32,
                height: rows as u32,
                depth_or_array_layers: 1,
            };
            let origin = wgpu::Origin3d {
                x: 0,
                y: tile.uploaded_rows as u32,
                z: 0,
            };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tile.height_tex,
                    mip_level: 0,
                    origin,
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&raster.heights[start..end]),
                layout,
                extent,
            );
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tile.color_tex,
                    mip_level: 0,
                    origin,
                    aspect: wgpu::TextureAspect::All,
                },
                &raster.colors[start * 4..end * 4],
                layout,
                extent,
            );
            tile.uploaded_rows += rows;
            *budget = budget.saturating_sub(bytes);
        }

        // 2. Independently stage forest mask if one matches this raster — never
        //    re-allocating or re-uploading height/color textures.
        let mut forest_pending = false;
        if let Some(mask) = forest.filter(|m| m.raster_id == raster.id) {
            if tile.forest_id != mask.id {
                let fw = mask.size[0] as u32;
                let fh = mask.size[1] as u32;
                let old_forest_bytes = tile.forest_size[0] * tile.forest_size[1];
                let new_forest_bytes = mask.size[0] * mask.size[1];
                let forest_tex = device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("unified_terrain_forest"),
                    size: wgpu::Extent3d {
                        width: fw,
                        height: fh,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::R8Unorm,
                    usage,
                    view_formats: &[],
                });
                tile.bind_group = make_source_bind_group(
                    device,
                    &self.source_layout,
                    &self.sampler,
                    &tile.height_tex,
                    &tile.color_tex,
                    &forest_tex,
                );
                tile.forest_tex = forest_tex;
                tile.forest_id = mask.id;
                tile.forest_size = mask.size;
                tile.forest_uploaded_rows = 0;
                self.total_bytes = self
                    .total_bytes
                    .saturating_sub(old_forest_bytes)
                    + new_forest_bytes;
                tile.bytes = tile.bytes.saturating_sub(old_forest_bytes) + new_forest_bytes;
            }
            let f_row_bytes = mask.size[0].max(1);
            while tile.forest_uploaded_rows < mask.size[1] && *budget > 0 {
                let rows = (STRIP_BYTES / f_row_bytes)
                    .max(1)
                    .min((*budget / f_row_bytes).max(1))
                    .min(mask.size[1] - tile.forest_uploaded_rows);
                let bytes = rows * f_row_bytes;
                let start = tile.forest_uploaded_rows * mask.size[0];
                let end = start + rows * mask.size[0];
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &tile.forest_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: 0,
                            y: tile.forest_uploaded_rows as u32,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &mask.pixels[start..end],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(mask.size[0] as u32),
                        rows_per_image: Some(rows as u32),
                    },
                    wgpu::Extent3d {
                        width: mask.size[0] as u32,
                        height: rows as u32,
                        depth_or_array_layers: 1,
                    },
                );
                tile.forest_uploaded_rows += rows;
                *budget = budget.saturating_sub(bytes);
            }
            forest_pending = tile.forest_uploaded_rows < mask.size[1];
        }

        !tile.is_ready() || forest_pending
    }

    fn evict_cold(&mut self, keep: &HashSet<u64>) {
        while self.total_bytes > self.budget_bytes {
            let oldest = self
                .tiles
                .iter()
                .filter(|(id, _)| !keep.contains(id))
                .min_by_key(|(_, t)| t.last_used)
                .map(|(&id, _)| id);
            let Some(id) = oldest else {
                break;
            };
            if let Some(removed) = self.tiles.remove(&id) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn encode_into_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        color_view: &wgpu::TextureView,
        depth_view: &wgpu::TextureView,
        proj: &MapProjection,
        rasters: &[Arc<Raster>],
        forest: Option<&Arc<atlas_forest::Mask>>,
        style: crate::atlas_style::AtlasStyle,
        light_jd: f64,
        contours: bool,
        bathymetry: bool,
        coastlines: bool,
        contour_width_px: f32,
        contour_interval_m: f32,
    ) -> bool {
        self.sync_generation();
        if rasters.is_empty() {
            return false;
        }
        self.tick = self.tick.wrapping_add(1);
        let count = rasters.len().min(MAX_TILES_PER_FRAME);

        // 1. Stage uploads incrementally within the per-frame byte budget.
        let mut budget = self.upload_budget_bytes;
        let mut any_pending = false;
        let mut keep = HashSet::with_capacity(count);
        for r in rasters.iter().take(count) {
            keep.insert(r.id);
            if self.stage_tile(device, queue, r, forest, &mut budget) {
                any_pending = true;
            }
        }
        // Only evict cold off-screen tiles AFTER touching every active raster.
        self.evict_cold(&keep);

        // 2. Gather only GPU-ready tiles so incomplete uploads never replace or
        //    punch holes in already-visible coarser/finer tiles.
        let mut ready: Vec<&Arc<Raster>> = rasters
            .iter()
            .take(count)
            .filter(|r| self.tiles.get(&r.id).is_some_and(GpuTile::is_ready))
            .collect();
        if ready.is_empty() {
            return any_pending;
        }

        // Order strictly coarsest -> finest (Global overview -> 5° tiles -> detail pyramid).
        ready.sort_by(|a, b| {
            let tier = |r: &Raster| {
                let b = r.core.unwrap_or(r.bounds);
                let span = (b[2] - b[0]).abs();
                if span > 180.0 {
                    0u8
                } else if r.core.is_some() {
                    1u8
                } else {
                    2u8
                }
            };
            let span_a = {
                let b = a.core.unwrap_or(a.bounds);
                (b[2] - b[0]).abs() * (b[3] - b[1]).abs()
            };
            let span_b = {
                let b = b.core.unwrap_or(b.bounds);
                (b[2] - b[0]).abs() * (b[3] - b[1]).abs()
            };
            tier(a)
                .cmp(&tier(b))
                .then_with(|| span_b.total_cmp(&span_a))
                .then_with(|| a.id.cmp(&b.id))
        });

        // 3. Build 72×36 5°-tile coverage mask + ordered detail stack from READY tiles only.
        let mut coverage = [0u8; 72 * 36];
        let mut has_5deg_tiles = false;
        let mut ready_details: Vec<(u64, [f32; 4])> = Vec::new();
        for r in &ready {
            if let Some(core) = r.core {
                let span_lon = core[2] - core[0];
                let span_lat = core[3] - core[1];
                if (span_lon - 5.0).abs() < 0.05 && (span_lat - 5.0).abs() < 0.05 {
                    let cx = (((core[0] + 2.5 + 540.0) % 360.0) / 5.0).floor() as usize;
                    let cy = (((core[1] + 2.5 + 90.0) / 5.0).floor() as usize).min(35);
                    if cx < 72 && cy < 36 {
                        coverage[cy * 72 + cx] = 1;
                        has_5deg_tiles = true;
                    }
                }
            } else if (r.bounds[2] - r.bounds[0]) < 180.0 {
                ready_details.push((r.id, r.bounds));
            }
        }
        queue.write_texture(
            self.coverage_tex.as_image_copy(),
            &coverage,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(72),
                rows_per_image: Some(36),
            },
            wgpu::Extent3d {
                width: 72,
                height: 36,
                depth_or_array_layers: 1,
            },
        );

        let style = style.normalized();
        let light = style.light(light_jd);
        let flags = u32::from(crate::theme::tanaka_contours())
            | ((crate::theme::terrain_analysis_mode_u8() as u32 & 3) << 1);
        let major_col = super::gpu_color::rgba(crate::theme::hot_color());
        let minor_col = super::gpu_color::rgba(crate::theme::contour_color());

        let mut draw_specs: Vec<(u64, u32, u32, u32)> = Vec::with_capacity(ready.len());
        let coarsest_detail_bounds = ready_details.first().map(|(_, b)| *b);

        for (slot, r) in ready.iter().enumerate() {
            let draw_bounds = r.core.unwrap_or(r.bounds);
            let center_lon = ((draw_bounds[0] + draw_bounds[2]) * 0.5) as f64;
            let center_lat = ((draw_bounds[1] + draw_bounds[3]) * 0.5) as f64;
            let tile_origin = geo_to_ecef(center_lat, center_lon, 0.0, proj.radius_m);
            let (east, north, up) = local_enu_basis(center_lat, center_lon);
            let (s0, c0) = center_lat.to_radians().sin_cos();

            // Adaptive mesh density: enough triangles to follow both curvature and height detail.
            let is_global = (draw_bounds[2] - draw_bounds[0]) > 180.0;
            let limit = if is_global { 512usize } else { 1024usize };
            let px_per_deg =
                (111_320.0 / proj.meters_per_pixel().max(0.01)).clamp(1.0, 200_000.0) as f32;
            let span_lon = (draw_bounds[2] - draw_bounds[0]).abs();
            let span_lat = (draw_bounds[3] - draw_bounds[1]).abs();
            let cols = (r.size[0] - 1)
                .min(limit)
                .min(((span_lon * px_per_deg).ceil() as usize).max(if is_global { 128 } else { 24 }))
                .max(4) as u32;
            let rows = (r.size[1] - 1)
                .min(limit)
                .min(((span_lat * px_per_deg).ceil() as usize).max(if is_global { 64 } else { 24 }))
                .max(4) as u32;

            // Bitmask exclusion (`1 = 5° mask`, `2 = bbox exclude`):
            // - Global overview excludes BOTH ready 5° tiles AND ready detail tiles.
            // - 5° tiles exclude ready detail tiles.
            // - Coarser detail tiles exclude the next finer ready detail tile inside them.
            let (exclude_flags, exclude_bounds, lod_tier) = if is_global {
                let mut ex = 0u32;
                let mut eb = [0.0f32; 4];
                if has_5deg_tiles {
                    ex |= 1;
                }
                if let Some(detail) = coarsest_detail_bounds {
                    ex |= 2;
                    eb = detail;
                }
                (ex, eb, 0u32)
            } else if r.core.is_some() {
                if let Some(detail) = coarsest_detail_bounds {
                    (2u32, detail, 1u32)
                } else {
                    (0u32, [0.0; 4], 1u32)
                }
            } else {
                let idx = ready_details
                    .iter()
                    .position(|(id, _)| *id == r.id)
                    .unwrap_or(0);
                if let Some((_, finer_bounds)) = ready_details.get(idx + 1) {
                    (2u32, *finer_bounds, 2 + idx as u32)
                } else {
                    (0u32, [0.0; 4], 2 + idx as u32)
                }
            };

            let forest_on = forest.is_some_and(|m| {
                m.raster_id == r.id
                    && self
                        .tiles
                        .get(&r.id)
                        .is_some_and(|t| t.is_forest_ready(m.id))
            });
            let u = UnifiedTerrainUniforms {
                cam: proj.rtc_uniforms(tile_origin),
                region: r.bounds,
                core: draw_bounds,
                tile_east: [
                    east.x as f32,
                    east.y as f32,
                    east.z as f32,
                    center_lon.to_radians() as f32,
                ],
                tile_north: [
                    north.x as f32,
                    north.y as f32,
                    north.z as f32,
                    center_lat.to_radians() as f32,
                ],
                tile_up: [up.x as f32, up.y as f32, up.z as f32, c0 as f32],
                grid: [
                    s0 as f32,
                    cols as f32,
                    rows as f32,
                    u32::from(coastlines) as f32,
                ],
                style: [
                    contour_interval_m.max(0.5),
                    contour_width_px,
                    u32::from(contours) as f32,
                    u32::from(bathymetry) as f32,
                ],
                appearance: [
                    style.color_richness,
                    style.relief_strength,
                    u32::from(forest_on) as f32,
                    flags as f32,
                ],
                light,
                major: major_col,
                minor: minor_col,
                exclude: exclude_bounds,
                extra: [
                    exclude_flags as f32,
                    u32::from(r.core.is_some()) as f32,
                    1.0,
                    lod_tier as f32 * 1.5e-6,
                ],
            };
            queue.write_buffer(
                &self.uniform_buf,
                slot as u64 * UNIFORM_STRIDE,
                bytemuck::bytes_of(&u),
            );
            draw_specs.push((r.id, slot as u32, cols, rows));
        }

        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("unified_terrain_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: color_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                view: depth_view,
                depth_ops: Some(wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                }),
                stencil_ops: None,
            }),
            timestamp_writes: None,
            occlusion_query_set: None,
        });
        pass.set_pipeline(&self.pipeline);
        for (raster_id, slot, cols, rows) in draw_specs {
            let Some(tile) = self.tiles.get(&raster_id) else {
                continue;
            };
            pass.set_bind_group(0, &self.uniform_bind, &[slot * (UNIFORM_STRIDE as u32)]);
            pass.set_bind_group(1, &tile.bind_group, &[]);
            pass.draw(0..(cols + 1) * 2, 0..rows);
        }

        any_pending
    }
}

pub struct UnifiedTerrainCallback {
    pub ctx: egui::Context,
    pub proj: MapProjection,
    pub rasters: Vec<Arc<Raster>>,
    pub forest: Option<Arc<atlas_forest::Mask>>,
    pub style: crate::atlas_style::AtlasStyle,
    pub light_jd: f64,
    pub contours: bool,
    pub bathymetry: bool,
    pub coastlines: bool,
    pub contour_width_px: f32,
    pub contour_interval_m: f32,
}

impl UnifiedTerrainCallback {
    pub fn into_paint_callback(self) -> egui::PaintCallback {
        let rect = self.proj.viewport;
        egui_wgpu::Callback::new_paint_callback(rect, self)
    }
}

impl egui_wgpu::CallbackTrait for UnifiedTerrainCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen: &egui_wgpu::ScreenDescriptor,
        encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        if self.rasters.is_empty() {
            return Vec::new();
        }
        let Some(scene) = resources.get::<UnifiedSceneTarget>() else {
            return Vec::new();
        };
        let Some((color_view, depth_view, _)) = scene.views() else {
            return Vec::new();
        };
        let color_view = color_view.clone();
        let depth_view = depth_view.clone();
        let mut any_pending = false;
        if let Some(terrain) = resources.get_mut::<UnifiedTerrainResources>() {
            any_pending = terrain.encode_into_scene(
                device,
                queue,
                encoder,
                &color_view,
                &depth_view,
                &self.proj,
                &self.rasters,
                self.forest.as_ref(),
                self.style,
                self.light_jd,
                self.contours,
                self.bathymetry,
                self.coastlines,
                self.contour_width_px,
                self.contour_interval_m,
            );
        }
        if any_pending {
            self.ctx.request_repaint();
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        _render_pass: &mut wgpu::RenderPass<'static>,
        _resources: &egui_wgpu::CallbackResources,
    ) {
    }
}

const UNIFIED_TERRAIN_WGSL: &str = concat!(
    include_str!("unified_camera.wgsl"),
    "\n",
    include_str!("unified_terrain.wgsl"),
    "\n",
    include_str!("atlas_lighting.wgsl")
);
