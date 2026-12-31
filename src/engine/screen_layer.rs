//! Hands the screen to the VR runtime as a layer of its own.
//!
//! Drawn into the eye images, the screen is resampled twice: by us and by the
//! runtime when it corrects the lens distortion. A layer is only resampled once
//! and therefore sharper. It is also only redrawn when its content changes.

use std::sync::Weak;

use anyhow::{ensure, Context};
use ash::vk::{self, Handle};
use wgpu::util::DeviceExt;

use crate::{
    config::ScreenView, conversions::vulkan_image_to_texture, frame_pacer::SlotLease,
    loaders::StereoMode,
};

use super::{formats::InternalColorFormat, screen_filter::MipChain, texture::map_texture_usage};

pub(super) const FORMAT: InternalColorFormat = InternalColorFormat::Bgra8UnormSrgb;
/// Screen pixels per headset pixel that the layer keeps. The runtime averages
/// them with the mipmaps, more would only get blurred again.
const OVERSAMPLING: f32 = 2.0;
const MIN_SIZE: u32 = 16;

/// Where the runtime shows the layer, in meters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LayerShape {
    Flat {
        z: f32,
        width: f32,
        height: f32,
    },
    Cylinder {
        /// Center of the cylinder, not of the screen.
        z: f32,
        radius: f32,
        central_angle: f32,
        aspect_ratio: f32,
    },
}

impl LayerShape {
    /// Follows the mesh in shader.wgsl: a parabola through the edges, `distance`
    /// away. A cylinder has no vertical curvature, so its average depth is used.
    pub fn new(
        distance: f32,
        width: f32,
        height: f32,
        x_curvature: f32,
        y_curvature: f32,
    ) -> Option<Self> {
        let half_width = width / 2.0;
        let edge_z = -(distance + y_curvature * half_width * 2.0 / 3.0);
        if x_curvature.abs() < 0.01 {
            return Some(Self::Flat {
                z: edge_z,
                width,
                height,
            });
        }
        if x_curvature < 0.0 {
            return None;
        }
        let sagitta = x_curvature * half_width;
        let radius = (half_width * half_width + sagitta * sagitta) / (2.0 * sagitta);
        let central_angle = 4.0 * x_curvature.atan();
        Some(Self::Cylinder {
            z: edge_z - sagitta + radius,
            radius,
            central_angle,
            aspect_ratio: radius * central_angle / height,
        })
    }

    /// Width of the screen as it appears in its middle, in units of its distance.
    fn apparent_width(&self) -> f32 {
        match *self {
            Self::Flat { z, width, .. } => width / -z,
            Self::Cylinder {
                z,
                radius,
                central_angle,
                ..
            } => radius * central_angle / (radius - z),
        }
    }
}

/// Everything the images of a layer depend on, besides the content.
#[derive(Clone, Copy, Debug, PartialEq)]
struct LayerLayout {
    size: (u32, u32),
    eyes: u32,
    /// Origin and scale of each eye's part of the source.
    rects: [([f32; 2], [f32; 2]); 2],
    /// Source level that is shrunk to the first level of the layer.
    source_level: u32,
    levels: u32,
}

