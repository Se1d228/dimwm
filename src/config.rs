use std::{collections::BTreeMap, fs, path::PathBuf};

use smithay::input::keyboard::{keysyms, Keysym, ModifiersState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelSide {
    Top,
    Right,
    Bottom,
    Left,
    Center,
}

impl PanelSide {
    pub fn as_str(self) -> &'static str {
        match self {
            PanelSide::Top => "top",
            PanelSide::Right => "right",
            PanelSide::Bottom => "bottom",
            PanelSide::Left => "left",
            PanelSide::Center => "center",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "right" => PanelSide::Right,
            "bottom" => PanelSide::Bottom,
            "left" => PanelSide::Left,
            "center" | "centre" | "radial" | "ring" => PanelSide::Center,
            _ => PanelSide::Top,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelWidthMode {
    Fixed,
    FitContent,
    WholeScreen,
}

impl PanelWidthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PanelWidthMode::Fixed => "fixed",
            PanelWidthMode::FitContent => "fit_content",
            PanelWidthMode::WholeScreen => "whole_screen",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().replace(' ', "_").as_str() {
            "fit" | "fit_content" | "content" | "auto" => PanelWidthMode::FitContent,
            "whole" | "whole_screen" | "full" | "full_screen" | "screen" => {
                PanelWidthMode::WholeScreen
            }
            _ => PanelWidthMode::Fixed,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioServer {
    PulseAudio,
    PipeWire,
}

impl AudioServer {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioServer::PulseAudio => "pulseaudio",
            AudioServer::PipeWire => "pipewire",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "pulseaudio" | "pulse" | "pactl" | "pa" => AudioServer::PulseAudio,
            _ => AudioServer::PipeWire,
        }
    }
    pub fn code(self) -> u8 {
        match self {
            AudioServer::PulseAudio => 0,
            AudioServer::PipeWire => 1,
        }
    }
    pub fn from_code(code: u8) -> Self {
        if code == 0 {
            AudioServer::PulseAudio
        } else {
            AudioServer::PipeWire
        }
    }
}

pub(crate) const PANEL_ELEMENTS: &[&str] = &[
    "launcher",
    "clock",
    "tray",
    "network",
    "audio",
    "brightness",
    "battery",
    "apps",
    "settings",
];

pub(crate) fn default_panel_elements() -> Vec<String> {
    PANEL_ELEMENTS.iter().map(|s| s.to_string()).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MainMod {
    Super,
    Alt,
    Ctrl,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Exec(String),
    Screenshot,
    RegionScreenshot,
    ToggleRecord,
    PauseRecord,
    CloseWindow,
    FocusNext,
    FocusPrev,
    YawLeft,
    YawRight,
    ResizeUp,
    ResizeDown,
    ResizeLeft,
    ResizeRight,
    ZoomIn,
    ZoomOut,
    ResetView,
    Fullscreen,
    StretchScreen,
    SnapTile,
    ReloadConfig,
    SwitchShader(String),
    SwitchShaderNoTimereset(String),
    RingMenu,
    Overview,
    SettingsMenu,
    DisplayNext,
    DisplayPrev,
    VolumeUp,
    VolumeDown,
    VolumeMute,
    BrightnessUp,
    BrightnessDown,
    MoveWindowLeft,
    MoveWindowRight,
    MoveWindowUp,
    MoveWindowDown,
    MoveWindowForward,
    MoveWindowBack,
    Exit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseButton {
    None,
    Left,
    Right,
    Middle,
    Side1,
    Side2,
    Code(u32),
}

impl MouseButton {
    pub fn matches_code(self, code: u32) -> bool {
        match self {
            MouseButton::None => false,
            MouseButton::Left => code == 0x110,   // BTN_LEFT
            MouseButton::Right => code == 0x111,  // BTN_RIGHT
            MouseButton::Middle => code == 0x112, // BTN_MIDDLE
            MouseButton::Side1 => code == 0x113,  // BTN_SIDE
            MouseButton::Side2 => code == 0x114,  // BTN_EXTRA
            MouseButton::Code(c) => code == c,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseAction {
    CameraLook,
    MoveFreehand,
    MoveOrbit,
    RotateFree,
    RotateX,
    RotateY,
    RotateZ,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModMask {
    /// Logical `Mod`/`Main` flag. Resolved to a physical modifier once the
    /// configuration's `mod` setting is known.
    pub main: bool,
    /// Physical Super/Logo/Win key.
    pub logo: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
}

impl ModMask {
    pub fn from_modifiers(m: &ModifiersState) -> Self {
        Self {
            main: false,
            logo: m.logo,
            shift: m.shift,
            ctrl: m.ctrl,
            alt: m.alt,
        }
    }

    pub fn resolve(self, main_mod: MainMod) -> Self {
        let Self {
            main,
            logo,
            shift,
            ctrl,
            alt,
        } = self;
        let (logo, ctrl, alt) = if main {
            match main_mod {
                MainMod::Super => (true, ctrl, alt),
                MainMod::Ctrl => (logo, true, alt),
                MainMod::Alt => (logo, ctrl, true),
            }
        } else {
            (logo, ctrl, alt)
        };
        Self {
            main: false,
            logo,
            shift,
            ctrl,
            alt,
        }
    }

    pub fn has_any(self) -> bool {
        self.main || self.logo || self.shift || self.ctrl || self.alt
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Keybind {
    pub mods: ModMask,
    pub keysym: Keysym,
    pub key_label: String,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MouseBind {
    pub mods: ModMask,
    pub extra_key: Option<Keysym>,
    pub button: MouseButton,
    pub action: MouseAction,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OutputConfig {
    /// Selected resolution [width, height]; None = automatic/default mode.
    pub resolution: Option<(i32, i32)>,
    /// Preferred refresh rate in Hz; None = best available for the resolution.
    pub refresh: Option<u32>,
    /// Per-output DRM max bpc: 0 = driver auto, otherwise bits (default 8).
    pub color_depth: u32,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            resolution: None,
            refresh: None,
            color_depth: 8,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Config {
    pub main_mod: MainMod,
    pub fps: u32,
    pub window_size: (i32, i32),
    pub spawn_dist: f32,
    pub mouse_sens: f32,
    pub xkb_layout: String,
    pub xkb_options: String,
    pub bg_color: [f32; 3],
    pub bg_shader_source: Option<String>,
    /// Filesystem path of the active `bg_shader` file (if any), used by
    /// shader-switch actions and optional ambient sounds.
    pub bg_shader_path: Option<PathBuf>,
    /// Render scale of the background shader relative to the output size
    /// (0.25 = quarter resolution, the historical default).
    pub bg_shader_scale: f32,
    pub binds: Vec<Keybind>,
    pub mouse_binds: Vec<MouseBind>,
    pub autostart: Vec<String>,
    /// Recording target resolution; (0, 0) follows the output resolution.
    pub record_resolution: (i32, i32),
    /// Recording framerate; 0 follows the compositor fps capped at 60.
    pub record_fps: u32,
    pub record_audio: bool,
    /// Maximum recording file size in MB; 0 = unlimited. Larger outputs are
    /// re-encoded at stop to fit (default 9 fits Discord's 10 MB upload cap).
    pub record_max_size_mb: u32,
    pub panel_side: PanelSide,
    pub panel_width_mode: PanelWidthMode,
    pub panel_width: i32,
    /// Length of the vertical panel (used for left/right sides; horizontal
    /// panels derive their height from content).
    pub panel_height: i32,
    pub panel_opacity: f32,
    pub panel_accent: [f32; 3],
    pub panel_bg: [f32; 3],
    pub panel_elements: Vec<String>,
    /// Per-connector overrides keyed by DRM connector name (e.g. "eDP-1", "HDMI-A-1").
    pub outputs: BTreeMap<String, OutputConfig>,
    /// Audio backend for volume/mute controls and recording.
    pub audio_server: AudioServer,
}

impl Default for Config {
    fn default() -> Self {
        let mut cfg = Config::default_config_base();
        cfg.binds = default_binds();
        cfg.mouse_binds = default_mouse_binds();
        resolve_binds(&mut cfg.binds, &mut cfg.mouse_binds, cfg.main_mod);
        cfg
    }
}

fn default_shader_code() -> String {
    r#"#version 300 es
precision highp float;
in vec2 v_uv;
in vec3 v_ray_dir;
uniform float u_time;
uniform vec2 u_resolution;
uniform vec3 u_cam_pos;
// Background fragment-shader API (all optional, declare what you use):
//   uniform float u_cam_yaw, u_cam_pitch, u_cam_dist, u_y_sign;
//   uniform vec3  u_cam_vel;     camera velocity, world units/second
//   uniform float u_cam_speed;   length(u_cam_vel)
//   uniform float u_move_speed;  alias of u_cam_speed
//   uniform vec2  u_cam_ang_vel; yaw/pitch rates, radians/second
//   uniform float u_cam_dist_vel; zoom (cam_dist) rate, units/second
// Shaders mentioning u_time or any movement uniform are redrawn every
// frame; all others are cached and only re-rendered on camera changes.
out vec4 frag_color;

float hash21(vec2 p) {
    p = fract(p * vec2(123.34, 456.21));
    p += dot(p, p + 45.32);
    return fract(p.x * p.y);
}

float noise(vec2 p) {
    vec2 i = floor(p);
    vec2 f = fract(p);
    f = f * f * (3.0 - 2.0 * f);
    float a = hash21(i);
    float b = hash21(i + vec2(1.0, 0.0));
    float c = hash21(i + vec2(0.0, 1.0));
    float d = hash21(i + vec2(1.0, 1.0));
    return mix(mix(a, b, f.x), mix(c, d, f.x), f.y);
}

float fbm(vec2 p) {
    float v = 0.0;
    float amp = 0.5;
    mat2 rot = mat2(0.8, 0.6, -0.6, 0.8);
    for (int i = 0; i < 4; i++) {
        v += amp * noise(p);
        p = rot * p * 2.03 + vec2(17.1, 31.7);
        amp *= 0.5;
    }
    return v;
}

void main() {
    vec3 rd = normalize(v_ray_dir);
    float h = clamp(rd.y * 0.5 + 0.5, 0.0, 1.0);

    vec3 c_bot  = vec3(0.73, 0.89, 0.99);
    vec3 c_mid  = vec3(0.95, 0.81, 0.89);
    vec3 c_top  = vec3(0.83, 0.86, 0.99);
    vec3 sky = mix(c_bot, c_mid, smoothstep(0.08, 0.52, h));
    sky = mix(sky, c_top, smoothstep(0.52, 0.96, h));

    float band = exp(-pow((rd.y - 0.04) * 3.8, 2.0));
    sky += vec3(0.11, 0.08, 0.12) * band;

    float up_mask = smoothstep(-0.18, 0.35, rd.y);
    if (up_mask > 0.001) {
        vec2 uv = rd.xz / (max(rd.y, 0.08) + 0.32) + u_cam_pos.xz * 0.08;
        float t = u_time * 0.025;
        float n1 = fbm(uv * 1.45 + vec2(t, -t * 0.6));
        float n2 = fbm(uv * 2.85 - vec2(t * 0.7, t * 0.9) + n1 * 1.15);
        float cloud = smoothstep(0.46, 0.80, n1 * 0.62 + n2 * 0.45);
        vec3 cloud_col = mix(vec3(0.99, 0.95, 0.98), vec3(0.88, 0.96, 1.0), n2);
        sky = mix(sky, cloud_col, cloud * 0.55 * up_mask);
    }

    float g_mask = smoothstep(0.02, -0.25, rd.y);
    if (g_mask > 0.001 && rd.y < -0.005) {
        float dist = (1.65 + u_cam_pos.y) / max(-rd.y, 0.02);
        if (dist > 0.0 && dist < 38.0) {
            vec2 gp = u_cam_pos.xz + rd.xz * dist;
            vec2 cell = abs(fract(gp * 0.85 - 0.5) - 0.5) / max(fwidth(gp * 0.85), vec2(0.001));
            float line = 1.0 - min(min(cell.x, cell.y), 1.0);
            float fade = exp(-dist * 0.085) * g_mask;
            vec3 grid_col = mix(vec3(0.55, 0.84, 0.98), vec3(0.96, 0.68, 0.80), 0.5 + 0.5 * sin(gp.x * 0.35 + u_time * 0.6));
            sky = mix(sky, grid_col, line * fade * 0.42);
        }
    }

    float v = length(v_uv - 0.5);
    sky *= 1.0 - v * v * 0.14;
    frag_color = vec4(sky, 1.0);
}
"#
    .to_string()
}

fn default_config_text(shader_path: &std::path::Path) -> String {
    r##"# dimwm configuration
# Reload live with Mod + Shift + R without restarting the session.

mod = "super" # super | alt | ctrl
fps = 180
window_size = [1150, 780]
spawn_dist = 2.12
mouse_sens = 0.0025

# XKB keyboard layouts (toggle with Alt + Shift)
xkb_layout = "us,ru"
xkb_options = "grp:alt_shift_toggle"

# Custom GLSL fragment shader for the 3D background (path or "none")
bg_shader = "__DIMWM_BG_SHADER__"

# Background shader render scale relative to the output size (0.25 = quarter res).
# Lower = cheaper GPU, blurrier background; 1.0 = full resolution. Percent also ok ("50%").
bg_shader_scale = 0.25

# Optional ambient audio for the active shader: place
#   <shader-name>.once.ogg  next to the .glsl file  (played once on activation)
#   <shader-name>.loop.ogg  next to the .glsl file  (looped while active)
# Switch at runtime with binds like:
#   bind = Mod + Alt, 1, switch-shader ~/.config/dimwm/dark.glsl
#   bind = Mod + Alt, 2, switch-shader-notimereset ~/.config/dimwm/bl.glsl

# Solid fallback background color when bg_shader = "none"
bg_color = "#101018"

# Audio backend for volume/mute controls and recording: pulseaudio | pipewire
# pulseaudio uses pactl/parec, pipewire uses wpctl/pw-record.
audioserver = "pipewire"

# Commands launched once when dimwm starts.
# Repeat the key for several commands, or use a list:
#   autostart = ["waybar", "mako"]
# autostart = "swaybg -i ~/wallpaper.png"
autostart = []

# Screen recording (Mod + R) settings.
# record_resolution = [W, H] scales the recording; [0, 0] = native output size.
# record_fps = 0 uses compositor fps capped at 60; lower values reduce CPU load.
# record_audio = true records system sound from the default PulseAudio/PipeWire sink monitor.
# record_max_size_mb = max file size in MB (0 = unlimited); larger clips are re-encoded to fit.
# 9 MB is a good default for Discord's 10 MB upload limit.
record_resolution = [0, 0]
record_fps = 0
record_audio = true
record_max_size_mb = 9

# Floating 3D panel (replaces the old radial menu).
# panel_side: top | right | bottom | left | center (radial ring menu)
# panel_width_mode: fixed | fit_content | whole_screen (whole_screen spans the output edge)
# panel_width: panel width (thickness on left/right sides) in pixels (300..2500)
# panel_elements: order/visibility of panel elements:
#   launcher, clock, tray, network, audio, brightness, battery, apps, settings
panel_side = "top"
panel_width_mode = "fixed"
panel_width = 760
panel_opacity = 0.94
panel_accent = "#9ee6fa"
panel_bg = "#11141f"
panel_elements = ["launcher", "clock", "tray", "network", "audio", "brightness", "battery", "apps", "settings"]

# Per-display output settings (connector names match /sys/class/drm):
# [output."eDP-1"]
# resolution = [1920, 1080]
# refresh = 60
# color_depth = 8   # DRM max bpc; 8 = force 8-bit, 0 = driver/EDID auto

# 3D mouse bindings: mouse_bind = MODS, BUTTON, ACTION
# Buttons: none, lmb, rmb, mmb, side1, side2
# Actions: camera_look, move_freehand, move_orbit, rotate_free, rotate_x, rotate_y, rotate_z
#   Mod + move mouse (none)  -> look around
#   Mod + LMB drag           -> move window freely in the camera plane
#   Mod + RMB drag           -> orbit window around the camera
#   Mod + MMB drag           -> rotate window freely
#   Mod + Side1/Side2 drag   -> rotate window Y/X
#   Mod + Z/X/C + move mouse -> rotate window Y/X/Z
mouse_bind = Mod, none, camera_look
mouse_bind = Mod, lmb, move_freehand
mouse_bind = Mod, rmb, move_orbit
mouse_bind = Mod, mmb, rotate_free
mouse_bind = Mod, side1, rotate_y
mouse_bind = Mod, side2, rotate_x
mouse_bind = Mod + Z, none, rotate_y
mouse_bind = Mod + X, none, rotate_x
mouse_bind = Mod + C, none, rotate_z

# Keyboard bindings: bind = MODS, KEY, ACTION
# Modifiers: Mod, Super, Shift, Ctrl, Alt, None
# Actions:
#   exec <cmd>, screenshot, regionscreenshot, toggle_record, pause_record,
#   close, focus_next, focus_prev, yaw_left, yaw_right,
#   resize_up, resize_down, resize_left, resize_right,
#   zoom_in, zoom_out, reset_view,
#   fullscreen, stretch_screen, snap_tile,
#   ring_menu, panel_menu, overview, settings_menu, display_next, display_prev,
#   volume_up, volume_down, volume_mute,
#   brightness_up, brightness_down,
#   move_window_left, move_window_right, move_window_up, move_window_down,
#   move_window_forward, move_window_back,
#   switch-shader <path>, switch-shader-notimereset <path>,
#   reload_config, exit
bind = Mod, Return, exec alacritty
bind = Mod, Space, exec fuzzel
bind = Mod, E, exec thunar
bind = Mod, B, exec firefox
bind = Mod, S, screenshot
bind = Mod, P, regionscreenshot
bind = Mod, R, toggle_record
bind = Mod + Shift, P, pause_record
bind = Mod, Q, close
bind = Mod, F, fullscreen
bind = Mod + Alt, F, stretch_screen
bind = Mod, T, snap_tile
bind = Mod, Tab, focus_next
bind = Mod + Shift, Tab, focus_prev
bind = Mod, Left, yaw_left
bind = Mod, Right, yaw_right
bind = Mod + Shift, Up, resize_up
bind = Mod + Shift, Down, resize_down
bind = Mod + Shift, Left, resize_left
bind = Mod + Shift, Right, resize_right
bind = Mod, equal, zoom_in
bind = Mod, minus, zoom_out
bind = Mod, 0, reset_view
bind = Mod + Alt, Space, panel_menu
bind = Mod, O, overview
bind = Mod + Alt, S, settings_menu
bind = Mod + Alt, Tab, display_next
bind = Mod + Alt + Shift, Tab, display_prev
bind = None, XF86AudioRaiseVolume, volume_up
bind = None, XF86AudioLowerVolume, volume_down
bind = None, XF86AudioMute, volume_mute
bind = None, XF86MonBrightnessUp, brightness_up
bind = None, XF86MonBrightnessDown, brightness_down
bind = Mod + Ctrl, Left, move_window_left
bind = Mod + Ctrl, Right, move_window_right
bind = Mod + Ctrl, Up, move_window_up
bind = Mod + Ctrl, Down, move_window_down
bind = Mod + Ctrl, Page_Up, move_window_forward
bind = Mod + Ctrl, Page_Down, move_window_back
bind = Mod + Shift, R, reload_config
bind = Mod + Shift, E, exit
"##
    .replace("__DIMWM_BG_SHADER__", &shader_path.to_string_lossy())
}

fn default_binds() -> Vec<Keybind> {
    let raw = [
        ("Mod", "Return", "exec alacritty"),
        ("Mod", "Space", "exec fuzzel"),
        ("Mod", "E", "exec thunar"),
        ("Mod", "B", "exec firefox"),
        ("Mod", "S", "screenshot"),
        ("Mod", "P", "regionscreenshot"),
        ("Mod", "R", "toggle_record"),
        ("Mod + Shift", "P", "pause_record"),
        ("Mod", "Q", "close"),
        ("Mod", "F", "fullscreen"),
        ("Mod + Alt", "F", "stretch_screen"),
        ("Mod", "T", "snap_tile"),
        ("Mod", "Tab", "focus_next"),
        ("Mod + Shift", "Tab", "focus_prev"),
        ("Mod", "Left", "yaw_left"),
        ("Mod", "Right", "yaw_right"),
        ("Mod + Shift", "Up", "resize_up"),
        ("Mod + Shift", "Down", "resize_down"),
        ("Mod + Shift", "Left", "resize_left"),
        ("Mod + Shift", "Right", "resize_right"),
        ("Mod", "equal", "zoom_in"),
        ("Mod", "minus", "zoom_out"),
        ("Mod", "0", "reset_view"),
        ("Mod + Alt", "Space", "panel_menu"),
        ("Mod", "O", "overview"),
        ("Mod + Alt", "S", "settings_menu"),
        ("Mod + Alt", "Tab", "display_next"),
        ("Mod + Alt + Shift", "Tab", "display_prev"),
        ("None", "XF86AudioRaiseVolume", "volume_up"),
        ("None", "XF86AudioLowerVolume", "volume_down"),
        ("None", "XF86AudioMute", "volume_mute"),
        ("None", "XF86MonBrightnessUp", "brightness_up"),
        ("None", "XF86MonBrightnessDown", "brightness_down"),
        ("Mod + Ctrl", "Left", "move_window_left"),
        ("Mod + Ctrl", "Right", "move_window_right"),
        ("Mod + Ctrl", "Up", "move_window_up"),
        ("Mod + Ctrl", "Down", "move_window_down"),
        ("Mod + Ctrl", "Page_Up", "move_window_forward"),
        ("Mod + Ctrl", "Page_Down", "move_window_back"),
        ("Mod + Shift", "R", "reload_config"),
        ("Mod + Shift", "E", "exit"),
    ];
    raw.into_iter()
        .filter_map(|(m, k, a)| parse_bind_parts(m, k, a))
        .collect()
}

fn default_mouse_binds() -> Vec<MouseBind> {
    let raw = [
        ("Mod", "none", "camera_look"),
        ("Mod", "lmb", "move_freehand"),
        ("Mod", "rmb", "move_orbit"),
        ("Mod", "mmb", "rotate_free"),
        ("Mod", "side1", "rotate_y"),
        ("Mod", "side2", "rotate_x"),
        ("Mod + Z", "none", "rotate_y"),
        ("Mod + X", "none", "rotate_x"),
        ("Mod + C", "none", "rotate_z"),
    ];
    raw.into_iter()
        .filter_map(|(m, b, a)| parse_mouse_bind_parts(m, b, a))
        .collect()
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home).join(rest);
            }
        }
    }
    PathBuf::from(path)
}

/// Resolve a `bg_shader` / `switch-shader` path: expand `~`, and resolve
/// relative paths against dimwm's config directory.
pub(crate) fn resolve_shader_path(raw: &str) -> PathBuf {
    resolve_shader_path_in(raw, &config_dir())
}

fn resolve_shader_path_in(raw: &str, dir: &std::path::Path) -> PathBuf {
    let p = expand_tilde(raw);
    if p.is_relative() {
        dir.join(p)
    } else {
        p
    }
}

fn config_dir() -> PathBuf {
    std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
                .unwrap_or_else(|| PathBuf::from("/tmp"))
        })
        .join("dimwm")
}

fn strip_comment(raw: &str) -> &str {
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (i, b) in raw.bytes().enumerate() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if q == b'"' && b == b'\\' {
                escaped = true;
            } else if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'#' {
            return &raw[..i];
        }
    }
    raw
}

fn unquote(s: &str) -> &str {
    let t = s.trim();
    let bytes = t.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return t[1..t.len() - 1].trim();
        }
    }
    t
}

fn root_has_key(content: &str, wanted: &str) -> bool {
    let mut in_table = false;
    for raw in content.lines() {
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_table = true;
            continue;
        }
        if in_table {
            continue;
        }
        if let Some((k, _)) = line.split_once('=') {
            if k.trim() == wanted {
                return true;
            }
        }
    }
    false
}

fn remove_root_keys(content: &str, keys: &[&str]) -> String {
    let mut out = String::new();
    let mut in_table = false;
    for line in content.lines() {
        let trimmed = strip_comment(line).trim();
        if trimmed.starts_with('[') {
            in_table = true;
        } else if !in_table {
            if let Some((k, _)) = trimmed.split_once('=') {
                let k = k.trim();
                if keys.iter().any(|key| k == *key) {
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn has_table(content: &str, wanted: &str) -> bool {
    content.lines().any(|line| {
        let t = strip_comment(line).trim();
        t.starts_with("[[")
            && t.ends_with("]]")
            && t[2..t.len() - 2].trim().eq_ignore_ascii_case(wanted)
    })
}

fn insert_root_additions(existing: &str, additions: &str) -> String {
    let mut out = String::new();
    let mut inserted = false;
    for line in existing.lines() {
        if !inserted && line.trim_start().starts_with('[') {
            out.push_str(additions.trim_end());
            out.push_str("\n\n");
            inserted = true;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !inserted {
        if !out.is_empty() && !out.ends_with("\n\n") {
            out.push('\n');
        }
        out.push_str(additions.trim_end());
        out.push('\n');
    }
    out
}

fn migrate_old_config(path: &std::path::Path, existing: &str) {
    let mut additions = Vec::new();
    if !root_has_key(existing, "spawn_dist") && !root_has_key(existing, "window_dist") {
        additions.push("spawn_dist = 2.12".to_string());
    }
    if !root_has_key(existing, "bg_shader_scale") {
        additions.push("bg_shader_scale = 0.25".to_string());
    }
    if !root_has_key(existing, "autostart") && !root_has_key(existing, "exec_on_start") {
        additions.push(
            "# Commands launched once when dimwm starts (repeat or use a list)\n\
             autostart = []"
                .to_string(),
        );
    }
    if !root_has_key(existing, "record_resolution") && !root_has_key(existing, "record_size") {
        additions.push(
            "# Screen recording settings\n\
             record_resolution = [0, 0]\n\
             record_fps = 0\n\
             record_audio = true\n\
             record_max_size_mb = 9"
                .to_string(),
        );
    } else if !root_has_key(existing, "record_max_size_mb")
        && !root_has_key(existing, "record_max_mb")
    {
        additions.push(
            "# Max recording file size in MB (0 = unlimited; 9 fits Discord's 10 MB limit)\n\
             record_max_size_mb = 9"
                .to_string(),
        );
    }
    if !root_has_key(existing, "panel_side") && !root_has_key(existing, "panel_width") {
        additions.push(
            "# Floating 3D panel\n\
             panel_side = \"top\"\n\
             panel_width_mode = \"fixed\"\n\
             panel_width = 760\n\
             panel_height = 640\n\
             panel_opacity = 0.94\n\
             panel_accent = \"#9ee6fa\"\n\
             panel_bg = \"#11141f\"\n\
             panel_elements = [\"launcher\", \"clock\", \"tray\", \"network\", \"audio\", \"brightness\", \"battery\", \"apps\", \"settings\"]"
                .to_string(),
        );
    }
    if !root_has_key(existing, "panel_height") {
        additions.push(
            "# Vertical panel length along the screen edge (left/right sides)
panel_height = 640"
                .to_string(),
        );
    }
    if !root_has_key(existing, "audioserver")
        && !root_has_key(existing, "audio_server")
        && !root_has_key(existing, "audio_backend")
        && !root_has_key(existing, "audio_system")
    {
        additions.push(
            "# Audio backend for volume/mute controls and recording: pulseaudio | pipewire\naudioserver = \"pipewire\""
                .to_string(),
        );
    }
    // Configs generated before the region-screenshot UI existed have no
    // Mod+P bind (and any explicit bind list replaces the defaults), so
    // add it when no bind line mentions the action. The actions comment
    // in the template also contains the word, hence the line check.
    // Only migrate explicit bind lists; a config with no binds at all uses
    // default_binds(), which already contains both actions. Adding a single
    // bind line there would suppress all the other defaults.
    let has_bind_lines = existing.lines().any(|line| {
        let l = strip_comment(line).trim().to_ascii_lowercase();
        l == "[[bind]]" || l.starts_with("bind =") || l.starts_with("bind=")
    });
    let has_region_bind = existing.lines().any(|line| {
        let l = strip_comment(line).trim().to_ascii_lowercase();
        l.starts_with("bind")
            && (l.contains("regionscreenshot") || l.contains("region_screenshot"))
    });
    if has_bind_lines && !has_region_bind {
        additions.push("bind = Mod, P, regionscreenshot".to_string());
    }
    let has_ring_bind = existing.lines().any(|line| {
        let l = strip_comment(line).trim().to_ascii_lowercase();
        l.starts_with("bind")
            && (l.contains("ring_menu")
                || l.contains("ringmenu")
                || l.contains("radial_menu")
                || l.contains("panel_menu"))
    });
    if has_bind_lines && !has_ring_bind {
        additions.push("bind = Mod + Alt, Space, panel_menu
bind = Mod + Alt, S, settings_menu".to_string());
    }
    let has_overview_bind = existing.lines().any(|line| {
        let l = strip_comment(line).trim().to_ascii_lowercase();
        l.starts_with("bind")
            && (l.contains("overview") || l.contains("expose"))
    });
    if has_bind_lines && !has_overview_bind {
        additions.push("bind = Mod, O, overview".to_string());
    }
    if has_bind_lines {
        let has_action = |act: &str| {
            existing.lines().any(|line| {
                let l = strip_comment(line).trim().to_ascii_lowercase();
                (l.starts_with("bind") || l.starts_with("action"))
                    && l.contains(&act.to_ascii_lowercase())
            })
        };
        let media_binds = [
            ("settings_menu", "bind = Mod + Alt, S, settings_menu"),
            ("display_next", "bind = Mod + Alt, Tab, display_next"),
            ("display_prev", "bind = Mod + Alt + Shift, Tab, display_prev"),
            ("volume_up", "bind = None, XF86AudioRaiseVolume, volume_up"),
            ("volume_down", "bind = None, XF86AudioLowerVolume, volume_down"),
            ("volume_mute", "bind = None, XF86AudioMute, volume_mute"),
            ("brightness_up", "bind = None, XF86MonBrightnessUp, brightness_up"),
            ("brightness_down", "bind = None, XF86MonBrightnessDown, brightness_down"),
            ("move_window_left", "bind = Mod + Ctrl, Left, move_window_left"),
            ("move_window_right", "bind = Mod + Ctrl, Right, move_window_right"),
            ("move_window_up", "bind = Mod + Ctrl, Up, move_window_up"),
            ("move_window_down", "bind = Mod + Ctrl, Down, move_window_down"),
            ("move_window_forward", "bind = Mod + Ctrl, Page_Up, move_window_forward"),
            ("move_window_back", "bind = Mod + Ctrl, Page_Down, move_window_back"),
        ];
        for (action, line) in media_binds {
            if !has_action(action) {
                additions.push(line.to_string());
            }
        }
    }
    if !root_has_key(existing, "mouse_bind") && !has_table(existing, "mouse_bind") {
        additions.push(
            "# 3D mouse bindings\n\
             mouse_bind = Mod, none, camera_look\n\
             mouse_bind = Mod, lmb, move_freehand\n\
             mouse_bind = Mod, rmb, move_orbit\n\
             mouse_bind = Mod, mmb, rotate_free\n\
             mouse_bind = Mod, side1, rotate_y\n\
             mouse_bind = Mod, side2, rotate_x\n\
             mouse_bind = Mod + Z, none, rotate_y\n\
             mouse_bind = Mod + X, none, rotate_x\n\
             mouse_bind = Mod + C, none, rotate_z"
                .to_string(),
        );
    }
    let mut updated = if additions.is_empty() {
        existing.to_string()
    } else {
        insert_root_additions(existing, &additions.join("\n"))
    };
    // Global color depth was removed in favour of per-display [output] settings.
    updated = remove_root_keys(&updated, &["color_depth", "output_color_depth"]);
    if updated != existing {
        let _ = fs::write(path, updated);
    }
}

#[derive(Default)]
struct BindDraft {
    mods: Option<String>,
    key: Option<String>,
    action: Option<String>,
    cmd: Option<String>,
}

#[derive(Default)]
struct MouseBindDraft {
    mods: Option<String>,
    button: Option<String>,
    action: Option<String>,
    key: Option<String>,
}

enum TableDraft {
    Bind(BindDraft),
    MouseBind(MouseBindDraft),
    Output(String, OutputConfig),
}

fn bind_from_draft(draft: BindDraft) -> Option<Keybind> {
    let mods = draft.mods.unwrap_or_default();
    let key = draft.key?;
    let action_name = draft.action?;
    let action = if action_name.trim().eq_ignore_ascii_case("exec") {
        let cmd = draft.cmd?.trim().to_string();
        if cmd.is_empty() {
            return None;
        }
        Action::Exec(cmd)
    } else {
        parse_action(action_name.trim())?
    };
    make_keybind(&mods, &key, action)
}

fn mouse_bind_from_draft(draft: MouseBindDraft) -> Option<MouseBind> {
    let mut mods = draft.mods.unwrap_or_default();
    if let Some(key) = draft.key {
        let key = key.trim();
        if !key.is_empty() {
            if !mods.trim().is_empty() {
                mods.push('+');
            }
            mods.push_str(key);
        }
    }
    let button = draft.button.unwrap_or_else(|| "none".to_string());
    let action = draft.action?;
    parse_mouse_bind_parts(&mods, &button, &action)
}

fn flush_table_draft(
    draft: &mut Option<TableDraft>,
    parsed_binds: &mut Vec<Keybind>,
    parsed_mouse_binds: &mut Vec<MouseBind>,
    parsed_outputs: &mut BTreeMap<String, OutputConfig>,
) {
    match draft.take() {
        Some(TableDraft::Bind(d)) => {
            if let Some(bind) = bind_from_draft(d) {
                parsed_binds.push(bind);
            }
        }
        Some(TableDraft::MouseBind(d)) => {
            if let Some(bind) = mouse_bind_from_draft(d) {
                parsed_mouse_binds.push(bind);
            }
        }
        Some(TableDraft::Output(name, cfg)) => {
            parsed_outputs.insert(name, cfg);
        }
        None => {}
    }
}

fn parse_output_section_name(header: &str) -> Option<String> {
    let t = header.trim();
    if !t.starts_with('[') || !t.ends_with(']') || t.starts_with("[[") {
        return None;
    }
    let inner = t[1..t.len() - 1].trim();
    for prefix in ["output.", "display."] {
        if inner.len() > prefix.len() && inner[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let rest = unquote(inner[prefix.len()..].trim());
            let rest = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

fn resolve_binds(binds: &mut [Keybind], mouse_binds: &mut [MouseBind], main_mod: MainMod) {
    for bind in binds {
        bind.mods = bind.mods.resolve(main_mod);
    }
    for bind in mouse_binds {
        bind.mods = bind.mods.resolve(main_mod);
    }
}

fn parse_config(content: &str, config_dir: &std::path::Path) -> Config {
    let mut cfg = Config::default_config_base();
    let mut parsed_binds = Vec::new();
    let mut parsed_mouse_binds = Vec::new();
    let mut parsed_outputs: BTreeMap<String, OutputConfig> = BTreeMap::new();
    let mut binds_specified = false;
    let mut mouse_binds_specified = false;
    let mut custom_shader_path: Option<String> = None;
    let mut draft: Option<TableDraft> = None;
    let mut autostart_multiline: Option<String> = None;

    for raw_line in content.lines() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }

        if let Some(buf) = autostart_multiline.as_mut() {
            buf.push(' ');
            buf.push_str(line);
            if line.ends_with(']') {
                let full = autostart_multiline.take().unwrap_or_default();
                for cmd in parse_string_list(&full) {
                    let cmd = cmd.trim().to_string();
                    if !cmd.is_empty() {
                        cfg.autostart.push(cmd);
                    }
                }
            }
            continue;
        }

        if line.starts_with("[[") && line.ends_with("]]") && line.len() >= 4 {
            flush_table_draft(&mut draft, &mut parsed_binds, &mut parsed_mouse_binds, &mut parsed_outputs);
            let table_name = line[2..line.len() - 2].trim();
            if table_name.eq_ignore_ascii_case("bind") {
                binds_specified = true;
                draft = Some(TableDraft::Bind(BindDraft::default()));
            } else if table_name.eq_ignore_ascii_case("mouse_bind") {
                mouse_binds_specified = true;
                draft = Some(TableDraft::MouseBind(MouseBindDraft::default()));
            }
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            flush_table_draft(&mut draft, &mut parsed_binds, &mut parsed_mouse_binds, &mut parsed_outputs);
            if let Some(name) = parse_output_section_name(line) {
                draft = Some(TableDraft::Output(name, OutputConfig::default()));
            }
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        let unquoted = unquote(val);

        if let Some(table) = draft.as_mut() {
            match table {
                TableDraft::Bind(d) => match key {
                    "mods" | "mod" => d.mods = Some(unquoted.to_string()),
                    "key" | "keysym" => d.key = Some(unquoted.to_string()),
                    "action" => d.action = Some(unquoted.to_string()),
                    "cmd" | "command" => d.cmd = Some(unquoted.to_string()),
                    _ => {}
                },
                TableDraft::MouseBind(d) => match key {
                    "mods" | "mod" => d.mods = Some(unquoted.to_string()),
                    "button" | "mouse_button" => d.button = Some(unquoted.to_string()),
                    "action" => d.action = Some(unquoted.to_string()),
                    "key" | "extra_key" => d.key = Some(unquoted.to_string()),
                    _ => {}
                },
                TableDraft::Output(_, d) => match key {
                    "resolution" | "mode" | "size" => {
                        if let Some((w, h)) = parse_int_pair(unquoted) {
                            if w >= 320 && h >= 240 {
                                d.resolution = Some((w, h));
                            }
                        }
                    }
                    "refresh" | "refresh_rate" | "hz" => {
                        if let Ok(n) = unquoted.trim().parse::<u32>() {
                            if n > 0 {
                                d.refresh = Some(n.clamp(24, 500));
                            }
                        }
                    }
                    "color_depth" | "output_color_depth" | "bpc" => {
                        if let Ok(n) = unquoted.trim().parse::<u32>() {
                            d.color_depth = if n == 0 { 0 } else { n.clamp(6, 16) };
                        }
                    }
                    _ => {}
                },
            }
            continue;
        }

        match key {
            "mod" | "main_mod" | "mod_key" => match unquoted.to_ascii_uppercase().as_str() {
                "ALT" | "MOD1" => cfg.main_mod = MainMod::Alt,
                "CTRL" | "CONTROL" => cfg.main_mod = MainMod::Ctrl,
                _ => cfg.main_mod = MainMod::Super,
            },
            "fps" => {
                if let Ok(n) = unquoted.parse::<u32>() {
                    cfg.fps = if n == 0 { 0 } else { n.clamp(30, 500) };
                }
            }
            "window_size" => {
                if let Some((w, h)) = parse_int_pair(unquoted) {
                    cfg.window_size = (w.clamp(320, 3840), h.clamp(240, 2160));
                }
            }
            "window_width" => {
                if let Ok(n) = unquoted.parse::<i32>() {
                    cfg.window_size.0 = n.clamp(320, 3840);
                }
            }
            "window_height" => {
                if let Ok(n) = unquoted.parse::<i32>() {
                    cfg.window_size.1 = n.clamp(240, 2160);
                }
            }
            "spawn_dist" | "window_dist" => {
                if let Ok(n) = unquoted.parse::<f32>() {
                    if n.is_finite() {
                        cfg.spawn_dist = n.clamp(0.6, 15.0);
                    }
                }
            }
            "mouse_sens" => {
                if let Ok(n) = unquoted.parse::<f32>() {
                    if n.is_finite() {
                        cfg.mouse_sens = n.clamp(0.0002, 0.05);
                    }
                }
            }
            "xkb_layout" => {
                cfg.xkb_layout = unquoted.to_string();
            }
            "xkb_options" => {
                cfg.xkb_options = unquoted.to_string();
            }
            "bg_color" => {
                if let Some(rgb) = parse_color(unquoted) {
                    cfg.bg_color = rgb;
                }
            }
            "bg_shader" => {
                custom_shader_path = Some(unquoted.to_string());
            }
            "bg_shader_scale" | "bg_shader_resolution" | "shader_scale" | "bg_resolution_scale" => {
                let (num, pct) = match unquoted.trim().strip_suffix('%') {
                    Some(p) => (p, true),
                    None => (unquoted, false),
                };
                if let Ok(n) = num.trim().parse::<f32>() {
                    if n.is_finite() {
                        let s = if pct { n / 100.0 } else { n };
                        cfg.bg_shader_scale = s.clamp(0.01, 4.0);
                    }
                }
            }
            "audioserver" | "audio_server" | "audio_backend" | "audio_system" => {
                cfg.audio_server = AudioServer::parse(unquoted);
            }
            "panel_side" => {
                cfg.panel_side = PanelSide::parse(unquoted);
            }
            "panel_width_mode" | "panel_width_auto" => {
                cfg.panel_width_mode = PanelWidthMode::parse(unquoted);
            }
            "panel_width" => {
                if let Ok(n) = unquoted.parse::<i32>() {
                    cfg.panel_width = n.clamp(300, 2500);
                }
            }
            "panel_height" => {
                if let Ok(n) = unquoted.parse::<i32>() {
                    cfg.panel_height = n.clamp(120, 2500);
                }
            }
            "panel_opacity" => {
                if let Ok(n) = unquoted.parse::<f32>() {
                    if n.is_finite() {
                        cfg.panel_opacity = n.clamp(0.25, 1.0);
                    }
                }
            }
            "panel_accent" => {
                if let Some(rgb) = parse_color(unquoted) {
                    cfg.panel_accent = rgb;
                }
            }
            "panel_bg" => {
                if let Some(rgb) = parse_color(unquoted) {
                    cfg.panel_bg = rgb;
                }
            }
            "panel_elements" => {
                let is_list = val.trim_start().starts_with('[');
                let elems: Vec<String> = parse_string_list(val)
                    .into_iter()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| PANEL_ELEMENTS.contains(&s.as_str()))
                    .collect();
                if is_list || !elems.is_empty() {
                    cfg.panel_elements = elems;
                }
            }
            "record_resolution" | "record_size" | "recording_resolution" => {
                if let Some((w, h)) = parse_int_pair(unquoted) {
                    if w <= 0 || h <= 0 {
                        cfg.record_resolution = (0, 0);
                    } else {
                        cfg.record_resolution = (w.clamp(160, 3840), h.clamp(120, 2160));
                    }
                }
            }
            "record_fps" | "record_framerate" | "recording_fps" => {
                if let Ok(n) = unquoted.parse::<u32>() {
                    cfg.record_fps = if n == 0 { 0 } else { n.clamp(1, 60) };
                }
            }
            "record_audio" | "recording_audio" => {
                let v = unquoted.to_ascii_lowercase();
                cfg.record_audio = matches!(v.as_str(), "true" | "yes" | "on" | "1");
            }
            "record_max_size_mb" | "record_max_mb" | "recording_max_size_mb" => {
                if let Ok(n) = unquoted.parse::<u32>() {
                    cfg.record_max_size_mb = n.min(1024);
                }
            }
            "autostart" | "exec_on_start" | "startup" => {
                if val.starts_with('[') && !val.trim_end().ends_with(']') {
                    autostart_multiline = Some(val.to_string());
                } else {
                    for cmd in parse_string_list(val) {
                        let cmd = cmd.trim().to_string();
                        if !cmd.is_empty() {
                            cfg.autostart.push(cmd);
                        }
                    }
                }
            }
            "bind" => {
                binds_specified = true;
                let parsed = parse_bind_line(val).or_else(|| {
                    let u = unquote(val);
                    if u != val { parse_bind_line(u) } else { None }
                });
                if let Some(bind) = parsed {
                    parsed_binds.push(bind);
                }
            }
            "mouse_bind" => {
                mouse_binds_specified = true;
                let parsed = parse_mouse_bind_line(val).or_else(|| {
                    let u = unquote(val);
                    if u != val { parse_mouse_bind_line(u) } else { None }
                });
                if let Some(bind) = parsed {
                    parsed_mouse_binds.push(bind);
                }
            }
            _ => {}
        }
    }
    flush_table_draft(&mut draft, &mut parsed_binds, &mut parsed_mouse_binds, &mut parsed_outputs);

    if binds_specified {
        cfg.binds = parsed_binds;
    } else {
        cfg.binds = default_binds();
    }
    if mouse_binds_specified {
        cfg.mouse_binds = parsed_mouse_binds;
    } else {
        cfg.mouse_binds = default_mouse_binds();
    }
    cfg.outputs = parsed_outputs;
    resolve_binds(&mut cfg.binds, &mut cfg.mouse_binds, cfg.main_mod);

    if let Some(sh) = custom_shader_path {
        if sh.eq_ignore_ascii_case("none") || sh.is_empty() {
            cfg.bg_shader_source = None;
            cfg.bg_shader_path = None;
        } else {
            let p = resolve_shader_path_in(&sh, config_dir);
            match fs::read_to_string(&p) {
                Ok(src) => {
                    cfg.bg_shader_source = Some(src);
                    cfg.bg_shader_path = Some(p);
                }
                Err(err) => {
                    eprintln!(
                        "[dimwm] failed to read bg_shader {}: {err}",
                        p.display()
                    );
                }
            }
        }
    }

    cfg
}

impl Config {
    fn default_config_base() -> Self {
        Self {
            main_mod: MainMod::Super,
            fps: 180,
            window_size: (1150, 780),
            spawn_dist: 2.12,
            mouse_sens: 0.0025,
            xkb_layout: "us,ru".to_string(),
            xkb_options: "grp:alt_shift_toggle".to_string(),
            bg_color: [0.06, 0.06, 0.09],
            bg_shader_source: Some(default_shader_code()),
            bg_shader_path: None,
            bg_shader_scale: 0.25,
            binds: Vec::new(),
            mouse_binds: Vec::new(),
            autostart: Vec::new(),
            record_resolution: (0, 0),
            record_fps: 0,
            record_audio: true,
            record_max_size_mb: 9,
            panel_side: PanelSide::Top,
            panel_width_mode: PanelWidthMode::Fixed,
            panel_width: 760,
            panel_height: 640,
            panel_opacity: 0.94,
            panel_accent: [0.62, 0.90, 0.98],
            panel_bg: [0.066, 0.078, 0.118],
            panel_elements: default_panel_elements(),
            outputs: BTreeMap::new(),
            audio_server: AudioServer::PipeWire,
        }
    }

    pub fn main_mod_label(&self) -> &'static str {
        match self.main_mod {
            MainMod::Super => "Super",
            MainMod::Alt => "Alt",
            MainMod::Ctrl => "Ctrl",
        }
    }

    pub fn is_mod_active(&self, m: &ModifiersState) -> bool {
        match self.main_mod {
            MainMod::Super => m.logo,
            MainMod::Alt => m.alt,
            MainMod::Ctrl => m.ctrl,
        }
    }

    pub fn recording_bind_labels(&self) -> (String, String) {
        let mut pause_lbl = format!("{}+Shift+P", self.main_mod_label());
        let mut stop_lbl = format!("{}+R", self.main_mod_label());
        for b in &self.binds {
            let mut parts = Vec::new();
            if b.mods.ctrl {
                parts.push("Ctrl");
            }
            if b.mods.alt {
                parts.push("Alt");
            }
            if b.mods.logo {
                parts.push("Super");
            }
            if b.mods.shift {
                parts.push("Shift");
            }
            parts.push(&b.key_label);
            let joined = parts.join("+");
            match b.action {
                Action::PauseRecord => pause_lbl = joined,
                Action::ToggleRecord => stop_lbl = joined,
                _ => {}
            }
        }
        (pause_lbl, stop_lbl)
    }

    fn load_internal(create: bool) -> Option<Self> {
        let dir = config_dir();
        let cfg_path = dir.join("config.toml");
        let shader_path = dir.join("bg.glsl");

        if create {
            let _ = fs::create_dir_all(&dir);
            if !shader_path.exists() {
                let _ = fs::write(&shader_path, default_shader_code());
            }
            if !cfg_path.exists() {
                let _ = fs::write(&cfg_path, default_config_text(&shader_path));
            } else if let Ok(existing) = fs::read_to_string(&cfg_path) {
                migrate_old_config(&cfg_path, &existing);
            }
        }

        let content = fs::read_to_string(&cfg_path).ok()?;
        Some(parse_config(&content, &dir))
    }

    pub fn load_or_create() -> Self {
        Self::load_internal(true).unwrap_or_default()
    }

    pub fn reload() -> Option<Self> {
        Self::load_internal(false)
    }
}

/// Parses either a single TOML-ish scalar (`"cmd"` / `cmd`) or a bracketed
/// list (`["cmd 1", 'cmd 2']`) used by `autostart`.
fn parse_string_list(raw: &str) -> Vec<String> {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        let mut chars = inner.chars().peekable();
        let flush = |cur: &mut String, out: &mut Vec<String>| {
            let v = cur.trim().to_string();
            if !v.is_empty() {
                out.push(v);
            }
            cur.clear();
        };
        while let Some(c) = chars.next() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                    cur.push(c);
                } else if q == b'"' && c == '\\' {
                    escaped = true;
                } else if c as u8 == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            } else if c == '"' || c == '\'' {
                quote = Some(c as u8);
            } else if c == ',' {
                flush(&mut cur, &mut out);
            } else {
                cur.push(c);
            }
        }
        flush(&mut cur, &mut out);
        return out;
    }
    let single = unquote(t);
    if single.is_empty() || single.eq_ignore_ascii_case("none") || single == "[]" {
        Vec::new()
    } else {
        vec![single.to_string()]
    }
}

fn color_hex(c: [f32; 3]) -> String {
    format!(
        "#{:02x}{:02x}{:02x}",
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8
    )
}

fn set_root_keys(content: &str, updates: &[(String, String)]) -> String {
    let mut found = vec![false; updates.len()];
    let mut out = String::new();
    let mut in_table = false;
    let mut inserted = false;
    let missing = |found: &[bool], updates: &[(String, String)]| -> String {
        updates
            .iter()
            .enumerate()
            .filter(|(i, _)| !found[*i])
            .map(|(_, (k, v))| format!("{k} = {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    for line in content.lines() {
        let trimmed = strip_comment(line).trim();
        if trimmed.starts_with('[') {
            if !in_table && !inserted {
                let add = missing(&found, updates);
                if !add.is_empty() {
                    out.push_str(&add);
                    out.push('\n');
                }
                inserted = true;
            }
            in_table = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if !in_table {
            if let Some((k, _)) = trimmed.split_once('=') {
                if let Some(idx) = updates.iter().position(|(key, _)| key == k.trim()) {
                    out.push_str(&updates[idx].0);
                    out.push_str(" = ");
                    out.push_str(&updates[idx].1);
                    out.push('\n');
                    found[idx] = true;
                    continue;
                }
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    if !inserted {
        let add = missing(&found, updates);
        if !add.is_empty() {
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&add);
            out.push('\n');
        }
    }
    out
}

pub(crate) fn save_panel_settings(cfg: &Config) -> bool {
    let path = config_dir().join("config.toml");
    let Ok(existing) = fs::read_to_string(&path) else {
        return false;
    };
    let elems = cfg
        .panel_elements
        .iter()
        .map(|e| format!("\"{}\"", e.replace('"', "")))
        .collect::<Vec<_>>()
        .join(", ");
    let updates = vec![
        (
            "panel_side".to_string(),
            format!("\"{}\"", cfg.panel_side.as_str()),
        ),
        (
            "panel_width_mode".to_string(),
            format!("\"{}\"", cfg.panel_width_mode.as_str()),
        ),
        ("panel_width".to_string(), cfg.panel_width.to_string()),
        ("panel_height".to_string(), cfg.panel_height.to_string()),
        (
            "panel_opacity".to_string(),
            format!("{:.2}", cfg.panel_opacity),
        ),
        (
            "panel_accent".to_string(),
            format!("\"{}\"", color_hex(cfg.panel_accent)),
        ),
        (
            "panel_bg".to_string(),
            format!("\"{}\"", color_hex(cfg.panel_bg)),
        ),
        ("panel_elements".to_string(), format!("[{elems}]")),
        (
            "audioserver".to_string(),
            format!("\"{}\"", cfg.audio_server.as_str()),
        ),
    ];
    let updated = set_root_keys(&existing, &updates);
    fs::write(path, updated).is_ok()
}

fn format_output_section(id: &str, cfg: &OutputConfig) -> Option<String> {
    let mut keys = Vec::new();
    if let Some((w, h)) = cfg.resolution {
        keys.push(format!("resolution = [{w}, {h}]"));
    }
    if let Some(hz) = cfg.refresh {
        keys.push(format!("refresh = {hz}"));
    }
    if cfg.color_depth != 8 || !keys.is_empty() {
        keys.push(format!("color_depth = {}", cfg.color_depth));
    }
    if keys.is_empty() {
        return None;
    }
    let name = id.replace('"', "");
    let mut out = format!("[output.\"{name}\"]\n");
    for key in keys {
        out.push_str(&key);
        out.push('\n');
    }
    Some(out)
}

fn set_output_section(content: &str, id: &str, cfg: &OutputConfig) -> String {
    let wanted = id.to_ascii_lowercase();
    let mut out = String::new();
    let mut skipping = false;
    let mut wrote = false;
    for line in content.lines() {
        let trimmed = strip_comment(line).trim();
        if trimmed.starts_with('[') {
            if skipping {
                skipping = false;
            }
            if let Some(name) = parse_output_section_name(trimmed) {
                if name.to_ascii_lowercase() == wanted {
                    skipping = true;
                    if !wrote {
                        if let Some(sec) = format_output_section(id, cfg) {
                            out.push_str(&sec);
                        }
                        wrote = true;
                    }
                    continue;
                }
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if skipping {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !wrote {
        if let Some(sec) = format_output_section(id, cfg) {
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&sec);
        }
    }
    out
}

/// Persist one display's settings section into config.toml.
pub(crate) fn save_output_settings(cfg: &Config, id: &str) -> bool {
    let path = config_dir().join("config.toml");
    let Ok(existing) = fs::read_to_string(&path) else {
        return false;
    };
    let out_cfg = cfg.outputs.get(id).cloned().unwrap_or_default();
    let updated = set_output_section(&existing, id, &out_cfg);
    fs::write(path, updated).is_ok()
}

fn format_action_arg(arg: &str) -> String {
    if arg.chars().any(|c| c.is_whitespace() || c == ',' || c == '#') {
        format!("\"{arg}\"")
    } else {
        arg.to_string()
    }
}

pub(crate) fn action_config_text(action: &Action) -> String {
    match action {
        Action::Exec(cmd) => format!("exec {cmd}"),
        Action::Screenshot => "screenshot".into(),
        Action::RegionScreenshot => "regionscreenshot".into(),
        Action::ToggleRecord => "toggle_record".into(),
        Action::PauseRecord => "pause_record".into(),
        Action::CloseWindow => "close".into(),
        Action::FocusNext => "focus_next".into(),
        Action::FocusPrev => "focus_prev".into(),
        Action::YawLeft => "yaw_left".into(),
        Action::YawRight => "yaw_right".into(),
        Action::ResizeUp => "resize_up".into(),
        Action::ResizeDown => "resize_down".into(),
        Action::ResizeLeft => "resize_left".into(),
        Action::ResizeRight => "resize_right".into(),
        Action::ZoomIn => "zoom_in".into(),
        Action::ZoomOut => "zoom_out".into(),
        Action::ResetView => "reset_view".into(),
        Action::Fullscreen => "fullscreen".into(),
        Action::StretchScreen => "stretch_screen".into(),
        Action::SnapTile => "snap_tile".into(),
        Action::ReloadConfig => "reload_config".into(),
        Action::SwitchShader(path) => format!(
            "switch-shader {}",
            format_action_arg(path)
        ),
        Action::SwitchShaderNoTimereset(path) => format!(
            "switch-shader-notimereset {}",
            format_action_arg(path)
        ),
        Action::RingMenu => "panel_menu".into(),
        Action::Overview => "overview".into(),
        Action::SettingsMenu => "settings_menu".into(),
        Action::DisplayNext => "display_next".into(),
        Action::DisplayPrev => "display_prev".into(),
        Action::VolumeUp => "volume_up".into(),
        Action::VolumeDown => "volume_down".into(),
        Action::VolumeMute => "volume_mute".into(),
        Action::BrightnessUp => "brightness_up".into(),
        Action::BrightnessDown => "brightness_down".into(),
        Action::MoveWindowLeft => "move_window_left".into(),
        Action::MoveWindowRight => "move_window_right".into(),
        Action::MoveWindowUp => "move_window_up".into(),
        Action::MoveWindowDown => "move_window_down".into(),
        Action::MoveWindowForward => "move_window_forward".into(),
        Action::MoveWindowBack => "move_window_back".into(),
        Action::Exit => "exit".into(),
    }
}

fn bind_mods_str(b: &Keybind, main_mod: MainMod) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let uses_main = match main_mod {
        MainMod::Super => b.mods.logo,
        MainMod::Alt => b.mods.alt,
        MainMod::Ctrl => b.mods.ctrl,
    };
    if uses_main {
        parts.push("Mod");
    }
    if b.mods.logo && !(uses_main && main_mod == MainMod::Super) {
        parts.push("Super");
    }
    if b.mods.ctrl && !(uses_main && main_mod == MainMod::Ctrl) {
        parts.push("Ctrl");
    }
    if b.mods.alt && !(uses_main && main_mod == MainMod::Alt) {
        parts.push("Alt");
    }
    if b.mods.shift {
        parts.push("Shift");
    }
    if parts.is_empty() {
        "None".to_string()
    } else {
        parts.join(" + ")
    }
}

pub(crate) fn bind_keys_label(b: &Keybind, main_mod: MainMod) -> String {
    let mods = bind_mods_str(b, main_mod);
    if mods == "None" {
        b.key_label.clone()
    } else {
        format!("{} + {}", mods, b.key_label)
    }
}

fn format_bind_line(b: &Keybind, main_mod: MainMod) -> String {
    format!(
        "bind = {}, {}, {}",
        bind_mods_str(b, main_mod),
        b.key_label,
        action_config_text(&b.action)
    )
}

pub(crate) fn save_binds_explicit(binds: &[Keybind], main_mod: MainMod) -> bool {
    let path = config_dir().join("config.toml");
    let Ok(existing) = fs::read_to_string(&path) else {
        return false;
    };
    let mut out = String::new();
    let mut in_table = false;
    let mut skipping_bind_table = false;
    for line in existing.lines() {
        let trimmed = strip_comment(line).trim().to_ascii_lowercase();
        if trimmed.starts_with("[[") {
            skipping_bind_table = trimmed == "[[bind]]";
            in_table = true;
            if skipping_bind_table {
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if trimmed.starts_with('[') {
            skipping_bind_table = false;
            in_table = true;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if skipping_bind_table {
            continue;
        }
        if !in_table && (trimmed.starts_with("bind =") || trimmed.starts_with("bind=")) {
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    let block = binds
        .iter()
        .map(|b| format_bind_line(b, main_mod))
        .collect::<Vec<_>>()
        .join("\n");
    let updated = insert_root_additions(&out, &block);
    fs::write(path, updated).is_ok()
}

fn parse_int_pair(s: &str) -> Option<(i32, i32)> {
    let trimmed = s.trim();
    let inner = trimmed.strip_prefix('[')?.strip_suffix(']')?;
    let (a, b) = inner.split_once(',')?;
    if b.contains(',') {
        return None;
    }
    let w = a.trim().parse::<i32>().ok()?;
    let h = b.trim().parse::<i32>().ok()?;
    Some((w, h))
}

fn parse_color(s: &str) -> Option<[f32; 3]> {
    let trimmed = s.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if hex.len() != 6 || !hex.is_ascii() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let r = u8::from_str_radix(&hex[0..2], 16).ok()? as f32 / 255.0;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()? as f32 / 255.0;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()? as f32 / 255.0;
        return Some([r, g, b]);
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        let nums: Result<Vec<f32>, _> = inner
            .split(',')
            .map(|p| p.trim().parse::<f32>())
            .collect();
        let nums = nums.ok()?;
        if nums.len() == 3 && nums.iter().all(|n| n.is_finite()) {
            return Some([
                nums[0].clamp(0.0, 1.0),
                nums[1].clamp(0.0, 1.0),
                nums[2].clamp(0.0, 1.0),
            ]);
        }
    }
    None
}

fn parse_mod_tokens(mods_str: &str, allow_extra_key: bool) -> Option<(ModMask, Option<Keysym>)> {
    let mut mods = ModMask {
        main: false,
        logo: false,
        shift: false,
        ctrl: false,
        alt: false,
    };
    let mut extra_key: Option<Keysym> = None;

    for token in mods_str.split(|c: char| c == '+' || c.is_whitespace()) {
        let t = unquote(token);
        if t.is_empty() || t.eq_ignore_ascii_case("NONE") {
            continue;
        }
        match t.to_ascii_uppercase().as_str() {
            "MOD" | "MAIN" => mods.main = true,
            "SUPER" | "WIN" | "LOGO" | "META" | "MOD4" => mods.logo = true,
            "SHIFT" => mods.shift = true,
            "CTRL" | "CONTROL" => mods.ctrl = true,
            "ALT" | "MOD1" => mods.alt = true,
            _ => {
                if allow_extra_key && extra_key.is_none() {
                    extra_key = parse_keysym(t);
                    if extra_key.is_none() {
                        return None;
                    }
                } else {
                    return None;
                }
            }
        }
    }
    Some((mods, extra_key))
}

fn parse_mouse_bind_line(val: &str) -> Option<MouseBind> {
    let mut parts = val.splitn(3, ',');
    let first = parts.next()?.trim();
    let second = parts.next()?.trim();
    if let Some(third) = parts.next() {
        return parse_mouse_bind_parts(first, second, third.trim());
    }

    let combo = first;
    let action = second;
    if parse_mouse_button(combo).is_some() {
        return parse_mouse_bind_parts("", combo, action);
    }
    if let Some((mods_part, btn_part)) = combo.rsplit_once('+') {
        if parse_mouse_button(btn_part.trim()).is_some() {
            return parse_mouse_bind_parts(mods_part, btn_part, action);
        }
    }
    parse_mouse_bind_parts(combo, "none", action)
}

fn parse_mouse_bind_parts(mods_str: &str, btn_str: &str, act_str: &str) -> Option<MouseBind> {
    let (mods, extra_key) = parse_mod_tokens(mods_str, true)?;
    let button = parse_mouse_button(unquote(btn_str))?;
    let action = parse_mouse_action(unquote(act_str))?;

    if !mods.has_any() && extra_key.is_none() && button == MouseButton::None {
        return None;
    }

    Some(MouseBind {
        mods,
        extra_key,
        button,
        action,
    })
}

fn parse_mouse_button(s: &str) -> Option<MouseButton> {
    match s.to_ascii_lowercase().as_str() {
        "" | "none" | "move" => Some(MouseButton::None),
        "lmb" | "left" | "btn_left" | "mouse1" | "1" => Some(MouseButton::Left),
        "rmb" | "right" | "btn_right" | "mouse2" | "2" => Some(MouseButton::Right),
        "mmb" | "middle" | "btn_middle" | "mouse3" | "3" => Some(MouseButton::Middle),
        "side1" | "side" | "btn_side" | "mouse4" | "4" => Some(MouseButton::Side1),
        "side2" | "extra" | "btn_extra" | "mouse5" | "5" => Some(MouseButton::Side2),
        "back" => Some(MouseButton::Code(0x116)),
        "forward" => Some(MouseButton::Code(0x115)),
        other => other.parse::<u32>().ok().map(MouseButton::Code),
    }
}

fn parse_mouse_action(s: &str) -> Option<MouseAction> {
    match s.to_ascii_lowercase().as_str() {
        "camera_look" | "look" | "camera" => Some(MouseAction::CameraLook),
        "move_freehand" | "freehand" | "move" | "drag" => Some(MouseAction::MoveFreehand),
        "move_orbit" | "orbit" => Some(MouseAction::MoveOrbit),
        "rotate_free" | "rotate" => Some(MouseAction::RotateFree),
        "rotate_x" => Some(MouseAction::RotateX),
        "rotate_y" => Some(MouseAction::RotateY),
        "rotate_z" => Some(MouseAction::RotateZ),
        _ => None,
    }
}

fn parse_bind_line(val: &str) -> Option<Keybind> {
    let mut parts = val.splitn(3, ',');
    let first = parts.next()?.trim();
    let second = parts.next()?.trim();
    if let Some(third) = parts.next() {
        return parse_bind_parts(first, second, third.trim());
    }

    let combo = first;
    let action = second;
    if let Some((mods_part, key_part)) = combo.rsplit_once('+') {
        parse_bind_parts(mods_part, key_part, action)
    } else if let Some((mods_part, key_part)) = combo.rsplit_once(char::is_whitespace) {
        parse_bind_parts(mods_part, key_part, action)
    } else {
        parse_bind_parts("", combo, action)
    }
}

fn make_keybind(mods_str: &str, key_str: &str, action: Action) -> Option<Keybind> {
    let (mods, _) = parse_mod_tokens(mods_str, false)?;
    let key_clean = unquote(key_str);
    let keysym = parse_keysym(key_clean)?;

    Some(Keybind {
        mods,
        keysym,
        key_label: key_clean.to_string(),
        action,
    })
}

fn parse_bind_parts(mods_str: &str, key_str: &str, act_str: &str) -> Option<Keybind> {
    let action = parse_action(unquote(act_str))?;
    make_keybind(mods_str, key_str, action)
}

fn parse_action(s: &str) -> Option<Action> {
    let s = s.trim();
    if let Some(prefix) = s.get(..4) {
        if prefix.eq_ignore_ascii_case("exec") {
            let after = &s[4..];
            if let Some(first) = after.chars().next() {
                if first.is_whitespace() || first == ',' {
                    let cmd = after[first.len_utf8()..]
                        .trim_start_matches(|c: char| c == ',' || c.is_whitespace())
                        .trim();
                    if !cmd.is_empty() {
                        return Some(Action::Exec(cmd.to_string()));
                    }
                }
            }
        }
    }
    let lower = s.to_ascii_lowercase();
    for (prefix, reset) in [
        ("switch-shader-notimereset", false),
        ("switch-shader", true),
        ("switch_shader_notimereset", false),
        ("switch_shader", true),
    ] {
        if lower.starts_with(prefix) {
            let after = &s[prefix.len()..];
            if let Some(first) = after.chars().next() {
                if first.is_whitespace() || first == ',' {
                    let path = unquote(
                        after[first.len_utf8()..]
                            .trim_start_matches(|c: char| c == ',' || c.is_whitespace()),
                    );
                    if !path.is_empty() {
                        return Some(if reset {
                            Action::SwitchShader(path.to_string())
                        } else {
                            Action::SwitchShaderNoTimereset(path.to_string())
                        });
                    }
                }
            }
        }
    }
    match lower.as_str() {
        "screenshot" => Some(Action::Screenshot),
        "regionscreenshot" | "region_screenshot" | "region" => Some(Action::RegionScreenshot),
        "toggle_record" | "record" => Some(Action::ToggleRecord),
        "pause_record" | "record_pause" => Some(Action::PauseRecord),
        "close" | "close_window" | "killactive" => Some(Action::CloseWindow),
        "focus_next" => Some(Action::FocusNext),
        "focus_prev" => Some(Action::FocusPrev),
        "yaw_left" => Some(Action::YawLeft),
        "yaw_right" => Some(Action::YawRight),
        "resize_up" => Some(Action::ResizeUp),
        "resize_down" => Some(Action::ResizeDown),
        "resize_left" => Some(Action::ResizeLeft),
        "resize_right" => Some(Action::ResizeRight),
        "zoom_in" => Some(Action::ZoomIn),
        "zoom_out" => Some(Action::ZoomOut),
        "reset_view" => Some(Action::ResetView),
        "fullscreen" | "toggle_fullscreen" => Some(Action::Fullscreen),
        "stretch_screen" | "stretch" | "maximize_screen" => Some(Action::StretchScreen),
        "snap_tile" | "snap" | "tile_snap" => Some(Action::SnapTile),
        "reload_config" | "reload" => Some(Action::ReloadConfig),
        "ring_menu" | "ringmenu" | "radial_menu" | "menu" | "panel_menu" | "panel" => {
            Some(Action::RingMenu)
        }
        "overview" | "expose" | "window_overview" | "show_windows" | "overview_mode" => {
            Some(Action::Overview)
        }
        "settings_menu" | "settings" | "panel_settings" | "menu_settings" => {
            Some(Action::SettingsMenu)
        }
        "display_next" | "next_display" | "monitor_next" | "output_next" => {
            Some(Action::DisplayNext)
        }
        "display_prev" | "prev_display" | "previous_display" | "monitor_prev"
        | "output_prev" => Some(Action::DisplayPrev),
        "volume_up" | "volup" | "volumeup" | "audio_up" | "raise_volume" => {
            Some(Action::VolumeUp)
        }
        "volume_down" | "voldown" | "volumedown" | "audio_down" | "lower_volume" => {
            Some(Action::VolumeDown)
        }
        "volume_mute" | "volmute" | "mute" | "audio_mute" | "toggle_mute" => {
            Some(Action::VolumeMute)
        }
        "brightness_up" | "brightup" | "brightnessup" | "bright_up" => {
            Some(Action::BrightnessUp)
        }
        "brightness_down" | "brightdown" | "brightnessdown" | "bright_down" => {
            Some(Action::BrightnessDown)
        }
        "move_window_left" | "move_left" | "window_left" => Some(Action::MoveWindowLeft),
        "move_window_right" | "move_right" | "window_right" => Some(Action::MoveWindowRight),
        "move_window_up" | "move_up" | "window_up" => Some(Action::MoveWindowUp),
        "move_window_down" | "move_down" | "window_down" => Some(Action::MoveWindowDown),
        "move_window_forward" | "move_forward" | "window_forward" | "move_window_front" => {
            Some(Action::MoveWindowForward)
        }
        "move_window_back" | "move_back" | "window_back" | "move_window_backward" => {
            Some(Action::MoveWindowBack)
        }
        "exit" | "quit" => Some(Action::Exit),
        _ => None,
    }
}

pub(crate) fn normalize_sym(sym: Keysym) -> Keysym {
    let raw = sym.raw();
    if (0x0041..=0x005A).contains(&raw) {
        return Keysym::new(raw + 0x20);
    }
    if (0x0410..=0x042F).contains(&raw) {
        return Keysym::new(raw + 0x20);
    }
    if raw == 0x0401 {
        return Keysym::new(0x0451);
    }
    match raw {
        0x0439 => Keysym::q,
        0x0446 => Keysym::w,
        0x0443 => Keysym::e,
        0x043A => Keysym::r,
        0x0435 => Keysym::t,
        0x043D => Keysym::y,
        0x0433 => Keysym::u,
        0x0448 => Keysym::i,
        0x0449 => Keysym::o,
        0x0437 => Keysym::p,
        0x0444 => Keysym::a,
        0x044B => Keysym::s,
        0x0432 => Keysym::d,
        0x0430 => Keysym::f,
        0x043F => Keysym::g,
        0x0440 => Keysym::h,
        0x043E => Keysym::j,
        0x043B => Keysym::k,
        0x0434 => Keysym::l,
        0x044F => Keysym::z,
        0x0447 => Keysym::x,
        0x0441 => Keysym::c,
        0x043C => Keysym::v,
        0x0438 => Keysym::b,
        0x0442 => Keysym::n,
        0x044C => Keysym::m,
        0x0445 => Keysym::bracketleft,
        0x044A => Keysym::bracketright,
        0x0436 => Keysym::semicolon,
        0x044D => Keysym::apostrophe,
        0x0431 => Keysym::comma,
        0x044E => Keysym::period,
        0x0451 => Keysym::grave,
        _ => sym,
    }
}

fn parse_keysym(name: &str) -> Option<Keysym> {
    let sym = match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => Keysym::Return,
        "space" => Keysym::space,
        "tab" => Keysym::Tab,
        "escape" | "esc" => Keysym::Escape,
        "backspace" => Keysym::BackSpace,
        "left" => Keysym::Left,
        "right" => Keysym::Right,
        "up" => Keysym::Up,
        "down" => Keysym::Down,
        "equal" | "=" => Keysym::equal,
        "plus" | "+" => Keysym::plus,
        "minus" | "-" => Keysym::minus,
        "0" => Keysym::_0,
        "1" => Keysym::_1,
        "2" => Keysym::_2,
        "3" => Keysym::_3,
        "4" => Keysym::_4,
        "5" => Keysym::_5,
        "6" => Keysym::_6,
        "7" => Keysym::_7,
        "8" => Keysym::_8,
        "9" => Keysym::_9,
        "a" => Keysym::a,
        "b" => Keysym::b,
        "c" => Keysym::c,
        "d" => Keysym::d,
        "e" => Keysym::e,
        "f" => Keysym::f,
        "g" => Keysym::g,
        "h" => Keysym::h,
        "i" => Keysym::i,
        "j" => Keysym::j,
        "k" => Keysym::k,
        "l" => Keysym::l,
        "m" => Keysym::m,
        "n" => Keysym::n,
        "o" => Keysym::o,
        "p" => Keysym::p,
        "q" => Keysym::q,
        "r" => Keysym::r,
        "s" => Keysym::s,
        "t" => Keysym::t,
        "u" => Keysym::u,
        "v" => Keysym::v,
        "w" => Keysym::w,
        "x" => Keysym::x,
        "y" => Keysym::y,
        "z" => Keysym::z,
        "f1" => Keysym::F1,
        "f2" => Keysym::F2,
        "f3" => Keysym::F3,
        "f4" => Keysym::F4,
        "f5" => Keysym::F5,
        "f6" => Keysym::F6,
        "f7" => Keysym::F7,
        "f8" => Keysym::F8,
        "f9" => Keysym::F9,
        "f10" => Keysym::F10,
        "f11" => Keysym::F11,
        "f12" => Keysym::F12,
        _ => {
            if name.contains('\0') {
                return None;
            }
            let raw = keysyms::KEY_NoSymbol;
            let parsed = smithay::input::keyboard::xkb::keysym_from_name(
                name,
                smithay::input::keyboard::xkb::KEYSYM_CASE_INSENSITIVE,
            );
            if parsed.raw() == raw {
                return None;
            }
            parsed
        }
    };
    Some(normalize_sym(sym))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_autostart_scalar_list_and_multiline() {
        let content = r#"
autostart = "first --flag"
autostart = ["second", 'third with space']
autostart = [
  "fourth",
  "fifth",
]
"#;
        let cfg = parse_config(content, std::path::Path::new("/tmp"));
        assert_eq!(
            cfg.autostart,
            vec![
                "first --flag".to_string(),
                "second".to_string(),
                "third with space".to_string(),
                "fourth".to_string(),
                "fifth".to_string()
            ]
        );
    }

    #[test]
    fn parses_recording_settings() {
        let cfg = parse_config(
            "record_resolution = [1600, 900]\nrecord_fps = 24\nrecord_audio = false\nrecord_max_size_mb = 12\n",
            std::path::Path::new("/tmp"),
        );
        assert_eq!(cfg.record_resolution, (1600, 900));
        assert_eq!(cfg.record_fps, 24);
        assert!(!cfg.record_audio);
        assert_eq!(cfg.record_max_size_mb, 12);
        let defaults = parse_config("", std::path::Path::new("/tmp"));
        assert_eq!(defaults.record_resolution, (0, 0));
        assert_eq!(defaults.record_fps, 0);
        assert_eq!(defaults.record_max_size_mb, 9);
        let unlimited = parse_config("record_max_size_mb = 0\n", std::path::Path::new("/tmp"));
        assert_eq!(unlimited.record_max_size_mb, 0);
        let cfg_native = parse_config(
            "record_resolution = [0, 0]\nrecord_fps = 0\nrecord_audio = yes\n",
            std::path::Path::new("/tmp"),
        );
        assert_eq!(cfg_native.record_resolution, (0, 0));
        assert_eq!(cfg_native.record_fps, 0);
        assert!(cfg_native.record_audio);
    }

    #[test]
    fn parses_panel_settings() {
        let cfg = parse_config(
            "panel_side = \"left\"\npanel_width_mode = \"fit_content\"\npanel_width = 900\npanel_height = 640\npanel_opacity = 0.7\npanel_accent = \"#ff8040\"\npanel_bg = [0.1, 0.2, 0.3]\npanel_elements = [\"clock\", \"settings\"]\n",
            std::path::Path::new("/tmp"),
        );
        assert_eq!(cfg.panel_side, PanelSide::Left);
        assert_eq!(cfg.panel_width_mode, PanelWidthMode::FitContent);
        assert_eq!(cfg.panel_width, 900);
        assert_eq!(cfg.panel_height, 640);
        assert!((cfg.panel_opacity - 0.7).abs() < 0.001);
        assert_eq!(cfg.panel_elements, vec!["clock".to_string(), "settings".to_string()]);
        let empty = parse_config("panel_elements = []\n", std::path::Path::new("/tmp"));
        assert!(empty.panel_elements.is_empty());
        assert_eq!(
            parse_config("panel_side = \"center\"\n", std::path::Path::new("/tmp")).panel_side,
            PanelSide::Center
        );
        assert_eq!(
            parse_config("audioserver = \"pulseaudio\"\n", std::path::Path::new("/tmp")).audio_server,
            AudioServer::PulseAudio
        );
        assert_eq!(
            parse_config("audioserver = \"pipewire\"\n", std::path::Path::new("/tmp")).audio_server,
            AudioServer::PipeWire
        );
        let out_cfg = parse_config(
            "[output.\"eDP-1\"]\nresolution = [1920, 1080]\nrefresh = 60\ncolor_depth = 10\n[output.\"HDMI-A-1\"]\ncolor_depth = 0\n",
            std::path::Path::new("/tmp"),
        );
        let edp = out_cfg.outputs.get("eDP-1").expect("eDP-1 section");
        assert_eq!(edp.resolution, Some((1920, 1080)));
        assert_eq!(edp.refresh, Some(60));
        assert_eq!(edp.color_depth, 10);
        assert_eq!(
            out_cfg.outputs.get("HDMI-A-1").map(|o| o.color_depth),
            Some(0)
        );
        assert_eq!(out_cfg.outputs.get("DP-1").map(|o| o.color_depth), None);
        assert_eq!(OutputConfig::default().color_depth, 8);
    }

    #[test]
    fn parses_mouse_binds() {
        let cfg = parse_config(
            "mouse_bind = Mod, none, camera_look\nmouse_bind = Mod + Z, none, rotate_y\nmouse_bind = Mod, lmb, move_freehand\n",
            std::path::Path::new("/tmp"),
        );
        assert_eq!(cfg.mouse_binds.len(), 3);
        assert_eq!(cfg.mouse_binds[0].action, MouseAction::CameraLook);
        assert_eq!(cfg.mouse_binds[1].action, MouseAction::RotateY);
        assert_eq!(cfg.mouse_binds[2].action, MouseAction::MoveFreehand);
        assert!(cfg.mouse_binds[0].mods.logo);
    }

    #[test]
    fn migration_adds_display_switch_binds() {
        let path = std::env::temp_dir().join(format!(
            "dimwm_cfg_migration_test_{}.toml",
            std::process::id()
        ));
        let existing = "bind = Mod, Q, close
bind = Mod + Alt, Space, ring_menu
bind = Mod + Alt, S, settings_menu
";
        fs::write(&path, existing).unwrap();
        migrate_old_config(&path, existing);
        let updated = fs::read_to_string(&path).unwrap();
        let _ = fs::remove_file(&path);
        let cfg = parse_config(&updated, std::path::Path::new("/tmp"));
        assert!(cfg.binds.iter().any(|b| b.action == Action::DisplayNext));
        assert!(cfg.binds.iter().any(|b| b.action == Action::DisplayPrev));
    }

    #[test]
    fn parses_ring_menu_action_and_default_bind() {
        let cfg = parse_config("bind = Mod + Alt, Space, panel_menu
bind = Mod + Alt, S, settings_menu
bind = Mod + Alt, Tab, display_next
bind = Mod + Alt + Shift, Tab, display_prev\n", std::path::Path::new("/tmp"));
        assert!(cfg
            .binds
            .iter()
            .any(|b| b.action == Action::RingMenu));
        assert!(default_binds()
            .iter()
            .any(|b| b.action == Action::RingMenu));
        let cfg = parse_config("bind = Mod, O, overview\n", std::path::Path::new("/tmp"));
        assert!(cfg
            .binds
            .iter()
            .any(|b| b.action == Action::Overview));
        assert!(default_binds()
            .iter()
            .any(|b| b.action == Action::Overview));
        let shader_cfg = parse_config(
            "bind = Mod + Alt, 1, switch-shader /tmp/a.glsl\nbind = Mod + Alt, 2, switch-shader-notimereset \"/tmp/b c.glsl\"\n",
            std::path::Path::new("/tmp"),
        );
        assert!(shader_cfg
            .binds
            .iter()
            .any(|b| b.action == Action::SwitchShader("/tmp/a.glsl".into())));
        assert!(shader_cfg.binds.iter().any(|b| {
            b.action == Action::SwitchShaderNoTimereset("/tmp/b c.glsl".into())
        }));
        assert_eq!(
            action_config_text(&Action::SwitchShaderNoTimereset("/tmp/b c.glsl".into())),
            "switch-shader-notimereset \"/tmp/b c.glsl\""
        );
        for act in [
            Action::VolumeUp,
            Action::VolumeDown,
            Action::VolumeMute,
            Action::BrightnessUp,
            Action::BrightnessDown,
            Action::MoveWindowLeft,
            Action::MoveWindowRight,
            Action::MoveWindowUp,
            Action::MoveWindowDown,
            Action::MoveWindowForward,
            Action::MoveWindowBack,
            Action::SettingsMenu,
            Action::DisplayNext,
            Action::DisplayPrev,
        ] {
            assert!(default_binds().iter().any(|b| b.action == act));
        }
    }
}
