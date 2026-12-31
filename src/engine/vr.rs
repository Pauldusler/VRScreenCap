use std::{
    ffi::{c_char, CStr},
    sync::Mutex,
};

use anyhow::{bail, Context};
use ash::vk::{self, Handle, QueueGlobalPriorityKHR};

use openxr as xr;
use wgpu::Device;
use wgpu_hal as hal;
use xr::SystemId;

use crate::{engine::swapchain::SwapchainCreationInfo, utils::commands::AppState};

#[cfg(target_os = "windows")]
use super::runtime_choice;
use super::{
    formats::InternalColorFormat, swapchain::Swapchain, WgpuContext, WgpuLoader, WgpuRunner,
    TARGET_VULKAN_VERSION,
};

pub struct OpenXRContext {
    pub entry: openxr::Entry,
    pub instance: openxr::Instance,
    pub props: openxr::InstanceProperties,
    pub system: openxr::SystemId,
    pub blend_mode: openxr::EnvironmentBlendMode,
    /// The runtime can show curved layers.
    pub cylinder_layers: bool,
    pub max_swapchain_size: (u32, u32),
    /// Mipmap levels that the images of a layer may have.
    pub max_layer_levels: u32,
    /// Whether the runtime resamples a screen layer only once. Otherwise it costs more
    /// than drawing the screen into the eye images and is not sharper.
    pub sharp_layers: bool,
    /// How much to sharpen the screen in the eye images.
    pub eye_sharpness: f32,
}

pub const VIEW_TYPE: openxr::ViewConfigurationType = openxr::ViewConfigurationType::PRIMARY_STEREO;
pub const VIEW_COUNT: u32 = 2;
pub const SWAPCHAIN_COLOR_FORMAT: InternalColorFormat = InternalColorFormat::Bgra8UnormSrgb;

fn is_steamvr(runtime_name: &str) -> bool {
    runtime_name.starts_with("SteamVR")
}

/// SteamVR 2.19.7 loses the Vulkan device as soon as it gets a layer with mipmaps.
fn max_layer_levels(runtime_name: &str) -> u32 {
    if is_steamvr(runtime_name) {
        1
    } else {
        u32::MAX
    }
}

/// For headsets with a runtime of their own, like Meta's, SteamVR's pictures are resampled
/// once more. This makes up for the blur.
fn eye_sharpness(runtime_name: &str) -> f32 {
    if is_steamvr(runtime_name) {
        1.0
    } else {
        0.0
    }
}

/// How much larger the eye images become on SteamVR, and the width where this ends.
/// Larger ones are a little sharper, but take video memory that games need: 1.5 times
/// the size made a game drop from 72 to 30 fps on a card with 16 GB.
const STEAMVR_EYE_SCALE: f32 = 1.2;
const STEAMVR_EYE_WIDTH: u32 = 3200;

/// For headsets with a runtime of their own, like Meta's, SteamVR draws all layers into
/// pictures as large as our eye images, and the other runtime resamples them. At the
/// recommended size that blurs even a sharp screen layer.
fn eye_image_size(runtime_name: &str, recommended: (u32, u32), max_size: (u32, u32)) -> (u32, u32) {
    if !is_steamvr(runtime_name) {
        return recommended;
    }
    let (width, height) = (recommended.0 as f32, recommended.1 as f32);
    let scale = STEAMVR_EYE_SCALE
        .min(STEAMVR_EYE_WIDTH as f32 / width)
        .min(max_size.0 as f32 / width)
        .min(max_size.1 as f32 / height)
        .max(1.0);
    ((width * scale) as u32, (height * scale) as u32)
}

#[cfg(not(feature = "dist"))]
pub fn openxr_layers() -> [&'static str; 0] {
    [] //TODO: ["VK_LAYER_KHRONOS_validation"]
}

#[cfg(feature = "dist")]
pub fn openxr_layers() -> [&'static str; 0] {
    []
}

/// The instance, what the runtime says about itself, and whether it has curved layers.
type CreatedInstance = (openxr::Instance, openxr::InstanceProperties, bool);

