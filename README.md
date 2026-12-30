# dimwm
###### an expansion of what a wm can be

## important warning
this is ***entirely vibecoded software*** with an ***experimental concept***. i'm serious, this has not been tested anywhere outside of my(and very few people's) own PC.

you probably **WILL NOT** be able to daily drive this. i myself do, but 3d workspaces are an experiment not a thing proven to be daily drivable.

if you do decide to daily this, good luck and thank you.

## what it is

**dimwm** is an experimental 3d wayland compositor, written in rust using smithay. the main point is to expand one dimension further from other compositors: when [niri](https://github.com/niri-wm/niri) made 1d possible and [driftwm](https://github.com/malbiruk/driftwm) made 2d possible, dimwm attempts to make 3d possible.

the only few 3D compositors i've seen are far from being fully realized. dimwm attempts to fix that - you get complete freedom in moving and rotating both your windows and your camera.

## configuration and compiling

dimwm stores its config file in `$HOME/.config/dimwm/config.toml`. it's quite easy to understand, but in case, here's what some parts mean:

- `mod = "super"` : specifies what the `Mod` key is an alias to in keybinds

- `fps = X` : specifies a capped framerate. 0 implies the maximum your monitor can produce.

- `audioserver = "pipewire" | "pulseaudio"` : chooses the audio backend for the panel volume/mute controls and recordings. `pipewire` (default) uses `wpctl` and `pw-record`; `pulseaudio` uses `pactl` and `parec`. It can also be toggled in Settings → Appearance → `AUDIO`; the panel poller updates immediately, recordings use the value active when recording starts.
- `window_size = [X,Y]` : specifies width and height of a window spawned by default.

- `spawn_dist = X.X` : distance of a window spawned by default from the camera, default to around 2

- `bg_shader = "X"` : path to a GLSL shader used as the background for dimwm

- `bg_shader_scale = X.X` : render scale of the background shader relative to the output size (default `0.25`, i.e. quarter resolution; `1.0` is full res, `"50%"` also works). Lower values are much cheaper on the GPU but blurrier.
- Switching shaders at runtime: `bind = Mod + Alt, 1, switch-shader ~/.config/dimwm/dark.glsl` loads another GLSL file live and resets the shader `u_time` to 0; `switch-shader-notimereset <path>` switches without resetting the shader timer (window/HUD animations are unaffected either way). Paths support `~/` and are relative to the dimwm config directory when not absolute. Note: this changes the active shader in memory; `bg_shader` in `config.toml` is only changed when you edit the file/reload config.
- Optional shader ambient sounds: next to a shader `foo.glsl`, dimwm looks for `foo.once.ogg` (played once when the shader is activated/switched) and `foo.loop.ogg` (looped while that shader is active); either or both files are optional and missing ones are skipped. Playback uses `ffplay` gaplessly, with `pw-play`/`paplay` as fallback; switching shaders stops the previous shader's sounds.

- `autostart = "CMD"` : command launched once when dimwm starts (shell syntax, with `WAYLAND_DISPLAY` set). Repeat the key for multiple commands, or use a list: `autostart = ["waybar", "mako"]` (multiline lists work too).

- `bind = Mod + Alt, Space, panel_menu` : toggles the floating camera-attached 3D panel (default `Mod+Alt+Space`). Instead of a static screen overlay it flies in around the camera with spring physics, can be placed on any side (`panel_side = top|right|bottom|left`), resized (`panel_width`) and its elements/order customized (`panel_elements = ["launcher", "clock", "tray", "network", "audio", "brightness", "battery", "apps", "settings"]`). It contains the tray icons, NetworkManager, PulseAudio/brightness sliders, battery, clock/date, app launcher, running app icons and a settings button. Vertical panels (`left`/`right`) are slim bars whose width equals the single-row horizontal panel height (~82px); `panel_width` applies only to horizontal panels, while `panel_height` controls the vertical panel's length along the screen edge (`panel_width_mode` then acts as its height mode: fixed / fit_content / whole_screen). `panel_side = "center"` restores the classic radial ring menu (center clock/apps button, tray/network/audio/brightness/battery ring, running-app ring, app launcher overlay, spring animations) as a separate mode; it is selected in Settings → Appearance → `SIDE` (`CENTER`). In vertical orientation the settings/apps panels keep a content-derived width (analogous to the content-derived height of the horizontal settings panel) so settings remain readable; volume and brightness sliders switch to vertical sliders inside the slim bar. Elements bounce and slide in with a stagger when the panel opens, pop with a springy overshoot on hover, and tray/attention items pulse.
- `bind = Mod + Alt, Space, ring_menu` : accepted alias for `panel_menu` (also `ringmenu`, `radial_menu`, `menu`). Items bounce in with a stagger when it opens and pop with a springy overshoot on hover; tray items needing attention pulse.

- `bind = Mod, O, overview` : toggles the overview (default `Mod+O`): every open window flies into a grid in front of the camera, shrunk just enough for all of them to fit on screen at once (hovering lifts a thumbnail). This is view-only — factual window sizes/positions are untouched, and closing the overview (or clicking a thumbnail, which also focuses that window) springs everything back exactly where it was. `Esc`/right-click on empty space exits without focusing.

- moving windows:
  - mouse: hold `Mod` and drag with LMB (`move_freehand`) to move a window in the camera plane; RMB drag orbits it around the camera (`move_orbit`); MMB drag rotates freely; side buttons rotate Y/X; `Mod + Z/X/C` + mouse move rotate around Y/X/Z; `Mod` alone + mouse move controls the camera. These live in `mouse_bind = ...` lines in the config.
  - keyboard: focused window can be moved with `Mod + Ctrl + arrows` (`move_window_left/right/up/down`) and `Mod + Ctrl + PageUp/PageDown` (`move_window_forward/back`); rebind or use `move_window_*` action names as needed. Also `Mod + Shift + wheel` moves the hovered/focused window forward/back, while `Mod + wheel` moves the camera.

- Multi-display (TTY/DRM): every connected output gets its own camera and view, while all outputs share the same 3D world (windows and popups live in the shared space and are rendered from every display camera, so moving/creating content on one display is visible from the others; our per-display camera zoom shifts the view eye rather than moving windows, keeping geometry identical across displays). Layer-shell surfaces are HUD-style quads attached to each display's camera. Each display remembers its own camera independently; pointer/keyboard camera controls and window interaction apply to the active display. Switch the active display with `Mod + Alt + Tab` (`display_next`) and `Mod + Alt + Shift + Tab` (`display_prev`) to control another display's camera (a HUD toast shows the newly active display; you can also click `USE` in the Displays settings tab). The floating panel, HUD, recordings and screenshots target the active display; with `fps = 0` the active display's refresh rate caps the loop.
- Display hotplug: on TTY/DRM monitors are added/removed automatically (udev DRM change events plus a sysfs status fallback). Unplugged outputs lose their `wl_output` global and surfaces; newly connected outputs get a fresh DRM surface, `wl_output`, default camera and rendering automatically. Mode/color-depth changes from the Displays tab are applied live (the DRM surface is recreated for mode changes while preserving the display's camera).

- Per-display settings: Settings → `DISPLAYS` lists every connected output with compact rows for resolution/refresh mode, per-display color depth (8/10/12-bit cycle, plus `AUTO` for driver/EDID default) and a `USE`/`ACTIVE` button to switch the active display. There is no global color-depth setting; every display has its own value (defaults to 8-bit). Values are saved per connector in `config.toml`:
  ```toml
  [output."eDP-1"]        # connector name as shown in /sys/class/drm
  resolution = [1920, 1080]
  refresh = 60
  color_depth = 8       # DRM max bpc; default 8, 0 = driver/EDID auto (restart)
  ```
  Resolution/refresh changes recreate the display's DRM surface and apply immediately; color-depth changes update the connector's `max bpc` live on TTY/DRM. Typical depths are 8, 10 or 12 bits (values are clamped to each connector's driver range).

- Recording (`Mod + R` / `Mod + Shift + P` pause) settings:
  ```toml
  record_resolution = [0, 0]     # [0, 0] = native output resolution
  record_fps = 0                  # 0 = compositor fps capped at 60
  record_audio = true             # system audio from default PulseAudio/PipeWire sink monitor
  record_max_size_mb = 9          # max file size in MB; 0 = unlimited (9 fits Discord's 10 MB limit)
  ```
  capture is GPU-scaled to the chosen resolution before readback/encoding, so lower resolutions/fps reduce recording lag a lot. Audio is muxed as AAC; if no sink monitor is available it falls back to video-only. Pause freezes both video and audio capture to keep them in sync. Recordings use compact H.264/AAC settings; if a finished clip is larger than `record_max_size_mb`, it is automatically re-encoded to fit (in the background after stopping).

- Screen sharing / demo mode (Discord, browsers, OBS via PipeWire):
  dimwm implements the `org.freedesktop.impl.portal.ScreenCast` xdg-desktop-portal backend and feeds a PipeWire `Video/Source` node from the active display; Discord/Zen/Chromium can pick the screen in their normal "Share screen" dialog. On startup dimwm writes `~/.local/share/xdg-desktop-portal/portals/dimwm.portal` and ensures `~/.config/xdg-desktop-portal/portals.conf` selects `dimwm` for ScreenCast (keeping the rest of the file intact). Runtime requirements: `gst-launch-1.0` with the `pipewiresink` element (PipeWire GStreamer plugin) and `pw-cli`. If xdg-desktop-portal was already running before dimwm was started, restart it (or re-login) once so it picks up the new portal backend.

- Panel width modes: `panel_width_mode = "fixed" | "fit_content" | "whole_screen"`. `fit_content` shrinks the panel to fit its elements, `whole_screen` stretches it edge-to-edge along its side (full width on top/bottom, full height on left/right). On `left`/`right` sides the panel is laid out vertically (elements stacked in full-width rows), and `panel_width` controls its thickness there.
- Settings panel: `bind = Mod + Alt, S, settings_menu` (or the gear element) opens the same floating panel in settings mode. Appearance page: panel side/mode (full names: `TOP`, `RIGHT`, `BOTTOM`, `LEFT`, `CENTER`), length mode (width mode horizontally / height mode vertically), size (width horizontally / height vertically), opacity, accent/background colors, audio backend (`PIPEWIRE` / `PULSEAUDIO`), enable/disable and reorder elements. Displays page: per-connected-display resolution/refresh, color depth and active-display switch. Binds page: click any binding and press the new key combination (`Esc` cancels); changes are saved back to `config.toml` immediately.

- Media keys are bound by default: `XF86AudioRaiseVolume` / `XF86AudioLowerVolume` / `XF86AudioMute` -> `volume_up` / `volume_down` / `volume_mute`, and `XF86MonBrightnessUp` / `XF86MonBrightnessDown` -> `brightness_up` / `brightness_down`. They work through `pactl` (or `wpctl`) and `brightnessctl` (or `/sys/class/backlight` fallback) and can be rebound like any other action.

the background fragment shader can declare these uniforms: `u_time`, `u_resolution`, `u_cam_pos`, `u_cam_yaw`, `u_cam_pitch`, `u_cam_dist`, `u_y_sign`, plus camera movement: `u_cam_vel` (vec3 velocity, units/sec), `u_cam_speed` / `u_move_speed` (float, its length), `u_cam_ang_vel` (vec2 yaw/pitch rates, rad/sec) and `u_cam_dist_vel` (float zoom rate). Shaders using `u_time` or the movement uniforms redraw every frame; others are cached and only re-render when the camera moves.

the other ones are pretty obvious i assume.

compiling dimwm is very easy and can be done in 2 lines of shell.

```bash
git clone https://github.com/skerrixx/dimwm && cd dimwm
cargo build --release
```

running dimwm after that is `./target/release/dimwm`

## advantages

dimwm has quite some advantages over other wms:

- a truly infinite workspace: until someone creates a 4d compositor with unknown means, a 3d compositor is the most space you can have.

- low-ish ram usage: from usage experience on my pc with arch linux and 16gb total ram, dimwm idles at about 680 to 900 megabytes of used ram.

- super easy to rice: dimwm uses a toml format with keybind formats defined by `bind = MODS, KEY, ACTION`. due to relying on mouse controls heavily in a lot of places, dimwm allows you to change the mouse-based controls too! (haven't seen this in other wms i used)

- Wayland drag & drop works between clients (files/text), including a drag icon that follows the cursor.


## what it lacks

*.. everything.* dimwm lacks pretty much tens of wayland protocols needed to run a lot of apps (though x11 apps run quite well using xwayland-satellite on dimwm!), uses quite a lot of gpu power, and is overall probably very buggy.

## what you can do

test the wm! it's not that hard to understand that, due to being vibecoded, dimwm probably contains a wild amount of bugs that just haven't been noticed yet because of personal usage by 1 person.

if you have your own AI or can code yourself, feel free to use them to find those bugs and suggest fixes! (i would really appreciate that)

if you want to improve the readme, feel free to do that too! i will always need better documentation