impl LayerLayout {
    fn new(
        source: (u32, u32),
        source_levels: u32,
        mode: &StereoMode,
        view: ScreenView,
        max_size: (u32, u32),
        pixels_across: f32,
    ) -> Option<Self> {
        let (stereo_x, stereo_y) = match mode {
            StereoMode::Mono => (0.0, 0.0),
            StereoMode::Sbs | StereoMode::FullSbs => (1.0, 0.0),
            StereoMode::Tab | StereoMode::FullTab => (0.0, 1.0),
        };
        let eyes = if stereo_x + stereo_y > 0.0 { 2 } else { 1 };
        let part = [1.0 / (1.0 + stereo_x), 1.0 / (1.0 + stereo_y)];
        let flip = [view.flip_x, view.flip_y];
        // The same as uv_to_stereo_uv in shader.wgsl.
        let rects = [0u32, 1].map(|eye| {
            let half = if (eye == 1) != view.swap_eyes {
                0.5
            } else {
                0.0
            };
            let first = [half * stereo_x, half * stereo_y];
            (
                [0, 1].map(|axis| first[axis] + if flip[axis] { part[axis] } else { 0.0 }),
                [0, 1].map(|axis| if flip[axis] { -part[axis] } else { part[axis] }),
            )
        });

        let full = [source.0 as f32 * part[0], source.1 as f32 * part[1]];
        let factor = (full[0] / (pixels_across * OVERSAMPLING))
            .max(full[0] / max_size.0 as f32)
            .max(full[1] / max_size.1 as f32);
        // Tiny reductions cost sharpness and gain nothing.
        let factor = if factor < 1.05 { 1.0 } else { factor };
        let size = if factor > 1.0 {
            // Even sizes for the mipmaps, and steps that keep small changes of the
            // field of view from replacing the images.
            let round = |length: f32| ((length / factor / 32.0).floor() as u32).max(1) * 32;
            (round(full[0]), round(full[1]))
        } else {
            (full[0] as u32, full[1] as u32)
        };
        if size.0.min(size.1) < MIN_SIZE {
            return None;
        }
        let source_level = (factor.log2().floor() as u32).min(source_levels - 1);
        Some(Self {
            size,
            eyes,
            rects,
            source_level,
            levels: source_levels - source_level,
        })
    }

    /// Still shows the same parts of the same source, just more or less sharp.
    fn differs_only_in_size(&self, other: &Self) -> bool {
        self.eyes == other.eyes && self.rects == other.rects
    }

    fn level_size(&self, level: u32) -> (u32, u32) {
        ((self.size.0 >> level).max(1), (self.size.1 >> level).max(1))
    }
}

/// Shrinks a prepared screen into the images of a layer.
struct LayerPainter {
    pipeline: wgpu::RenderPipeline,
    params_layout: wgpu::BindGroupLayout,
}

impl LayerPainter {
    fn new(device: &wgpu::Device, texture_layout: &wgpu::BindGroupLayout) -> anyhow::Result<Self> {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../mipmap.wgsl"));
        let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Screen Layer Params Layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Screen Layer Pipeline Layout"),
            bind_group_layouts: &[texture_layout, &params_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("Screen Layer Pipeline"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: "vs_main",
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: "resize_fs_main",
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT.try_into()?,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
        });
        Ok(Self {
            pipeline,
            params_layout,
        })
    }

    /// One per level.
    fn create_params(
        &self,
        device: &wgpu::Device,
        layout: &LayerLayout,
        eye: usize,
    ) -> Vec<wgpu::BindGroup> {
        let (origin, scale) = layout.rects[eye];
        (0..layout.levels)
            .map(|level| {
                let (width, height) = layout.level_size(level);
                let params: [[f32; 2]; 4] =
                    [origin, scale, [width as f32, height as f32], [0.0; 2]];
                let buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some("Screen Layer Params"),
                    contents: bytemuck::cast_slice(&params),
                    usage: wgpu::BufferUsages::UNIFORM,
                });
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("Screen Layer Params"),
                    layout: &self.params_layout,
                    entries: &[wgpu::BindGroupEntry {
                        binding: 0,
                        resource: buffer.as_entire_binding(),
                    }],
                })
            })
            .collect()
    }

    fn paint(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &MipChain,
        layout: &LayerLayout,
        params: &[wgpu::BindGroup],
        targets: &[wgpu::TextureView],
    ) -> anyhow::Result<()> {
        for ((level, params), target) in (0..layout.levels).zip(params).zip(targets) {
            let source = source
                .level_bind_groups
                .get((layout.source_level + level) as usize)
                .context("The screen has too few mipmaps")?;
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Screen Layer Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, source, &[]);
            pass.set_bind_group(1, params, &[]);
            pass.draw(0..3, 0..1);
        }
        Ok(())
    }
}

pub(super) fn create_views(texture: &wgpu::Texture, levels: u32) -> Vec<wgpu::TextureView> {
    (0..levels)
        .map(|level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                label: Some("Screen Layer View"),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        })
        .collect()
}

