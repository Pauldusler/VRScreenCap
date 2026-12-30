//! Shows the settings panel and its mouse pointer as layers in front of everything.
//!
//! The pointer is a layer of its own: moving it only changes its pose, so it follows
//! the mouse without anything being drawn.

use std::time::{Duration, Instant};

use anyhow::Context;
use cgmath::{InnerSpace, Quaternion, Rad, Rotation3, Vector3};
use wgpu::util::DeviceExt;

use crate::overlay::{Area, Overlay, PANEL_PIXELS, PANEL_SIZE};

use super::{
    screen_layer::{create_layer_images, XrLayer, FORMAT},
    WgpuContext,
};

/// Meters.
const DISTANCE: f32 = 2.0;
const PANEL_WIDTH: f32 = 1.6;
const METERS_PER_UNIT: f32 = PANEL_WIDTH / PANEL_SIZE.0;

const POINTER_PIXELS: u32 = 64;
/// Size of the pointer's image in panel units.
const POINTER_SIZE: f32 = 32.0;
/// Where in its image the pointer points, in pixels.
const POINTER_TIP: (f32, f32) = (6.0, 6.0);

/// One entry point for each mipmap level. The panel has more pixels than the headset
/// can show, without mipmaps its text would shimmer.
const LEVELS: [&str; 3] = ["full_fs_main", "half_fs_main", "quarter_fs_main"];

/// Nobody can see the overlay, for example because the headset is not worn. The mouse
/// must not stay caught.
const UNSEEN_LIMIT: Duration = Duration::from_secs(2);

/// An image in memory on its way to the levels of a layer.
struct Painter {
    pipelines: Vec<wgpu::RenderPipeline>,
    layout: wgpu::BindGroupLayout,
}

impl Painter {
    fn new(device: &wgpu::Device) -> anyhow::Result<Self> {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../overlay.wgsl"));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("Overlay Texture Layout"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Overlay Pipeline Layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let format: wgpu::TextureFormat = FORMAT.try_into()?;
        let pipelines = LEVELS
            .iter()
            .map(|entry_point| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some("Overlay Pipeline"),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: "vs_main",
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point,
                        targets: &[Some(format.into())],
                    }),
                    primitive: wgpu::PrimitiveState::default(),
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                })
            })
            .collect();
        Ok(Self { pipelines, layout })
    }

    /// Filled with `pixels`, which can be replaced later.
    fn create_source(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        (width, height): (u32, u32),
        pixels: &[[u8; 4]],
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let texture = device.create_texture_with_data(
            queue,
            &wgpu::TextureDescriptor {
                label: Some("Overlay Source"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                // Not sRGB: the shader has to undo the multiplication first.
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
            bytemuck::cast_slice(pixels),
        );
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("Overlay Source"),
            layout: &self.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &texture.create_view(&Default::default()),
                ),
            }],
        });
        (texture, bind_group)
    }

    fn paint(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        source: &wgpu::BindGroup,
        levels: &[wgpu::TextureView],
    ) {
        for (pipeline, level) in self.pipelines.iter().zip(levels) {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Overlay Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: level,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                ..Default::default()
            });
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, source, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

/// Replaces a part of the panel's texture.
fn upload(queue: &wgpu::Queue, texture: &wgpu::Texture, pixels: &[[u8; 4]], area: Area) {
    let first = (area.y * PANEL_PIXELS.0 + area.x) as usize;
    queue.write_texture(
        wgpu::ImageCopyTexture {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d {
                x: area.x,
                y: area.y,
                z: 0,
            },
            aspect: wgpu::TextureAspect::All,
        },
        bytemuck::cast_slice(&pixels[first..]),
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(PANEL_PIXELS.0 * 4),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: area.width,
            height: area.height,
            depth_or_array_layers: 1,
        },
    );
}

