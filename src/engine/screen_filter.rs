//! Prepares the screen for being shown smaller than it is.
//!
//! A 4K desktop covers about half as many pixels in the headset. Reading only the
//! nearest texels then skips parts of thin lines, different ones with every tiny
//! head movement, and text shimmers. Averaged copies in halving sizes (mipmaps)
//! prevent that. They hold linear light, as averaging gamma values is wrong.

use std::sync::Weak;

use anyhow::Context;

use super::{
    formats::InternalColorFormat,
    texture::{Bound, Texture2D},
};
use crate::frame_pacer::SlotLease;

const FORMAT: InternalColorFormat = InternalColorFormat::Bgra8UnormSrgb;
/// Enough for a screen that is 16 times larger than its image in the headset.
const MAX_LEVELS: u32 = 5;

pub struct ScreenFilter {
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    copy_pipeline: wgpu::RenderPipeline,
    halve_pipeline: wgpu::RenderPipeline,
    chain: Option<MipChain>,
}

/// The screen in halving sizes, holding linear light.
pub struct MipChain {
    size: (u32, u32),
    levels: Vec<wgpu::TextureView>,
    /// Each level as the source of the next one.
    pub level_bind_groups: Vec<wgpu::BindGroup>,
    /// For `smooth_fs_main`.
    pub all_levels: wgpu::BindGroup,
    /// The frame that was averaged last, if it can be recognized.
    content: Option<Weak<SlotLease>>,
}

impl MipChain {
    pub fn level_count(size: (u32, u32)) -> u32 {
        (size.0.min(size.1).max(1).ilog2() + 1).min(MAX_LEVELS)
    }
}