/// A swapchain for a layer and, for each of its images, one view per mipmap level.
pub(super) fn create_layer_images(
    session: &openxr::Session<openxr::Vulkan>,
    device: &wgpu::Device,
    (width, height): (u32, u32),
    levels: u32,
) -> anyhow::Result<(
    openxr::Swapchain<openxr::Vulkan>,
    Vec<Vec<wgpu::TextureView>>,
)> {
    let vk_format: vk::Format = FORMAT.try_into()?;
    let swapchain = session
        .create_swapchain(&openxr::SwapchainCreateInfo {
            create_flags: openxr::SwapchainCreateFlags::EMPTY,
            usage_flags: openxr::SwapchainUsageFlags::COLOR_ATTACHMENT
                | openxr::SwapchainUsageFlags::SAMPLED,
            format: vk_format.as_raw() as _,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: 1,
            mip_count: levels,
        })
        .context("Cannot create the layer swapchain")?;

    let format: wgpu::TextureFormat = FORMAT.try_into()?;
    let size = wgpu::Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    };
    let usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
    let views: Vec<_> = swapchain
        .enumerate_images()?
        .into_iter()
        .map(|image| {
            let texture = vulkan_image_to_texture(
                device,
                vk::Image::from_raw(image),
                wgpu::TextureDescriptor {
                    label: Some("Screen Layer"),
                    size,
                    mip_level_count: levels,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage,
                    view_formats: &[],
                },
                wgpu_hal::TextureDescriptor {
                    label: Some("Screen Layer"),
                    size,
                    mip_level_count: levels,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: map_texture_usage(usage, format.into()),
                    memory_flags: wgpu_hal::MemoryFlags::empty(),
                    view_formats: vec![],
                },
                // The image belongs to the runtime, wgpu must not destroy it.
                Some(Box::new(())),
            );
            create_views(&texture, levels)
        })
        .collect();
    ensure!(!views.is_empty(), "No layer images");
    Ok((swapchain, views))
}

/// One eye's images. Not one array for both eyes, because wgpu 0.17 cannot draw
/// into a single layer of an array correctly.
struct EyeImages {
    params: Vec<wgpu::BindGroup>,
    /// Per swapchain image one view for each level.
    views: Vec<Vec<wgpu::TextureView>>,
    acquired: bool,
    // After the views, which refer to its images.
    swapchain: openxr::Swapchain<openxr::Vulkan>,
}

struct LayerImages {
    layout: LayerLayout,
    source_size: (u32, u32),
    eyes: Vec<EyeImages>,
    /// The frame that was drawn last, if it can be recognized.
    content: Option<Weak<SlotLease>>,
}

pub struct ScreenLayer {
    painter: LayerPainter,
    images: Option<LayerImages>,
    max_size: (u32, u32),
    max_levels: u32,
}

/// What to show and for whom.
pub struct LayerContent<'a> {
    pub mode: &'a StereoMode,
    pub view: ScreenView,
    pub shape: &'a LayerShape,
    /// Headset pixels per unit of tangent.
    pub pixel_density: f32,
    /// The shape is about to change again. Keep the images, replacing them takes time.
    pub keep_images: bool,
    /// Identifies the frame. Without it, the layer is redrawn every time.
    pub frame: Option<Weak<SlotLease>>,
}

