#[cfg(target_os = "windows")]
use ::windows::Wdk::Graphics::Direct3D::{
    D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
    D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME,
};
#[cfg(target_os = "windows")]
use ::windows::Win32::{
    Foundation::GetLastError,
    Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES,
        SE_INC_BASE_PRIORITY_NAME, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
        TOKEN_QUERY,
    },
    System::Threading::{GetCurrentProcess, SetPriorityClass, HIGH_PRIORITY_CLASS},
    System::Threading::{
        GetCurrentThread, OpenProcessToken, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    },
};
use anyhow::Context;

use clap::Parser;
use config::{AppConfig, ScreenSettings, TemporalBlurParams};
#[cfg(target_os = "windows")]
use engine::overlay_layer::OverlayLayer;
use engine::{
    camera::{Camera, CameraUniform},
    geometry::{ModelVertex, Vertex},
    input::InputContext,
    screen::Screen,
    screen_filter::ScreenFilter,
    screen_layer::{LayerContent, LayerShape, ScreenLayer, XrLayer},
    space::AppSpace,
    swapchain::Swapchain,
    texture::{Bound, RoundRobinTextureBuffer, Texture2D, Unbound},
    vr::{enable_xr_runtime, OpenXRContext, SWAPCHAIN_COLOR_FORMAT, VIEW_COUNT, VIEW_TYPE},
    WgpuContext, WgpuLoader,
};
use frame_pacer::{Brake, FrameFeed};
use language::Language;
use loaders::{blank_loader::BlankLoader, CaptureSource, Loader, StereoMode};
use log::error;
use settings::Settings;
use utils::commands::AppState;

use std::{
    iter,
    num::NonZeroU32,
    sync::{Arc, Mutex},
};
use thread_priority::*;
use wgpu::{util::DeviceExt, BindGroupLayout};

use crate::{
    config::ConfigContext,
    utils::commands::{AppCommands, AppContext, RecenterRequest, ToggleSetting},
};

mod config;
mod conversions;
mod engine;
mod frame_pacer;
mod language;
mod loaders;
#[cfg(target_os = "windows")]
mod overlay;
mod settings;
mod utils;

#[macro_use]
mod macros;

/// A `CaptureSource` whose slots are ready to be drawn.
struct BoundCapture {
    feed: Arc<FrameFeed>,
    slots: Vec<Texture2D<Bound>>,
}

impl BoundCapture {
    fn new(source: CaptureSource, context: &WgpuContext, layout: &BindGroupLayout) -> Self {
        Self {
            feed: source.feed,
            slots: source
                .slots
                .into_iter()
                .map(|slot| slot.bind_to_context(context, layout))
                .collect(),
        }
    }
}

/// Without changes for this long, the screen layer gets images of the right size.
const SETTLE_TIME: std::time::Duration = std::time::Duration::from_millis(300);

const AMBIENT_BLUR_BASE_RES: u32 = 16;
const AMBIENT_BLUR_TEMPORAL_SAMPLES: u32 = 16;
#[cfg(feature = "dhat-heap")]
#[global_allocator]
static ALLOC: dhat::Alloc = dhat::Alloc;

pub fn launch() {
    #[cfg(not(target_os = "android"))]
    if let Err(err) = utils::logging::setup_logging() {
        log::error!("Failed to setup logging: {}", err);
    }

    let app_state = Arc::new(Mutex::new(AppState::default()));
    #[cfg(target_os = "windows")]
    {
        // Ends the program if the arguments are wrong, before anything happens to a
        // running instance.
        let config = AppConfig::parse();
        // First, because another instance may be starting as well.
        if let Err(err) = utils::close_window::open(&app_state) {
            log::warn!("Other programs cannot close VRScreenCap gracefully: {err:#}");
        }
        if let Some(process) = config.wait_for_process {
            utils::elevation::wait_for_process(process);
        }
        if !utils::single_instance::claim(&app_state) {
            return;
        }
    }

    try_elevate_priority();

    #[cfg(feature = "dhat-heap")]
    let _profiler = dhat::Profiler::new_heap();

    #[cfg(feature = "profiling")]
    tracy_client::Client::start();

    #[cfg(feature = "profiling")]
    profiling::register_thread!("Main Thread");

    #[cfg(feature = "renderdoc")]
    let _rd: renderdoc::RenderDoc<renderdoc::V110> =
        match renderdoc::RenderDoc::new().context("Unable to connect to renderdoc") {
            Ok(rd) => rd,
            Err(err) => {
                log::error!("Failed to connect to renderdoc: {}", err);
                return;
            }
        };

    let settings_file = Settings::load(AppConfig::parse().config_file.is_some());
    let language = settings_file.language().unwrap_or_else(Language::of_system);
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut app = match AppContext::new(app_state, language) {
        Ok(app) => app,
        Err(err) => {
            log::error!("Failed to create app context: {}", err);
            return;
        }
    };

    let mut config_context = config::ConfigContext::try_setup().unwrap_or(None);
    let skip_steamvr = config_context
        .as_ref()
        .and_then(|context| context.last_config.clone())
        .unwrap_or_else(AppConfig::parse)
        .skip_steamvr;

    let mut xr_context = match enable_xr_runtime(&app.state, skip_steamvr) {
        Ok(xr_context) => xr_context,
        Err(err) => {
            log::error!("Failed to enable OpenXR runtime: {}", err);
            return;
        }
    };

    let wgpu_context = match xr_context.load_wgpu() {
        Ok(wgpu_context) => wgpu_context,
        Err(err) => {
            log::error!("Failed to load WGPU: {}", err);
            return;
        }
    };

    #[cfg(target_os = "windows")]
    let overlay = match overlay::Overlay::start() {
        Ok(overlay) => Some(overlay),
        Err(err) => {
            log::error!("The overlay is not available: {err:#}");
            None
        }
    };

    log::info!("Finished initial setup, running main loop");

    if let Err(err) = run(
        &mut xr_context,
        &wgpu_context,
        &app.state,
        &mut config_context,
        settings_file,
        #[cfg(target_os = "windows")]
        &mut app.tray,
        #[cfg(target_os = "windows")]
        overlay.as_ref(),
    ) {
        log::error!("VRScreenCap closed unexpectedly with an error: {}", err);
    }
    if let Ok(mut state) = app.state.lock() {
        state.quitting = true;
    };
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn try_elevate_priority() {
    log::info!("Trying to elevate process priority");
    if set_current_thread_priority(ThreadPriority::Max).is_err() {
        log::warn!("Failed to set thread priority to max!");
    }

    #[cfg(target_os = "windows")]
    {
        try_elevate_privileges();

        if unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) }.is_err() {
            log::warn!("Failed to set process priority to max!");
        }

        if let Err(err) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) }
        {
            log::warn!("Failed to set thread priority to max! {}", err);
        }

        raise_gpu_priority();
    }
}