fn create_instance(entry: &openxr::Entry) -> anyhow::Result<CreatedInstance> {
    let available_extensions = entry.enumerate_extensions()?;
    log::info!("Available extensions: {:?}", available_extensions);
    assert!(available_extensions.khr_vulkan_enable2);

    let mut enabled_extensions = openxr::ExtensionSet::default();
    enabled_extensions.khr_vulkan_enable2 = true;
    enabled_extensions.khr_composition_layer_cylinder =
        available_extensions.khr_composition_layer_cylinder;

    #[cfg(target_os = "android")]
    {
        assert!(available_extensions.khr_android_create_instance);
        enabled_extensions.khr_android_create_instance = true;
    }
    log::info!("Enabled extensions: {:?}", enabled_extensions);

    #[cfg(not(feature = "dist"))]
    {
        for layer in entry.enumerate_layers()? {
            log::info!(
                "[OPENXR] Found layer: {} {:?}",
                layer.layer_name,
                layer.spec_version
            );
        }
    }

    log::info!("Loading OpenXR Runtime...");
    let instance = entry.create_instance(
        &openxr::ApplicationInfo {
            application_name: "VR Screen Viewer",
            application_version: 0,
            engine_name: "void*",
            engine_version: 0,
        },
        &enabled_extensions,
        &openxr_layers(),
    )?;

    let props = instance.properties()?;
    log::info!(
        "loaded OpenXR runtime: {} {}",
        props.runtime_name,
        props.runtime_version
    );
    let cylinder_layers = enabled_extensions.khr_composition_layer_cylinder;
    Ok((instance, props, cylinder_layers))
}

/// Meta's runtime if SteamVR is active, but only passes the picture on to it.
#[cfg(target_os = "windows")]
fn create_meta_instance(entry: &openxr::Entry) -> Option<CreatedInstance> {
    let manifest = runtime_choice::meta_behind_steamvr()?;
    runtime_choice::use_runtime(Some(&manifest));
    let created = create_instance(entry).and_then(|created| {
        // Fails unless a headset is connected this way.
        created.0.system(openxr::FormFactor::HEAD_MOUNTED_DISPLAY)?;
        Ok(created)
    });
    match created {
        Ok(created) => {
            log::info!("Using the headset's own runtime instead of SteamVR");
            Some(created)
        }
        Err(err) => {
            log::info!("Using SteamVR, Meta's runtime has no headset: {err:#}");
            runtime_choice::use_runtime(None);
            None
        }
    }
}

#[cfg_attr(feature = "profiling", profiling::function)]
pub fn enable_xr_runtime(
    app_state: &Mutex<AppState>,
    skip_steamvr: bool,
) -> anyhow::Result<OpenXRContext> {
    #[cfg(not(target_os = "android"))]
    let entry = openxr::Entry::linked();
    #[cfg(target_os = "android")]
    let entry = unsafe { openxr::Entry::load()? };

    #[cfg(target_os = "android")]
    entry.initialize_android_loader()?;

    #[cfg(target_os = "windows")]
    let direct = skip_steamvr.then(|| create_meta_instance(&entry)).flatten();
    #[cfg(not(target_os = "windows"))]
    let direct = None;
    let (instance, props, cylinder_layers) = match direct {
        Some(created) => created,
        None => create_instance(&entry)?,
    };

    // Request a form factor from the device (HMD, Handheld, etc.)
    let system = loop {
        match instance.system(openxr::FormFactor::HEAD_MOUNTED_DISPLAY) {
            Ok(system) => break system,
            Err(err) => {
                if err != openxr::sys::Result::ERROR_FORM_FACTOR_UNAVAILABLE {
                    return Err(err.into());
                }
            }
        }
        if app_state.lock().is_ok_and(|state| state.quit_requested()) {
            bail!("Asked to quit while waiting for a headset");
        }
        log::warn!("No HMD detected, trying again in 1 second");
        std::thread::sleep(std::time::Duration::from_secs(1));
    };

    // Check what blend mode is valid for this device (opaque vs transparent displays). We'll just
    // take the first one available!
    let blend_mode = instance.enumerate_environment_blend_modes(system, VIEW_TYPE)?[0];

    log::info!(
        "Created OpenXR context with : {:?} {:?}",
        system,
        blend_mode
    );

    let graphics = instance.system_properties(system)?.graphics_properties;

    let max_layer_levels = max_layer_levels(&props.runtime_name);
    let sharp_layers = !is_steamvr(&props.runtime_name);
    let eye_sharpness = eye_sharpness(&props.runtime_name);
    if max_layer_levels == 1 {
        log::info!("Layers get no mipmaps, this runtime cannot handle them");
    }

    Ok(OpenXRContext {
        entry,
        instance,
        props,
        system,
        blend_mode,
        cylinder_layers,
        max_swapchain_size: (
            graphics.max_swapchain_image_width,
            graphics.max_swapchain_image_height,
        ),
        max_layer_levels,
        sharp_layers,
        eye_sharpness,
    })
}