impl ScreenLayer {
    pub fn new(
        device: &wgpu::Device,
        texture_layout: &wgpu::BindGroupLayout,
        max_size: (u32, u32),
        max_levels: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            painter: LayerPainter::new(device, texture_layout)?,
            images: None,
            max_size,
            max_levels,
        })
    }

    /// Records the drawing if the layer does not show `content` yet; `prepare`
    /// delivers the averaged screen. Returns false if a layer makes no sense.
    /// `release` has to follow once the commands are submitted.
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn draw<'a>(
        &mut self,
        session: &openxr::Session<openxr::Vulkan>,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source_size: (u32, u32),
        content: LayerContent<'_>,
        prepare: impl FnOnce(
            &mut wgpu::CommandEncoder,
            Option<Weak<SlotLease>>,
        ) -> anyhow::Result<&'a MipChain>,
    ) -> anyhow::Result<bool> {
        let pixels_across = content.shape.apparent_width() * content.pixel_density;
        let Some(mut layout) = LayerLayout::new(
            source_size,
            MipChain::level_count(source_size),
            content.mode,
            content.view,
            self.max_size,
            pixels_across,
        ) else {
            return Ok(false);
        };
        layout.levels = layout.levels.min(self.max_levels);
        let fits = self.images.as_ref().is_some_and(|images| {
            images.layout == layout
                || (content.keep_images
                    && images.source_size == source_size
                    && images.layout.differs_only_in_size(&layout))
        });
        if !fits {
            self.clear(device);
            self.images = Some(self.create_images(session, device, layout, source_size)?);
        }
        let images = self.images.as_mut().context("No layer images")?;

        let unchanged = matches!(
            (&images.content, &content.frame),
            (Some(drawn), Some(new)) if drawn.ptr_eq(new)
        );
        if unchanged {
            return Ok(true);
        }

        let source = prepare(encoder, content.frame.clone())?;
        images.content = None;
        for eye in &mut images.eyes {
            let index = eye.swapchain.acquire_image()? as usize;
            eye.acquired = true;
            eye.swapchain.wait_image(openxr::Duration::INFINITE)?;
            self.painter.paint(
                encoder,
                source,
                &images.layout,
                &eye.params,
                &eye.views[index],
            )?;
        }
        images.content = content.frame;
        Ok(true)
    }

    /// Hands the images that were drawn last to the runtime.
    pub fn release(&mut self) -> anyhow::Result<()> {
        for eye in self.images.iter_mut().flat_map(|images| &mut images.eyes) {
            if eye.acquired {
                eye.acquired = false;
                eye.swapchain.release_image()?;
            }
        }
        Ok(())
    }

    /// Frees the images. The runtime destroys them, so wgpu has to let go first.
    pub fn clear(&mut self, device: &wgpu::Device) {
        if let Some(images) = self.images.take() {
            let swapchains: Vec<_> = images.eyes.into_iter().map(|eye| eye.swapchain).collect();
            device.poll(wgpu::Maintain::Wait);
            drop(swapchains);
        }
    }

    /// The parts of the layer, each to become an `XrLayer`.
    pub fn eyes(&self) -> Vec<LayerEye<'_>> {
        let Some(images) = &self.images else {
            return vec![];
        };
        let visibilities: &[openxr::EyeVisibility] = match images.layout.eyes {
            1 => &[openxr::EyeVisibility::BOTH],
            _ => &[openxr::EyeVisibility::LEFT, openxr::EyeVisibility::RIGHT],
        };
        visibilities
            .iter()
            .zip(&images.eyes)
            .map(|(&visibility, eye)| LayerEye {
                visibility,
                swapchain: &eye.swapchain,
                size: images.layout.size,
            })
            .collect()
    }

    fn create_images(
        &self,
        session: &openxr::Session<openxr::Vulkan>,
        device: &wgpu::Device,
        layout: LayerLayout,
        source_size: (u32, u32),
    ) -> anyhow::Result<LayerImages> {
        log::info!("Creating a screen layer: {:?}", layout);
        Ok(LayerImages {
            eyes: (0..layout.eyes as usize)
                .map(|eye| self.create_eye(session, device, &layout, eye))
                .collect::<anyhow::Result<_>>()?,
            layout,
            source_size,
            content: None,
        })
    }

    fn create_eye(
        &self,
        session: &openxr::Session<openxr::Vulkan>,
        device: &wgpu::Device,
        layout: &LayerLayout,
        eye: usize,
    ) -> anyhow::Result<EyeImages> {
        let (swapchain, views) = create_layer_images(session, device, layout.size, layout.levels)?;
        Ok(EyeImages {
            params: self.painter.create_params(device, layout, eye),
            views,
            acquired: false,
            swapchain,
        })
    }
}

/// One eye's part of the layer.
pub struct LayerEye<'a> {
    visibility: openxr::EyeVisibility,
    swapchain: &'a openxr::Swapchain<openxr::Vulkan>,
    size: (u32, u32),
}

