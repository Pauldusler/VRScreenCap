# ![VRScreenCap](RepoAssets/banner.webp)

VRScreenCap is a very simple rust program that uses the Vulkan backend of WPGU combined with OpenXR to show a virtual screen.

## Disclaimer
This was a pet project done in a few days of work, it doesn't offer any customization options and QoL features since It was meant to do just one thing.
The application was also only tested on a limited set of geo-11 games, with an nvidia card, so different configurations could have issues.
One of the underlying components of the application (WGPU) is still in development phase and could have issues on its own.

## Supported Inputs
Right now it only supports full side-by-side 3D feeds coming from [geo-11](https://helixmod.blogspot.com/2022/06/announcing-new-geo-11-3d-driver.html)'s
DX11 games.

## How to Use
- Setup geo-11's files for the game
- In `d3dxdm.ini` set `direct_mode` to `katanga_vr`, then adjust `dm_separation` to your likings (usually 20-30 is the range for VR viewing)
- Run the game
- Start VRScreenCap

The feed should then be visible on a curved screen. In case the video feed freezes, restart VRScreenCap.
Some VR runtimes don't seem to allow for screen recentering, a future update will probably take care of this in-app.

### Recentering
You can recenter the viewer at any point in time by holding one or two hand controller near the HMD for more than 3 seconds.
Doing it with one hand will keep the screen locked to the horizon, while using two hands will allow you to also change the screen's pitch.
Recentering can also be triggered by selecting the proper options from the menu in the icon tray.

**ATTENTION**: VRScreenCap doesn't open any window on the desktop, it only appears as a tray icon (and in your VR runtime's dashboard).

Only one instance runs at a time. Starting the same program again changes nothing. Another version, other launch parameters or administrator rights replace the running instance.

### Closing it from another program
Please avoid killing the process, it would not get to release its VR and graphics resources. Send `WM_CLOSE` instead and give it a few seconds to shut down, for example with `taskkill /IM vr-screen-cap.exe` (without `/F`) or in .NET:
```csharp
if (!process.CloseMainWindow() || !process.WaitForExit(5000))
    process.Kill();
```

### Asking for the refresh rate from another program
While VRScreenCap runs, other programs should not open an OpenXR session just to find out the refresh rate of the headset, that would take the headset away from it. Send the message registered as `VRScreenCapGetRefreshRate` (`RegisterWindowMessage`) to the window of the class `VRScreenCapCloseWindow` instead. The answer is the refresh rate in millihertz, or 0 if it is not known yet.


## Settings in the headset
Press **Ctrl+F9** while playing, or choose *Open Overlay* in the tray menu. A panel with a mouse pointer of its own appears where you look, and the game does not get the mouse until you close it with **Ctrl+F9**, **Esc** or the X. Drag it at its title to move it out of the way. VRScreenCap shows the hotkey for a few seconds whenever it or a game starts.

Changes from the panel and from the tray menu are saved in `%LOCALAPPDATA%\VRScreenCap\settings.json` and apply to all games. Launch parameters take precedence over them. With `--config-file`, only that file counts and changes last until VRScreenCap is closed. *Default settings* in the panel forgets everything you changed about screen and picture.

The panel and the tray menu are in English or German, like Windows. The *System* page of the panel lets you choose the language. For another one, copy `lang/de/LC_MESSAGES/vr-screen-cap.po` to a folder with its code, translate it and add it to `LANGUAGES` in `src/language.rs`.

Good to know:
- If only the game runs as administrator, Windows does not let VRScreenCap use the mouse. The panel then offers to restart VRScreenCap as administrator with **Ctrl+F10**; the tray menu can do the same.
- Games that read the mouse with DirectInput or in the background may still react to it.
- The panel closes by itself if nobody can see it, for example because you took the headset off.