impl ScreenFilter {
    /// `layout` has a texture at binding 0 and a sampler at 1.
    pub fn new(device: &wgpu::Device, layout: wgpu::BindGroupLayout) -> anyhow::Result<Self> {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../mipmap.wgsl"));
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Mipmap Pipeline Layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let format = FORMAT.try_into()?;
        let pipeline = |entry_point| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Mipmap Pipeline"),
                layout: Some(&pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: "vs_main",
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point,
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
            })
        };
        Ok(Self {
            copy_pipeline: pipeline("copy_fs_main"),
            halve_pipeline: pipeline("halve_fs_main"),
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("Smooth Screen Sampler"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                mipmap_filter: wgpu::FilterMode::Linear,
                // For the parts of a curved screen that are seen at an angle.
                anisotropy_clamp: 4,
                ..Default::default()
            }),
            layout,
            chain: None,
        })
    }

    /// Records the averaging of `source`. The result stays valid until the next call.
    /// `frame` identifies the content. Without it, the averaging is done every time.
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn prepare(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        source: &Texture2D<Bound>,
        frame: Option<Weak<SlotLease>>,
    ) -> anyhow::Result<&MipChain> {
        let size = (source.texture.width(), source.texture.height());
        if self.chain.as_ref().map(|chain| chain.size) != Some(size) {
            self.chain = Some(self.create_chain(device, size)?);
        }
        let chain = self.chain.as_mut().context("No mipmaps created")?;
        let unchanged = matches!(
            (&chain.content, &frame),
            (Some(averaged), Some(new)) if averaged.ptr_eq(new)
        );
        if unchanged {
            return Ok(chain);
        }
        chain.content = frame;

        let sources = std::iter::once(source.bind_group()).chain(&chain.level_bind_groups);
        for (index, (target, source)) in chain.levels.iter().zip(sources).enumerate() {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Mipmap Pass"),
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
            pass.set_pipeline(if index == 0 {
                &self.copy_pipeline
            } else {
                &self.halve_pipeline
            });
            pass.set_bind_group(0, source, &[]);
            pass.draw(0..3, 0..1);
        }
        Ok(chain)
    }

    fn create_chain(&self, device: &wgpu::Device, size: (u32, u32)) -> anyhow::Result<MipChain> {
        let level_count = MipChain::level_count(size);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Screen Mipmaps"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: level_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT.try_into()?,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let bind_group = |view: &wgpu::TextureView| {
            device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("Screen Mipmap Bind Group"),
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            })
        };
        let levels: Vec<_> = (0..level_count)
            .map(|level| {
                texture.create_view(&wgpu::TextureViewDescriptor {
                    base_mip_level: level,
                    mip_level_count: Some(1),
                    ..Default::default()
                })
            })
            .collect();
        Ok(MipChain {
            size,
            level_bind_groups: levels.iter().map(bind_group).collect(),
            all_levels: bind_group(&texture.create_view(&Default::default())),
            content: None,
            levels,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::num::NonZeroU32;

    use wgpu::util::DeviceExt;

    use super::*;
    use crate::{
        config::AppConfig,
        engine::geometry::{ModelVertex, Vertex},
        loaders::StereoMode,
    };

    const IMAGE_SIZE: u32 = 250;

    /// Draws a flat screen for both eyes, like the render loop does.
    pub struct Renderer {
        pub device: wgpu::Device,
        pub queue: wgpu::Queue,
        pub filter: ScreenFilter,
        pub source: Texture2D<Bound>,
        params_layout: wgpu::BindGroupLayout,
        plain: wgpu::RenderPipeline,
        smooth: wgpu::RenderPipeline,
        sharpness: f32,
    }

    impl Renderer {
        pub fn texture_layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
            let entry = |binding, ty| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty,
                count: None,
            };
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[
                    entry(
                        0,
                        wgpu::BindingType::Texture {
                            multisampled: false,
                            view_dimension: wgpu::TextureViewDimension::D2,
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        },
                    ),
                    entry(
                        1,
                        wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    ),
                ],
            })
        }

        pub fn new(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Self {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: wgpu::Backends::VULKAN,
                ..Default::default()
            });
            let adapter = instance
                .enumerate_adapters(wgpu::Backends::VULKAN)
                .find(|adapter| adapter.features().contains(wgpu::Features::MULTIVIEW))
                .expect("no GPU with multiview");
            let (device, queue) = block_on(adapter.request_device(
                &wgpu::DeviceDescriptor {
                    features: wgpu::Features::MULTIVIEW,
                    limits: adapter.limits(),
                    label: None,
                },
                None,
            ))
            .unwrap();

            let entry = |binding, ty, visibility| wgpu::BindGroupLayoutEntry {
                binding,
                visibility,
                ty,
                count: None,
            };
            let uniform = wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            };
            let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[0, 1, 2]
                    .map(|binding| entry(binding, uniform, wgpu::ShaderStages::VERTEX_FRAGMENT)),
            });
            let layout = Self::texture_layout(&device);

            let pixels: Vec<u8> = (0..width * height)
                .flat_map(|index| {
                    let [r, g, b] = pixel(index % width, index / width);
                    [b, g, r, 255]
                })
                .collect();
            let texture = device.create_texture_with_data(
                &queue,
                &wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                &pixels,
            );
            let unbound = Texture2D::<Bound>::from_wgpu(&device, texture, None);
            let source = Texture2D::<Bound> {
                bind_group: Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: None,
                    layout: &layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(&unbound.view),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::Sampler(&unbound.sampler),
                        },
                    ],
                })),
                texture: unbound.texture,
                view: unbound.view,
                sampler: unbound.sampler,
                state: std::marker::PhantomData,
            };

            let shader = device.create_shader_module(wgpu::include_wgsl!("../shader.wgsl"));
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&layout, &params_layout],
                push_constant_ranges: &[],
            });
            let pipeline = |entry_point| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: "vs_main",
                        buffers: &[ModelVertex::desc()],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point,
                        targets: &[Some(wgpu::TextureFormat::Rgba8Unorm.into())],
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: NonZeroU32::new(2),
                })
            };
            Self {
                plain: pipeline("fs_main"),
                smooth: pipeline("smooth_fs_main"),
                filter: ScreenFilter::new(&device, Self::texture_layout(&device)).unwrap(),
                source,
                params_layout,
                sharpness: 0.0,
                device,
                queue,
            }
        }

        /// Both eyes one after the other. `shift` moves the screen by image pixels.
        fn draw(&mut self, smooth: bool, mode: StereoMode, shift: f32) -> Vec<[u8; 4]> {
            let device = &self.device;
            let buffer = |contents: &[u8], usage| {
                device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: None,
                    contents,
                    usage,
                })
            };
            let x = shift * 2.0 / IMAGE_SIZE as f32;
            let identity = |x: f32| -> [f32; 16] {
                [
                    1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., x, 0., 0., 1.,
                ]
            };
            let config = AppConfig {
                x_curvature: 0.0,
                y_curvature: 0.0,
                swap_eyes: false,
                ..Default::default()
            };
            let uniforms = [
                buffer(
                    bytemuck::cast_slice(&[identity(x), identity(x)]),
                    wgpu::BufferUsages::UNIFORM,
                ),
                buffer(
                    bytemuck::cast_slice(&[config.uniform(1.0, 1, 1, &mode, self.sharpness)]),
                    wgpu::BufferUsages::UNIFORM,
                ),
                buffer(
                    bytemuck::cast_slice(&identity(0.0)),
                    wgpu::BufferUsages::UNIFORM,
                ),
            ];
            let params = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.params_layout,
                entries: &[0, 1, 2].map(|index| wgpu::BindGroupEntry {
                    binding: index as u32,
                    resource: uniforms[index].as_entire_binding(),
                }),
            });
            // x, y, z, u, v
            let vertices: [[f32; 5]; 6] = [
                [-1., -1., 0., 0., 1.],
                [1., -1., 0., 1., 1.],
                [-1., 1., 0., 0., 0.],
                [-1., 1., 0., 0., 0.],
                [1., -1., 0., 1., 1.],
                [1., 1., 0., 1., 0.],
            ];
            let vertices = buffer(bytemuck::cast_slice(&vertices), wgpu::BufferUsages::VERTEX);
            let size = wgpu::Extent3d {
                width: IMAGE_SIZE,
                height: IMAGE_SIZE,
                depth_or_array_layers: 2,
            };
            let target = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = target.create_view(&Default::default());
            let bytes_per_row = 1024;
            let result = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(bytes_per_row * IMAGE_SIZE * 2),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });

            let mut encoder = device.create_command_encoder(&Default::default());
            let (pipeline, texture) = if smooth {
                (
                    &self.smooth,
                    &self
                        .filter
                        .prepare(device, &mut encoder, &self.source, None)
                        .unwrap()
                        .all_levels,
                )
            } else {
                (&self.plain, self.source.bind_group())
            };
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: None,
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        resolve_target: None,
                        ops: Default::default(),
                    })],
                    depth_stencil_attachment: None,
                    ..Default::default()
                });
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, texture, &[]);
                pass.set_bind_group(1, &params, &[]);
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.draw(0..6, 0..1);
            }
            encoder.copy_texture_to_buffer(
                target.as_image_copy(),
                wgpu::ImageCopyBuffer {
                    buffer: &result,
                    layout: wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(IMAGE_SIZE),
                    },
                },
                size,
            );
            self.queue.submit([encoder.finish()]);
            result
                .slice(..)
                .map_async(wgpu::MapMode::Read, |result| result.unwrap());
            device.poll(wgpu::Maintain::Wait);
            let mapped = result.slice(..).get_mapped_range();
            mapped
                .chunks_exact(bytes_per_row as usize)
                .flat_map(|row| {
                    bytemuck::cast_slice::<u8, [u8; 4]>(&row[..IMAGE_SIZE as usize * 4])
                })
                .copied()
                .collect()
        }
    }

    fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::sync::Arc::new(Unpark(std::thread::current())).into();
        let mut context = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
            std::thread::park();
        }
    }

    #[test]
    fn fine_lines_stay_calm_when_the_head_moves() {
        // One pixel wide lines, shown at a bit less than half their size.
        let mut renderer = Renderer::new(512, 512, |x, _| [if x % 4 == 0 { 0 } else { 255 }; 3]);
        // Largest change of any pixel in the middle row over tiny movements.
        let mut flicker = |smooth| {
            let rows: Vec<_> = (0..8)
                .map(|step| {
                    let image = renderer.draw(smooth, StereoMode::Mono, step as f32 / 8.0);
                    let start = (IMAGE_SIZE / 2 * IMAGE_SIZE) as usize;
                    image[start + 10..start + IMAGE_SIZE as usize - 10].to_vec()
                })
                .collect();
            let changes: Vec<u32> = (0..rows[0].len())
                .map(|x| {
                    let values = rows.iter().map(|row| u32::from(row[x][0]));
                    values.clone().max().unwrap() - values.min().unwrap()
                })
                .collect();
            changes.iter().sum::<u32>() / changes.len() as u32
        };
        let (plain, smooth) = (flicker(false), flicker(true));
        println!("average change of a pixel: plain {plain}, smooth {smooth}");
        assert!(smooth * 2 < plain, "plain {plain}, smooth {smooth}");
    }

    #[test]
    fn smooth_filter_keeps_brightness_and_separates_the_eyes() {
        // Left half red, right half grey.
        let mut renderer = Renderer::new(2048, 1024, |x, _| {
            if x < 1024 {
                [200, 0, 0]
            } else {
                [100, 100, 100]
            }
        });
        let image = renderer.draw(true, StereoMode::FullSbs, 0.0);
        let (left, right) = image.split_at(image.len() / 2);
        let near = |pixel: &[u8; 4], expected: [u8; 3]| {
            (0..3).all(|channel| pixel[channel].abs_diff(expected[channel]) <= 1)
        };
        assert!(left.iter().all(|pixel| near(pixel, [200, 0, 0])));
        assert!(right.iter().all(|pixel| near(pixel, [100, 100, 100])));
    }

    #[test]
    fn sharpening_emphasizes_details_only() {
        // Lines on the left, one color on the right.
        let mut renderer = Renderer::new(1000, 1000, |x, _| {
            let bright = x < 500 && x % 16 < 8;
            [if bright { 160 } else { 120 }; 3]
        });
        let mut row = |sharpness| {
            renderer.sharpness = sharpness;
            let start = (IMAGE_SIZE / 2 * IMAGE_SIZE) as usize;
            renderer.draw(true, StereoMode::Mono, 0.0)[start..start + IMAGE_SIZE as usize].to_vec()
        };
        let contrast = |row: &[[u8; 4]]| {
            let lines = row[20..100].iter().map(|pixel| pixel[0]);
            lines.clone().max().unwrap() - lines.min().unwrap()
        };
        let (soft, sharp) = (row(0.0), row(0.5));
        assert!(contrast(&sharp) > contrast(&soft) + 5);
        assert!(sharp[200][0].abs_diff(120) <= 1);
    }

    /// `cargo test --release -- --ignored --nocapture cost`
    #[test]
    #[ignore]
    fn cost_of_the_smooth_filter() {
        for (width, height) in [(3840, 2160), (7680, 2160)] {
            let mut renderer = Renderer::new(width, height, |x, y| [(x ^ y) as u8; 3]);
            let mut run = |passes: u32| {
                let start = std::time::Instant::now();
                let mut encoder = renderer.device.create_command_encoder(&Default::default());
                for _ in 0..passes {
                    renderer
                        .filter
                        .prepare(&renderer.device, &mut encoder, &renderer.source, None)
                        .unwrap();
                }
                renderer.queue.submit([encoder.finish()]);
                renderer.device.poll(wgpu::Maintain::Wait);
                start.elapsed()
            };
            run(200);
            println!("{width}x{height}: {:?} per frame", run(1000) / 1000);
        }
    }
}