/// Windows may prefer the game so much that copies of its frames wait for up to a
/// quarter of a second, although each takes less than a millisecond. The priority of a
/// D3D11 device only counts among devices of the same class, so the class has to change.
/// Has to come before any device is created.
#[cfg(target_os = "windows")]
fn raise_gpu_priority() {
    let set =
        |class| unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) };
    // Realtime needs the privilege that was just requested.
    for (name, class) in [
        ("realtime", D3DKMT_SCHEDULINGPRIORITYCLASS_REALTIME),
        ("high", D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH),
    ] {
        match set(class) {
            Ok(()) => {
                log::info!("GPU scheduling class: {name}");
                return;
            }
            Err(err) => log::warn!("GPU scheduling class {name} not granted: {err}"),
        }
    }
}

// Tries to enable SE_INC_BASE_PRIORITY_NAME privilege, allows to set vulkan global queue priority
#[cfg(target_os = "windows")]
fn try_elevate_privileges() {
    use std::mem::size_of;

    let mut h_token = Default::default();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut h_token,
        )
    }
    .is_ok()
    {
        let privs = LUID_AND_ATTRIBUTES {
            Luid: Default::default(),
            Attributes: SE_PRIVILEGE_ENABLED,
        };
        let mut tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [privs; 1],
        };

        if unsafe {
            LookupPrivilegeValueW(None, SE_INC_BASE_PRIORITY_NAME, &mut tp.Privileges[0].Luid)
        }
        .is_err()
        {
            log::warn!("Failed to lookup SE_INC_BASE_PRIORITY_NAME privilege");
            return;
        }

        if unsafe {
            AdjustTokenPrivileges(
                h_token,
                false,
                Some(&tp),
                size_of::<TOKEN_PRIVILEGES>() as _,
                None,
                None,
            )
        }
        .is_err()
        {
            log::warn!("Failed to adjust SE_INC_BASE_PRIORITY privilege");
            return;
        }

        if unsafe { GetLastError() }.is_err() {
            log::warn!("Failed to request SE_INC_BASE_PRIORITY privilege, if you want VRScreenCap to run at max priority, please run it as administrator");
        } else {
            log::info!("Running in high priority mode");
        }
    } else {
        log::warn!("Failed to request SE_INC_BASE_PRIORITY privilege, if you want VRScreenCap to run at max priority, please run it as administrator");
    }
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn run(
    xr_context: &mut OpenXRContext,
    wgpu_context: &WgpuContext,
    app_state: &Arc<Mutex<AppState>>,
    config: &mut Option<ConfigContext>,
    mut settings_file: Settings,
    #[cfg(target_os = "windows")] tray: &mut Option<tray_item::TrayItem>,
    #[cfg(target_os = "windows")] overlay: Option<&overlay::Overlay>,
) -> anyhow::Result<()> {
    // Load the shaders from disk
    let screen_shader = wgpu_context
        .device
        .create_shader_module(wgpu::include_wgsl!("shader.wgsl"));
    let blit_shader = wgpu_context
        .device
        .create_shader_module(wgpu::include_wgsl!("blit.wgsl"));

    // We don't need to configure the texture view much, so let's
    // let wgpu define it.

    let mut stereo_mode = StereoMode::Mono;
    let mut current_loader = None;

    let mut app_config = match config {
        Some(ConfigContext {
            last_config: Some(config),
            ..
        }) => config.clone(),
        _ => AppConfig::parse(),
    };
    settings_file.apply(&mut app_config);
    let mut default_stereo_mode = settings_file.desktop_stereo_mode();
    #[cfg(target_os = "windows")]
    let mut hint = overlay::HintTimer::new();

    let mut loaders: Vec<Box<dyn Loader>> = vec![
        #[cfg(target_os = "windows")]
        {
            use loaders::katanga_loader::KatangaLoaderContext;
            Box::new(KatangaLoaderContext::new(
                app_config.frame_sync,
                std::time::Duration::from_millis(app_config.capture_delay_ms.into()),
                app_config.pacing_stats,
            ))
        },
        #[cfg(target_os = "windows")]
        {
            use loaders::desktop_duplication_loader::DesktopDuplicationLoader;
            Box::new(DesktopDuplicationLoader::new(0)?)
        },
        #[cfg(any(target_os = "unix"))]
        {
            use loaders::captrs_loader::CaptrLoader;
            Box::new(CaptrLoader::new(0)?)
        },
        Box::<BlankLoader>::default(),
    ];
    let mut loader_errors = vec![None; loaders.len()];

    let texture_bind_group_layout_descriptor = wgpu::BindGroupLayoutDescriptor {
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    multisampled: false,
                    view_dimension: wgpu::TextureViewDimension::D2,
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                // This should match the filterable field of the
                // corresponding Texture entry above.
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
        label: Some("texture_bind_group_layout"),
    };
    let texture_bind_group_layout = wgpu_context
        .device
        .create_bind_group_layout(&texture_bind_group_layout_descriptor);

    let mut screen_texture = loaders
        .last_mut()
        .unwrap()
        .load(
            &wgpu_context.instance,
            &wgpu_context.device,
            &wgpu_context.queue,
        )?
        .texture
        .bind_to_context(wgpu_context, &texture_bind_group_layout);

    let mut ambient_texture = get_ambient_texture(
        &screen_texture,
        1.0,
        &StereoMode::Mono,
        wgpu_context,
        &texture_bind_group_layout,
    )?;

    let fullscreen_triangle_index_buffer =
        wgpu_context
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Fullscreen Tri Index Buffer"),
                contents: bytemuck::cast_slice(&[0, 1, 2]),
                usage: wgpu::BufferUsages::INDEX,
            });

    let mut temporal_blur_params = TemporalBlurParams {
        jitter: [0.0, 0.0],
        scale: [1.1, 1.1],
        resolution: [
            ambient_texture.current().texture.width() as f32,
            ambient_texture.current().texture.height() as f32,
        ],
        history_decay: 0.985,
    };

    let mut screen = Screen::new(
        &wgpu_context.device,
        -app_config.distance,
        app_config.scale,
        1.0,
        app_config.ambient,
    );

    let screen_params_buffer =
        wgpu_context
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Screen Params Buffer"),
                contents: bytemuck::cast_slice(&[app_config.uniform(
                    1.0,
                    1,
                    1,
                    &stereo_mode,
                    xr_context.eye_sharpness,
                )]),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

    let temporal_blur_params_buffer =
        wgpu_context
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Temporal Blur Params Buffer"),
                contents: bytemuck::cast_slice(&[temporal_blur_params.uniform()]),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

    let screen_model_matrix_buffer =
        wgpu_context
            .device
            .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                label: Some("Screen Model Matrix Buffer"),
                contents: bytemuck::cast_slice(&[screen.entity.uniform()]),
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            });

    let mut cameras = vec![Camera::default(), Camera::default()];
    let mut camera_uniform = vec![CameraUniform::new(), CameraUniform::new()];

    let camera_buffer = wgpu_context
        .device
        .create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("Camera Buffer"),
            contents: bytemuck::cast_slice(camera_uniform.as_slice()),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

    let global_temporal_blur_uniform_layout =
        wgpu_context
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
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
                label: Some("global_temporal_blur_bind_group_layout"),
            });

    let global_uniform_bind_group_layout =
        wgpu_context
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    },
                ],
                label: Some("global_uniform_bind_group_layout"),
            });

    let mut screen_filter = ScreenFilter::new(
        &wgpu_context.device,
        wgpu_context
            .device
            .create_bind_group_layout(&texture_bind_group_layout_descriptor),
    )?;

    let mut screen_layer = ScreenLayer::new(
        &wgpu_context.device,
        &texture_bind_group_layout,
        xr_context.max_swapchain_size,
        xr_context.max_layer_levels,
    )?;
    let mut layer_failed = false;
    // Headset pixels per unit of tangent, known once the views are located.
    let mut pixel_density: Option<f32> = None;

    let global_uniform_bind_group =
        wgpu_context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                layout: &global_uniform_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: camera_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: screen_params_buffer.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: screen_model_matrix_buffer.as_entire_binding(),
                    },
                ],
                label: Some("global_uniform_bind_group"),
            });

    let global_temporal_blur_uniform_bind_group =
        wgpu_context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                layout: &global_temporal_blur_uniform_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: temporal_blur_params_buffer.as_entire_binding(),
                }],
                label: Some("global_temporal_blur_uniform_bind_group"),
            });

    let render_pipeline_layout =
        wgpu_context
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Render Pipeline Layout"),
                bind_group_layouts: &[
                    &texture_bind_group_layout,
                    &global_uniform_bind_group_layout,
                ],
                push_constant_ranges: &[],
            });

    let blit_pipeline_layout =
        wgpu_context
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("Blit Pipeline Layout"),
                bind_group_layouts: &[
                    &texture_bind_group_layout,
                    &texture_bind_group_layout,
                    &global_temporal_blur_uniform_layout,
                ],
                push_constant_ranges: &[],
            });

    let screen_render_pipeline =
        wgpu_context
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Render Pipeline"),
                layout: Some(&render_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &screen_shader,
                    entry_point: "vs_main",
                    buffers: &[ModelVertex::desc()],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &screen_shader,
                    entry_point: "fs_main",
                    targets: &[Some(wgpu::ColorTargetState {
                        format: SWAPCHAIN_COLOR_FORMAT.to_norm().try_into()?,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: NonZeroU32::new(VIEW_COUNT),
            });

    let smooth_render_pipeline =
        wgpu_context
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Smooth Render Pipeline"),
                layout: Some(&render_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &screen_shader,
                    entry_point: "vs_main",
                    buffers: &[ModelVertex::desc()],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &screen_shader,
                    entry_point: "smooth_fs_main",
                    targets: &[Some(wgpu::ColorTargetState {
                        format: SWAPCHAIN_COLOR_FORMAT.to_norm().try_into()?,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: NonZeroU32::new(VIEW_COUNT),
            });

    let ambient_dome_pipeline =
        wgpu_context
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Ambient Dome Pipeline"),
                layout: Some(&render_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &screen_shader,
                    entry_point: "mv_vs_main",
                    buffers: &[ModelVertex::desc()],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &screen_shader,
                    entry_point: "vignette_fs_main",
                    targets: &[Some(wgpu::ColorTargetState {
                        format: SWAPCHAIN_COLOR_FORMAT.to_norm().try_into()?,
                        blend: Some(wgpu::BlendState::REPLACE),
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: NonZeroU32::new(VIEW_COUNT),
            });

    let temporal_blur_pipeline =
        wgpu_context
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Blit Pipeline"),
                layout: Some(&blit_pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &blit_shader,
                    entry_point: "vs_main",
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &blit_shader,
                    entry_point: "temporal_fs_main",
                    targets: &[
                        Some(wgpu::ColorTargetState {
                            format: SWAPCHAIN_COLOR_FORMAT.to_norm().try_into()?,
                            blend: Some(wgpu::BlendState::REPLACE),
                            write_mask: wgpu::ColorWrites::ALL,
                        }),
                        Some(wgpu::ColorTargetState {
                            format: SWAPCHAIN_COLOR_FORMAT.to_norm().try_into()?,
                            blend: Some(wgpu::BlendState::REPLACE),
                            write_mask: wgpu::ColorWrites::ALL,
                        }),
                    ],
                }),
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview: None,
            });

    // Start the OpenXR session
    let (xr_session, mut frame_wait, mut frame_stream) = unsafe {
        xr_context.instance.create_session::<openxr::Vulkan>(
            xr_context.system,
            &openxr::vulkan::SessionCreateInfo {
                instance: wgpu_context.vk_instance_ptr as _,
                physical_device: wgpu_context.vk_phys_device_ptr as _,
                device: wgpu_context.vk_device_ptr as _,
                queue_family_index: wgpu_context.family_queue_index,
                queue_index: 0,
            },
        )?
    };

    // Create a room-scale reference space
    let mut app_space = AppSpace::new(&xr_session)?;
    #[cfg(target_os = "windows")]
    let mut overlay_layer = overlay.map(|overlay| {
        OverlayLayer::new(
            overlay,
            &xr_session,
            wgpu_context,
            xr_context.max_layer_levels,
        )
    });
    let mut event_storage = openxr::EventDataBuffer::new();
    let mut session_running = false;
    let mut refresh_rate = 0;
    let mut brake = Brake::default();
    let mut brake_delay = std::time::Duration::ZERO;
    let mut swapchain = None;
    let mut screen_invalidated = false;
    let mut screen_params_changed = true;
    let mut capture: Option<BoundCapture> = None;
    let mut recenter_request = None;
    let mut last_invalidation_check = std::time::Instant::now();
    let mut last_upgrade_check = std::time::Instant::now();
    // The user is dragging a slider, or changed something at this time.
    let mut still_changing = false;
    let mut last_change: Option<std::time::Instant> = None;
    let mut input_context = match app_config.no_input {
        false => InputContext::init(&xr_context.instance)
            .map(Some)
            .unwrap_or(None),
        true => None,
    };

    if input_context.is_some() {
        let mut attach_context = input_context
            .take()
            .context("Cannot attach input context to session")?;
        if let Err(attach_context_err) = attach_context.attach_to_session(&xr_session) {
            log::error!(
                "Cannot attach input context to session: {}",
                attach_context_err
            );
        } else {
            input_context = Some(attach_context);
        }
    } else {
        log::debug!("No input context available");
    }

    let mut jitter_frame: u32 = 0;
    // Handle OpenXR events
    'render_loop: loop {
        #[cfg(feature = "profiling")]
        profiling::scope!("main loop");

        let time = std::time::Instant::now();

        #[cfg(target_os = "windows")]
        if let Some(overlay) = &mut overlay_layer {
            overlay.update();
        }

        // Non-XR Input processing
        {
            #[cfg(feature = "profiling")]
            profiling::scope!("Interface input update logic");
            let mut commands: Vec<AppCommands> = app_state
                .lock()
                .ok()
                .context("Cannot get lock on app state")?
                .message
                .take()
                .into_iter()
                .cloned()
                .collect();
            #[cfg(target_os = "windows")]
            commands.extend(overlay.iter().flat_map(|overlay| overlay.commands()));

            for command in commands {
                let settings = app_config.settings();
                let changed = match command {
                    AppCommands::Quit => {
                        log::info!("Qutting app manually...");
                        // Closing takes a moment.
                        if let Ok(mut state) = app_state.lock() {
                            state.quitting = true;
                        }
                        break 'render_loop;
                    }
                    AppCommands::Reload => {
                        current_loader = None;
                        // Give the screen layer another chance, too.
                        layer_failed = false;
                        None
                    }
                    AppCommands::Recenter(horizon_locked) => {
                        recenter_request = Some(RecenterRequest {
                            horizon_locked,
                            delay: 0,
                        });
                        None
                    }
                    AppCommands::ToggleSettings(setting) => Some(match setting {
                        ToggleSetting::SwapEyes => ScreenSettings {
                            swap_eyes: !settings.swap_eyes,
                            ..settings
                        },
                        ToggleSetting::FlipX => ScreenSettings {
                            flip_x: !settings.flip_x,
                            ..settings
                        },
                        ToggleSetting::FlipY => ScreenSettings {
                            flip_y: !settings.flip_y,
                            ..settings
                        },
                        ToggleSetting::AmbientLight => ScreenSettings {
                            ambient: !settings.ambient,
                            ..settings
                        },
                    }),
                    AppCommands::ApplySettings { settings, changing } => {
                        still_changing = changing;
                        last_change = Some(time);
                        Some(settings)
                    }
                    AppCommands::ResetSettings => {
                        app_config.set_settings(AppConfig::default().settings());
                        settings_file.reset_screen();
                        if default_stereo_mode != StereoMode::Mono {
                            default_stereo_mode = StereoMode::Mono;
                            screen_invalidated = true;
                        }
                        // Already in place, but still to be passed on.
                        Some(app_config.settings())
                    }
                    AppCommands::SetStereoMode(stereo_mode) => {
                        default_stereo_mode = stereo_mode;
                        settings_file.change_desktop_stereo_mode(stereo_mode);
                        screen_invalidated = true;
                        None
                    }
                    #[cfg(target_os = "windows")]
                    AppCommands::SetLanguage(chosen) => {
                        let before = settings_file.language();
                        settings_file.change_language(chosen);
                        let language = chosen.unwrap_or_else(Language::of_system);
                        if language != before.unwrap_or_else(Language::of_system) {
                            utils::tray::translate_tray(tray, app_state, language);
                        }
                        None
                    }
                    #[cfg(target_os = "windows")]
                    AppCommands::ToggleOverlay => {
                        if let Some(overlay) = overlay {
                            overlay.toggle();
                        }
                        None
                    }
                    #[cfg(target_os = "windows")]
                    AppCommands::ShowHint => {
                        hint.show_again();
                        None
                    }
                    #[cfg(target_os = "windows")]
                    AppCommands::RestartAsAdmin => {
                        utils::elevation::restart_as_admin(app_state);
                        None
                    }
                    #[cfg(not(target_os = "windows"))]
                    _ => None,
                };
                if let Some(new) = changed {
                    // Not what it was before a reset.
                    let before = app_config.settings();
                    app_config.change_settings(new, stereo_mode);
                    settings_file.change_screen(before, app_config.settings());
                    screen.apply(&app_config);
                    screen_params_changed = true;
                }
            }

            #[cfg(target_os = "windows")]
            if let Some(overlay) = overlay {
                if overlay.is_open() {
                    hint.overlay_opened();
                }
                let source = match current_loader {
                    Some(0) => overlay::Source::Katanga,
                    Some(1) => overlay::Source::Desktop,
                    _ => overlay::Source::Nothing,
                };
                hint.source_is(source, time);
                overlay.show(overlay::PanelState {
                    settings: app_config.settings(),
                    source,
                    stereo_mode: if source == overlay::Source::Katanga {
                        stereo_mode
                    } else {
                        default_stereo_mode
                    },
                    language: settings_file.language(),
                });
            }
        }

        // Try to upgrade the loader to one that has higher priority
        if current_loader.is_none() || time.duration_since(last_upgrade_check).as_secs() > 10 {
            #[cfg(feature = "profiling")]
            profiling::scope!("Loader Upgrade");

            if let Some((texture, aspect, mode, loader, source)) = try_to_load_texture(
                &mut loaders,
                &mut loader_errors,
                wgpu_context,
                current_loader,
            ) {
                let mode = mode.unwrap_or(default_stereo_mode);
                capture =
                    source.map(|s| BoundCapture::new(s, wgpu_context, &texture_bind_group_layout));
                screen_texture = texture.bind_to_context(wgpu_context, &texture_bind_group_layout);
                ambient_texture = get_ambient_texture(
                    &screen_texture,
                    aspect,
                    &mode,
                    wgpu_context,
                    &texture_bind_group_layout,
                )?;
                screen.change_aspect_ratio(aspect);
                stereo_mode = mode;
                screen_params_changed = true;
                current_loader = Some(loader);
            }

            last_upgrade_check = time;
        }

        // Check if the loader needs to be invalidated
        if current_loader.is_some() || time.duration_since(last_invalidation_check).as_secs() > 10 {
            #[cfg(feature = "profiling")]
            profiling::scope!("Loader Invalidation Check");

            check_loader_invalidation(current_loader, &loaders, &mut screen_invalidated)?;
            last_invalidation_check = time;
        }

        // Check if the loader has been invalidated
        if screen_invalidated {
            #[cfg(feature = "profiling")]
            profiling::scope!("Loader Invalidation");

            // Try to load a new texture from the same loader, or from any loader if the current one fails
            let new_loader = current_loader
                .map(|loader_idx| (loaders.get_mut(loader_idx), loader_idx))
                .filter(|(loader, _)| loader.is_some())
                .map(|(loader, loader_idx)| {
                    try_loader(
                        loader.unwrap(),
                        &mut loader_errors[loader_idx],
                        wgpu_context,
                        loader_idx,
                    )
                })
                .map(|loader| {
                    if loader.is_some() {
                        loader
                    } else {
                        try_to_load_texture(&mut loaders, &mut loader_errors, wgpu_context, None)
                    }
                })
                .unwrap_or_default();

            if let Some((texture, aspect, mode, loader, source)) = new_loader {
                let mode = mode.unwrap_or(default_stereo_mode);
                capture =
                    source.map(|s| BoundCapture::new(s, wgpu_context, &texture_bind_group_layout));
                screen_texture = texture.bind_to_context(wgpu_context, &texture_bind_group_layout);
                ambient_texture = get_ambient_texture(
                    &screen_texture,
                    aspect,
                    &mode,
                    wgpu_context,
                    &texture_bind_group_layout,
                )?;
                screen.change_aspect_ratio(aspect);
                current_loader = Some(loader);
                stereo_mode = mode;
                screen_params_changed = true;
            }
            screen_invalidated = false;
        }

        if screen_params_changed {
            wgpu_context.queue.write_buffer(
                &screen_model_matrix_buffer,
                0,
                bytemuck::cast_slice(&[screen.entity.uniform()]),
            );

            let width_multiplier = match &stereo_mode {
                StereoMode::FullSbs => 2,
                _ => 1,
            };

            wgpu_context.queue.write_buffer(
                &screen_params_buffer,
                0,
                bytemuck::cast_slice(&[app_config.uniform(
                    screen.aspect_ratio,
                    screen_texture.texture.width() * width_multiplier,
                    ambient_texture.current().texture.width() * width_multiplier,
                    &stereo_mode,
                    xr_context.eye_sharpness,
                )]),
            );
            screen_params_changed = false;
        }

        // Run loader update logic
        if let Some(current_loader) = current_loader {
            #[cfg(feature = "profiling")]
            profiling::scope!("Loader Update");

            if let Err(error) = loaders
                .get_mut(current_loader)
                .map(|loader| {
                    loader.update(
                        &wgpu_context.instance,
                        &wgpu_context.device,
                        &wgpu_context.queue,
                        &screen_texture,
                    )
                })
                .unwrap_or(Err(anyhow::anyhow!("Loader not found")))
            {
                screen_invalidated = true;
                error!("Loader update failed: {}", error);
            }
        }

        while let Some(event) = xr_context.instance.poll_event(&mut event_storage)? {
            match event {
                openxr::Event::SessionStateChanged(e) => {
                    // Session state change is where we can begin and end sessions, as well as
                    // find quit messages!
                    log::info!("Entered state {:?}", e.state());
                    match e.state() {
                        openxr::SessionState::READY => {
                            xr_session.begin(VIEW_TYPE)?;
                            session_running = true;
                        }
                        openxr::SessionState::STOPPING => {
                            xr_session.end()?;
                            session_running = false;
                        }
                        openxr::SessionState::EXITING => {
                            break 'render_loop;
                        }
                        _ => {}
                    }
                }
                openxr::Event::InstanceLossPending(_) => {}
                openxr::Event::EventsLost(e) => {
                    log::error!("Lost {} OpenXR events", e.lost_event_count());
                }
                openxr::Event::ReferenceSpaceChangePending(_) => {
                    log::info!("Reference space change pending, recentering XR space");
                    //Reset XR space to follow runtime
                    reset_app_space(&mut app_space, &xr_session, input_context.as_mut())?;
                    #[cfg(target_os = "windows")]
                    if let Some(overlay) = &mut overlay_layer {
                        overlay.place_again();
                    }
                }
                _ => {}
            }
        }

        // Render to HMD only if we have an active session
        if !session_running {
            #[cfg(feature = "profiling")]
            profiling::scope!("Session Sleep");

            // avoid looping too fast
            std::thread::sleep(std::time::Duration::from_millis(11));
        } else {
            // Block until the previous frame is finished displaying, and is ready for
            // another one. Also returns a prediction of when the next frame will be
            // displayed, for use with predicting locations of controllers, viewpoints, etc.
            let xr_frame_state = {
                #[cfg(feature = "profiling")]
                profiling::scope!("Wait for frame");

                if !brake_delay.is_zero() {
                    std::thread::sleep(brake_delay);
                }
                frame_wait.wait()?
            };
            brake_delay = brake.delay(
                std::time::Instant::now(),
                std::time::Duration::from_nanos(
                    xr_frame_state.predicted_display_period.as_nanos().max(0) as u64,
                ),
            );

            let new_refresh_rate =
                refresh_rate_millihertz(xr_frame_state.predicted_display_period.as_nanos());
            if new_refresh_rate != refresh_rate {
                refresh_rate = new_refresh_rate;
                if let Ok(mut state) = app_state.lock() {
                    state.refresh_rate = refresh_rate;
                }
            }

            // Hand capture slots back that the GPU has finished reading.
            wgpu_context.device.poll(wgpu::Maintain::Poll);

            // Also while not rendering, so no stale frames pile up.
            let captured_slot = capture.as_ref().and_then(|capture| {
                capture.feed.tick(
                    xr_frame_state.predicted_display_time.as_nanos(),
                    xr_frame_state.predicted_display_period.as_nanos(),
                )
            });
            let frame_texture = captured_slot
                .as_ref()
                .zip(capture.as_ref())
                .and_then(|(slot, capture)| capture.slots.get(slot.index()))
                .unwrap_or(&screen_texture);

            // If we do not have a swapchain yet, create it
            let (color_swapchain, resolution) = {
                #[cfg(feature = "profiling")]
                profiling::scope!("Swapchain Setup");

                match swapchain {
                    Some(ref mut swapchain) => swapchain,
                    None => {
                        let new_swapchain =
                            xr_context.create_swapchain(&xr_session, &wgpu_context.device)?;
                        swapchain.get_or_insert(new_swapchain)
                    }
                }
            };

            // Check which image we need to render to and wait until the compositor is
            // done with this image
            let swapchain_color_view = color_swapchain.wait_next_image()?;

            // Must be called before any rendering is done!
            {
                #[cfg(feature = "profiling")]
                profiling::scope!("Begin FrameStream");
                frame_stream.begin()?;
            }

            #[cfg(feature = "profiling")]
            profiling::scope!("FrameStream Recording");

            // Only render if we should
            if !xr_frame_state.should_render {
                #[cfg(feature = "profiling")]
                {
                    let predicted_display_time_nanos =
                        xr_frame_state.predicted_display_time.as_nanos();
                    profiling::scope!(
                        "Show Time Calculation",
                        format!("{predicted_display_time_nanos}").as_str()
                    );
                }

                color_swapchain.release_image()?;

                // Early bail
                if let Err(err) = frame_stream.end(
                    xr_frame_state.predicted_display_time,
                    xr_context.blend_mode,
                    &[],
                ) {
                    log::error!(
                        "Failed to end frame stream when should_render is FALSE : {:?}",
                        err
                    );
                };
                continue;
            }

            #[cfg(feature = "profiling")]
            profiling::scope!("Encode Render Passes");

            // Render!
            let mut encoder =
                wgpu_context
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("Render Encorder"),
                    });

            if let Some(loader) = current_loader.and_then(|index| loaders.get(index)) {
                loader.encode_pre_pass(&mut encoder, &screen_texture)?;
            }

            if screen.ambient_enabled {
                #[cfg(feature = "profiling")]
                profiling::scope!("Encode Ambient Pass");

                ambient_texture.next();
                let mut blit_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Blit Pass"),
                    color_attachments: &[
                        Some(wgpu::RenderPassColorAttachment {
                            view: &ambient_texture.current().view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                        Some(wgpu::RenderPassColorAttachment {
                            view: &ambient_texture.previous(1).view,
                            resolve_target: None,
                            ops: wgpu::Operations {
                                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                store: wgpu::StoreOp::Store,
                            },
                        }),
                    ],
                    depth_stencil_attachment: None,
                    ..Default::default()
                });

                blit_pass.set_pipeline(&temporal_blur_pipeline);
                blit_pass.set_bind_group(0, frame_texture.bind_group(), &[]);
                blit_pass.set_bind_group(1, ambient_texture.previous(2).bind_group(), &[]);
                blit_pass.set_bind_group(2, &global_temporal_blur_uniform_bind_group, &[]);
                blit_pass.set_index_buffer(
                    fullscreen_triangle_index_buffer.slice(..),
                    wgpu::IndexFormat::Uint32,
                );
                blit_pass.draw_indexed(0..3, 0, 0..1);
            }
            let wants_layer =
                app_config.smooth && app_config.layer && xr_context.sharp_layers && !layer_failed;
            let mut layer_shape = screen
                .layer_shape(app_config.x_curvature, app_config.y_curvature)
                .filter(|shape| {
                    wants_layer
                        && (xr_context.cylinder_layers || matches!(shape, LayerShape::Flat { .. }))
                });
            if let (Some(shape), Some(pixel_density)) = (&layer_shape, pixel_density) {
                let drawn = screen_layer.draw(
                    &xr_session,
                    &wgpu_context.device,
                    &mut encoder,
                    (
                        frame_texture.texture.width(),
                        frame_texture.texture.height(),
                    ),
                    LayerContent {
                        mode: &stereo_mode,
                        view: app_config.view(),
                        shape,
                        pixel_density,
                        keep_images: still_changing
                            || last_change.is_some_and(|last| last.elapsed() < SETTLE_TIME),
                        frame: captured_slot.as_ref().map(Arc::downgrade),
                    },
                    |encoder, frame| {
                        screen_filter.prepare(&wgpu_context.device, encoder, frame_texture, frame)
                    },
                );
                match drawn {
                    Ok(true) => {}
                    Ok(false) => layer_shape = None,
                    Err(err) => {
                        log::error!("Cannot use a screen layer, drawing the screen: {:#}", err);
                        layer_failed = true;
                        layer_shape = None;
                    }
                }
            } else {
                layer_shape = None;
            }

            // Without a layer, the screen becomes part of the eye images.
            let screen_source = if layer_shape.is_some() {
                None
            } else if app_config.smooth {
                let mipmaps = screen_filter.prepare(
                    &wgpu_context.device,
                    &mut encoder,
                    frame_texture,
                    captured_slot.as_ref().map(Arc::downgrade),
                )?;
                Some((&smooth_render_pipeline, &mipmaps.all_levels))
            } else {
                Some((&screen_render_pipeline, frame_texture.bind_group()))
            };
            {
                #[cfg(feature = "profiling")]
                profiling::scope!("Encode Render Pass");
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("Render Pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: swapchain_color_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    ..Default::default()
                });

                // Render the ambient dome
                if screen.ambient_enabled {
                    let ambient_mesh = &screen.ambient_mesh;
                    rpass.set_pipeline(&ambient_dome_pipeline);
                    rpass.set_bind_group(0, ambient_texture.current().bind_group(), &[]);
                    rpass.set_bind_group(1, &global_uniform_bind_group, &[]);
                    rpass.set_vertex_buffer(0, ambient_mesh.vertex_buffer().slice(..));
                    rpass.set_index_buffer(
                        ambient_mesh.index_buffer().slice(..),
                        wgpu::IndexFormat::Uint32,
                    );
                    rpass.draw_indexed(0..ambient_mesh.indices(), 0, 0..1);
                }

                // Render the screen
                if let Some((pipeline, bind_group)) = screen_source {
                    rpass.set_pipeline(pipeline);
                    rpass.set_bind_group(0, bind_group, &[]);
                    rpass.set_bind_group(1, &global_uniform_bind_group, &[]);
                    rpass.set_vertex_buffer(0, screen.mesh.vertex_buffer().slice(..));
                    rpass.set_index_buffer(
                        screen.mesh.index_buffer().slice(..),
                        wgpu::IndexFormat::Uint32,
                    );
                    rpass.draw_indexed(0..screen.mesh.indices(), 0, 0..1);
                }
            }

            #[cfg(target_os = "windows")]
            let overlay_shown = overlay_layer.as_mut().is_some_and(|overlay| {
                overlay.draw(&wgpu_context.queue, &mut encoder, || {
                    app_space.view_space().locate(
                        app_space.reference_space(),
                        xr_frame_state.predicted_display_time,
                    )
                })
            });

            if screen.ambient_enabled {
                upload_blur_uniforms(
                    &ambient_texture,
                    &mut jitter_frame,
                    &mut temporal_blur_params,
                    wgpu_context,
                    &temporal_blur_params_buffer,
                );
            }

            // Fetch the view transforms. To minimize latency, we intentionally do this
            // *after* recording commands to render the scene, i.e. at the last possible
            // moment before rendering begins in earnest on the GPU. Uniforms dependent on
            // this data can be sent to the GPU just-in-time by writing them to per-frame
            // host-visible memory which the GPU will only read once the command buffer is
            // submitted.
            log::trace!("Locate views");
            let (_, views) = {
                #[cfg(feature = "profiling")]
                profiling::scope!("Locate Views");
                xr_session.locate_views(
                    VIEW_TYPE,
                    xr_frame_state.predicted_display_time,
                    app_space.space(),
                )?
            };

            if let Some(view) = views.first() {
                let width = view.fov.angle_right.tan() - view.fov.angle_left.tan();
                pixel_density = Some(resolution.width as f32 / width);
            }

            upload_camera_uniforms(
                &views,
                &mut cameras,
                &mut camera_uniform,
                wgpu_context,
                &camera_buffer,
            )?;

            log::trace!("Submit command buffer");
            {
                #[cfg(feature = "profiling")]
                profiling::scope!("Encoder Submit");
                wgpu_context.queue.submit(iter::once(encoder.finish()));
                if let Some((slot, capture)) = captured_slot.zip(capture.as_ref()) {
                    let feed = capture.feed.clone();
                    feed.mark_rendering();
                    wgpu_context.queue.on_submitted_work_done(move || {
                        feed.mark_rendered();
                        // The capture must not overwrite the slot before now.
                        drop(slot);
                    });
                }
            }

            log::trace!("Release swapchain image");
            {
                #[cfg(feature = "profiling")]
                profiling::scope!("Release Swapchain");

                color_swapchain.release_image()?;
                screen_layer.release()?;
                #[cfg(target_os = "windows")]
                if let Some(overlay) = &mut overlay_layer {
                    overlay.release();
                }
            }

            let layer_eyes = screen_layer.eyes();
            let screen_layers: Vec<_> = layer_shape
                .iter()
                .flat_map(|shape| {
                    layer_eyes
                        .iter()
                        .map(|eye| XrLayer::new(eye, shape, app_space.space()))
                })
                .collect();
            let has_screen_layer = !screen_layers.is_empty();
            #[cfg(target_os = "windows")]
            let overlay_layers = overlay_layer
                .as_ref()
                .filter(|_| overlay_shown)
                .map(|overlay| overlay.layers(app_space.reference_space()))
                .unwrap_or_default();
            #[cfg(not(target_os = "windows"))]
            let overlay_layers = vec![];
            let layers: Vec<_> = screen_layers.into_iter().chain(overlay_layers).collect();
            let shown = end_framestream(
                #[cfg(feature = "profiling")]
                &time,
                FrameStreamEndInfo {
                    xr_frame_state: &xr_frame_state,
                    resolution,
                    frame_stream: &mut frame_stream,
                    xr_context,
                    xr_space: app_space.space(),
                    views: &views,
                    color_swapchain,
                    layers: &layers,
                },
            );
            drop(layers);
            #[cfg(target_os = "windows")]
            if let Some(overlay) = overlay.filter(|_| shown && hint.frame_shown(time)) {
                overlay.show_hint();
            }
            // If a frame with the overlay is rejected, try without it first.
            #[cfg(target_os = "windows")]
            let has_screen_layer = match overlay_layer.as_mut().filter(|_| overlay_shown) {
                Some(overlay) if shown => {
                    overlay.shown();
                    has_screen_layer
                }
                Some(overlay) => {
                    log::error!("The VR runtime rejects the overlay, closing it");
                    overlay.reject();
                    false
                }
                None => has_screen_layer,
            };
            if !shown && has_screen_layer {
                log::error!("The VR runtime rejects the screen layer, drawing the screen");
                layer_failed = true;
            }

            //XR Input processing
            if input_context.is_some() {
                #[cfg(feature = "profiling")]
                profiling::scope!("Process Inputs");

                let input_context = input_context
                    .as_mut()
                    .context("Cannot borrow input context as mutable")?;

                match input_context.process_inputs(
                    &xr_session,
                    &xr_frame_state,
                    app_space.reference_space(),
                    app_space.view_space(),
                ) {
                    Ok(()) => {
                        if let Some(new_state) = &input_context.input_state {
                            if new_state.hands_near_head > 0
                                && new_state.near_start.elapsed().as_secs() > 3
                            {
                                let should_unlock_horizon = new_state.hands_near_head > 1
                                    || (new_state.hands_near_head == 1
                                        && new_state.count_change.elapsed().as_secs() < 1);

                                if recenter_request.is_none() {
                                    recenter_request = Some(RecenterRequest {
                                        horizon_locked: !should_unlock_horizon,
                                        delay: 0,
                                    });
                                }
                            }
                        }
                    }
                    Err(err) => {
                        log::error!("Failed to process inputs: {}", err);
                        reset_app_space(&mut app_space, &xr_session, Some(input_context))?;
                    }
                }
            }

            if let Some(recenter_request) = recenter_request.take() {
                #[cfg(feature = "profiling")]
                profiling::scope!("Recenter Scene");

                if let Err(err) = app_space.recenter(
                    &xr_session,
                    xr_frame_state.predicted_display_time,
                    recenter_request.horizon_locked,
                    recenter_request.delay,
                ) {
                    log::error!("Failed to recenter scene: {}", err);
                }
            }
        }

        if let Some(ConfigContext {
            config_notifier: Some(config_receiver),
            ..
        }) = config
        {
            #[cfg(feature = "profiling")]
            profiling::scope!("File Config Watcher");

            if config_receiver.try_recv().is_ok() {
                let config = config
                    .as_mut()
                    .context("Cannot borrow configuration as mutable")?;
                let config_changed = config.update_config().is_ok();

                if config_changed {
                    if let Some(new_params) = config.last_config.clone() {
                        app_config = new_params;
                        screen.apply(&app_config);
                        screen_params_changed = true;
                    }
                }
            }
        }

        #[cfg(feature = "profiling")]
        profiling::finish_frame!();
    }

    screen_layer.clear(&wgpu_context.device);
    #[cfg(target_os = "windows")]
    if let Some(overlay) = &mut overlay_layer {
        overlay.clear(&wgpu_context.device);
    }
    if let Some((swapchain, _)) = swapchain {
        swapchain.destroy(&wgpu_context.device);
    }
    Ok(())
}