/// A layer the way OpenXR wants it.
pub enum XrLayer<'a> {
    Quad(openxr::CompositionLayerQuad<'a, openxr::Vulkan>),
    Cylinder(openxr::CompositionLayerCylinderKHR<'a, openxr::Vulkan>),
}

impl<'a> XrLayer<'a> {
    pub fn new(eye: &LayerEye<'a>, shape: &LayerShape, space: &'a openxr::Space) -> Self {
        let sub_image = openxr::SwapchainSubImage::new()
            .swapchain(eye.swapchain)
            .image_array_index(0)
            .image_rect(openxr::Rect2Di {
                offset: openxr::Offset2Di { x: 0, y: 0 },
                extent: openxr::Extent2Di {
                    width: eye.size.0 as i32,
                    height: eye.size.1 as i32,
                },
            });
        let pose = |z| openxr::Posef {
            position: openxr::Vector3f { x: 0.0, y: 0.0, z },
            ..openxr::Posef::IDENTITY
        };
        match *shape {
            LayerShape::Flat { z, width, height } => Self::Quad(
                openxr::CompositionLayerQuad::new()
                    .space(space)
                    .eye_visibility(eye.visibility)
                    .sub_image(sub_image)
                    .pose(pose(z))
                    .size(openxr::Extent2Df { width, height }),
            ),
            LayerShape::Cylinder {
                z,
                radius,
                central_angle,
                aspect_ratio,
            } => Self::Cylinder(
                openxr::CompositionLayerCylinderKHR::new()
                    .space(space)
                    .eye_visibility(eye.visibility)
                    .sub_image(sub_image)
                    .pose(pose(z))
                    .radius(radius)
                    .central_angle(central_angle)
                    .aspect_ratio(aspect_ratio),
            ),
        }
    }

    pub fn base(&self) -> &openxr::CompositionLayerBase<'a, openxr::Vulkan> {
        match self {
            Self::Quad(layer) => layer,
            Self::Cylinder(layer) => layer,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::screen_filter::tests::Renderer;

    const VIEW: ScreenView = ScreenView {
        swap_eyes: false,
        flip_x: false,
        flip_y: false,
    };

    fn layout(source: (u32, u32), mode: StereoMode, view: ScreenView, across: f32) -> LayerLayout {
        let levels = MipChain::level_count(source);
        LayerLayout::new(source, levels, &mode, view, (4096, 4096), across).unwrap()
    }

    /// Paints like the layer does and returns the first level for every eye.
    fn paint(renderer: &mut Renderer, layout: &LayerLayout, repeat: u32) -> Vec<Vec<[u8; 4]>> {
        (0..layout.eyes as usize)
            .map(|eye| paint_eye(renderer, layout, eye, repeat))
            .collect()
    }

    fn paint_eye(
        renderer: &mut Renderer,
        layout: &LayerLayout,
        eye: usize,
        repeat: u32,
    ) -> Vec<[u8; 4]> {
        let device = &renderer.device;
        let texture_layout = Renderer::texture_layout(device);
        let painter = LayerPainter::new(device, &texture_layout).unwrap();
        let params = painter.create_params(device, layout, eye);
        let (width, height) = layout.size;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: layout.levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT.try_into().unwrap(),
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let views = create_views(&texture, layout.levels);
        let bytes_per_row = (width * 4 + 255) / 256 * 256;
        let result = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(bytes_per_row * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let source = renderer
            .filter
            .prepare(device, &mut encoder, &renderer.source, None)
            .unwrap();
        for _ in 0..repeat {
            painter
                .paint(&mut encoder, source, layout, &params, &views)
                .unwrap();
        }
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::ImageCopyBuffer {
                buffer: &result,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            texture.size(),
        );
        renderer.queue.submit([encoder.finish()]);
        result
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.unwrap());
        device.poll(wgpu::Maintain::Wait);
        let mapped = result.slice(..).get_mapped_range();
        mapped
            .chunks_exact(bytes_per_row as usize)
            .flat_map(|row| bytemuck::cast_slice::<u8, [u8; 4]>(&row[..width as usize * 4]))
            .copied()
            .collect()
    }

    #[test]
    fn cylinder_follows_the_curved_mesh() {
        // The defaults: 40 m wide, edges 20 m away, middle 8 m further back.
        let Some(LayerShape::Cylinder {
            z,
            radius,
            central_angle,
            aspect_ratio,
        }) = LayerShape::new(20.0, 40.0, 22.5, 0.4, 0.0)
        else {
            panic!("not a cylinder");
        };
        let point = |angle: f32| (radius * angle.sin(), z - radius * angle.cos());
        let (edge_x, edge_z) = point(central_angle / 2.0);
        assert!((edge_x - 20.0).abs() < 0.01 && (edge_z + 20.0).abs() < 0.01);
        assert!((point(0.0).1 + 28.0).abs() < 0.01);
        assert!((radius * central_angle / aspect_ratio - 22.5).abs() < 0.01);

        assert!(matches!(
            LayerShape::new(20.0, 40.0, 22.5, 0.0, 0.0),
            Some(LayerShape::Flat { .. })
        ));
        assert_eq!(LayerShape::new(20.0, 40.0, 22.5, -0.4, 0.0), None);
    }

    #[test]
    fn layer_size_matches_what_the_headset_can_show() {
        let small = layout((1920, 1080), StereoMode::Mono, VIEW, 1350.0);
        assert_eq!((small.size, small.source_level), ((1920, 1080), 0));
        let large = layout((3840, 2160), StereoMode::Mono, VIEW, 1350.0);
        assert_eq!((large.size, large.eyes), ((2688, 1504), 1));
        let stereo = layout((7680, 2160), StereoMode::FullSbs, VIEW, 4000.0);
        assert_eq!((stereo.size, stereo.eyes), ((3840, 2160), 2));
    }

    #[test]
    fn images_are_kept_while_the_size_changes() {
        let size = (7680, 2160);
        let before = layout(size, StereoMode::FullSbs, VIEW, 1350.0);
        let smaller = layout(size, StereoMode::FullSbs, VIEW, 700.0);
        assert_ne!(before, smaller);
        assert!(before.differs_only_in_size(&smaller));
        let swapped = ScreenView {
            swap_eyes: true,
            ..VIEW
        };
        let swapped = layout(size, StereoMode::FullSbs, swapped, 1350.0);
        assert!(!before.differs_only_in_size(&swapped));
        assert!(!before.differs_only_in_size(&layout(size, StereoMode::Mono, VIEW, 1350.0)));
    }

    #[test]
    fn unscaled_layer_is_an_exact_copy() {
        let pixel = |x: u32, y: u32| [(x * 7 + y) as u8, (x ^ y) as u8, (y * 5) as u8];
        let mut renderer = Renderer::new(256, 128, pixel);
        for flip_x in [false, true] {
            let view = ScreenView { flip_x, ..VIEW };
            let layout = layout((256, 128), StereoMode::Mono, view, 256.0);
            let image = &paint(&mut renderer, &layout, 1)[0];
            for (index, actual) in image.iter().enumerate() {
                let (x, y) = (index as u32 % 256, index as u32 / 256);
                let [r, g, b] = pixel(if flip_x { 255 - x } else { x }, y);
                for (actual, expected) in actual.iter().zip([b, g, r]) {
                    assert!(actual.abs_diff(expected) <= 1, "{x} {y}");
                }
            }
        }
    }

    #[test]
    fn shrinking_keeps_the_contrast_of_fine_lines() {
        // What Lanczos leaves of waves, calculated without any of the shader's shortcuts.
        let exact = |factor: f64, period: f64| {
            let lanczos = |x: f64| match x.abs() * std::f64::consts::PI {
                x if x < 0.001 => 1.0,
                x if x >= std::f64::consts::TAU => 0.0,
                x => 2.0 * x.sin() * (x / 2.0).sin() / (x * x),
            };
            let weights = (-40..=40).map(|step| f64::from(step) / 10.0);
            let sum: f64 = weights.clone().map(|x| lanczos(x / factor)).sum();
            let wave = |x: f64| lanczos(x / factor) * (x * std::f64::consts::TAU / period).cos();
            weights.map(wave).sum::<f64>() / sum
        };
        for (across, factor) in [(188.0, 1.45), (160.0, 1.6), (128.0, 2.0)] {
            let layout = layout((512, 256), StereoMode::Mono, VIEW, across);
            assert!((512.0 / f64::from(layout.size.0) - factor).abs() < 0.05);
            let factor = 512.0 / f64::from(layout.size.0);
            for period in [5.0, 7.0, 10.0] {
                let mut renderer = Renderer::new(512, 256, |x, _| {
                    let wave = (f64::from(x) * std::f64::consts::TAU / period).cos();
                    // Around a medium brightness, as linear light.
                    let linear: f64 = 0.4 + 0.2 * wave;
                    [((1.055 * linear.powf(1.0 / 2.4) - 0.055) * 255.0).round() as u8; 3]
                });
                let image = &paint(&mut renderer, &layout, 1)[0];
                let start = (layout.size.0 * layout.size.1 / 2) as usize;
                let row: Vec<f64> = image[start + 8..start + layout.size.0 as usize - 8]
                    .iter()
                    .map(|pixel| ((f64::from(pixel[0]) / 255.0 + 0.055) / 1.055).powf(2.4) - 0.4)
                    .collect();
                // The spread of a wave is its height divided by the square root of two.
                let spread =
                    (row.iter().map(|value| value * value).sum::<f64>() / row.len() as f64).sqrt();
                let (contrast, expected) = (spread * 2f64.sqrt() / 0.2, exact(factor, period));
                println!("factor {factor:.2}, period {period}: {contrast:.2}, exact {expected:.2}");
                assert!((contrast - expected).abs() < 0.08);
            }
        }
    }

    #[test]
    fn shrunk_layer_separates_the_eyes() {
        let mut renderer = Renderer::new(2048, 1024, |x, _| {
            if x < 1024 {
                [200, 0, 0]
            } else {
                [100, 100, 100]
            }
        });
        let layout = layout((2048, 1024), StereoMode::FullSbs, VIEW, 360.0);
        assert!(layout.size.0 < 1024);
        let eyes = paint(&mut renderer, &layout, 1);
        let all = |eye: &[[u8; 4]], expected: [u8; 3]| {
            eye.iter()
                .all(|pixel| (0..3).all(|channel| pixel[channel].abs_diff(expected[channel]) <= 1))
        };
        assert!(all(&eyes[0], [0, 0, 200]));
        assert!(all(&eyes[1], [100, 100, 100]));
    }

    /// `cargo test --release -- --ignored --nocapture cost`
    #[test]
    #[ignore]
    fn cost_of_the_screen_layer() {
        for (size, mode) in [
            ((3840, 2160), StereoMode::Mono),
            ((7680, 2160), StereoMode::FullSbs),
        ] {
            let mut renderer = Renderer::new(size.0, size.1, |x, y| [(x ^ y) as u8; 3]);
            let layout = layout(size, mode, VIEW, 1350.0);
            let mut run = |repeat| {
                let start = std::time::Instant::now();
                paint(&mut renderer, &layout, repeat);
                start.elapsed()
            };
            run(100);
            let (few, many) = (run(100), run(400));
            println!("{:?} -> {:?}: {:?}", size, layout.size, (many - few) / 300);
        }
    }

    /// Needs a connected headset and no other VR application:
    /// `cargo test -- --ignored --nocapture vr_runtime`
    #[test]
    #[ignore]
    fn vr_runtime_accepts_the_layer() {
        use crate::engine::{vr::enable_xr_runtime, WgpuLoader};

        let state = std::sync::Mutex::new(crate::utils::commands::AppState::default());
        let mut xr = enable_xr_runtime(&state, false).unwrap();
        println!(
            "{}: cylinders {}, up to {:?}",
            xr.props.runtime_name, xr.cylinder_layers, xr.max_swapchain_size
        );
        let context = xr.load_wgpu().unwrap();
        let (session, _wait, _stream) = unsafe {
            xr.instance.create_session::<openxr::Vulkan>(
                xr.system,
                &openxr::vulkan::SessionCreateInfo {
                    instance: context.vk_instance_ptr as _,
                    physical_device: context.vk_phys_device_ptr as _,
                    device: context.vk_device_ptr as _,
                    queue_family_index: context.family_queue_index,
                    queue_index: 0,
                },
            )
        }
        .unwrap();
        let device = &context.device;
        let texture_layout = Renderer::texture_layout(device);
        let mut layer = ScreenLayer::new(
            device,
            &texture_layout,
            xr.max_swapchain_size,
            xr.max_layer_levels,
        )
        .unwrap();
        for (source, mode) in [
            ((3840, 2160), StereoMode::Mono),
            ((7680, 2160), StereoMode::FullSbs),
        ] {
            let mut layout = layout(source, mode, VIEW, 1350.0);
            layout.levels = layout.levels.min(xr.max_layer_levels);
            layer.images = Some(
                layer
                    .create_images(&session, device, layout, source)
                    .unwrap(),
            );
            let images = layer.images.as_ref().unwrap();
            println!("{:?}: {} images", layout, images.eyes[0].views.len());
            layer.clear(device);
        }
    }
}