#[cfg(feature = "dist")]
fn instance_flags() -> hal::InstanceFlags {
    hal::InstanceFlags::empty()
}

#[cfg(not(feature = "dist"))]
fn instance_flags() -> hal::InstanceFlags {
    hal::InstanceFlags::VALIDATION | hal::InstanceFlags::DEBUG
}

#[cfg(not(feature = "dist"))]
fn vulkan_layers() -> Vec<*const c_char> {
    let layer_names = [CStr::from_bytes_with_nul(b"VK_LAYER_KHRONOS_validation\0").unwrap()];
    layer_names
        .iter()
        .map(|raw_name| raw_name.as_ptr())
        .collect()
}

#[cfg(not(feature = "dist"))]
fn populate_debug_messenger_create_info() -> Option<vk::DebugUtilsMessengerCreateInfoEXT> {
    use std::ptr;

    use crate::utils::validation;

    Some(vk::DebugUtilsMessengerCreateInfoEXT {
        s_type: vk::StructureType::DEBUG_UTILS_MESSENGER_CREATE_INFO_EXT,
        p_next: ptr::null(),
        flags: vk::DebugUtilsMessengerCreateFlagsEXT::empty(),
        message_severity: vk::DebugUtilsMessageSeverityFlagsEXT::WARNING |
            // vk::DebugUtilsMessageSeverityFlagsEXT::VERBOSE |
            // vk::DebugUtilsMessageSeverityFlagsEXT::INFO |
            vk::DebugUtilsMessageSeverityFlagsEXT::ERROR,
        message_type: vk::DebugUtilsMessageTypeFlagsEXT::GENERAL
            | vk::DebugUtilsMessageTypeFlagsEXT::PERFORMANCE
            | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION,
        pfn_user_callback: Some(validation::debug_callback),
        p_user_data: ptr::null_mut(),
    })
}

#[cfg(not(feature = "dist"))]
fn setup_debug_utils(
    entry: &ash::Entry,
    instance: &ash::Instance,
) -> (
    Option<ash::extensions::ext::DebugUtils>,
    Option<vk::DebugUtilsMessengerEXT>,
) {
    let debug_utils_loader = ash::extensions::ext::DebugUtils::new(entry, instance);
    let messenger_ci = populate_debug_messenger_create_info().unwrap();

    let utils_messenger = unsafe {
        debug_utils_loader
            .create_debug_utils_messenger(&messenger_ci, None)
            .expect("Debug Utils Callback")
    };

    (Some(debug_utils_loader), Some(utils_messenger))
}

#[cfg(feature = "dist")]
fn vulkan_layers() -> Vec<*const c_char> {
    vec![]
}

#[cfg(feature = "dist")]
fn populate_debug_messenger_create_info() -> Option<vk::DebugUtilsMessengerCreateInfoEXT> {
    None
}

#[cfg(feature = "dist")]
fn setup_debug_utils(
    _entry: &ash::Entry,
    _instance: &ash::Instance,
) -> (
    Option<ash::extensions::ext::DebugUtils>,
    Option<vk::DebugUtilsMessengerEXT>,
) {
    (None, None)
}