fn refresh_rate_millihertz(display_period_nanos: i64) -> u32 {
    if display_period_nanos <= 0 {
        return 0;
    }
    (1e12 / display_period_nanos as f64).round() as u32
}

fn reset_app_space(
    app_space: &mut AppSpace,
    xr_session: &openxr::Session<openxr::Vulkan>,
    input_context: Option<&mut InputContext>,
) -> Result<(), anyhow::Error> {
    *app_space = AppSpace::new(xr_session)?;
    if let Some(input_context) = input_context {
        input_context.reset_space();
    };
    Ok(())
}

struct FrameStreamEndInfo<'a> {
    xr_frame_state: &'a openxr::FrameState,
    resolution: &'a ash::vk::Extent2D,
    frame_stream: &'a mut openxr::FrameStream<openxr::Vulkan>,
    xr_context: &'a OpenXRContext,
    xr_space: &'a openxr::Space,
    views: &'a [openxr::View],
    color_swapchain: &'a Swapchain,
    /// Shown in front of the eye images.
    layers: &'a [XrLayer<'a>],
}
fn end_framestream(
    #[cfg(feature = "profiling")] frame_begin_instant: &std::time::Instant,
    frame_stream_end_info: FrameStreamEndInfo<'_>,
) -> bool {
    let FrameStreamEndInfo {
        xr_frame_state,
        resolution,
        frame_stream,
        xr_context,
        xr_space,
        views,
        color_swapchain,
        layers: front_layers,
    } = frame_stream_end_info;

    log::trace!("End frame stream");

    // End rendering and submit the images
    let rect = openxr::Rect2Di {
        offset: openxr::Offset2Di { x: 0, y: 0 },
        extent: openxr::Extent2Di {
            width: resolution.width as _,
            height: resolution.height as _,
        },
    };

    let proj_views = [
        get_projection_view(0, views, color_swapchain, rect),
        get_projection_view(1, views, color_swapchain, rect),
    ];

    {
        #[cfg(feature = "profiling")]
        let predicted_display_time_nanos = xr_frame_state.predicted_display_time.as_nanos();
        #[cfg(feature = "profiling")]
        let actual_duration = std::time::Instant::now()
            .duration_since(*frame_begin_instant)
            .as_nanos() as i64;
        #[cfg(feature = "profiling")]
        let prediction_latentcy =
            xr_frame_state.predicted_display_period.as_nanos() - actual_duration;
        #[cfg(feature = "profiling")]
        profiling::scope!(
            "End Frame",
            format!("Predicted: {predicted_display_time_nanos}, PredictionLatency: {prediction_latentcy}").as_str()
        );

        let projection = openxr::CompositionLayerProjection::new()
            .space(xr_space)
            .views(&proj_views);
        let mut layers: Vec<&openxr::CompositionLayerBase<openxr::Vulkan>> = vec![&projection];
        layers.extend(front_layers.iter().map(XrLayer::base));

        let result = frame_stream.end(
            xr_frame_state.predicted_display_time,
            xr_context.blend_mode,
            &layers,
        );
        if let Err(err) = &result {
            log::error!("Failed to end frame stream: {}", err);
        }
        result.is_ok()
    }
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn get_projection_view<'a>(
    eye_index: usize,
    views: &[openxr::View],
    color_swapchain: &'a engine::swapchain::Swapchain,
    rect: openxr::Rect2Di,
) -> openxr::CompositionLayerProjectionView<'a, openxr::Vulkan> {
    openxr::CompositionLayerProjectionView::new()
        .pose(views[eye_index].pose)
        .fov(views[eye_index].fov)
        .sub_image(
            openxr::SwapchainSubImage::new()
                .swapchain(color_swapchain.internal())
                .image_array_index(eye_index as u32)
                .image_rect(rect),
        )
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn upload_blur_uniforms(
    ambient_texture: &RoundRobinTextureBuffer<Texture2D<Bound>, 3>,
    jitter_frame: &mut u32,
    temporal_blur_params: &mut TemporalBlurParams,
    wgpu_context: &WgpuContext,
    temporal_blur_params_buffer: &wgpu::Buffer,
) {
    log::trace!("Writing temporal blur uniforms");
    let ambient_texture = &ambient_texture.current().texture;
    let resolution = [
        ambient_texture.width() as f32,
        ambient_texture.height() as f32,
    ];
    *jitter_frame = (*jitter_frame + 1) % AMBIENT_BLUR_TEMPORAL_SAMPLES;
    temporal_blur_params.jitter = engine::jitter::get_jitter(*jitter_frame, &resolution);
    temporal_blur_params.resolution = resolution;
    wgpu_context.queue.write_buffer(
        temporal_blur_params_buffer,
        0,
        bytemuck::cast_slice(&[temporal_blur_params.uniform()]),
    );
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn upload_camera_uniforms(
    views: &[openxr::View],
    cameras: &mut [Camera],
    camera_uniform: &mut Vec<CameraUniform>,
    wgpu_context: &WgpuContext,
    camera_buffer: &wgpu::Buffer,
) -> Result<(), anyhow::Error> {
    for (view_idx, view) in views.iter().enumerate() {
        let eye = cameras
            .get_mut(view_idx)
            .context("Cannot borrow camera as mutable")?;
        eye.entity.position.x = view.pose.position.x;
        eye.entity.position.y = view.pose.position.y;
        eye.entity.position.z = view.pose.position.z;
        eye.entity.rotation.v.x = view.pose.orientation.x;
        eye.entity.rotation.v.y = view.pose.orientation.y;
        eye.entity.rotation.v.z = view.pose.orientation.z;
        eye.entity.rotation.s = view.pose.orientation.w;
        eye.entity.update_matrices(&[]);
        eye.update_projection_from_tangents(view.fov);
        let camera_uniform = camera_uniform
            .get_mut(view_idx)
            .context("Cannot borrow camera uniform buffer as mutable")?;
        camera_uniform.update_view_proj(eye)?;
    }
    log::trace!("Write views");
    wgpu_context.queue.write_buffer(
        camera_buffer,
        0,
        bytemuck::cast_slice(camera_uniform.as_slice()),
    );
    Ok(())
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn get_ambient_texture(
    screen_texture: &Texture2D<Bound>,
    aspect: f32,
    stereo_mode: &StereoMode,
    wgpu_context: &WgpuContext,
    bind_group_layout: &BindGroupLayout,
) -> anyhow::Result<RoundRobinTextureBuffer<Texture2D<Bound>, 3>> {
    let height_multiplier = match stereo_mode {
        StereoMode::FullTab => 2,
        _ => 1,
    };

    let width_multiplier = match stereo_mode {
        StereoMode::FullSbs => 2,
        _ => 1,
    };
    let buffer = RoundRobinTextureBuffer::new(
        (0..3)
            .flat_map(|idx| {
                screen_texture
                    .as_render_target_with_extent(
                        format!("Ambient Texture {idx}").as_str(),
                        wgpu::Extent3d {
                            width: AMBIENT_BLUR_BASE_RES * width_multiplier,
                            height: (AMBIENT_BLUR_BASE_RES as f32 / aspect) as u32
                                * height_multiplier,
                            depth_or_array_layers: screen_texture.texture.depth_or_array_layers(),
                        },
                        SWAPCHAIN_COLOR_FORMAT.to_norm(),
                        None,
                        &wgpu_context.device,
                    )
                    .map(|texture| texture.bind_to_context(wgpu_context, bind_group_layout))
            })
            .collect::<Vec<_>>()
            .try_into()
            .ok()
            .context("Cannot create ambient texture buffer")?,
    );

    Ok(buffer)
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn check_loader_invalidation(
    current_loader: Option<usize>,
    loaders: &[Box<dyn loaders::Loader>],
    screen_invalidated: &mut bool,
) -> anyhow::Result<()> {
    if let Some(loader) = current_loader {
        if loaders
            .get(loader)
            .context("Error getting loader")?
            .is_invalid()
        {
            log::info!("Reloading app...");
            *screen_invalidated = true;
        }
    } else {
        *screen_invalidated = true;
    }

    Ok(())
}

/// Texture, aspect ratio, stereo mode, index of the loader, captured frames.
type LoadedTexture = (
    Texture2D<Unbound>,
    f32,
    Option<StereoMode>,
    usize,
    Option<CaptureSource>,
);

#[cfg_attr(feature = "profiling", profiling::function)]
fn try_to_load_texture(
    loaders: &mut [Box<dyn loaders::Loader>],
    loader_errors: &mut [Option<String>],
    wgpu_context: &WgpuContext,
    current_loader: Option<usize>,
) -> Option<LoadedTexture> {
    for (loader_idx, loader) in loaders.iter_mut().enumerate() {
        if current_loader == Some(loader_idx) {
            break;
        }

        let loaded_texture = try_loader(
            loader,
            &mut loader_errors[loader_idx],
            wgpu_context,
            loader_idx,
        );
        if loaded_texture.is_some() {
            return loaded_texture;
        }
    }
    None
}

#[cfg_attr(feature = "profiling", profiling::function)]
fn try_loader(
    loader: &mut Box<dyn Loader>,
    last_error: &mut Option<String>,
    wgpu_context: &WgpuContext,
    loader_idx: usize,
) -> Option<LoadedTexture> {
    match loader.load(
        &wgpu_context.instance,
        &wgpu_context.device,
        &wgpu_context.queue,
    ) {
        Ok(tex_source) => {
            *last_error = None;
            let aspect_ratio_multiplier = tex_source
                .stereo_mode
                .as_ref()
                .map(|stereo_mode| stereo_mode.aspect_ratio_multiplier())
                .unwrap_or(1.0);
            Some((
                tex_source.texture,
                (tex_source.width as f32 * aspect_ratio_multiplier) / tex_source.height as f32,
                tex_source.stereo_mode,
                loader_idx,
                tex_source.capture,
            ))
        }
        Err(error) => {
            // Loaders are retried all the time, only report what is new.
            let error = format!("{error:#}");
            if last_error.as_ref() != Some(&error) {
                log::warn!("Loader {loader_idx} is unavailable: {error}");
                *last_error = Some(error);
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn refresh_rate_comes_from_the_display_period() {
        assert_eq!(super::refresh_rate_millihertz(11_111_111), 90_000);
        assert_eq!(super::refresh_rate_millihertz(8_333_333), 120_000);
        assert_eq!(super::refresh_rate_millihertz(0), 0);
    }
}

#[cfg_attr(target_os = "android", ndk_glue::main(backtrace = "full"))]
pub fn main() {
    launch();
}