/// The images of one layer.
struct Images {
    source: wgpu::Texture,
    source_bind_group: wgpu::BindGroup,
    /// Per swapchain image one view for each level.
    views: Vec<Vec<wgpu::TextureView>>,
    acquired: bool,
    // After the views, which refer to its images.
    swapchain: openxr::Swapchain<openxr::Vulkan>,
    size: (u32, u32),
}

impl Images {
    fn new(
        painter: &Painter,
        session: &openxr::Session<openxr::Vulkan>,
        context: &WgpuContext,
        size: (u32, u32),
        max_levels: u32,
        pixels: &[[u8; 4]],
    ) -> anyhow::Result<Self> {
        let (source, source_bind_group) =
            painter.create_source(&context.device, &context.queue, size, pixels);
        let levels = (LEVELS.len() as u32).min(max_levels);
        let (swapchain, views) = create_layer_images(session, &context.device, size, levels)?;
        Ok(Self {
            source,
            source_bind_group,
            views,
            acquired: false,
            swapchain,
            size,
        })
    }

    fn paint(
        &mut self,
        painter: &Painter,
        encoder: &mut wgpu::CommandEncoder,
    ) -> anyhow::Result<()> {
        let index = self.swapchain.acquire_image()? as usize;
        self.acquired = true;
        self.swapchain.wait_image(openxr::Duration::INFINITE)?;
        let views = self.views.get(index).context("Unknown overlay image")?;
        painter.paint(encoder, &self.source_bind_group, views);
        Ok(())
    }

    fn release(&mut self) -> anyhow::Result<()> {
        if std::mem::take(&mut self.acquired) {
            self.swapchain.release_image()?;
        }
        Ok(())
    }

    fn layer<'a>(
        &'a self,
        space: &'a openxr::Space,
        pose: openxr::Posef,
        size: (f32, f32),
    ) -> XrLayer<'a> {
        XrLayer::Quad(
            openxr::CompositionLayerQuad::new()
                .layer_flags(openxr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                .space(space)
                .eye_visibility(openxr::EyeVisibility::BOTH)
                .sub_image(
                    openxr::SwapchainSubImage::new()
                        .swapchain(&self.swapchain)
                        .image_array_index(0)
                        .image_rect(openxr::Rect2Di {
                            offset: openxr::Offset2Di { x: 0, y: 0 },
                            extent: openxr::Extent2Di {
                                width: self.size.0 as i32,
                                height: self.size.1 as i32,
                            },
                        }),
                )
                .pose(pose)
                .size(openxr::Extent2Df {
                    width: size.0,
                    height: size.1,
                }),
        )
    }
}

/// Where the panel hangs in the room: around the head and facing it.
#[derive(Clone, Copy, Debug)]
struct Placement {
    head: Vector3<f32>,
    yaw: Rad<f32>,
    pitch: Rad<f32>,
    center: Vector3<f32>,
    orientation: Quaternion<f32>,
}

impl Placement {
    /// The user cannot move the panel higher or lower. Directly above the head there
    /// is no left and right.
    const STEEPEST: f32 = 1.3;

    /// In front of the eyes and facing them, but level even if the head is tilted.
    fn new(head: Vector3<f32>, gaze: Quaternion<f32>) -> Self {
        let forward = (gaze * Vector3::new(0.0, 0.0, -1.0)).normalize();
        let yaw = Rad((-forward.x).atan2(-forward.z));
        let pitch = Rad(forward.y.clamp(-1.0, 1.0).asin());
        Self::at(head, yaw, pitch)
    }

    fn at(head: Vector3<f32>, yaw: Rad<f32>, pitch: Rad<f32>) -> Self {
        let orientation = Quaternion::from_angle_y(yaw) * Quaternion::from_angle_x(pitch);
        Self {
            head,
            yaw,
            pitch,
            center: head + orientation * Vector3::new(0.0, 0.0, -DISTANCE),
            orientation,
        }
    }