impl WgpuLoader for OpenXRContext {
    fn load_wgpu(&mut self) -> anyhow::Result<super::WgpuContext> {
        // OpenXR wants to ensure apps are using the correct graphics card and Vulkan features and
        // extensions, so the instance and device MUST be set up before Instance::create_session.

        let wgpu_limits = wgpu::Limits::default();

        let wgpu_features = wgpu::Features::MULTIVIEW;
        let vk_target_version = TARGET_VULKAN_VERSION; // Vulkan 1.1 guarantees multiview support
        let vk_target_version_xr = xr::Version::new(1, 1, 0);

        let reqs = self
            .instance
            .graphics_requirements::<xr::Vulkan>(self.system)?;

        if vk_target_version_xr < reqs.min_api_version_supported
            || vk_target_version_xr.major() > reqs.max_api_version_supported.major()
        {
            bail!(
                "OpenXR runtime requires Vulkan version > {}, < {}.0.0",
                reqs.min_api_version_supported,
                reqs.max_api_version_supported.major() + 1
            );
        }

        let vk_entry = unsafe { ash::Entry::load()? };
        log::info!("Successfully loaded Vulkan entry");

        let vk_app_info = vk::ApplicationInfo::builder()
            .application_version(0)
            .engine_version(0)
            .api_version(vk_target_version);

        let flags = instance_flags();

        let instance_extensions = <hal::api::Vulkan as hal::Api>::Instance::desired_extensions(
            &vk_entry,
            vk_target_version,
            flags,
        )?;

        log::info!("Requested instance extensions: {:?}", instance_extensions);
        let instance_extensions_ptrs: Vec<_> =
            instance_extensions.iter().map(|x| x.as_ptr()).collect();

        #[cfg(not(feature = "dist"))]
        {
            for layer in vk_entry.enumerate_instance_layer_properties()? {
                log::info!(
                    "[VULKAN] Found layer: {} {:?}",
                    String::from_utf8_lossy(unsafe {
                        &*(layer.layer_name.as_ref() as *const _ as *const [u8])
                    }),
                    layer.spec_version
                );
            }
        }

        let instance_layers = vulkan_layers();

        // This create info used to debug issues in vk::createInstance and vk::destroyInstance.
        let mut debug_info = populate_debug_messenger_create_info();

        let mut create_info = vk::InstanceCreateInfo::builder()
            .application_info(&vk_app_info)
            .enabled_extension_names(&instance_extensions_ptrs)
            .enabled_layer_names(&instance_layers);

        if let Some(debug_info) = &mut debug_info {
            create_info = create_info.push_next(debug_info);
        }

        let vk_instance = unsafe {
            let vk_instance = self
                .instance
                .create_vulkan_instance(
                    self.system,
                    std::mem::transmute(vk_entry.static_fn().get_instance_proc_addr),
                    &create_info as *const _ as *const _,
                )
                .context("XR error creating Vulkan instance")?
                .map_err(vk::Result::from_raw)
                .context("Vulkan error creating Vulkan instance")?;
            ash::Instance::load(
                vk_entry.static_fn(),
                vk::Instance::from_raw(vk_instance as _),
            )
        };

        log::info!("Successfully created Vulkan instance");

        let (debug_utils, debug_messenger) = setup_debug_utils(&vk_entry, &vk_instance);

        let vk_physical_device = vk::PhysicalDevice::from_raw(unsafe {
            self.instance
                .vulkan_graphics_device(self.system, vk_instance.handle().as_raw() as _)?
                as _
        });

        let vk_device_properties =
            unsafe { vk_instance.get_physical_device_properties(vk_physical_device) };
        if vk_device_properties.api_version < vk_target_version {
            unsafe { vk_instance.destroy_instance(None) };
            panic!("Vulkan phyiscal device doesn't support version 1.1");
        }

        log::info!(
            "Got Vulkan physical device with properties {:?}",
            vk_device_properties
        );

        let queue_family_index = unsafe {
            vk_instance
                .get_physical_device_queue_family_properties(vk_physical_device)
                .into_iter()
                .enumerate()
                .find_map(|(queue_family_index, info)| {
                    if info.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                        Some(queue_family_index as u32)
                    } else {
                        None
                    }
                })
                .context("Vulkan device has no graphics queue")?
        };

        log::info!("Got Vulkan queue family index {}", queue_family_index);

        let hal_instance = unsafe {
            <hal::api::Vulkan as hal::Api>::Instance::from_raw(
                vk_entry.clone(),
                vk_instance.clone(),
                vk_target_version,
                0,
                None,
                instance_extensions,
                flags,
                false,
                Some(Box::new(())),
            )?
        };
        let hal_exposed_adapter = hal_instance
            .expose_adapter(vk_physical_device)
            .context("Cannot expose WGpu-Hal adapter")?;

        log::info!("Created WGPU-HAL instance and adapter");

        let device_create_info = VkDeviceCreateInfo {
            xr_instance: &self.instance.clone(),
            system_id: self.system,
            hal_exposed_adapter: &hal_exposed_adapter,
            wgpu_features,
            queue_family_index,
            vk_entry: &vk_entry,
            vk_physical_device,
            vk_instance: &vk_instance,
        };

        // The compositor deadline is easily missed behind a busy game, so ask for a
        // queue that gets ahead of it. High priorities may need privileges we do not
        // have: step down until one is granted.
        let (device_extensions, vk_device) = [
            QueueGlobalPriorityKHR::REALTIME,
            QueueGlobalPriorityKHR::HIGH,
        ]
        .into_iter()
        .find_map(
            |priority| match create_vk_device(device_create_info, Some(priority)) {
                Ok(created) => {
                    log::info!("Vulkan queue priority: {:?}", priority);
                    Some(created)
                }
                Err(err) => {
                    log::warn!(
                        "Vulkan queue priority {:?} not granted: {:#}",
                        priority,
                        err
                    );
                    None
                }
            },
        )
        .map_or_else(|| create_vk_device(device_create_info, None), Ok)?;