[![Made with Slint](https://raw.githubusercontent.com/slint-ui/slint/master/logo/MadeWithSlint-logo-light.svg)](https://slint.dev)

## Launch Parameters

VR-Screen-Cap offers a few configuration launch parameters (all of them are optional):
```
vr-screen-cap.exe [OPTIONS]
  OPTIONS:
    --x-curvature=0.4
    --y-curvature=0.08
    --swap-eyes=true
    --flip-x=false
    --flip-y=false
    --distance=20.0
    --scale=10.0
    --ambient=true
    --smooth=true
    --layer=true
    --skip-steamvr=true
    --no-input=false
    --frame-sync=buffered
    --capture-delay-ms=0
    --pacing-stats
    --config-file=<file-path>
```
Where every distance is in meters. The effects of horizontal and vertical curvature are summed together, with a curvature of 1.0 the center of the screen will be bent inwards of about half its size.

You normally do not need this, because changes made in the headset are saved automatically. A json configuration file can be provided and it will be watched for changes, the structure of the json config is similar to the launch parameters:
```json
{
    "distance" : 20.0,
    "scale": 10.0,
    "x_curvature": 0.4,
    "y_curvature": 0.08
}
```

### Smooth filter
A 4K screen has about twice as many pixels per direction as the headset can show at the default size. `--smooth=true` (default) averages them, so that text stays calm when you move your head. `--smooth=false` only reads the nearest pixels, which is crisper but shimmers.

### Sharp layer
With `--layer=true` (default) the screen is handed to the VR runtime as a layer of its own, which resamples it once instead of twice and keeps text sharper. A layer has no vertical curvature. VRScreenCap draws the screen itself, as with `--layer=false`, if the runtime has no curved layers, if `--smooth=false` is set or if the horizontal curvature is negative. If the runtime rejected the layer, *Reload Screen* in the tray menu tries it again. It also does so with SteamVR as the runtime: SteamVR resamples layers once more, so they cost more there without being sharper. VRScreenCap uses slightly larger eye images and sharpens them instead.

The headset has fewer pixels than a 4K desktop at the default size. For more detail, make the screen appear larger with a lower `--distance` or a higher `--scale`.

### SteamVR
If SteamVR is the active OpenXR runtime and a Meta headset is connected through Link, SteamVR only passes the picture on to Meta's runtime. That costs sharpness, GPU time and several hundred MB of video memory. With `--skip-steamvr=true` (default) VRScreenCap uses Meta's runtime directly in this case. The setting in Windows stays as it is, and VRScreenCap falls back to SteamVR if Meta's runtime finds no headset. Set `--skip-steamvr=false` if you want SteamVR's dashboard or overlays while watching.

OpenXR does not allow this choice to programs that run as administrator, so VRScreenCap uses SteamVR then. The option is read at startup and is called `skip_steamvr` in the json configuration.

### Frame pacing
The game and the headset run on separate clocks. Even at the same nominal rate they drift apart, which shows up as phases of stutter when the headset reads the shared image just as the game replaces it.

- `--frame-sync=buffered` (default) copies every frame when the game signals it (`Local\KatangaFrameReady`, sent by [UU3D](https://github.com/oneup03/UU3D)) and evens out jitter with a short queue. This adds roughly 1-2 frames of latency, with the plugin below up to 3. A single frame is still repeated or skipped each time the clocks have drifted apart by a whole frame. Sources without the signal are shown as with `direct`.
- `--frame-sync=direct` reads the shared image whenever the headset needs a frame: lowest latency, no protection against stutter or tearing.
- `--capture-delay-ms=<0-20>` waits between the signal and the copy. Better than guessing a time is the plugin below, which signals when the frame is drawn.
- `--pacing-stats` writes a line to `logs/output.log` every 10 seconds: frame intervals of game and headset, repeated and skipped frames, average queue length, missed headset frames, headset frames the GPU had not finished one frame later, and how long a copy took. With the plugin below, also how long the GPU took to draw a frame after the game submitted it, and how many repeats and skips there would have been without waiting for that. With `direct`, repeated and skipped frames are estimated from the signal.

These options are read at startup. In the json configuration they are called `frame_sync`, `capture_delay_ms` and `pacing_stats`. The buffer takes six copies of the shared image in video memory, about 400 MB at 4K per eye, and seven with the plugin.

UU3D sends its signal when a frame is submitted, not when the GPU has drawn it (except with its frame generation on DX12). As soon as the GPU is a millisecond or two behind, the copy overtakes the drawing and gets the previous frame. If the load varies around that point, or around the time of a whole frame, frames are shown twice or skipped although the frame rate is steady. The plugin in [uu3d-plugin](uu3d-plugin) sends a second signal (`Local\KatangaFrameDrawn`) when the frame is drawn, and VRScreenCap prefers it. `KatangaFrameDrawn.dll` comes with the Windows download, next to the program. Copy it to `%APPDATA%\UU3D\<game>\plugins`, or build it yourself as described in [CMakeLists.txt](uu3d-plugin/CMakeLists.txt). Do not use it together with UU3D's frame generation.

For UU3D, set *VSync Override* to *Use In-Game Setting*, turn off VSync in the game and *Uncap Framerate* in UU3D, and limit the game to the headset rate with a single frame limiter (e.g. `t.MaxFPS=72`). *No-Tear Fast* replaces `t.MaxFPS` with a cap based on the monitor's refresh rate, *Force On* and *Force 1/2* tie the game to the monitor. With *Synchronized Sequential* or *Alternating* the game needs twice the headset rate, e.g. 144 fps for 72 Hz.

## Build Info

### Windows
The release version published here were compiled with the following configuration:
```
cargo build --release --no-default-features --features dist
```
With CMake 4 or newer, set the environment variable `CMAKE_POLICY_VERSION_MINIMUM=3.5` first.

### Android Targets
Standalone is still in experimental phase:
1. Install *cargo-apk* `cargo install cargo-apk`
2. Add android targets to your rust installation `rustup target add aarch64-linux-android`
3. Build through `cargo apk build --no-default-features --features dist`

## WMR Users Disclaimer

This application uses Vulkan as its backend. To the best of my knowledge WMR still doesn't support OpenXR Vulkan applications so this one won't work out of the box for you. You can try to run VR Screen Cap through projects like [OpenXR-Vk-D3D12](https://github.com/mbucchia/OpenXR-Vk-D3D12) but I can't guarantee It'll work.