    /// Moves it around the head, by panel units to the right and down.
    fn moved(self, (x, y): (f32, f32)) -> Self {
        let angle = |units: f32| units * METERS_PER_UNIT / DISTANCE;
        // The user may have looked up even further.
        let steepest = Self::STEEPEST.max(self.pitch.0.abs());
        let pitch = (self.pitch.0 - angle(y)).clamp(-steepest, steepest);
        // The circles around the head get smaller towards the top.
        let circle = pitch.cos().max(Self::STEEPEST.cos());
        let yaw = self.yaw.0 - angle(x) / circle;
        Self::at(self.head, Rad(yaw), Rad(pitch))
    }

    /// Pose of something centered at a position in panel units.
    fn pose_at(&self, (x, y): (f32, f32)) -> openxr::Posef {
        let offset = Vector3::new(x - PANEL_SIZE.0 / 2.0, PANEL_SIZE.1 / 2.0 - y, 0.0);
        let position = self.center + self.orientation * (offset * METERS_PER_UNIT);
        openxr::Posef {
            orientation: openxr::Quaternionf {
                x: self.orientation.v.x,
                y: self.orientation.v.y,
                z: self.orientation.v.z,
                w: self.orientation.s,
            },
            position: openxr::Vector3f {
                x: position.x,
                y: position.y,
                z: position.z,
            },
        }
    }
}

/// Center of the pointer's image if it points at `position`.
fn pointer_center(position: (f32, f32)) -> (f32, f32) {
    let offset = |tip: f32| POINTER_SIZE * (0.5 - tip / POINTER_PIXELS as f32);
    (
        position.0 + offset(POINTER_TIP.0),
        position.1 + offset(POINTER_TIP.1),
    )
}

/// The images that exist as long as the session.
struct Layers {
    painter: Painter,
    panel: Images,
    pointer: Images,
    pointer_painted: bool,
}

/// Shows the overlay while it is open.
pub struct OverlayLayer<'a> {
    overlay: &'a Overlay,
    layers: Option<Layers>,
    /// Since the overlay was opened.
    placement: Option<Placement>,
    /// Does not work, wait until it is closed.
    rejected: bool,
    unseen_since: Option<Instant>,
    was_open: bool,
}

impl<'a> OverlayLayer<'a> {
    pub fn new(
        overlay: &'a Overlay,
        session: &openxr::Session<openxr::Vulkan>,
        context: &WgpuContext,
        max_levels: u32,
    ) -> Self {
        let create = || -> anyhow::Result<Layers> {
            let painter = Painter::new(&context.device)?;
            let empty = vec![[0; 4]; (PANEL_PIXELS.0 * PANEL_PIXELS.1) as usize];
            let panel = Images::new(&painter, session, context, PANEL_PIXELS, max_levels, &empty)?;
            let pointer = Images::new(
                &painter,
                session,
                context,
                (POINTER_PIXELS, POINTER_PIXELS),
                max_levels,
                &draw_pointer(),
            )?;
            Ok(Layers {
                painter,
                panel,
                pointer,
                pointer_painted: false,
            })
        };
        let layers = match create() {
            Ok(layers) => {
                log::info!("The overlay is ready to be shown");
                Some(layers)
            }
            Err(err) => {
                log::error!("The overlay cannot be shown: {err:#}");
                None
            }
        };
        Self {
            overlay,
            layers,
            placement: None,
            rejected: false,
            unseen_since: None,
            was_open: false,
        }
    }

    /// To be called in every round of the render loop, whether it draws or not.
    pub fn update(&mut self) {
        let open = self.overlay.is_open();
        if open && !self.was_open {
            // The user may look elsewhere than when the hint appeared.
            self.placement = None;
        }
        self.was_open = open;
        if !open {
            if !self.overlay.shows_hint() {
                self.placement = None;
                self.rejected = false;
            }
            self.unseen_since = None;
            return;
        }
        let since = *self.unseen_since.get_or_insert_with(Instant::now);
        if since.elapsed() > UNSEEN_LIMIT {
            log::warn!("Closing the overlay, it cannot be seen");
            self.reject();
        }
    }