        let vk_device_ptr = vk_device.handle().as_raw();
        log::info!("Successfully created Vulkan device");

        let hal_device = unsafe {
            hal_exposed_adapter.adapter.device_from_raw(
                vk_device,
                true, //    TODO: is this right?
                &device_extensions,
                wgpu_features,
                queue_family_index,
                0,
            )?
        };

        log::info!("Successfully created WGPU-HAL device from vulkan device");

        let wgpu_instance =
            unsafe { wgpu::Instance::from_hal::<wgpu_hal::api::Vulkan>(hal_instance) };
        let wgpu_adapter = unsafe { wgpu_instance.create_adapter_from_hal(hal_exposed_adapter) };
        let (wgpu_device, wgpu_queue) = unsafe {
            wgpu_adapter.create_device_from_hal(
                hal_device,
                &wgpu::DeviceDescriptor {
                    features: wgpu_features,
                    limits: wgpu_limits,
                    label: None,
                },
                None,
            )?
        };

        log::info!("Successfully created WGPU context");

        log::info!(
            "Queue timestamp period: {}",
            wgpu_queue.get_timestamp_period()
        );

        Ok(super::WgpuContext {
            instance: wgpu_instance,
            device: wgpu_device,
            physical_device: wgpu_adapter,
            queue: wgpu_queue,
            family_queue_index: queue_family_index,
            vk_entry,
            vk_device_ptr,
            vk_instance_ptr: vk_instance.handle().as_raw(),
            vk_phys_device_ptr: vk_physical_device.as_raw(),
            debug_messenger,
            debug_utils,
        })
    }
}

impl Drop for WgpuContext {
    fn drop(&mut self) {
        if let (Some(debug_messenger), Some(debug_utils_loader)) =
            (self.debug_messenger, self.debug_utils.take())
        {
            unsafe {
                debug_utils_loader.destroy_debug_utils_messenger(debug_messenger, None);
            }
        }
    }
}

impl WgpuRunner for OpenXRContext {
    fn run(&mut self, _wgpu_context: &super::WgpuContext) {
        todo!()
    }
}

impl OpenXRContext {
    #[cfg_attr(feature = "profiling", profiling::function)]
    pub fn create_swapchain(
        &self,
        xr_session: &openxr::Session<openxr::Vulkan>,
        device: &Device,
    ) -> anyhow::Result<(Swapchain, vk::Extent2D)> {
        log::info!("Creating OpenXR swapchain");

        // Fetch the views we need to render to (the eye screens on the HMD)
        let views = self
            .instance
            .enumerate_view_configuration_views(self.system, VIEW_TYPE)?;
        assert_eq!(views.len(), VIEW_COUNT as usize);
        assert_eq!(views[0], views[1]);

        // Create the OpenXR swapchain
        let recommended = (
            views[0].recommended_image_rect_width,
            views[0].recommended_image_rect_height,
        );
        let (width, height) = eye_image_size(
            &self.props.runtime_name,
            recommended,
            (
                views[0].max_image_rect_width,
                views[0].max_image_rect_height,
            ),
        );
        log::info!("Eye images: {width}x{height}, recommended {recommended:?}");
        let resolution = vk::Extent2D { width, height };

        //TODO: Enumerate swapchain formats and pick the best one, remember that WGPU gamma corrects everything
        let color_swapchain = Swapchain::new(
            "OpenXR Swapchain Image",
            xr_session,
            device,
            SwapchainCreationInfo {
                resolution,
                format: SWAPCHAIN_COLOR_FORMAT,
                view_format: Some(SWAPCHAIN_COLOR_FORMAT.to_norm()),
                usage_flags: openxr::SwapchainUsageFlags::COLOR_ATTACHMENT,
                view_count: VIEW_COUNT,
            },
        )?;

        if color_swapchain.is_empty() {
            return Err(anyhow::anyhow!("No swapchain images"));
        }

        Ok((color_swapchain, resolution))
    }
}

#[derive(Clone, Copy)]
struct VkDeviceCreateInfo<'a> {
    xr_instance: &'a openxr::Instance,
    system_id: SystemId,
    hal_exposed_adapter: &'a hal::ExposedAdapter<hal::vulkan::Api>,
    wgpu_features: wgpu::Features,
    queue_family_index: u32,
    vk_entry: &'a ash::Entry,
    vk_physical_device: vk::PhysicalDevice,
    vk_instance: &'a ash::Instance,
}

