use std::env::var;
use std::io;
#[cfg(windows)]
use winres::WindowsResource;

fn main() -> io::Result<()> {
    if var("CARGO_CFG_TARGET_OS")
        .map(|target_os| target_os == "windows")
        .unwrap_or(false)
    {
        #[cfg(windows)]
        {
            WindowsResource::new()
                // This path can be absolute, or relative to your crate root.
                .set_icon_with_id("assets/icon.ico", "tray-icon")
                .compile()?;
            // The tray menu uses the same translations, and it has no contexts.
            let config = slint_build::CompilerConfiguration::new()
                .with_bundled_translations("lang")
                .with_default_translation_context(slint_build::DefaultTranslationContext::None);
            slint_build::compile_with_config("ui/overlay.slint", config)
                .map_err(io::Error::other)?;
        }
    }

    // On Android, we must ensure that we're dynamically linking against the C++ standard library.
    // For more details, see https://github.com/rust-windowing/android-ndk-rs/issues/167
    if var("TARGET")
        .map(|target| target == "aarch64-linux-android")
        .unwrap_or(false)
    {
        println!("cargo:rustc-link-lib=dylib=c++");
    }

    Ok(())
}