    /// Closes the overlay, which takes a moment, and stops showing it at once.
    pub fn reject(&mut self) {
        self.rejected = true;
        self.unseen_since = None;
        self.overlay.hide_hint();
        self.overlay.close();
    }

    /// The spaces have changed, look for a new place.
    pub fn place_again(&mut self) {
        self.placement = None;
    }

    /// Records the drawing if something changed. `head` locates the head in the space
    /// that is later passed to `layers`. Returns whether the overlay is shown; `release`
    /// has to follow once the commands are submitted.
    pub fn draw(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        head: impl FnOnce() -> openxr::Result<openxr::SpaceLocation>,
    ) -> bool {
        if self.rejected || !(self.overlay.is_open() || self.overlay.shows_hint()) {
            return false;
        }
        match self.try_draw(queue, encoder, head) {
            Ok(shown) => shown,
            Err(err) => {
                log::error!("Cannot show the overlay: {err:#}");
                self.reject();
                false
            }
        }
    }

    fn try_draw(
        &mut self,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        head: impl FnOnce() -> openxr::Result<openxr::SpaceLocation>,
    ) -> anyhow::Result<bool> {
        let layers = self.layers.as_mut().context("There are no images")?;
        if self.placement.is_none() {
            let head = head()?;
            let needed = openxr::SpaceLocationFlags::POSITION_VALID
                | openxr::SpaceLocationFlags::ORIENTATION_VALID;
            if !head.location_flags.contains(needed) {
                return Ok(false);
            }
            let (position, gaze) = (head.pose.position, head.pose.orientation);
            self.placement = Some(Placement::new(
                Vector3::new(position.x, position.y, position.z),
                Quaternion::new(gaze.w, gaze.x, gaze.y, gaze.z),
            ));
        }
        let movement = self.overlay.take_movement();
        if movement != (0.0, 0.0) {
            self.placement = self.placement.map(|placement| placement.moved(movement));
        }
        let source = &layers.panel.source;
        if self
            .overlay
            .take_changes(|pixels, area| upload(queue, source, pixels, area))
        {
            layers.panel.paint(&layers.painter, encoder)?;
        }
        if !layers.pointer_painted {
            layers.pointer.paint(&layers.painter, encoder)?;
            layers.pointer_painted = true;
        }
        Ok(true)
    }

    /// Hands the images that were drawn last to the runtime.
    pub fn release(&mut self) {
        let released = self.layers.as_mut().map_or(Ok(()), |layers| {
            layers.panel.release().and(layers.pointer.release())
        });
        if let Err(err) = released {
            log::error!("Cannot show the overlay: {err:#}");
            self.reject();
        }
    }

    /// The panel and the pointer in front of it.
    pub fn layers<'s>(&'s self, space: &'s openxr::Space) -> Vec<XrLayer<'s>> {
        let (Some(layers), Some(placement), false) = (&self.layers, &self.placement, self.rejected)
        else {
            return vec![];
        };
        let size = |units: f32| units * METERS_PER_UNIT;
        let middle = (PANEL_SIZE.0 / 2.0, PANEL_SIZE.1 / 2.0);
        let panel = layers.panel.layer(
            space,
            placement.pose_at(middle),
            (size(PANEL_SIZE.0), size(PANEL_SIZE.1)),
        );
        let pointer = self.overlay.pointer().map(|position| {
            layers.pointer.layer(
                space,
                placement.pose_at(pointer_center(position)),
                (size(POINTER_SIZE), size(POINTER_SIZE)),
            )
        });
        std::iter::once(panel).chain(pointer).collect()
    }

    /// The runtime accepted the frame with the overlay.
    pub fn shown(&mut self) {
        self.unseen_since = None;
    }