fn create_vk_device(
    create_info: VkDeviceCreateInfo<'_>,
    global_queue_priority: Option<QueueGlobalPriorityKHR>,
) -> anyhow::Result<(Vec<&'static CStr>, ash::Device)> {
    let VkDeviceCreateInfo {
        xr_instance,
        system_id,
        hal_exposed_adapter,
        wgpu_features,
        queue_family_index,
        vk_entry,
        vk_physical_device,
        vk_instance,
    } = create_info;

    let mut device_extensions = hal_exposed_adapter
        .adapter
        .required_device_extensions(wgpu_features);
    #[cfg(target_os = "windows")]
    device_extensions.push(ash::extensions::khr::ExternalMemoryWin32::name());
    if global_queue_priority.is_some() {
        // The requested priority only counts with the extension enabled.
        let extension =
            unsafe { vk_instance.enumerate_device_extension_properties(vk_physical_device) }?
                .iter()
                .map(|extension| unsafe { CStr::from_ptr(extension.extension_name.as_ptr()) })
                .find_map(|name| {
                    [
                        vk::KhrGlobalPriorityFn::name(),
                        vk::ExtGlobalPriorityFn::name(),
                    ]
                    .into_iter()
                    .find(|&known| known == name)
                })
                .context("The driver does not support global queue priorities")?;
        device_extensions.push(extension);
    }
    log::info!("Requested device extensions: {:?}", device_extensions);
    let mut priority_info = vk::DeviceQueueGlobalPriorityCreateInfoKHR::builder()
        .global_priority(global_queue_priority.unwrap_or(QueueGlobalPriorityKHR::MEDIUM));
    let mut family_info = vk::DeviceQueueCreateInfo::builder()
        .queue_family_index(queue_family_index)
        .queue_priorities(&[1.0]);

    if global_queue_priority.is_some() {
        family_info = family_info.push_next(&mut priority_info);
    }

    let device_extensions_ptrs = device_extensions
        .iter()
        .map(|x| x.as_ptr())
        .collect::<Vec<_>>();
    let mut enabled_features = hal_exposed_adapter
        .adapter
        .physical_device_features(&device_extensions, wgpu_features);
    let mut multiview_params = vk::PhysicalDeviceMultiviewFeatures {
        multiview: vk::TRUE,
        ..Default::default()
    };
    let device_create_info = enabled_features
        .add_to_device_create_builder(vk::DeviceCreateInfo::builder())
        .queue_create_infos(std::slice::from_ref(&family_info))
        .enabled_extension_names(&device_extensions_ptrs)
        .push_next(&mut multiview_params);
    let vk_device = {
        unsafe {
            let vk_device = xr_instance
                .create_vulkan_device(
                    system_id,
                    std::mem::transmute(vk_entry.static_fn().get_instance_proc_addr),
                    vk_physical_device.as_raw() as _,
                    &device_create_info as *const _ as *const _,
                )
                .context("XR error creating Vulkan device")?
                .map_err(vk::Result::from_raw)
                .context("Vulkan error creating Vulkan device")?;

            log::info!("Creating ash vulkan device device from native");
            ash::Device::load(vk_instance.fp_v1_0(), vk::Device::from_raw(vk_device as _))
        }
    };
    Ok((device_extensions, vk_device))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_steamvr_gets_layers_without_mipmaps() {
        assert_eq!(max_layer_levels("SteamVR/OpenXR"), 1);
        assert!(max_layer_levels("Oculus") > 1);
        assert!(max_layer_levels("VirtualDesktopXR") > 1);
    }

    #[test]
    fn only_steamvr_gets_larger_eye_images() {
        let max = (8192, 8192);
        let quest = (2064, 2272);
        assert_eq!(eye_image_size("Oculus", quest, max), quest);
        assert_eq!(eye_image_size("SteamVR/OpenXR", quest, max), (2476, 2726));
        // Already large, by the user's choice.
        assert_eq!(
            eye_image_size("SteamVR/OpenXR", (4400, 4800), max),
            (4400, 4800)
        );
        assert_eq!(eye_image_size("SteamVR/OpenXR", quest, quest), quest);
        let (width, height) = eye_image_size("SteamVR/OpenXR", (3000, 3000), max);
        assert_eq!((width, height), (3200, 3200));
    }
}
