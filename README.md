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

- `window_size = [X,Y]` : specifies width and height of a window spawned by default.

- `spawn_dist = X.X` : distance of a window spawned by default from the camera, default to around 2

- `bg_shader = "X"` : path to a GLSL shader used as the background for dimwm

- `bg_shader_scale = X.X` : render scale of the background shader relative to the output size (default `0.25`, i.e. quarter resolution; `1.0` is full res, `"50%"` also works). Lower values are much cheaper on the GPU but blurrier.

- `autostart = "CMD"` : command launched once when dimwm starts (shell syntax, with `WAYLAND_DISPLAY` set). Repeat the key for multiple commands, or use a list: `autostart = ["waybar", "mako"]` (multiline lists work too).

- `bind = Mod + Alt, Space, ring_menu` : toggles the radial ring menu (default `Mod+Alt+Space`). The center shows the clock/date and an apps button; the first ring holds the actual tray app icons (built-in StatusNotifierWatcher host), NetworkManager, PulseAudio volume slider, screen brightness slider and battery status; the second ring evenly displays running apps and automatically expands its radius when there are too many. Drag the volume/brightness sliders directly (right-click volume to mute), click an app/window icon to focus or launch it, use the mouse wheel in the app list to flip pages, and `Esc`/right-click to close.

- Moving windows:
  - Mouse: hold `Mod` and drag with LMB (`move_freehand`) to move a window in the camera plane; RMB drag orbits it around the camera (`move_orbit`); MMB drag rotates freely; side buttons rotate Y/X; `Mod + Z/X/C` + mouse move rotate around Y/X/Z; `Mod` alone + mouse move controls the camera. These live in `mouse_bind = ...` lines in the config.
  - Keyboard: focused window can be moved with `Mod + Ctrl + arrows` (`move_window_left/right/up/down`) and `Mod + Ctrl + PageUp/PageDown` (`move_window_forward/back`); rebind or use `move_window_*` action names as needed. Also `Mod + Shift + wheel` moves the hovered/focused window forward/back, while `Mod + wheel` moves the camera.

- Recording (`Mod + R` / `Mod + Shift + P` pause) settings:
  ```toml
  record_resolution = [0, 0]     # [0, 0] = native output resolution
  record_fps = 0                  # 0 = compositor fps capped at 60
  record_audio = true             # system audio from default PulseAudio/PipeWire sink monitor
  ```
  Capture is GPU-scaled to the chosen resolution before readback/encoding, so lower resolutions/fps reduce recording lag a lot. Audio is muxed as AAC; if no sink monitor is available it falls back to video-only. Pause freezes both video and audio capture to keep them in sync.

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