    /// Frees the images. The runtime destroys them, so wgpu has to let go first.
    pub fn clear(&mut self, device: &wgpu::Device) {
        if let Some(layers) = self.layers.take() {
            let swapchains = [layers.panel, layers.pointer].map(|images| images.swapchain);
            device.poll(wgpu::Maintain::Wait);
            drop(swapchains);
        }
    }
}

/// A white arrow with a dark edge, multiplied with alpha.
fn draw_pointer() -> Vec<[u8; 4]> {
    const EDGE: f32 = 3.5;
    // Clockwise around the arrow, starting at the tip.
    let (x, y) = POINTER_TIP;
    let corners = [
        (0.0, 0.0),
        (34.0, 34.0),
        (19.5, 34.0),
        (27.5, 50.0),
        (20.0, 53.5),
        (12.0, 37.5),
        (0.0, 48.0),
    ]
    .map(|corner| (corner.0 + x, corner.1 + y));

    // Distance to the outline, negative on the inside.
    let distance = |x: f32, y: f32| {
        let (mut nearest, mut inside) = (f32::MAX, false);
        for (index, &(ax, ay)) in corners.iter().enumerate() {
            let (bx, by) = corners[(index + 1) % corners.len()];
            let (dx, dy) = (bx - ax, by - ay);
            let along = ((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy);
            let along = along.clamp(0.0, 1.0);
            nearest = nearest.min((x - ax - along * dx).hypot(y - ay - along * dy));
            if (ay > y) != (by > y) && x < ax + (y - ay) / dy * dx {
                inside = !inside;
            }
        }
        if inside {
            -nearest
        } else {
            nearest
        }
    };
    (0..POINTER_PIXELS * POINTER_PIXELS)
        .map(|index| {
            let (x, y) = (index % POINTER_PIXELS, index / POINTER_PIXELS);
            let distance = distance(x as f32 + 0.5, y as f32 + 0.5);
            let white = (0.5 - distance).clamp(0.0, 1.0);
            let alpha = (0.5 + EDGE - distance).clamp(0.0, 1.0);
            let color = ((white * 0.94 + 0.06) * alpha * 255.0).round() as u8;
            [color, color, color, (alpha * 255.0).round() as u8]
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::screen_filter::tests::Renderer;

    fn close(a: openxr::Vector3f, b: [f32; 3]) -> bool {
        (a.x - b[0]).abs() < 0.001 && (a.y - b[1]).abs() < 0.001 && (a.z - b[2]).abs() < 0.001
    }

    #[test]
    fn panel_hangs_where_the_user_looks() {
        let head = Vector3::new(1.0, 1.5, 0.0);
        let ahead = Placement::new(head, Quaternion::new(1.0, 0.0, 0.0, 0.0));
        let top_left = ahead.pose_at((0.0, 0.0)).position;
        assert!(close(top_left, [0.2, 1.5 + 1.6 * 280.0 / 720.0, -2.0]));

        // To the left, up, and with a tilted head.
        let (yaw, pitch) = (Rad(0.9f32), Rad(0.4f32));
        let gaze = Quaternion::from_angle_y(yaw)
            * Quaternion::from_angle_x(pitch)
            * Quaternion::from_angle_z(Rad(0.7));
        let placed = Placement::new(head, gaze);
        let center = placed.pose_at((360.0, 280.0)).position;
        assert!(close(
            center,
            [
                1.0 - 2.0 * pitch.0.cos() * yaw.0.sin(),
                1.5 + 2.0 * pitch.0.sin(),
                -2.0 * pitch.0.cos() * yaw.0.cos(),
            ]
        ));
        // Faces the head and is level.
        let front = placed.orientation * Vector3::new(0.0, 0.0, 1.0);
        assert!((placed.center + front * DISTANCE - head).magnitude() < 0.001);
        assert!((placed.orientation * Vector3::new(1.0, 0.0, 0.0)).y.abs() < 0.001);
    }

    #[test]
    fn moved_panel_follows_the_mouse_and_faces_the_user() {
        let head = Vector3::new(1.0, 1.5, 0.0);
        let faces_head = |placed: &Placement| {
            let front = placed.orientation * Vector3::new(0.0, 0.0, 1.0);
            assert!((placed.center + front * DISTANCE - head).magnitude() < 0.001);
            assert!((placed.orientation * Vector3::new(1.0, 0.0, 0.0)).y.abs() < 0.001);
        };
        for pitch in [0.0, 0.8] {
            let gaze = Quaternion::from_angle_y(Rad(0.5)) * Quaternion::from_angle_x(Rad(pitch));
            let start = Placement::new(head, gaze);
            for (movement, x, y) in [((9.0, 0.0), 0.02, 0.0), ((0.0, 9.0), 0.0, -0.02)] {
                let moved = start.moved(movement);
                faces_head(&moved);
                // As far as the pointer would have moved on the panel.
                let way = start.orientation.conjugate() * (moved.center - start.center);
                assert!((way.x - x).abs() < 0.0005, "{way:?}");
                assert!((way.y - y).abs() < 0.0005, "{way:?}");
            }
        }

        // Never over the top, and back at once.
        let ahead = Placement::new(head, Quaternion::new(1.0, 0.0, 0.0, 0.0));
        let top = ahead.moved((0.0, -100_000.0));
        faces_head(&top);
        assert_eq!(top.pitch.0, Placement::STEEPEST);
        assert!(top.moved((0.0, 90.0)).pitch.0 < top.pitch.0 - 0.09);
    }

    #[test]
    fn pointer_points_at_its_position() {
        let image = draw_pointer();
        let alpha = |x: u32, y: u32| image[(y * POINTER_PIXELS + x) as usize][3];
        assert_eq!(
            alpha(POINTER_TIP.0 as u32 + 1, POINTER_TIP.1 as u32 + 3),
            255
        );
        // The edge has to fit in.
        for i in 0..POINTER_PIXELS {
            let last = POINTER_PIXELS - 1;
            assert!([(i, 0), (0, i), (i, last), (last, i)]
                .iter()
                .all(|&(x, y)| alpha(x, y) == 0));
        }
        assert!(image.iter().all(|pixel| pixel[0] <= pixel[3]));
        // The tip is 6 of 64 pixels into the image, the center 32.
        assert_eq!(pointer_center((100.0, 50.0)), (113.0, 63.0));

        let picture = image::RgbaImage::from_fn(POINTER_PIXELS, POINTER_PIXELS, |x, y| {
            let [color, _, _, alpha] = image[(y * POINTER_PIXELS + x) as usize];
            let mixed = color + (f32::from(255 - alpha) * 0.35) as u8;
            image::Rgba([mixed, mixed, mixed, 255])
        });
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/target/overlay-pointer.png");
        picture.save(path).unwrap();
    }

    /// Paints like the layer does and returns a level as RGBA.
    fn paint(renderer: &Renderer, pixels: &[[u8; 4]], level: u32) -> Vec<[u8; 4]> {
        let (device, queue) = (&renderer.device, &renderer.queue);
        let painter = Painter::new(device).unwrap();
        let empty = vec![[0; 4]; pixels.len()];
        let (source, bind_group) = painter.create_source(device, queue, PANEL_PIXELS, &empty);
        // In two parts, the way changes arrive.
        let left = Area {
            width: 600,
            ..Area::PANEL
        };
        let right = Area {
            x: 600,
            width: PANEL_PIXELS.0 - 600,
            ..Area::PANEL
        };
        upload(queue, &source, pixels, left);
        upload(queue, &source, pixels, right);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: source.size(),
            mip_level_count: LEVELS.len() as u32,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: FORMAT.try_into().unwrap(),
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let views = crate::engine::screen_layer::create_views(&texture, LEVELS.len() as u32);
        let (width, height) = (PANEL_PIXELS.0 >> level, PANEL_PIXELS.1 >> level);
        let bytes_per_row = (width * 4).div_ceil(256) * 256;
        let result = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(bytes_per_row * height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        painter.paint(&mut encoder, &bind_group, &views);
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                mip_level: level,
                ..texture.as_image_copy()
            },
            wgpu::ImageCopyBuffer {
                buffer: &result,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        result
            .slice(..)
            .map_async(wgpu::MapMode::Read, |result| result.unwrap());
        device.poll(wgpu::Maintain::Wait);
        let mapped = result.slice(..).get_mapped_range();
        mapped
            .chunks_exact(bytes_per_row as usize)
            .flat_map(|row| bytemuck::cast_slice::<u8, [u8; 4]>(&row[..width as usize * 4]))
            .map(|&[b, g, r, a]| [r, g, b, a])
            .collect()
    }

    #[test]
    fn alpha_is_converted_for_linear_blending() {
        let renderer = Renderer::new(16, 16, |_, _| [0; 3]);
        // Opaque, half transparent white, and nothing, changing every pixel or column.
        let pixels: Vec<[u8; 4]> = (0..PANEL_PIXELS.0 * PANEL_PIXELS.1)
            .map(
                |index| match (index % PANEL_PIXELS.0, index / PANEL_PIXELS.0) {
                    (x, 0..=99) => [x as u8, 100, 20, 255],
                    (_, 100..=199) => [128, 128, 128, 128],
                    (_, 200..=299) => [0; 4],
                    (x, _) => [if x % 2 == 0 { 255 } else { 0 }; 4],
                },
            )
            .collect();
        let near = |actual: [u8; 4], expected: [u8; 4]| {
            (0..4).all(|channel| actual[channel].abs_diff(expected[channel]) <= 1)
        };
        let full = paint(&renderer, &pixels, 0);
        let at = |x: u32, y: u32| full[(y * PANEL_PIXELS.0 + x) as usize];
        for x in 0..PANEL_PIXELS.0 {
            assert!(near(at(x, 50), [x as u8, 100, 20, 255]), "{x}");
        }
        // Half of the light, which is 188 and not 128 as a gamma value.
        assert!(
            near(at(700, 150), [188, 188, 188, 128]),
            "{:?}",
            at(700, 150)
        );
        assert_eq!(at(700, 250), [0; 4]);

        // A pixel of each smaller level covers as many light as dark pixels.
        for level in [1, 2] {
            let small = paint(&renderer, &pixels, level);
            let index = (400 >> level) * (PANEL_PIXELS.0 >> level) + 101;
            let pixel = small[index as usize];
            assert!(near(pixel, [188, 188, 188, 128]), "{level}: {pixel:?}");
        }
    }

    /// `cargo test --release -- --ignored --nocapture overlay_upload`
    #[test]
    #[ignore]
    fn cost_of_an_overlay_upload() {
        let renderer = Renderer::new(16, 16, |_, _| [0; 3]);
        let painter = Painter::new(&renderer.device).unwrap();
        let pixels = vec![[7; 4]; (PANEL_PIXELS.0 * PANEL_PIXELS.1) as usize];
        let (source, _) =
            painter.create_source(&renderer.device, &renderer.queue, PANEL_PIXELS, &pixels);
        let slider = Area {
            x: 60,
            y: 300,
            width: 1320,
            height: 130,
        };
        for (what, area) in [("everything", Area::PANEL), ("a slider", slider)] {
            let mut times: Vec<_> = (0..50)
                .map(|_| {
                    let start = Instant::now();
                    upload(&renderer.queue, &source, &pixels, area);
                    let time = start.elapsed();
                    renderer.queue.submit([]);
                    renderer.device.poll(wgpu::Maintain::Wait);
                    time
                })
                .collect();
            times.sort();
            println!("{what}: median {:?}, longest {:?}", times[25], times[49]);
        }
    }
}
