use std::{
    collections::{HashMap, HashSet},
    process::Command,
    thread,
    time::Instant,
};

use glam::{Mat4, Quat, Vec3, Vec4};
use smithay::{
    backend::{
        allocator::{
            dmabuf::Dmabuf,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc,
        },
        drm::{DrmDevice, DrmDeviceFd, GbmBufferedSurface},
        input::{
            AbsolutePositionEvent, Axis, ButtonState, InputEvent, InputTime, KeyState,
            KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent,
        },
        renderer::{gles::GlesTexture, glow::GlowRenderer, utils::on_commit_buffer_handler, ImportDma},
        session::{libseat::LibSeatSession, Session},
        winit::WinitGraphicsBackend,
    },
    desktop::{utils::under_from_surface_tree, WindowSurfaceType},
    input::{
        dnd::{DnDGrab, DndGrabHandler, DndTarget, GrabType, Source},
        keyboard::{FilterResult, Keysym, XkbConfig},
        pointer::{AxisFrame, ButtonEvent, Focus, MotionEvent, PointerHandle},
        Seat, SeatHandler, SeatState,
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        drm::control::{
            atomic::AtomicModeReq,
            connector, crtc,
            property::{Value as DrmPropertyValue, ValueType as DrmPropertyValueType},
            AtomicCommitFlags, Device as ControlDevice, Mode as DrmMode, ModeTypeFlags,
        },
        input::Libinput,
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1,
            shell::server::xdg_toplevel,
        },
        wayland_server::{
            backend::{ClientData, ClientId, DisconnectReason, GlobalId},
            protocol::{wl_buffer, wl_output::WlOutput, wl_seat, wl_surface::WlSurface},
            DisplayHandle, Resource,
        },
    },
    utils::{Buffer as BufferCoord, Logical, Physical, Point, Serial, Size, SERIAL_COUNTER},
    wayland::{
        buffer::BufferHandler,
        compositor::{with_states, CompositorClientState, CompositorHandler, CompositorState},
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier},
        output::{OutputHandler, OutputManagerState},
        pointer_constraints::PointerConstraintsHandler,
        presentation::PresentationState,
        selection::{
            data_device::{
                set_data_device_focus, DataDeviceHandler, DataDeviceState, WaylandDndGrabHandler,
            },
            SelectionHandler,
        },
        shell::{
            wlr_layer::{
                Layer, LayerSurface, LayerSurfaceData, WlrLayerShellHandler, WlrLayerShellState,
            },
            xdg::{
                decoration::{XdgDecorationHandler, XdgDecorationState},
                PopupSurface, PositionerState, ToplevelSurface, XdgPopupSurfaceData,
                XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            },
        },
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
        xdg_activation::{
            XdgActivationHandler, XdgActivationState, XdgActivationToken,
            XdgActivationTokenData,
        },
    },
};

use crate::{
    ambient::AmbientPlayer,
    config::{
        self, normalize_sym, Action, Config, Keybind, ModMask, MouseAction, MouseButton,
        OutputConfig,
    },
    ring::{self, PanelHit, PanelStyle, RadialHit, RadialMenu, RingMenu, RingSliderKind},
    scene::{
        camera_eye, compute_popup_model, compute_view_proj, dir_from_yaw_pitch, raycast_quad,
        Layer3D,
        Popup3D, Saved3DState, Window3D, FOV_Y_DEG, QUAD_HALF_H, QUAD_HALF_W,
    },
};

pub(crate) fn set_connector_max_bpc(
    drm_fd: &DrmDeviceFd,
    connector: connector::Handle,
    depth: u32,
) -> Result<u32, String> {
    let props = drm_fd
        .get_properties(connector)
        .map_err(|e| format!("get_properties: {e}"))?;
    for (prop_handle, _) in props.iter() {
        let info = drm_fd
            .get_property(*prop_handle)
            .map_err(|e| format!("get_property: {e}"))?;
        if info.name().to_str().ok() == Some("max bpc") {
            let requested = depth as u64;
            let value = match info.value_type() {
                DrmPropertyValueType::UnsignedRange(min, max) => requested.clamp(min, max),
                _ => requested,
            };
            let mut req = AtomicModeReq::new();
            req.add_property(
                connector,
                *prop_handle,
                DrmPropertyValue::UnsignedRange(value),
            );
            drm_fd
                .atomic_commit(AtomicCommitFlags::ALLOW_MODESET, req)
                .map_err(|e| format!("atomic commit: {e}"))?;
            return Ok(value as u32);
        }
    }
    Err("connector has no 'max bpc' property".into())
}

pub(crate) fn collect_available_modes(conn: &connector::Info) -> Vec<DisplayModeInfo> {
    let mut modes: Vec<DisplayModeInfo> = conn
        .modes()
        .iter()
        .map(|m| {
            let (w, h) = m.size();
            DisplayModeInfo {
                w: w as i32,
                h: h as i32,
                refresh: m.vrefresh(),
            }
        })
        .collect();
    modes.sort_by(|a, b| {
        b.w.cmp(&a.w)
            .then_with(|| b.h.cmp(&a.h))
            .then_with(|| b.refresh.cmp(&a.refresh))
    });
    modes.dedup();
    modes
}

pub(crate) fn choose_drm_mode(
    conn: &connector::Info,
    out_cfg: &OutputConfig,
    target_fps: u32,
) -> Option<DrmMode> {
    let modes = conn.modes();
    if let Some((rw, rh)) = out_cfg.resolution {
        let matching: Vec<DrmMode> = modes
            .iter()
            .copied()
            .filter(|m| {
                let (w, h) = m.size();
                w as i32 == rw && h as i32 == rh
            })
            .collect();
        if !matching.is_empty() {
            if let Some(hz) = out_cfg.refresh {
                return matching
                    .into_iter()
                    .min_by_key(|m| (m.vrefresh() as i32 - hz as i32).abs());
            }
            return matching.into_iter().max_by_key(|m| m.vrefresh());
        }
    }
    if let Some(hz) = out_cfg.refresh {
        if let Some(m) = modes.iter().copied().min_by_key(|m| {
            let (w, h) = m.size();
            let diff = (m.vrefresh() as i32 - hz as i32).abs();
            (diff, -(w as i64 * h as i64))
        }) {
            return Some(m);
        }
    }
    if target_fps > 0 {
        modes
            .iter()
            .max_by_key(|m| {
                let (w, h) = m.size();
                let hz = m.vrefresh();
                let fps_diff = (hz as i32 - target_fps as i32).abs();
                (w as u64 * h as u64, -fps_diff)
            })
            .copied()
    } else {
        modes
            .iter()
            .max_by_key(|m| {
                let (w, h) = m.size();
                (w as u64 * h as u64, m.vrefresh())
            })
            .copied()
    }
    .or_else(|| {
        modes
            .iter()
            .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
            .copied()
    })
    .or_else(|| modes.first().copied())
}

pub(crate) fn create_tty_surface(
    drm: &mut DrmDevice,
    gbm: &GbmDevice<DrmDeviceFd>,
    renderer: &mut GlowRenderer,
    id: String,
    crtc: crtc::Handle,
    conn_handle: connector::Handle,
    drm_mode: DrmMode,
) -> Result<TtyDisplaySurface, String> {
    let drm_surface = drm
        .create_surface(crtc, drm_mode, &[conn_handle])
        .map_err(|e| format!("create_surface: {e}"))?;
    let allocator = GbmAllocator::new(
        gbm.clone(),
        GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
    );
    let render_formats = renderer.egl_context().dmabuf_render_formats().clone();
    let surface = GbmBufferedSurface::new(
        drm_surface,
        allocator,
        &[Fourcc::Argb8888, Fourcc::Xrgb8888],
        render_formats,
    )
    .map_err(|e| format!("GbmBufferedSurface: {e:?}"))?;
    let size = Mode::from(drm_mode).size;
    Ok(TtyDisplaySurface {
        id,
        crtc,
        surface,
        size,
        waiting_for_vblank: false,
        needs_redraw: true,
    })
}

pub(crate) struct ClientState {
    pub compositor_state: CompositorClientState,
}
impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DisplayModeInfo {
    pub w: i32,
    pub h: i32,
    pub refresh: u32,
}

impl DisplayModeInfo {
    pub fn label(&self) -> String {
        format!("{}x{}@{}", self.w, self.h, self.refresh)
    }
}

pub(crate) struct DisplayInit {
    pub id: String,
    pub mode: Mode,
    pub mode_info: DisplayModeInfo,
    pub refresh_hz: u32,
    pub available_modes: Vec<DisplayModeInfo>,
}

pub(crate) struct TtyDisplaySurface {
    pub id: String,
    pub crtc: crtc::Handle,
    pub surface: GbmBufferedSurface<GbmAllocator<DrmDeviceFd>, ()>,
    pub size: Size<i32, Physical>,
    pub waiting_for_vblank: bool,
    /// Set when the shared scene changed and this output has not yet
    /// presented the updated frame (e.g. it was waiting for vblank).
    pub needs_redraw: bool,
}

pub(crate) enum ActiveBackend {
    Winit(WinitGraphicsBackend<GlowRenderer>),
    Tty {
        displays: Vec<TtyDisplaySurface>,
        active_display: usize,
        renderer: GlowRenderer,
        drm: DrmDevice,
        gbm: GbmDevice<DrmDeviceFd>,
        libinput: Libinput,
        session: LibSeatSession,
    },
}

impl ActiveBackend {
    pub fn renderer(&mut self) -> &mut GlowRenderer {
        match self {
            ActiveBackend::Winit(b) => b.renderer(),
            ActiveBackend::Tty { renderer, .. } => renderer,
        }
    }

    pub fn size(&self) -> Size<i32, Physical> {
        match self {
            ActiveBackend::Winit(b) => b.window_size(),
            ActiveBackend::Tty {
                displays,
                active_display,
                ..
            } => displays
                .get(*active_display)
                .map(|d| d.size)
                .unwrap_or_else(|| (1, 1).into()),
        }
    }

    pub fn is_tty(&self) -> bool {
        matches!(self, ActiveBackend::Tty { .. })
    }

    pub fn any_ready(&self) -> bool {
        match self {
            ActiveBackend::Winit(_) => true,
            ActiveBackend::Tty { displays, .. } => {
                displays.is_empty() || displays.iter().any(|d| !d.waiting_for_vblank)
            }
        }
    }

    pub fn set_active_display(&mut self, idx: usize) {
        if let ActiveBackend::Tty {
            displays,
            active_display,
            ..
        } = self
        {
            if !displays.is_empty() {
                *active_display = idx.min(displays.len() - 1);
            }
        }
    }

}

#[derive(Clone, Copy, Default)]
pub(crate) struct CameraState {
    pub cam_pos: Vec3,
    pub target_pos: Vec3,
    pub cam_yaw: f32,
    pub cam_pitch: f32,
    pub cam_dist: f32,
    pub target_yaw: f32,
    pub target_pitch: f32,
    pub target_dist: f32,
}

pub(crate) struct DisplaySlot {
    pub id: String,
    pub output: Output,
    pub global: GlobalId,
    pub mode: Mode,
    pub mode_info: DisplayModeInfo,
    pub refresh_hz: u32,
    pub available_modes: Vec<DisplayModeInfo>,
    pub camera: CameraState,
}

enum RaycastHit {
    Layer {
        surf: WlSurface,
        surf_origin: Point<f64, Logical>,
        coords: (f64, f64),
    },
    Popup {
        surf: WlSurface,
        surf_origin: Point<f64, Logical>,
        coords: (f64, f64),
    },
    Window {
        idx: usize,
        surf: WlSurface,
        surf_origin: Point<f64, Logical>,
        coords: (f64, f64),
        norm: (f32, f32),
    },
}

fn next_palette(cur: [f32; 3], palette: &[[f32; 3]]) -> [f32; 3] {
    let idx = palette
        .iter()
        .position(|c| {
            (c[0] - cur[0]).abs() < 0.02
                && (c[1] - cur[1]).abs() < 0.02
                && (c[2] - cur[2]).abs() < 0.02
        })
        .map(|i| (i + 1) % palette.len())
        .unwrap_or(0);
    palette[idx]
}

pub(crate) struct State {
    pub display_handle: DisplayHandle,
    pub socket_name: String,
    pub config: Config,
    pub refresh_hz: u32,
    pub shader_dirty: bool,
    shader_time_offset: f32,
    ambient: AmbientPlayer,
    pub screenshot_requested: bool,
    pub region_screenshot_active: bool,
    pub region_screenshot_dragging: bool,
    pub region_screenshot_start: (f64, f64),
    pub region_screenshot_end: (f64, f64),
    pub record_toggle_requested: bool,
    pub record_pause_requested: bool,
    pub backend: ActiveBackend,
    pub compositor_state: CompositorState,
    pub xdg_shell_state: XdgShellState,
    pub _xdg_decoration_state: XdgDecorationState,
    pub layer_shell_state: WlrLayerShellState,
    pub shm_state: ShmState,
    pub dmabuf_state: DmabufState,
    pub data_device_state: DataDeviceState,
    #[allow(dead_code)]
    pub output_manager_state: OutputManagerState,
    #[allow(dead_code)]
    pub viewporter_state: ViewporterState,
    #[allow(dead_code)]
    pub single_pixel_buffer_state: SinglePixelBufferState,
    #[allow(dead_code)]
    pub presentation_state: PresentationState,
    pub xdg_activation_state: XdgActivationState,
    pub seat_state: SeatState<Self>,
    pub seat: Seat<Self>,
    pub output: Output,
    pub displays: Vec<DisplaySlot>,
    pub active_display: usize,
    pub outputs_dirty: bool,
    pub outputs_force_probe: bool,
    pub display_toast: Option<(String, Instant)>,

    pub windows: Vec<Window3D>,
    pub layers: Vec<Layer3D>,
    pub popups: Vec<Popup3D>,
    pub focused_idx: usize,
    pub hovered_idx: Option<usize>,
    pub manipulated_win: Option<usize>,
    pub phase_counter: f32,

    pub cam_pos: Vec3,
    pub target_pos: Vec3,
    pub cam_yaw: f32,
    pub cam_pitch: f32,
    pub cam_dist: f32,
    pub target_yaw: f32,
    pub target_pitch: f32,
    pub target_dist: f32,

    pub win_pressed: bool,
    pub ctrl_pressed: bool,
    pub shift_pressed: bool,
    pub alt_pressed: bool,
    pub logo_pressed: bool,
    pub space_pressed: bool,
    pub held_buttons: HashSet<u32>,
    pub held_keys: HashSet<Keysym>,
    pub swallowed_buttons: HashSet<u32>,
    pub swallowed_keys: HashSet<Keysym>,
    pub cursor_pos: (f64, f64),
    pub last_winit_pos: Option<(f64, f64)>,
    pub running: bool,
    pub start_time: Instant,
    pub ring_menu: RingMenu,
    pub radial_menu: RadialMenu,
    pub overview_open: bool,
    ring_slider_drag: Option<RingSliderKind>,
    radial_slider_drag: Option<usize>,
    pub bind_capture: Option<Action>,
    panel_local: Vec3,
    panel_vel: Vec3,
    panel_latched: bool,
    pub dnd_icon: Option<WlSurface>,
    pub dnd_icon_cache: Option<(Size<i32, BufferCoord>, GlesTexture)>,
    pub dnd_icon_origin: (f64, f64),
    pub dnd_icon_dirty: bool,
    pub dnd_icon_pos: (f32, f32),
    pub dnd_icon_vel: (f32, f32),
    pub dnd_icon_angle: f32,
    pub dnd_icon_ang_vel: f32,
    dnd_icon_physics_ready: bool,
}

impl State {
    pub fn new(
        dh: &DisplayHandle,
        socket_name: String,
        config: Config,
        mut backend: ActiveBackend,
        display_inits: Vec<DisplayInit>,
    ) -> Self {
        let compositor_state = CompositorState::new::<Self>(dh);
        let xdg_shell_state = XdgShellState::new::<Self>(dh);
        let _xdg_decoration_state = XdgDecorationState::new::<Self>(dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(dh);
        let shm_state = ShmState::new::<Self>(dh, vec![]);
        let data_device_state = DataDeviceState::new::<Self>(dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(dh);
        let viewporter_state = ViewporterState::new::<Self>(dh);
        let single_pixel_buffer_state = SinglePixelBufferState::new::<Self>(dh);
        let presentation_state = PresentationState::new::<Self>(dh, 1);
        let xdg_activation_state = XdgActivationState::new::<Self>(dh);

        let dmabuf_formats = backend.renderer().dmabuf_formats();
        let mut dmabuf_state = DmabufState::new();
        let _dmabuf_global = dmabuf_state.create_global::<Self>(dh, dmabuf_formats);

        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(dh, "seat-3d");

        let xkb_opts = if config.xkb_options.trim().is_empty() {
            None
        } else {
            Some(config.xkb_options.clone())
        };
        let xkb_cfg = XkbConfig {
            rules: "",
            model: "",
            layout: &config.xkb_layout,
            variant: "",
            options: xkb_opts,
        };
        if seat.add_keyboard(xkb_cfg, 200, 25).is_err() {
            seat.add_keyboard(Default::default(), 200, 25).unwrap();
        }
        seat.add_pointer();

        let mut displays: Vec<DisplaySlot> = Vec::new();
        let mut offset_x = 0;
        let inits = if display_inits.is_empty() {
            let mode = Mode {
                size: (1280, 720).into(),
                refresh: 60000,
            };
            vec![DisplayInit {
                id: "winit".to_string(),
                mode,
                mode_info: DisplayModeInfo {
                    w: mode.size.w,
                    h: mode.size.h,
                    refresh: 60,
                },
                refresh_hz: 60,
                available_modes: vec![DisplayModeInfo {
                    w: mode.size.w,
                    h: mode.size.h,
                    refresh: 60,
                }],
            }]
        } else {
            display_inits
        };
        for (idx, init) in inits.into_iter().enumerate() {
            let mode = init.mode;
            let output = Output::new(
                if idx == 0 {
                    "3dwm-out".to_string()
                } else {
                    format!("3dwm-out-{}", init.id)
                },
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "dimwm".into(),
                    model: init.id.clone(),
                    serial_number: format!("{idx:04}"),
                },
            );
            let global = output.create_global::<Self>(dh);
            output.change_current_state(
                Some(mode),
                None,
                None,
                Some((offset_x, 0).into()),
            );
            output.set_preferred(mode);
            offset_x += mode.size.w;
            displays.push(DisplaySlot {
                id: init.id,
                output,
                global,
                mode,
                mode_info: init.mode_info,
                refresh_hz: init.refresh_hz,
                available_modes: init.available_modes,
                camera: CameraState::default(),
            });
        }
        let output = if let Some(slot) = displays.first() {
            slot.output.clone()
        } else {
            let fallback = Output::new(
                "3dwm-out".to_string(),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "dimwm".into(),
                    model: "Virtual".into(),
                    serial_number: "0000".into(),
                },
            );
            fallback.create_global::<Self>(dh);
            fallback
        };
        let refresh_hz = displays.first().map(|d| d.refresh_hz).unwrap_or(60);
        let first_size = displays
            .first()
            .map(|d| d.mode.size)
            .unwrap_or_else(|| (1280, 720).into());
        let init_x = first_size.w as f64 * 0.5;
        let init_y = first_size.h as f64 * 0.5;
        let audio_server = config.audio_server;

        Self {
            display_handle: dh.clone(),
            socket_name,
            config,
            refresh_hz,
            shader_dirty: false,
            shader_time_offset: 0.0,
            ambient: AmbientPlayer::new(),
            screenshot_requested: false,
            region_screenshot_active: false,
            region_screenshot_dragging: false,
            region_screenshot_start: (init_x, init_y),
            region_screenshot_end: (init_x, init_y),
            record_toggle_requested: false,
            record_pause_requested: false,
            backend,
            compositor_state,
            xdg_shell_state,
            _xdg_decoration_state,
            layer_shell_state,
            shm_state,
            dmabuf_state,
            data_device_state,
            output_manager_state,
            viewporter_state,
            single_pixel_buffer_state,
            presentation_state,
            xdg_activation_state,
            seat_state,
            seat,
            output,
            displays,
            active_display: 0,
            outputs_dirty: false,
            outputs_force_probe: false,
            display_toast: None,
            windows: Vec::new(),
            layers: Vec::new(),
            popups: Vec::new(),
            focused_idx: 0,
            hovered_idx: None,
            manipulated_win: None,
            phase_counter: 0.0,
            cam_pos: Vec3::ZERO,
            target_pos: Vec3::ZERO,
            cam_yaw: 0.0,
            cam_pitch: 0.0,
            cam_dist: 0.0,
            target_yaw: 0.0,
            target_pitch: 0.0,
            target_dist: 0.0,
            win_pressed: false,
            ctrl_pressed: false,
            shift_pressed: false,
            alt_pressed: false,
            logo_pressed: false,
            space_pressed: false,
            held_buttons: HashSet::new(),
            held_keys: HashSet::new(),
            swallowed_buttons: HashSet::new(),
            swallowed_keys: HashSet::new(),
            cursor_pos: (init_x, init_y),
            last_winit_pos: None,
            running: true,
            start_time: Instant::now(),
            ring_menu: RingMenu::new(audio_server),
            radial_menu: RadialMenu::new(audio_server),
            overview_open: false,
            ring_slider_drag: None,
            radial_slider_drag: None,
            bind_capture: None,
            panel_local: Vec3::ZERO,
            panel_vel: Vec3::ZERO,
            panel_latched: false,
            dnd_icon: None,
            dnd_icon_cache: None,
            dnd_icon_origin: (0.0, 0.0),
            dnd_icon_dirty: false,
            dnd_icon_pos: (0.0, 0.0),
            dnd_icon_vel: (0.0, 0.0),
            dnd_icon_angle: 0.0,
            dnd_icon_ang_vel: 0.0,
            dnd_icon_physics_ready: false,
        }
    }

    fn load_active_camera_from_slot(&mut self) {
        let Some(slot) = self.displays.get(self.active_display) else {
            return;
        };
        let cam = slot.camera;
        self.cam_pos = cam.cam_pos;
        self.target_pos = cam.target_pos;
        self.cam_yaw = cam.cam_yaw;
        self.cam_pitch = cam.cam_pitch;
        self.cam_dist = cam.cam_dist;
        self.target_yaw = cam.target_yaw;
        self.target_pitch = cam.target_pitch;
        self.target_dist = cam.target_dist;
    }

    fn after_display_refresh(&mut self, reload_camera: bool) {
        if let Some(slot) = self.displays.get(self.active_display) {
            self.refresh_hz = slot.refresh_hz;
            if reload_camera {
                let cam = slot.camera;
                self.cam_pos = cam.cam_pos;
                self.target_pos = cam.target_pos;
                self.cam_yaw = cam.cam_yaw;
                self.cam_pitch = cam.cam_pitch;
                self.cam_dist = cam.cam_dist;
                self.target_yaw = cam.target_yaw;
                self.target_pitch = cam.target_pitch;
                self.target_dist = cam.target_dist;
            }
        }
        if let Some(first) = self.displays.first() {
            self.output = first.output.clone();
        }
        if let Some(slot) = self.displays.get(self.active_display) {
            let size = slot.mode.size;
            if size.w > 0 && size.h > 0 {
                self.cursor_pos.0 = self.cursor_pos.0.clamp(0.0, (size.w - 1) as f64);
                self.cursor_pos.1 = self.cursor_pos.1.clamp(0.0, (size.h - 1) as f64);
            }
        }
        if let ActiveBackend::Tty {
            active_display, ..
        } = &mut self.backend
        {
            *active_display = self
                .active_display
                .min(self.displays.len().saturating_sub(1));
        }
    }

    /// Re-enumerates DRM connectors, adding/removing hot-plugged displays and
    /// applying per-output mode/color-depth config. Returns true when the
    /// active display had to change (e.g. it was unplugged).
    fn refresh_displays_inner(&mut self, force_probe: bool) -> bool {
        let Self {
            backend,
            displays,
            display_handle,
            config,
            output,
            active_display,
            ..
        } = self;
        let ActiveBackend::Tty {
            displays: tty,
            active_display: backend_active,
            drm,
            renderer,
            gbm,
            ..
        } = backend
        else {
            return false;
        };
        let active_id = displays.get(*active_display).map(|d| d.id.clone());
        let res = match drm.resource_handles() {
            Ok(res) => res,
            Err(err) => {
                eprintln!("[dimwm] failed to read DRM resources: {err}");
                return false;
            }
        };
        let all_crtcs: Vec<crtc::Handle> = res.crtcs().to_vec();
        let connector_handles: Vec<connector::Handle> = res.connectors().to_vec();

        struct Desired {
            id: String,
            handle: connector::Handle,
            drm_mode: DrmMode,
            mode: Mode,
            mode_info: DisplayModeInfo,
            refresh_hz: u32,
            available_modes: Vec<DisplayModeInfo>,
            possible_crtcs: Vec<crtc::Handle>,
            depth: u32,
        }
        let mut desired: Vec<Desired> = Vec::new();
        for handle in connector_handles {
            let Ok(conn) = drm.get_connector(handle, force_probe) else {
                continue;
            };
            if conn.state() != connector::State::Connected || conn.modes().is_empty() {
                continue;
            }
            let id = conn.to_string();
            let out_cfg = config.outputs.get(&id).cloned().unwrap_or_default();
            let Some(drm_mode) = choose_drm_mode(&conn, &out_cfg, config.fps) else {
                continue;
            };
            let mode = Mode::from(drm_mode);
            let size = mode.size;
            let mode_info = DisplayModeInfo {
                w: size.w,
                h: size.h,
                refresh: drm_mode.vrefresh(),
            };
            let possible_crtcs = conn
                .encoders()
                .iter()
                .filter_map(|&e| drm.get_encoder(e).ok())
                .flat_map(|enc| res.filter_crtcs(enc.possible_crtcs()))
                .collect::<Vec<_>>();
            let available_modes = collect_available_modes(&conn);
            let depth = out_cfg.color_depth;
            desired.push(Desired {
                id,
                handle,
                drm_mode,
                mode,
                mode_info,
                refresh_hz: drm_mode.vrefresh().max(60),
                available_modes,
                possible_crtcs,
                depth,
            });
        }

        let drm_fd = drm.device_fd().clone();
        for d in desired.iter() {
            if d.depth > 0 {
                match set_connector_max_bpc(&drm_fd, d.handle, d.depth) {
                    Ok(effective) => {
                        if effective != d.depth {
                            eprintln!(
                                "[dimwm] connector {}: requested color depth {} clamped to {} bpc by driver",
                                d.id, d.depth, effective
                            );
                        }
                    }
                    Err(err) => eprintln!(
                        "[dimwm] connector {}: could not set color depth {} ({}); leaving driver default",
                        d.id, d.depth, err
                    ),
                }
            }
        }

        let mut old_tty: HashMap<String, TtyDisplaySurface> = tty
            .drain(..)
            .map(|t| (t.id.clone(), t))
            .collect();
        let mut old_slots: HashMap<String, DisplaySlot> = displays
            .drain(..)
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut new_tty: Vec<TtyDisplaySurface> = Vec::new();
        let mut new_slots: Vec<DisplaySlot> = Vec::new();
        let mut used_crtcs: HashSet<crtc::Handle> = HashSet::new();

        for d in desired {
            let mut existing = old_tty.remove(&d.id);
            let existing_mode_same = existing.is_some()
                && old_slots
                    .get(&d.id)
                    .is_some_and(|s| s.mode_info == d.mode_info);
            let surface = if let Some(old_crtc) = existing.as_ref().map(|old| old.crtc) {
                if existing_mode_same {
                    used_crtcs.insert(old_crtc);
                    existing.take()
                } else {
                    drop(existing.take());
                    match create_tty_surface(
                        drm,
                        gbm,
                        renderer,
                        d.id.clone(),
                        old_crtc,
                        d.handle,
                        d.drm_mode,
                    ) {
                        Ok(s) => {
                            used_crtcs.insert(old_crtc);
                            Some(s)
                        }
                        Err(err) => {
                            eprintln!("[dimwm] connector {}: could not set mode: {err}", d.id);
                            None
                        }
                    }
                }
            } else {
                let crtc = d
                    .possible_crtcs
                    .iter()
                    .copied()
                    .find(|c| !used_crtcs.contains(c))
                    .or_else(|| all_crtcs.iter().copied().find(|c| !used_crtcs.contains(c)));
                match crtc {
                    Some(crtc) => match create_tty_surface(
                        drm,
                        gbm,
                        renderer,
                        d.id.clone(),
                        crtc,
                        d.handle,
                        d.drm_mode,
                    ) {
                        Ok(s) => {
                            used_crtcs.insert(crtc);
                            Some(s)
                        }
                        Err(err) => {
                            eprintln!("[dimwm] connector {}: could not create surface: {err}", d.id);
                            None
                        }
                    },
                    None => {
                        eprintln!("[dimwm] connector {}: no free CRTC, skipping", d.id);
                        None
                    }
                }
            };
            let Some(mut surface) = surface else {
                continue;
            };
            surface.id = d.id.clone();
            let mut slot = match old_slots.remove(&d.id) {
                Some(mut slot) => {
                    slot.mode = d.mode;
                    slot.mode_info = d.mode_info;
                    slot.refresh_hz = d.refresh_hz;
                    slot.available_modes = d.available_modes;
                    slot
                }
                None => {
                    let idx = new_slots.len();
                    let output = Output::new(
                        format!("3dwm-{}", d.id),
                        PhysicalProperties {
                            size: (0, 0).into(),
                            subpixel: Subpixel::Unknown,
                            make: "dimwm".into(),
                            model: d.id.clone(),
                            serial_number: format!("{idx:04}"),
                        },
                    );
                    let global = output.create_global::<Self>(&*display_handle);
                    output.set_preferred(d.mode);
                    DisplaySlot {
                        id: d.id.clone(),
                        output,
                        global,
                        mode: d.mode,
                        mode_info: d.mode_info,
                        refresh_hz: d.refresh_hz,
                        available_modes: d.available_modes,
                        camera: CameraState::default(),
                    }
                }
            };
            // Keep mode/output in sync for slots that existed before.
            slot.mode = d.mode;
            slot.mode_info = d.mode_info;
            slot.refresh_hz = d.refresh_hz;
            if surface.size != slot.mode.size {
                surface.size = slot.mode.size;
            }
            new_tty.push(surface);
            new_slots.push(slot);
        }

        // Drop surfaces for unplugged connectors.
        drop(old_tty);
        // Remove Wayland output globals for displays that went away.
        for (_, slot) in old_slots.drain() {
            display_handle.remove_global::<Self>(slot.global);
        }

        // Recompute output layout and apply mode changes.
        let mut offset_x = 0;
        for slot in new_slots.iter_mut() {
            slot.output.change_current_state(
                Some(slot.mode),
                None,
                None,
                Some((offset_x, 0).into()),
            );
            slot.output.set_preferred(slot.mode);
            offset_x += slot.mode.size.w.max(1);
        }
        if let Some(first) = new_slots.first() {
            *output = first.output.clone();
        }

        let new_active = active_id
            .as_ref()
            .and_then(|id| new_slots.iter().position(|s| &s.id == id))
            .unwrap_or_else(|| {
                (*active_display).min(new_slots.len().saturating_sub(1))
            });
        *active_display = new_active;
        *backend_active = new_active;
        let active_changed = active_id.as_deref() != new_slots.get(new_active).map(|s| s.id.as_str());
        *tty = new_tty;
        *displays = new_slots;
        active_changed
    }

    pub fn refresh_displays(&mut self, force_probe: bool) {
        let reload_camera = self.refresh_displays_inner(force_probe);
        self.after_display_refresh(reload_camera);
    }

    pub fn save_active_camera_to_slot(&mut self) {
        if let Some(slot) = self.displays.get_mut(self.active_display) {
            slot.camera = CameraState {
                cam_pos: self.cam_pos,
                target_pos: self.target_pos,
                cam_yaw: self.cam_yaw,
                cam_pitch: self.cam_pitch,
                cam_dist: self.cam_dist,
                target_yaw: self.target_yaw,
                target_pitch: self.target_pitch,
                target_dist: self.target_dist,
            };
        }
    }

    pub fn switch_display(&mut self, delta: isize) {
        if self.displays.len() < 2 {
            return;
        }
        let len = self.displays.len() as isize;
        let next = (self.active_display as isize + delta).rem_euclid(len) as usize;
        self.switch_display_to(next);
        if self.ring_menu.open {
            self.ring_menu.close();
        }
        if self.radial_menu.open {
            self.radial_menu.close();
        }
        self.radial_slider_drag = None;
    }

    fn switch_display_to(&mut self, idx: usize) {
        if idx >= self.displays.len() || idx == self.active_display {
            return;
        }
        self.save_active_camera_to_slot();
        self.active_display = idx;
        self.load_active_camera_from_slot();
        self.refresh_hz = self.displays[idx].refresh_hz;
        self.backend.set_active_display(idx);
        let sz = self.displays[idx].mode.size;
        // Keep the pointer where it was on screen instead of teleporting
        // it to the center when switching displays; only clamp to bounds.
        if sz.w > 0 && sz.h > 0 {
            self.cursor_pos.0 = self.cursor_pos.0.clamp(0.0, (sz.w - 1) as f64);
            self.cursor_pos.1 = self.cursor_pos.1.clamp(0.0, (sz.h - 1) as f64);
        }
        self.last_winit_pos = None;
        let id = self.displays[idx].id.clone();
        self.display_toast = Some((
            format!("{}/{}  {}", idx + 1, self.displays.len(), id),
            Instant::now(),
        ));
    }

    pub fn enter_all_outputs(&self, surface: &WlSurface) {
        for d in &self.displays {
            d.output.enter(surface);
        }
    }

    /// Springy dangling motion for the drag-and-drop icon. The icon is
    /// attached to the cursor with an underdamped spring and swings/tilts
    /// based on its lag and velocity instead of snapping rigidly to the
    /// cursor.
    pub fn step_dnd_icon(&mut self, dt: f32) {
        if self.dnd_icon.is_none() {
            self.dnd_icon_physics_ready = false;
            return;
        }
        let dt = dt.clamp(0.0, 0.033);
        if dt <= 0.0 {
            return;
        }
        let (iw, ih) = self
            .dnd_icon_cache
            .as_ref()
            .map(|(sz, _)| (sz.w.max(1) as f32, sz.h.max(1) as f32))
            .unwrap_or((48.0, 48.0));
        let win = self.backend.size();
        let max_x = (win.w.max(1) as f32 - iw).max(0.0);
        let max_y = (win.h.max(1) as f32 - ih).max(0.0);
        let target = (
            (self.cursor_pos.0 as f32 + 12.0).clamp(0.0, max_x),
            (self.cursor_pos.1 as f32 + 12.0).clamp(0.0, max_y),
        );
        if !self.dnd_icon_physics_ready {
            self.dnd_icon_pos = target;
            self.dnd_icon_vel = (0.0, 0.0);
            self.dnd_icon_angle = 0.0;
            self.dnd_icon_ang_vel = 0.0;
            self.dnd_icon_physics_ready = true;
            return;
        }

        // Underdamped 2D spring (slightly bouncy pendulum-like follow).
        let k = 280.0_f32;
        let damp = 14.0_f32;
        let ax = (target.0 - self.dnd_icon_pos.0) * k - self.dnd_icon_vel.0 * damp;
        let ay = (target.1 - self.dnd_icon_pos.1) * k - self.dnd_icon_vel.1 * damp;
        self.dnd_icon_vel.0 += ax * dt;
        self.dnd_icon_vel.1 += ay * dt;
        self.dnd_icon_pos.0 += self.dnd_icon_vel.0 * dt;
        self.dnd_icon_pos.1 += self.dnd_icon_vel.1 * dt;

        // Bounce softly off screen edges.
        if self.dnd_icon_pos.0 < 0.0 {
            self.dnd_icon_pos.0 = 0.0;
            self.dnd_icon_vel.0 = self.dnd_icon_vel.0.abs() * 0.35;
        } else if self.dnd_icon_pos.0 > max_x {
            self.dnd_icon_pos.0 = max_x;
            self.dnd_icon_vel.0 = -self.dnd_icon_vel.0.abs() * 0.35;
        }
        if self.dnd_icon_pos.1 < 0.0 {
            self.dnd_icon_pos.1 = 0.0;
            self.dnd_icon_vel.1 = self.dnd_icon_vel.1.abs() * 0.35;
        } else if self.dnd_icon_pos.1 > max_y {
            self.dnd_icon_pos.1 = max_y;
            self.dnd_icon_vel.1 = -self.dnd_icon_vel.1.abs() * 0.35;
        }

        // Swing angle follows the spring lag/velocity, with its own damped
        // spring for the wobble.
        let lag_x = self.dnd_icon_pos.0 - target.0;
        let desired_angle =
            (-lag_x * 0.010 - self.dnd_icon_vel.0 * 0.0045).clamp(-0.65, 0.65);
        let ang_acc = (desired_angle - self.dnd_icon_angle) * 170.0
            - self.dnd_icon_ang_vel * 12.0;
        self.dnd_icon_ang_vel += ang_acc * dt;
        self.dnd_icon_angle =
            (self.dnd_icon_angle + self.dnd_icon_ang_vel * dt).clamp(-0.85, 0.85);
    }

    pub fn start_autostart(&self) {
        for cmd in &self.config.autostart {
            ring::spawn_shell(cmd, &self.socket_name);
        }
    }

    /// Background shader time (`u_time`), which can be reset independently of
    /// window/HUD animation time by `switch-shader`.
    pub fn shader_time_secs(&self) -> f32 {
        (self.start_time.elapsed().as_secs_f32() + self.shader_time_offset).max(0.0)
    }

    /// Start ambient `.once.ogg` / `.loop.ogg` playback for the initial shader.
    pub fn start_shader_ambient(&self) {
        self.ambient
            .activate(self.config.bg_shader_path.as_deref(), self.config.audio_server);
    }

    fn switch_shader(&mut self, raw_path: &str, reset_time: bool) {
        let path = config::resolve_shader_path(raw_path);
        let src = match std::fs::read_to_string(&path) {
            Ok(src) => src,
            Err(err) => {
                eprintln!(
                    "[dimwm] failed to switch shader {}: {err}",
                    path.display()
                );
                return;
            }
        };
        self.config.bg_shader_source = Some(src);
        self.config.bg_shader_path = Some(path.clone());
        self.shader_dirty = true;
        if reset_time {
            self.shader_time_offset = -self.start_time.elapsed().as_secs_f32();
        }
        self.ambient
            .activate(Some(&path), self.config.audio_server);
    }

    /// Smallest region (in pixels) a drag must cover to count as a
    /// selection; anything smaller is treated as a stray click and cancels.
    pub const REGION_SCREENSHOT_MIN: i32 = 8;

    /// Normalized region-selection rectangle `(x, y, w, h)` clamped to the
    /// output, or `None` while no meaningful drag has happened yet.
    pub fn region_rect(
        &self,
        win_size: smithay::utils::Size<i32, smithay::utils::Physical>,
    ) -> Option<(i32, i32, i32, i32)> {
        if win_size.w <= 0 || win_size.h <= 0 {
            return None;
        }
        let x1 = self
            .region_screenshot_start
            .0
            .min(self.region_screenshot_end.0)
            .clamp(0.0, win_size.w as f64);
        let y1 = self
            .region_screenshot_start
            .1
            .min(self.region_screenshot_end.1)
            .clamp(0.0, win_size.h as f64);
        let x2 = self
            .region_screenshot_start
            .0
            .max(self.region_screenshot_end.0)
            .clamp(0.0, win_size.w as f64);
        let y2 = self
            .region_screenshot_start
            .1
            .max(self.region_screenshot_end.1)
            .clamp(0.0, win_size.h as f64);
        let w = (x2 - x1) as i32;
        let h = (y2 - y1) as i32;
        if w < Self::REGION_SCREENSHOT_MIN || h < Self::REGION_SCREENSHOT_MIN {
            return None;
        }
        Some((x1 as i32, y1 as i32, w, h))
    }

    pub fn cancel_region_screenshot(&mut self) {
        self.region_screenshot_active = false;
        self.region_screenshot_dragging = false;
    }

    pub fn effective_fps(&self) -> u32 {
        if self.config.fps > 0 {
            self.config.fps.clamp(30, 500)
        } else {
            self.refresh_hz.max(60)
        }
    }

    pub fn y_sign(&self) -> f32 {
        if self.backend.is_tty() {
            1.0
        } else {
            -1.0
        }
    }

    pub fn cam_forward(&self) -> Vec3 {
        dir_from_yaw_pitch(self.cam_yaw, self.cam_pitch)
    }

    pub fn cam_right(&self) -> Vec3 {
        let fwd = self.cam_forward();
        let r = fwd.cross(Vec3::Y);
        if r.length_squared() > 1e-6 {
            r.normalize()
        } else {
            Vec3::X
        }
    }

    pub fn view_proj(&self) -> Mat4 {
        compute_view_proj(
            self.backend.size(),
            self.cam_pos,
            self.cam_yaw,
            self.cam_pitch,
            self.cam_dist,
            self.backend.is_tty(),
        )
    }

    fn cursor_ray(&self) -> Option<(Vec3, Vec3)> {
        let size = self.backend.size();
        if size.w <= 0 || size.h <= 0 {
            return None;
        }
        let ndc_x = (2.0 * self.cursor_pos.0 as f32 / size.w as f32) - 1.0;
        let ndc_y = self.y_sign() * ((2.0 * self.cursor_pos.1 as f32 / size.h as f32) - 1.0);
        let inv_vp = self.view_proj().inverse();
        let near_h = inv_vp * Vec4::new(ndc_x, ndc_y, -1.0, 1.0);
        let far_h = inv_vp * Vec4::new(ndc_x, ndc_y, 1.0, 1.0);
        if near_h.w.abs() < 1e-6 || far_h.w.abs() < 1e-6 {
            return None;
        }
        let near = near_h.truncate() / near_h.w;
        let far = far_h.truncate() / far_h.w;
        let dir = (far - near).normalize_or_zero();
        if dir.length_squared() > 0.001 {
            Some((near, dir))
        } else {
            None
        }
    }

    /// World-space direction of the ray from the camera through the cursor.
    fn cursor_ray_dir(&self) -> Vec3 {
        self.cursor_ray()
            .map(|(_, d)| d)
            .unwrap_or_else(|| self.cam_forward())
    }

    fn panel_half_extents(&self) -> (f32, f32) {
        let win = self.backend.size();
        let aspect = win.w.max(1) as f32 / win.h.max(1) as f32;
        let dist = 0.95_f32;
        let view_h = 2.0 * dist * (FOV_Y_DEG * 0.5).to_radians().tan();
        let view_w = view_h * aspect;
        (view_w, view_h)
    }

    pub fn panel_style_snapshot(&self) -> PanelStyle {
        PanelStyle {
            side: self.config.panel_side,
            width_mode: self.config.panel_width_mode,
            width: self.config.panel_width,
            height: self.config.panel_height,
            opacity: self.config.panel_opacity,
            accent: self.config.panel_accent,
            bg: self.config.panel_bg,
            elements: self.config.panel_elements.clone(),
            audio_server: self.config.audio_server,
        }
    }

    pub fn panel_overlay_visible(&self) -> bool {
        self.ring_menu.open
            && !(matches!(self.config.panel_side, config::PanelSide::Center)
                && self.ring_menu.mode == ring::PanelMode::Panel)
    }

    pub fn panel_bind_rows_snapshot(&self) -> Vec<ring::BindRowView> {
        self.config
            .binds
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let id = config::action_config_text(&b.action);
                let mut label = id.replace('_', " ");
                if label.len() > 26 {
                    label.truncate(25);
                }
                ring::BindRowView {
                    id,
                    label: format!("{:02} {}", i + 1, label),
                    keys: config::bind_keys_label(b, self.config.main_mod),
                }
            })
            .collect()
    }

    pub fn display_rows_snapshot(&self) -> Vec<ring::DisplayRowView> {
        self.displays
            .iter()
            .enumerate()
            .map(|(idx, slot)| {
                let out_cfg = self.config.outputs.get(&slot.id).cloned().unwrap_or_default();
                let depth_label = if out_cfg.color_depth == 0 {
                    "AUTO (RESTART)".to_string()
                } else {
                    format!("{}-BIT", out_cfg.color_depth)
                };
                ring::DisplayRowView {
                    id: slot.id.clone(),
                    active: idx == self.active_display,
                    mode_label: slot.mode_info.label(),
                    depth_label,
                    mode_count: slot.available_modes.len(),
                }
            })
            .collect()
    }

    pub fn step_panel(&mut self, dt: f32) {
        if !self.ring_menu.open {
            self.panel_latched = false;
            return;
        }
        let dt = dt.clamp(0.0, 0.033);
        let win = self.backend.size();
        let (pw, ph) = self
            .ring_menu
            .view
            .as_ref()
            .map(|v| (v.panel_w as f32, v.panel_h as f32))
            .unwrap_or((self.config.panel_width as f32, 100.0));
        let (view_w, view_h) = self.panel_half_extents();
        let wpp = view_h / win.h.max(1) as f32;
        let pw_w = pw * wpp;
        let ph_w = ph * wpp;
        let margin = 18.0 * wpp;
        let side = self.config.panel_side;
        let whole = self.config.panel_width_mode == config::PanelWidthMode::WholeScreen;
        let margin_x = if whole && matches!(side, config::PanelSide::Top | config::PanelSide::Bottom) {
            0.0
        } else {
            margin
        };
        let margin_y = if whole && matches!(side, config::PanelSide::Left | config::PanelSide::Right) {
            0.0
        } else {
            margin
        };
        let target = match side {
            config::PanelSide::Top => Vec3::new(0.0, view_h * 0.5 - margin_y - ph_w * 0.5, 0.0),
            config::PanelSide::Bottom => Vec3::new(0.0, -view_h * 0.5 + margin_y + ph_w * 0.5, 0.0),
            config::PanelSide::Left => Vec3::new(-view_w * 0.5 + margin_x + pw_w * 0.5, 0.0, 0.0),
            config::PanelSide::Right => Vec3::new(view_w * 0.5 - margin_x - pw_w * 0.5, 0.0, 0.0),
            config::PanelSide::Center => Vec3::ZERO,
        };
        if !self.panel_latched {
            self.panel_latched = true;
            let outside = match side {
                config::PanelSide::Top => Vec3::new(0.0, view_h * 0.65, 0.0),
                config::PanelSide::Bottom => Vec3::new(0.0, -view_h * 0.65, 0.0),
                config::PanelSide::Left => Vec3::new(-view_w * 0.65, 0.0, 0.0),
                config::PanelSide::Right => Vec3::new(view_w * 0.65, 0.0, 0.0),
                config::PanelSide::Center => Vec3::ZERO,
            };
            self.panel_local = target + outside;
            self.panel_vel = Vec3::ZERO;
            return;
        }
        if dt <= 0.0 {
            return;
        }
        let k = 150.0_f32;
        let damp = 12.0_f32;
        let acc = (target - self.panel_local) * k - self.panel_vel * damp;
        self.panel_vel += acc * dt;
        self.panel_local += self.panel_vel * dt;
    }

    pub fn panel_model(&self, view: &ring::PanelView) -> Mat4 {
        let win = self.backend.size();
        let (view_w, view_h) = self.panel_half_extents();
        let wpp = view_h / win.h.max(1) as f32;
        let cam_rot =
            Quat::from_rotation_y(-self.cam_yaw) * Quat::from_rotation_x(self.cam_pitch);
        let fwd = self.cam_forward();
        let t = self.start_time.elapsed().as_secs_f32();
        let bob = Vec3::new(
            (t * 0.9).sin() * view_w * 0.006,
            (t * 1.25).cos() * view_h * 0.009,
            0.0,
        );
        let local_rot = Quat::from_rotation_y((t * 0.75).sin() * 0.045)
            * Quat::from_rotation_x((t * 1.05).cos() * 0.032)
            * Quat::from_rotation_z((t * 0.6).sin() * 0.016);
        let offset = self.panel_local + bob;
        let center = self.cam_pos + fwd * 0.95 + cam_rot * offset;
        let rot = cam_rot * local_rot;
        let w_world = view.panel_w as f32 * wpp;
        let h_world = view.panel_h as f32 * wpp;
        let scale = Vec3::new(
            w_world / (2.0 * QUAD_HALF_W),
            h_world / (2.0 * QUAD_HALF_H),
            1.0,
        );
        Mat4::from_scale_rotation_translation(scale, rot, center)
    }

    pub fn panel_local_cursor(&self) -> Option<(f32, f32)> {
        let view = self.ring_menu.view.as_ref()?;
        let (ro, rd) = self.cursor_ray()?;
        let model = self.panel_model(view);
        let inv = model.inverse();
        raycast_quad(
            ro,
            rd,
            inv,
            (view.panel_w as f64, view.panel_h as f64),
            (0.0, 0.0),
        )
        .map(|(_, (u, v), _)| (u as f32, v as f32))
    }

    fn current_mod_mask(&self) -> ModMask {
        ModMask {
            main: false,
            logo: self.logo_pressed,
            shift: self.shift_pressed,
            ctrl: self.ctrl_pressed,
            alt: self.alt_pressed,
        }
    }

    fn active_mouse_action(&self) -> Option<MouseAction> {
        let cur_mods = self.current_mod_mask();
        let mut best: Option<(u8, MouseAction)> = None;

        for b in &self.config.mouse_binds {
            if b.mods != cur_mods {
                continue;
            }
            if let Some(k) = b.extra_key {
                if !self.held_keys.contains(&k) {
                    continue;
                }
            }
            if b.button != MouseButton::None
                && !self
                    .held_buttons
                    .iter()
                    .any(|&code| b.button.matches_code(code))
            {
                continue;
            }

            let score = (if b.button != MouseButton::None { 4 } else { 0 })
                + (if b.extra_key.is_some() { 2 } else { 0 });
            if best.map_or(true, |(best_score, _)| score >= best_score) {
                best = Some((score, b.action));
            }
        }

        best.map(|(_, action)| action)
    }

    fn is_window_mouse_action(action: MouseAction) -> bool {
        matches!(
            action,
            MouseAction::MoveFreehand
                | MouseAction::MoveOrbit
                | MouseAction::RotateFree
                | MouseAction::RotateX
                | MouseAction::RotateY
                | MouseAction::RotateZ
        )
    }

    fn sync_grab_state(&mut self) {
        match self.active_mouse_action() {
            Some(act) if Self::is_window_mouse_action(act) => {
                if self.resolve_manipulated_window().is_some() {
                    self.space_pressed = true;
                } else {
                    self.manipulated_win = None;
                    self.space_pressed = false;
                }
            }
            _ => {
                self.manipulated_win = None;
                self.space_pressed = false;
            }
        }
    }

    pub fn update_fullscreen_windows(&mut self) {
        let size = self.backend.size();
        if size.w <= 0 || size.h <= 0 {
            return;
        }
        let fwd = self.cam_forward();
        let cam_pos = camera_eye(self.cam_pos, self.cam_yaw, self.cam_pitch, self.cam_dist);
        let yaw = self.cam_yaw;
        let pitch = self.cam_pitch;
        let aspect = size.w as f32 / size.h as f32;
        let tan_half_fov = (FOV_Y_DEG * 0.5).to_radians().tan();

        for win in &mut self.windows {
            if !win.is_fullscreen || win.closing {
                continue;
            }
            let half_h = (win.cur_scale.1 * QUAD_HALF_H).max(0.05);
            let half_w = (win.cur_scale.0 * QUAD_HALF_W).max(0.05);
            let dist_h = half_h / tan_half_fov;
            let dist_w = half_w / (tan_half_fov * aspect.max(0.1));
            let fit_dist = dist_h.max(dist_w);

            win.pos = cam_pos + fwd * fit_dist;
            win.orientation = (Quat::from_rotation_y(-yaw) * Quat::from_rotation_x(pitch)).normalize();
            win.vel = Vec3::ZERO;
            win.ang_vel = Vec3::ZERO;
        }
    }

    pub fn toggle_overview(&mut self) {
        self.set_overview(!self.overview_open);
    }

    /// Overview shows every window shrunk into a camera-facing grid so all
    /// fit on screen at once. This is purely visual: layout() writes only
    /// the per-window overview slots (blended in scene.rs); real pos,
    /// orientation and size are never modified, so closing the overview
    /// (or picking a window) lands everything exactly where it was.
    pub fn set_overview(&mut self, open: bool) {
        if self.overview_open == open {
            return;
        }
        self.overview_open = open;
        self.manipulated_win = None;
        self.space_pressed = false;
        if open {
            self.ring_menu.close();
            self.ring_slider_drag = None;
            self.radial_menu.close();
            self.radial_slider_drag = None;
            self.refresh_overview_layout();
            // Stagger the flight out (and, reversed, back in).
            let mut ord = 0usize;
            for win in &mut self.windows {
                if !win.closing && win.surface.alive() {
                    win.ov_delay = ord as f32 * 0.04;
                    ord += 1;
                }
            }
        } else {
            let mut rev: Vec<usize> = self
                .windows
                .iter()
                .enumerate()
                .filter(|(_, w)| !w.closing && w.surface.alive())
                .map(|(i, _)| i)
                .collect();
            rev.reverse();
            for (ord, idx) in rev.into_iter().enumerate() {
                self.windows[idx].ov_delay = ord as f32 * 0.022;
            }
        }
    }

    /// Recompute each open window's overview grid slot from the actual
    /// (smoothed) camera, so slots stay screen-aligned and move rigidly
    /// with the view. Called on toggle and once per frame while the
    /// overview is open, so windows spawning/resizing during it join/leave
    /// the grid smoothly.
    pub fn refresh_overview_layout(&mut self) {
        let size = self.backend.size();
        if size.w <= 0 || size.h <= 0 {
            return;
        }
        let eligible: Vec<usize> = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.closing && w.surface.alive())
            .map(|(i, _)| i)
            .collect();
        let n = eligible.len();
        if n == 0 {
            return;
        }

        let fwd = dir_from_yaw_pitch(self.cam_yaw, self.cam_pitch);
        let right = {
            let r = fwd.cross(Vec3::Y);
            if r.length_squared() > 1e-6 { r.normalize() } else { Vec3::X }
        };
        let up = right.cross(fwd).normalize();
        let cam = self.cam_pos;
        let quat = (Quat::from_rotation_y(-self.cam_yaw)
            * Quat::from_rotation_x(self.cam_pitch))
        .normalize();

        // Grid plane a fixed distance in front of the camera; pick the
        // column count whose fitted thumbnails cover the most area.
        let dist = 3.4_f32;
        let aspect = size.w as f32 / size.h as f32;
        let avail_h = 2.0 * dist * (FOV_Y_DEG * 0.5).to_radians().tan() * 0.90;
        let avail_w = avail_h * aspect;
        let world_size = |w: &Window3D| {
            (
                (w.target_scale.0 * QUAD_HALF_W * 2.0).max(0.05),
                (w.target_scale.1 * QUAD_HALF_H * 2.0).max(0.05),
            )
        };
        let mut best: Option<(usize, usize, f32)> = None;
        for cols in 1..=n {
            let rows = n.div_ceil(cols);
            let cell_w = avail_w / cols as f32;
            let cell_h = avail_h / rows as f32;
            let mut score = 0.0_f32;
            for &idx in &eligible {
                let (ww, wh) = world_size(&self.windows[idx]);
                let k = (cell_w * 0.88 / ww).min(cell_h * 0.88 / wh).min(1.0);
                score += ww * k * wh * k;
            }
            if best.map_or(true, |(_, _, s)| score > s + 1e-6) {
                best = Some((cols, rows, score));
            }
        }
        let (cols, rows, _) = best.unwrap();

        for (slot, &idx) in eligible.iter().enumerate() {
            let col = slot % cols;
            let row = slot / cols;
            let in_row = (n - row * cols).min(cols);
            let cell_w = avail_w / cols as f32;
            let cell_h = avail_h / rows as f32;
            let x_off = (col as f32 - (in_row - 1) as f32 * 0.5) * cell_w;
            let y_off = ((rows - 1) as f32 * 0.5 - row as f32) * cell_h;
            let win = &mut self.windows[idx];
            let (ww, wh) = world_size(win);
            let k = (cell_w * 0.88 / ww).min(cell_h * 0.88 / wh).min(1.0);
            win.ov_pos = cam + right * x_off + up * y_off + fwd * dist;
            win.ov_quat = quat;
            win.ov_scale = (win.target_scale.0 * k, win.target_scale.1 * k);
            win.ov_lift_dir = -fwd;
        }
    }

    pub fn update_focus(&mut self) {
        self.layers.retain(|l| l.surface.alive());
        self.popups.retain(|p| p.surface.alive());

        if let Some(layer) = self.layers.last() {
            let target = layer.surface.wl_surface().clone();
            if let Some(kbd) = self.seat.get_keyboard() {
                kbd.set_focus(self, Some(target), SERIAL_COUNTER.next_serial());
            }
            return;
        }

        if let Some(win) = self.windows.get(self.focused_idx) {
            if !win.closing && win.surface.alive() {
                let target = win.surface.wl_surface().clone();
                if let Some(kbd) = self.seat.get_keyboard() {
                    kbd.set_focus(self, Some(target), SERIAL_COUNTER.next_serial());
                }
                return;
            }
        }

        if let Some((idx, win)) = self
            .windows
            .iter()
            .enumerate()
            .rev()
            .find(|(_, w)| !w.closing && w.surface.alive())
        {
            self.focused_idx = idx;
            let target = win.surface.wl_surface().clone();
            if let Some(kbd) = self.seat.get_keyboard() {
                kbd.set_focus(self, Some(target), SERIAL_COUNTER.next_serial());
            }
        } else {
            self.focused_idx = 0;
            if let Some(kbd) = self.seat.get_keyboard() {
                kbd.set_focus(self, None, SERIAL_COUNTER.next_serial());
            }
        }
    }

    pub fn auto_focus_visible(&mut self) {
        if self.windows.is_empty() {
            return;
        }
        if self
            .windows
            .get(self.focused_idx)
            .map_or(false, |w| w.is_fullscreen && !w.closing)
        {
            return;
        }

        let size = self.backend.size();
        if size.w <= 0 || size.h <= 0 {
            return;
        }

        let vp = self.view_proj();
        let elapsed = self.start_time.elapsed().as_secs_f32();

        let current_visible = self
            .windows
            .get(self.focused_idx)
            .map(|w| !w.closing && w.surface.alive() && w.is_visible(vp, elapsed))
            .unwrap_or(false);

        if current_visible {
            return;
        }

        let mut best: Option<(usize, f32)> = None;
        for (i, win) in self.windows.iter().enumerate() {
            if win.closing || !win.surface.alive() {
                continue;
            }
            if !win.is_visible(vp, elapsed) {
                continue;
            }
            if let Some(dist_sq) = win.screen_center_dist_sq(vp, elapsed) {
                if best.map_or(true, |(_, best_d)| dist_sq < best_d) {
                    best = Some((i, dist_sq));
                }
            }
        }

        if let Some((next_idx, _)) = best {
            if next_idx != self.focused_idx {
                self.focused_idx = next_idx;
                self.update_focus();
            }
        }
    }

    fn cycle_focus(&mut self, dir: isize) {
        let alive_indices: Vec<usize> = self
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.closing && w.surface.alive())
            .map(|(i, _)| i)
            .collect();

        if alive_indices.is_empty() {
            return;
        }

        let pos = alive_indices
            .iter()
            .position(|&i| i == self.focused_idx)
            .unwrap_or(0);
        let len = alive_indices.len() as isize;
        let next_pos = ((pos as isize + dir).rem_euclid(len)) as usize;
        let next_idx = alive_indices[next_pos];

        self.focused_idx = next_idx;
        let to_win = (self.windows[next_idx].pos - self.cam_pos).normalize_or_zero();
        if to_win.length_squared() > 0.001 {
            self.target_yaw = to_win.x.atan2(-to_win.z);
            self.target_pitch = to_win.y.clamp(-0.98, 0.98).asin().clamp(-1.25, 1.25);
        }
        self.update_focus();
    }

    fn resize_focused(&mut self, dw: i32, dh: i32) {
        if let Some(win) = self.windows.get_mut(self.focused_idx) {
            if win.closing || win.is_fullscreen {
                return;
            }
            let new_w = (win.logical_size.0 as i32 + dw).clamp(240, 3840);
            let new_h = (win.logical_size.1 as i32 + dh).clamp(180, 2160);
            win.update_size(new_w, new_h);
            win.dirty = true;
            win.surface.with_pending_state(|state| {
                state.size = Some((new_w, new_h).into());
            });
            win.surface.send_configure();
        }
    }

    /// Stretches the focused window to match the output resolution without moving the camera.
    fn toggle_stretch_screen(&mut self) {
        let screen = self.backend.size();
        if screen.w <= 0 || screen.h <= 0 {
            return;
        }

        let Some(win) = self.windows.get_mut(self.focused_idx) else {
            return;
        };
        if win.closing || win.is_fullscreen {
            return;
        }

        if win.is_stretched {
            let (orig_w, orig_h) = win
                .saved_3d
                .as_ref()
                .map(|s| s.logical_size)
                .unwrap_or(self.config.window_size);
            win.is_stretched = false;
            if !win.is_fullscreen {
                win.saved_3d = None;
            }
            win.update_size(orig_w, orig_h);
            win.dirty = true;
            win.surface.with_pending_state(|state| {
                state.size = Some((orig_w, orig_h).into());
                state.states.unset(xdg_toplevel::State::Maximized);
            });
            win.surface.send_configure();
        } else {
            if win.saved_3d.is_none() {
                win.saved_3d = Some(Saved3DState {
                    pos: win.pos,
                    orientation: win.orientation,
                    logical_size: (win.logical_size.0 as i32, win.logical_size.1 as i32),
                });
            }
            win.is_stretched = true;
            win.update_size(screen.w, screen.h);
            win.dirty = true;
            win.surface.with_pending_state(|state| {
                state.size = Some((screen.w, screen.h).into());
                state.states.set(xdg_toplevel::State::Maximized);
            });
            win.surface.send_configure();
        }
    }

    /// Pulls the focused window into a full-viewport theater mode in front of the camera.
    fn toggle_fullscreen(&mut self) {
        let screen = self.backend.size();
        if screen.w <= 0 || screen.h <= 0 {
            return;
        }

        let Some(win) = self.windows.get_mut(self.focused_idx) else {
            return;
        };
        if win.closing {
            return;
        }

        if win.is_fullscreen {
            win.is_fullscreen = false;
            if let Some(saved) = win.saved_3d.take() {
                win.pos = saved.pos;
                win.orientation = saved.orientation;
                win.vel = Vec3::ZERO;
                win.ang_vel = Vec3::ZERO;
                win.is_stretched = false;
                win.update_size(saved.logical_size.0, saved.logical_size.1);
                win.dirty = true;
                win.surface.with_pending_state(|state| {
                    state.size = Some(saved.logical_size.into());
                    state.states.unset(xdg_toplevel::State::Fullscreen);
                    state.states.unset(xdg_toplevel::State::Maximized);
                });
                win.surface.send_configure();
            }
        } else {
            if win.saved_3d.is_none() {
                win.saved_3d = Some(Saved3DState {
                    pos: win.pos,
                    orientation: win.orientation,
                    logical_size: (win.logical_size.0 as i32, win.logical_size.1 as i32),
                });
            }
            win.is_fullscreen = true;
            win.vel = Vec3::ZERO;
            win.ang_vel = Vec3::ZERO;
            win.update_size(screen.w, screen.h);
            win.dirty = true;
            win.surface.with_pending_state(|state| {
                state.size = Some((screen.w, screen.h).into());
                state.states.set(xdg_toplevel::State::Fullscreen);
            });
            win.surface.send_configure();
        }
    }

    fn move_focused_window(&mut self, delta: Vec3) {
        let Some(win) = self.windows.get_mut(self.focused_idx) else {
            return;
        };
        if win.closing || win.is_fullscreen {
            return;
        }
        win.pos += delta;
        win.vel = Vec3::ZERO;
        win.ang_vel = Vec3::ZERO;
    }

    /// Snaps the focused window edge-to-edge next to its nearest neighbor in 3D space.
    fn snap_to_nearest_window(&mut self) {
        let idx = self.focused_idx;
        let Some(cur) = self.windows.get(idx) else {
            return;
        };
        if cur.closing || cur.is_fullscreen {
            return;
        }
        let cur_pos = cur.pos;
        let cur_half_w = cur.cur_scale.0 * QUAD_HALF_W;

        let mut best_neighbor: Option<(usize, f32)> = None;
        for (i, other) in self.windows.iter().enumerate() {
            if i == idx || other.closing || other.is_fullscreen {
                continue;
            }
            let d2 = (other.pos - cur_pos).length_squared();
            if best_neighbor.map_or(true, |(_, best_d2)| d2 < best_d2) {
                best_neighbor = Some((i, d2));
            }
        }

        let Some((neighbor_idx, _)) = best_neighbor else {
            return;
        };

        let n_pos = self.windows[neighbor_idx].pos;
        let n_rot = self.windows[neighbor_idx].orientation;
        let n_half_w = self.windows[neighbor_idx].cur_scale.0 * QUAD_HALF_W;
        let n_right = n_rot * Vec3::X;

        let side = if (cur_pos - n_pos).dot(n_right) >= 0.0 {
            1.0
        } else {
            -1.0
        };
        let gap = 0.035_f32;
        let target_pos = n_pos + n_right * (side * (n_half_w + cur_half_w + gap));

        if let Some(win) = self.windows.get_mut(idx) {
            win.pos = target_pos;
            win.orientation = n_rot;
            win.vel = Vec3::ZERO;
            win.ang_vel = Vec3::ZERO;
        }
    }

    pub fn execute_action(&mut self, action: Action) {
        match action {
            Action::Exec(cmd) => match Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .env("WAYLAND_DISPLAY", &self.socket_name)
                .spawn()
            {
                Ok(mut child) => {
                    thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
                Err(err) => eprintln!("[dimwm] failed to execute `{cmd}`: {err}"),
            },
            Action::Screenshot => {
                self.screenshot_requested = true;
            }
            Action::RegionScreenshot => {
                self.set_overview(false);
                self.ring_menu.close();
                if self.radial_menu.open {
                    self.radial_menu.close();
                }
                self.radial_slider_drag = None;
                if self.region_screenshot_active {
                    // Pressing the bind again toggles selection off.
                    self.cancel_region_screenshot();
                } else {
                    self.region_screenshot_active = true;
                    self.region_screenshot_dragging = false;
                    self.region_screenshot_start = self.cursor_pos;
                    self.region_screenshot_end = self.cursor_pos;
                }
            }
            Action::ToggleRecord => {
                self.record_toggle_requested = true;
            }
            Action::PauseRecord => {
                self.record_pause_requested = true;
            }
            Action::CloseWindow => {
                if let Some(win) = self.windows.get_mut(self.focused_idx) {
                    win.surface.send_close();
                    win.start_closing();
                }
                self.update_focus();
            }
            Action::FocusNext => self.cycle_focus(1),
            Action::FocusPrev => self.cycle_focus(-1),
            Action::YawLeft => self.target_yaw -= 0.25,
            Action::YawRight => self.target_yaw += 0.25,
            Action::ResizeUp => self.resize_focused(0, 60),
            Action::ResizeDown => self.resize_focused(0, -60),
            Action::ResizeLeft => self.resize_focused(-80, 0),
            Action::ResizeRight => self.resize_focused(80, 0),
            Action::ZoomIn => self.target_dist = (self.target_dist - 0.25).clamp(-1.2, 3.0),
            Action::ZoomOut => self.target_dist = (self.target_dist + 0.25).clamp(-1.2, 3.0),
            Action::ResetView => {
                self.target_pos = Vec3::ZERO;
                self.target_yaw = 0.0;
                self.target_pitch = 0.0;
                self.target_dist = 0.0;
            }
            Action::Fullscreen => self.toggle_fullscreen(),
            Action::StretchScreen => self.toggle_stretch_screen(),
            Action::SnapTile => self.snap_to_nearest_window(),
            Action::ReloadConfig => {
                let Some(new_config) = Config::reload() else {
                    eprintln!("[dimwm] could not read config; keeping current configuration");
                    return;
                };
                let old_config = std::mem::replace(&mut self.config, new_config);
                let new_layout = self.config.xkb_layout.clone();
                let new_opts = if self.config.xkb_options.trim().is_empty() {
                    None
                } else {
                    Some(self.config.xkb_options.clone())
                };
                let xkb_result = if let Some(kbd) = self.seat.get_keyboard() {
                    kbd.set_xkb_config(
                        self,
                        XkbConfig {
                            rules: "",
                            model: "",
                            layout: &new_layout,
                            variant: "",
                            options: new_opts,
                        },
                    )
                } else {
                    Ok(())
                };
                match xkb_result {
                    Ok(()) => {
                        let shader_source_changed =
                            self.config.bg_shader_source != old_config.bg_shader_source;
                        let shader_changed = shader_source_changed
                            || self.config.bg_shader_scale != old_config.bg_shader_scale;
                        if shader_changed {
                            self.shader_dirty = true;
                        }
                        if shader_source_changed
                            || self.config.bg_shader_path != old_config.bg_shader_path
                        {
                            self.ambient.activate(
                                self.config.bg_shader_path.as_deref(),
                                self.config.audio_server,
                            );
                        }
                        if self.config.outputs != old_config.outputs {
                            self.outputs_dirty = true;
                        }
                        if self.config.audio_server != old_config.audio_server {
                            self.ring_menu.set_audio_server(self.config.audio_server);
                            self.radial_menu.set_audio_server(self.config.audio_server);
                        }
                        self.sync_grab_state();
                    }
                    Err(err) => {
                        eprintln!("[dimwm] invalid keyboard layout/options ({err}); keeping previous configuration");
                        self.config = old_config;
                        let old_layout = self.config.xkb_layout.clone();
                        let old_opts = if self.config.xkb_options.trim().is_empty() {
                            None
                        } else {
                            Some(self.config.xkb_options.clone())
                        };
                        if let Some(kbd) = self.seat.get_keyboard() {
                            let _ = kbd.set_xkb_config(
                                self,
                                XkbConfig {
                                    rules: "",
                                    model: "",
                                    layout: &old_layout,
                                    variant: "",
                                    options: old_opts,
                                },
                            );
                        }
                    }
                }
            }
            Action::SwitchShader(path) => self.switch_shader(&path, true),
            Action::SwitchShaderNoTimereset(path) => self.switch_shader(&path, false),
            Action::RingMenu => {
                if self.region_screenshot_active {
                    self.cancel_region_screenshot();
                }
                self.ring_slider_drag = None;
                self.radial_slider_drag = None;
                self.bind_capture = None;
                if matches!(self.config.panel_side, config::PanelSide::Center) {
                    if self.ring_menu.open {
                        self.ring_menu.close();
                    }
                    self.radial_menu.toggle();
                    if self.radial_menu.open {
                        self.set_overview(false);
                    }
                } else {
                    if self.radial_menu.open {
                        self.radial_menu.close();
                    }
                    self.ring_menu.toggle();
                    if self.ring_menu.open {
                        self.set_overview(false);
                    }
                }
            }
            Action::Overview => {
                if self.region_screenshot_active {
                    self.cancel_region_screenshot();
                }
                self.toggle_overview();
            }
            Action::SettingsMenu => {
                if self.region_screenshot_active {
                    self.cancel_region_screenshot();
                }
                self.ring_slider_drag = None;
                self.radial_slider_drag = None;
                if self.radial_menu.open {
                    self.radial_menu.close();
                }
                self.bind_capture = None;
                self.ring_menu.toggle_settings();
            }
            Action::DisplayNext => self.switch_display(1),
            Action::DisplayPrev => self.switch_display(-1),
            Action::VolumeUp => ring::step_audio(&self.socket_name, 5, self.config.audio_server),
            Action::VolumeDown => ring::step_audio(&self.socket_name, -5, self.config.audio_server),
            Action::VolumeMute => {
                ring::trigger_audio_toggle(&self.socket_name, self.config.audio_server)
            }
            Action::BrightnessUp => ring::step_brightness(&self.socket_name, 5),
            Action::BrightnessDown => ring::step_brightness(&self.socket_name, -5),
            Action::MoveWindowLeft => {
                let delta = -self.cam_right() * 0.22;
                self.move_focused_window(delta);
            }
            Action::MoveWindowRight => {
                let delta = self.cam_right() * 0.22;
                self.move_focused_window(delta);
            }
            Action::MoveWindowUp => {
                let cam_up = self.cam_right().cross(self.cam_forward()).normalize();
                self.move_focused_window(cam_up * 0.22);
            }
            Action::MoveWindowDown => {
                let cam_up = self.cam_right().cross(self.cam_forward()).normalize();
                self.move_focused_window(-cam_up * 0.22);
            }
            Action::MoveWindowForward => {
                let delta = self.cam_forward() * 0.22;
                self.move_focused_window(delta);
            }
            Action::MoveWindowBack => {
                let delta = -self.cam_forward() * 0.22;
                self.move_focused_window(delta);
            }
            Action::Exit => {
                self.running = false;
            }
        }
    }

    fn resolve_surface_hit(
        root: &WlSurface,
        coords: (f64, f64),
    ) -> (WlSurface, Point<f64, Logical>) {
        if let Some((sub_surf, sub_loc)) = under_from_surface_tree(
            root,
            coords.into(),
            Point::<i32, Logical>::from((0, 0)),
            WindowSurfaceType::ALL,
        ) {
            (sub_surf, sub_loc.to_f64())
        } else {
            (root.clone(), (0.0, 0.0).into())
        }
    }

    fn raycast_target(&self) -> Option<RaycastHit> {
        let size = self.backend.size();
        if size.w <= 0 || size.h <= 0 {
            return None;
        }

        let ndc_x = (2.0 * self.cursor_pos.0 as f32 / size.w as f32) - 1.0;
        let ndc_y = self.y_sign() * ((2.0 * self.cursor_pos.1 as f32 / size.h as f32) - 1.0);

        let inv_vp = self.view_proj().inverse();
        let near_h = inv_vp * Vec4::new(ndc_x, ndc_y, -1.0, 1.0);
        let far_h = inv_vp * Vec4::new(ndc_x, ndc_y, 1.0, 1.0);
        if near_h.w.abs() < 1e-6 || far_h.w.abs() < 1e-6 {
            return None;
        }
        let ray_orig = near_h.truncate() / near_h.w;
        let far = far_h.truncate() / far_h.w;
        let ray_dir = (far - ray_orig).normalize();
        let eye = camera_eye(self.cam_pos, self.cam_yaw, self.cam_pitch, self.cam_dist);

        for (i, layer) in self.layers.iter().enumerate().rev() {
            let inv_model = layer
                .model_matrix(eye, self.cam_yaw, self.cam_pitch, i)
                .inverse();
            if let Some((_, coords, _)) = raycast_quad(
                ray_orig,
                ray_dir,
                inv_model,
                layer.tex_logical_size,
                layer.tex_origin,
            ) {
                let (surf, surf_origin) =
                    Self::resolve_surface_hit(layer.surface.wl_surface(), coords);
                return Some(RaycastHit::Layer {
                    surf,
                    surf_origin,
                    coords,
                });
            }
        }

        let elapsed = self.start_time.elapsed().as_secs_f32();

        for p_idx in (0..self.popups.len()).rev() {
            let Some((model, _, _)) = compute_popup_model(
                p_idx,
                &self.popups,
                &self.windows,
                &self.layers,
                self.focused_idx,
                eye,
                self.cam_yaw,
                self.cam_pitch,
                elapsed,
            ) else {
                continue;
            };
            let popup = &self.popups[p_idx];
            if let Some((_, coords, _)) = raycast_quad(
                ray_orig,
                ray_dir,
                model.inverse(),
                popup.tex_logical_size,
                popup.tex_origin,
            ) {
                let (surf, surf_origin) =
                    Self::resolve_surface_hit(popup.surface.wl_surface(), coords);
                return Some(RaycastHit::Popup {
                    surf,
                    surf_origin,
                    coords,
                });
            }
        }

        let mut best_hit: Option<(f32, usize, (f64, f64), (f32, f32))> = None;
        for (i, win) in self.windows.iter().enumerate() {
            if win.closing {
                continue;
            }
            let inv_model = win.model_matrix(elapsed).inverse();
            if let Some((t, coords, norm)) = raycast_quad(
                ray_orig,
                ray_dir,
                inv_model,
                win.tex_logical_size,
                win.tex_origin,
            ) {
                // Pick the window actually drawn closest along the ray. The
                // focused window is already pulled forward by its focus
                // animation; an extra depth bias here would let clicks pass
                // through a window visible in front of it.
                if best_hit.map_or(true, |(best_t, _, _, _)| t < best_t) {
                    best_hit = Some((t, i, coords, norm));
                }
            }
        }

        if let Some((_, idx, coords, norm)) = best_hit {
            let (surf, surf_origin) =
                Self::resolve_surface_hit(self.windows[idx].surface.wl_surface(), coords);
            return Some(RaycastHit::Window {
                idx,
                surf,
                surf_origin,
                coords,
                norm,
            });
        }

        None
    }

    /// Place a new window beside existing ones instead of exactly on top of
    /// them. Spawning every client at the same point left the focused window
    /// covering all older windows (and collisions only separated them along
    /// the view axis), so clicks could only ever reach one window.
    fn spawn_offset(
        &self,
        new_half_w: f32,
        new_half_h: f32,
        right: Vec3,
        up: Vec3,
    ) -> Vec3 {
        let step_x = (new_half_w * 0.9).max(0.05);
        let step_y = (new_half_h * 0.9).max(0.05);
        let anchor = self.target_pos
            + dir_from_yaw_pitch(self.target_yaw, self.target_pitch) * self.config.spawn_dist;

        let mut candidates: Vec<(i32, i32)> = vec![(0, 0)];
        for ring in 1..=5 {
            for &(gx, gy) in &[
                (1, 0),
                (0, 1),
                (-1, 0),
                (0, -1),
                (1, 1),
                (-1, 1),
                (-1, -1),
                (1, -1),
            ] {
                candidates.push((gx * ring, gy * ring));
            }
        }

        for (gx, gy) in candidates {
            let offset = right * (gx as f32 * step_x) + up * (gy as f32 * step_y);
            let pos = anchor + offset;
            let clear = self.windows.iter().all(|w| {
                if w.closing || !w.surface.alive() {
                    return true;
                }
                let rel = w.pos - pos;
                let dx = rel.dot(right).abs();
                let dy = rel.dot(up).abs();
                let r = w.orientation;
                let ax = [r * Vec3::X, r * Vec3::Y, r * Vec3::Z];
                let ex = (w.target_scale.0 * QUAD_HALF_W).max(0.08);
                let ey = (w.target_scale.1 * QUAD_HALF_H).max(0.06);
                let ez = 0.09_f32;
                let ehx = ax[0].dot(right).abs() * ex
                    + ax[1].dot(right).abs() * ey
                    + ax[2].dot(right).abs() * ez;
                let ehy = ax[0].dot(up).abs() * ex
                    + ax[1].dot(up).abs() * ey
                    + ax[2].dot(up).abs() * ez;
                dx >= 0.42 * (new_half_w + ehx) || dy >= 0.42 * (new_half_h + ehy)
            });
            if clear {
                return offset;
            }
        }
        Vec3::ZERO
    }

    fn resolve_manipulated_window(&mut self) -> Option<usize> {
        if let Some(idx) = self.manipulated_win {
            if self
                .windows
                .get(idx)
                .map_or(false, |w| !w.closing && !w.is_fullscreen)
            {
                return Some(idx);
            }
        }
        let idx = self.hovered_idx.unwrap_or(self.focused_idx);
        if self
            .windows
            .get(idx)
            .map_or(false, |w| !w.closing && !w.is_fullscreen)
        {
            self.manipulated_win = Some(idx);
            self.focused_idx = idx;
            Some(idx)
        } else {
            None
        }
    }

    fn process_pointer_move(&mut self, dx: f32, dy: f32) {
        let sens = self.config.mouse_sens;

        // In the overview the grid owns the pointer: no camera/window drags,
        // just hover highlighting (handled by the raycast tail below).
        if let Some(action) = if self.overview_open {
            None
        } else {
            self.active_mouse_action()
        } {
            match action {
                MouseAction::CameraLook => {
                    self.manipulated_win = None;
                    self.space_pressed = false;
                    self.target_yaw += dx * sens;
                    self.target_pitch = (self.target_pitch - dy * sens).clamp(-1.25, 1.25);
                    return;
                }
                MouseAction::MoveFreehand => {
                    let cam_pos = self.cam_pos;
                    let cam_fwd = self.cam_forward();
                    let cam_right = self.cam_right();
                    let cam_up = cam_right.cross(cam_fwd).normalize();
                    let screen_h = self.backend.size().h.max(1) as f32;

                    if let Some(target_idx) = self.resolve_manipulated_window() {
                        self.space_pressed = true;
                        if let Some(win) = self.windows.get_mut(target_idx) {
                            let dist = (win.pos - cam_pos).length().max(0.5);
                            let units_per_px =
                                (2.0 * dist * (FOV_Y_DEG * 0.5).to_radians().tan()) / screen_h;
                            let delta =
                                cam_right * (dx * units_per_px) - cam_up * (dy * units_per_px);
                            win.pos += delta;
                            let throw_vel = (delta * 52.0).clamp_length_max(16.0);
                            win.vel = win.vel.lerp(throw_vel, 0.42);
                            win.drag_bank = (win.drag_bank - dx * sens * 2.4).clamp(-0.30, 0.30);
                            win.drag_pitch_vel =
                                (win.drag_pitch_vel - dy * sens * 1.8).clamp(-0.22, 0.22);
                        }
                    }
                    return;
                }
                MouseAction::MoveOrbit => {
                    let cam_pos = self.cam_pos;
                    let cam_right = self.cam_right();
                    if let Some(target_idx) = self.resolve_manipulated_window() {
                        self.space_pressed = true;
                        if let Some(win) = self.windows.get_mut(target_idx) {
                            let dyaw = -dx * sens;
                            let dpitch = -dy * sens;
                            let q_orbit = Quat::from_axis_angle(Vec3::Y, dyaw)
                                * Quat::from_axis_angle(cam_right, dpitch);
                            let old_pos = win.pos;
                            let rel = old_pos - cam_pos;
                            let new_pos = cam_pos + q_orbit * rel;
                            win.pos = new_pos;
                            win.orientation = (q_orbit * win.orientation).normalize();

                            let step_delta = new_pos - old_pos;
                            let throw_vel = (step_delta * 48.0).clamp_length_max(16.0);
                            win.vel = win.vel.lerp(throw_vel, 0.40);
                            win.drag_bank = (win.drag_bank + dyaw * 3.2).clamp(-0.32, 0.32);
                            win.drag_pitch_vel =
                                (win.drag_pitch_vel + dpitch * 2.4).clamp(-0.25, 0.25);
                        }
                    }
                    return;
                }
                MouseAction::RotateFree
                | MouseAction::RotateX
                | MouseAction::RotateY
                | MouseAction::RotateZ => {
                    let cam_right = self.cam_right();
                    let cam_fwd = self.cam_forward();
                    if let Some(target_idx) = self.resolve_manipulated_window() {
                        self.space_pressed = true;
                        if let Some(win) = self.windows.get_mut(target_idx) {
                            let yaw_delta = -dx * sens * 1.65;
                            let pitch_delta = -dy * sens * 1.65;
                            let roll_delta = -(dx + dy) * sens * 1.35;

                            let (step_rot, target_ang_vel) = match action {
                                MouseAction::RotateY => (
                                    Quat::from_rotation_y(yaw_delta),
                                    Vec3::Y * (yaw_delta * 26.0),
                                ),
                                MouseAction::RotateX => (
                                    Quat::from_axis_angle(cam_right, pitch_delta),
                                    cam_right * (pitch_delta * 26.0),
                                ),
                                MouseAction::RotateZ => (
                                    Quat::from_axis_angle(cam_fwd, roll_delta),
                                    cam_fwd * (roll_delta * 26.0),
                                ),
                                _ => {
                                    let q = Quat::from_rotation_y(yaw_delta)
                                        * Quat::from_axis_angle(cam_right, pitch_delta);
                                    let w = Vec3::Y * (yaw_delta * 24.0)
                                        + cam_right * (pitch_delta * 24.0);
                                    (q, w)
                                }
                            };

                            win.orientation = (step_rot * win.orientation).normalize();
                            win.ang_vel = win.ang_vel.lerp(target_ang_vel, 0.55);
                        }
                    }
                    return;
                }
            }
        }

        self.manipulated_win = None;
        self.space_pressed = false;

        let hit = self.raycast_target();
        self.hovered_idx = match &hit {
            Some(RaycastHit::Window { idx, .. }) => Some(*idx),
            _ => None,
        };

        if let Some(RaycastHit::Window { idx, norm, .. }) = &hit {
            if let Some(win) = self.windows.get_mut(*idx) {
                win.target_hover_tilt = *norm;
            }
        }

        if let Some(ptr) = self.seat.get_pointer() {
            let serial = SERIAL_COUNTER.next_serial();
            let time = InputTime::now();
            match hit {
                Some(RaycastHit::Layer {
                    surf,
                    surf_origin,
                    coords: (sx, sy),
                })
                | Some(RaycastHit::Popup {
                    surf,
                    surf_origin,
                    coords: (sx, sy),
                })
                | Some(RaycastHit::Window {
                    surf,
                    surf_origin,
                    coords: (sx, sy),
                    ..
                }) => {
                    ptr.motion(
                        self,
                        Some((surf, surf_origin)),
                        &MotionEvent {
                            location: (sx, sy).into(),
                            serial,
                            time,
                        },
                    );
                }
                None => {
                    ptr.motion(
                        self,
                        None,
                        &MotionEvent {
                            location: (0.0, 0.0).into(),
                            serial,
                            time,
                        },
                    );
                }
            }
            ptr.frame(self);
        }
    }

    fn focus_window_index(&mut self, idx: usize) {
        if idx >= self.windows.len() {
            return;
        }
        self.focused_idx = idx;
        let cam_pos = self.cam_pos;
        let to_win = self.windows[idx].pos - cam_pos;
        if to_win.length_squared() > 0.001 {
            let dir = to_win.normalize();
            self.target_yaw = dir.x.atan2(-dir.z);
            self.target_pitch = dir.y.clamp(-0.98, 0.98).asin().clamp(-1.25, 1.25);
        }
        self.update_focus();
    }

    fn update_radial_slider_drag(&mut self) {
        let Some(idx) = self.radial_slider_drag else { return };
        let win_size = self.backend.size();
        let cursor = self.cursor_pos;
        if let Some(frac) = self.radial_menu.slider_fraction_at(idx, cursor, win_size) {
            self.radial_menu.preview_slider(idx, frac);
        }
    }

    fn handle_radial_button(&mut self, code: u32, state: ButtonState) {
        if state == ButtonState::Pressed {
            self.swallowed_buttons.insert(code);
            self.radial_slider_drag = None;
            let left = code == 0x110;
            let right = code == 0x111;
            let middle = code == 0x112;
            let win_size = self.backend.size();
            let hit = if left || right || middle {
                self.radial_menu.hit_test(self.cursor_pos, win_size)
            } else {
                None
            };
            if right {
                if let Some(RadialHit::Ring1(idx)) = hit {
                    if self.radial_menu.tray_service_for(idx).is_some() {
                        self.radial_menu
                            .send_tray_click(&RadialHit::Ring1(idx), true, self.cursor_pos);
                        return;
                    }
                    if self.radial_menu.slider_kind(idx) == Some(ring::RingSliderKind::Audio) {
                        ring::trigger_audio_toggle(&self.socket_name, self.config.audio_server);
                        self.radial_menu.mark_dirty();
                        return;
                    }
                }
                if self.radial_menu.app_menu_open {
                    self.radial_menu.set_app_menu_open(false);
                } else {
                    self.radial_menu.close();
                }
                return;
            }
            if !(left || middle) {
                return;
            }
            let Some(hit) = hit else {
                if self.radial_menu.app_menu_open {
                    self.radial_menu.set_app_menu_open(false);
                } else {
                    self.radial_menu.close();
                }
                return;
            };
            match hit {
                RadialHit::Center => {
                    if left {
                        self.radial_menu.toggle_app_menu();
                    }
                }
                RadialHit::Ring1(idx) => {
                    let kind = {
                        let Some(view) = self.radial_menu.view.as_ref() else { return };
                        let Some(entry) = view.ring1.get(idx) else { return };
                        entry.kind.clone()
                    };
                    match kind {
                        ring::Ring1Kind::Tray { .. } => {
                            if left || right {
                                self.radial_menu.send_tray_click(&hit, right, self.cursor_pos);
                                if left {
                                    self.radial_menu.close();
                                }
                            }
                        }
                        ring::Ring1Kind::Network => {
                            if left {
                                ring::trigger_network_editor(&self.socket_name);
                                self.radial_menu.close();
                            }
                        }
                        ring::Ring1Kind::Audio | ring::Ring1Kind::Brightness => {
                            if left
                                && self
                                    .radial_menu
                                    .slider_track_at(idx, self.cursor_pos, win_size)
                            {
                                if let Some(frac) = self
                                    .radial_menu
                                    .slider_fraction_at(idx, self.cursor_pos, win_size)
                                {
                                    self.radial_menu.preview_slider(idx, frac);
                                    if self.radial_menu.slider_kind(idx).is_some() {
                                        self.radial_slider_drag = Some(idx);
                                    }
                                }
                            }
                        }
                        ring::Ring1Kind::Battery => {}
                    }
                }
                RadialHit::Ring2(idx) => {
                    let window_idx = self
                        .radial_menu
                        .view
                        .as_ref()
                        .and_then(|v| v.ring2.get(idx))
                        .map(|e| e.window_idx);
                    if let Some(win_idx) = window_idx {
                        if left {
                            self.focus_window_index(win_idx);
                            self.radial_menu.close();
                        } else if middle {
                            if let Some(win) = self.windows.get_mut(win_idx) {
                                win.surface.send_close();
                                win.start_closing();
                            }
                            self.update_focus();
                            self.radial_menu.mark_dirty();
                        }
                    }
                }
                RadialHit::AppEntry(idx) => {
                    if left {
                        let app_index = self
                            .radial_menu
                            .view
                            .as_ref()
                            .and_then(|v| v.app_entries.get(idx))
                            .map(|e| e.app_index);
                        if let Some(app_idx) = app_index {
                            if let Some(entry) = self.radial_menu.apps.get(app_idx).cloned() {
                                ring::launch_desktop(&entry, &self.socket_name);
                            }
                        }
                        self.radial_menu.close();
                    }
                }
                RadialHit::AppPrev => {
                    if left {
                        self.radial_menu.change_page(-1);
                    }
                }
                RadialHit::AppNext => {
                    if left {
                        self.radial_menu.change_page(1);
                    }
                }
                RadialHit::Panel => {
                    if left && self.radial_menu.app_menu_open {
                        self.radial_menu.set_app_menu_open(false);
                    }
                }
            }
        } else {
            if code == 0x110 {
                if let Some(idx) = self.radial_slider_drag.take() {
                    self.radial_menu.commit_slider(idx, &self.socket_name);
                }
            }
            self.swallowed_buttons.remove(&code);
            self.held_buttons.remove(&code);
        }
    }

    fn update_ring_slider_drag(&mut self) {
        let Some(kind) = self.ring_slider_drag else { return };
        if let Some(local) = self.panel_local_cursor() {
            let frac = self.ring_menu.slider_fraction(kind, local);
            self.ring_menu.preview_slider(kind, frac);
        }
    }

    fn handle_ring_button(&mut self, code: u32, state: ButtonState) {
        if state == ButtonState::Pressed {
            self.swallowed_buttons.insert(code);
            self.ring_slider_drag = None;
            let left = code == 0x110;
            let right = code == 0x111;
            let middle = code == 0x112;
            let local = self.panel_local_cursor();
            let hit = if left || right || middle {
                local.and_then(|l| self.ring_menu.hit_test_local(l))
            } else {
                None
            };

            if right {
                match hit {
                    Some(PanelHit::Tray(idx)) => {
                        self.ring_menu.send_tray_click(idx, true, self.cursor_pos);
                    }
                    Some(PanelHit::Audio) | Some(PanelHit::SliderAudio) => {
                        ring::trigger_audio_toggle(&self.socket_name, self.config.audio_server);
                        self.ring_menu.mark_dirty();
                    }
                    _ => self.ring_menu.close(),
                }
                return;
            }
            if !(left || middle) {
                return;
            }
            let Some(hit) = hit else {
                self.ring_menu.close();
                return;
            };
            match hit {
                PanelHit::Launcher => {
                    if left {
                        self.ring_menu.toggle_apps();
                    }
                }
                PanelHit::Tray(idx) => {
                    if left || middle {
                        self.ring_menu.send_tray_click(idx, false, self.cursor_pos);
                        self.ring_menu.close();
                    }
                }
                PanelHit::Network => {
                    if left {
                        ring::trigger_network_editor(&self.socket_name);
                        self.ring_menu.close();
                    }
                }
                PanelHit::Audio => {}
                PanelHit::SliderAudio => {
                    if left {
                        if let Some(l) = local {
                            let frac = self.ring_menu.slider_fraction(RingSliderKind::Audio, l);
                            self.ring_menu.preview_slider(RingSliderKind::Audio, frac);
                            self.ring_slider_drag = Some(RingSliderKind::Audio);
                        }
                    }
                }
                PanelHit::Brightness => {}
                PanelHit::SliderBrightness => {
                    if left {
                        if let Some(l) = local {
                            let frac = self.ring_menu.slider_fraction(RingSliderKind::Brightness, l);
                            self.ring_menu.preview_slider(RingSliderKind::Brightness, frac);
                            self.ring_slider_drag = Some(RingSliderKind::Brightness);
                        }
                    }
                }
                PanelHit::Battery => {}
                PanelHit::Settings => {
                    if left {
                        self.ring_menu.open_settings();
                    }
                }
                PanelHit::RunningApp(idx) => {
                    let window_idx = self
                        .ring_menu
                        .view
                        .as_ref()
                        .and_then(|v| v.running_apps.get(idx))
                        .map(|e| e.window_idx);
                    if let Some(win_idx) = window_idx {
                        if left {
                            self.focus_window_index(win_idx);
                            self.ring_menu.close();
                        } else if middle {
                            if let Some(win) = self.windows.get_mut(win_idx) {
                                win.surface.send_close();
                                win.start_closing();
                            }
                            self.update_focus();
                            self.ring_menu.mark_dirty();
                        }
                    }
                }
                PanelHit::AppEntry(idx) => {
                    if left {
                        let app_index = self
                            .ring_menu
                            .view
                            .as_ref()
                            .and_then(|v| v.app_entries.get(idx))
                            .map(|e| e.app_index);
                        if let Some(app_idx) = app_index {
                            if let Some(entry) = self.ring_menu.apps.get(app_idx).cloned() {
                                ring::launch_desktop(&entry, &self.socket_name);
                            }
                        }
                        self.ring_menu.close();
                    }
                }
                PanelHit::PagePrev => {
                    if left {
                        self.ring_menu.change_page(-1);
                    }
                }
                PanelHit::PageNext => {
                    if left {
                        self.ring_menu.change_page(1);
                    }
                }
                PanelHit::Back => {
                    if left {
                        self.ring_menu.back();
                    }
                }
                PanelHit::SettingsTab(tab) => {
                    if left {
                        self.ring_menu.set_settings_tab(tab);
                    }
                }
                PanelHit::SetSide(side) => {
                    if left {
                        self.config.panel_side = side;
                        if !matches!(side, config::PanelSide::Center) && self.radial_menu.open {
                            self.radial_menu.close();
                            self.radial_slider_drag = None;
                        }
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::SetWidthMode(mode) => {
                    if left {
                        self.config.panel_width_mode = mode;
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::WidthDelta(d) => {
                    if left {
                        if matches!(
                            self.config.panel_side,
                            config::PanelSide::Left | config::PanelSide::Right
                        ) {
                            self.config.panel_height =
                                (self.config.panel_height + d).clamp(120, 2500);
                        } else {
                            self.config.panel_width =
                                (self.config.panel_width + d).clamp(300, 2500);
                        }
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::OpacityDelta(d) => {
                    if left {
                        self.config.panel_opacity =
                            (self.config.panel_opacity + d).clamp(0.25, 1.0);
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::AccentNext => {
                    if left {
                        const PALETTE: [[f32; 3]; 7] = [
                            [0.62, 0.90, 0.98],
                            [0.96, 0.66, 0.72],
                            [0.72, 0.88, 0.70],
                            [0.98, 0.84, 0.56],
                            [0.78, 0.68, 0.98],
                            [0.95, 0.64, 0.50],
                            [0.55, 0.82, 0.94],
                        ];
                        self.config.panel_accent = next_palette(self.config.panel_accent, &PALETTE);
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::BgNext => {
                    if left {
                        const PALETTE: [[f32; 3]; 5] = [
                            [0.066, 0.078, 0.118],
                            [0.05, 0.05, 0.07],
                            [0.11, 0.09, 0.13],
                            [0.07, 0.11, 0.12],
                            [0.14, 0.11, 0.09],
                        ];
                        self.config.panel_bg = next_palette(self.config.panel_bg, &PALETTE);
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::CycleAudioServer => {
                    if left {
                        self.config.audio_server = match self.config.audio_server {
                            config::AudioServer::PulseAudio => config::AudioServer::PipeWire,
                            config::AudioServer::PipeWire => config::AudioServer::PulseAudio,
                        };
                        self.ring_menu.set_audio_server(self.config.audio_server);
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::ActivateDisplay(id) => {
                    if left {
                        if let Some(idx) = self.displays.iter().position(|d| d.id == id) {
                            self.switch_display_to(idx);
                            self.ring_menu.mark_dirty();
                        }
                    }
                }
                PanelHit::CycleDisplayMode(id, dir) => {
                    if left {
                        let modes = self
                            .displays
                            .iter()
                            .find(|d| d.id == id)
                            .map(|d| d.available_modes.clone())
                            .unwrap_or_default();
                        if !modes.is_empty() {
                            let cur = self
                                .displays
                                .iter()
                                .find(|d| d.id == id)
                                .and_then(|d| modes.iter().position(|m| *m == d.mode_info))
                                .unwrap_or(0);
                            let len = modes.len() as i32;
                            let next = ((cur as i32 + dir).rem_euclid(len)) as usize;
                            let m = modes[next];
                            let entry = self.config.outputs.entry(id.clone()).or_default();
                            entry.resolution = Some((m.w, m.h));
                            entry.refresh = Some(m.refresh);
                            let _ = config::save_output_settings(&self.config, &id);
                            self.outputs_dirty = true;
                            self.ring_menu.mark_dirty();
                        }
                    }
                }
                PanelHit::CycleDisplayDepth(id) => {
                    if left {
                        let cur = self
                            .config
                            .outputs
                            .get(&id)
                            .map(|o| o.color_depth)
                            .unwrap_or(8);
                        const OPTS: [u32; 4] = [8, 10, 12, 0];
                        let idx = OPTS
                            .iter()
                            .position(|d| *d == cur)
                            .map(|i| (i + 1) % OPTS.len())
                            .unwrap_or(0);
                        let next = OPTS[idx];
                        let entry = self.config.outputs.entry(id.clone()).or_default();
                        entry.color_depth = next;
                        if entry.resolution.is_none()
                            && entry.refresh.is_none()
                            && entry.color_depth == 8
                        {
                            self.config.outputs.remove(&id);
                        }
                        let _ = config::save_output_settings(&self.config, &id);
                        self.outputs_dirty = true;
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::ToggleElement(name) => {
                    if left {
                        if let Some(pos) = self
                            .config
                            .panel_elements
                            .iter()
                            .position(|e| e == &name)
                        {
                            self.config.panel_elements.remove(pos);
                        } else {
                            self.config.panel_elements.push(name);
                        }
                        let _ = config::save_panel_settings(&self.config);
                        self.ring_menu.mark_dirty();
                    }
                }
                PanelHit::MoveElement(name, dir) => {
                    if left {
                        if let Some(pos) = self
                            .config
                            .panel_elements
                            .iter()
                            .position(|e| e == &name)
                        {
                            let target = (pos as i32 + dir)
                                .clamp(0, self.config.panel_elements.len() as i32 - 1)
                                as usize;
                            if target != pos {
                                self.config.panel_elements.swap(pos, target);
                                let _ = config::save_panel_settings(&self.config);
                                self.ring_menu.mark_dirty();
                            }
                        }
                    }
                }
                PanelHit::BindRow(idx) => {
                    if left {
                        let id = self
                            .ring_menu
                            .view
                            .as_ref()
                            .and_then(|v| v.bind_rows.get(idx))
                            .map(|r| r.id.clone());
                        if let Some(id) = id {
                            let action = self
                                .config
                                .binds
                                .iter()
                                .find(|b| config::action_config_text(&b.action) == id)
                                .map(|b| b.action.clone());
                            if let Some(action) = action {
                                self.bind_capture = Some(action);
                                self.ring_menu.set_awaiting_bind(Some(id));
                            }
                        }
                    }
                }
                PanelHit::Panel => {}
            }
        } else {
            if code == 0x110 {
                if let Some(kind) = self.ring_slider_drag.take() {
                    self.ring_menu.commit_slider(kind, &self.socket_name, self.config.audio_server);
                }
            }
            self.swallowed_buttons.remove(&code);
            self.held_buttons.remove(&code);
        }
    }

    pub fn handle_input<I: smithay::backend::input::InputBackend>(&mut self, event: InputEvent<I>) {
        match event {
            InputEvent::PointerMotion { event } => {
    let dx = event.delta_x() as f32;
    let dy = event.delta_y() as f32;
    let size = self.backend.size();
    if self.region_screenshot_active {
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 =
                (self.cursor_pos.0 + dx as f64).clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 =
                (self.cursor_pos.1 + dy as f64).clamp(0.0, (size.h - 1) as f64);
        }
        if self.region_screenshot_dragging {
            self.region_screenshot_end = self.cursor_pos;
        }
        return;
    }
    if self.ring_menu.open {
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 =
                (self.cursor_pos.0 + dx as f64).clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 =
                (self.cursor_pos.1 + dy as f64).clamp(0.0, (size.h - 1) as f64);
        }
        self.update_ring_slider_drag();
        return;
    }
    if self.radial_menu.open {
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 =
                (self.cursor_pos.0 + dx as f64).clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 =
                (self.cursor_pos.1 + dy as f64).clamp(0.0, (size.h - 1) as f64);
        }
        self.update_radial_slider_drag();
        return;
    }
    if size.w > 0 && size.h > 0 {
        self.cursor_pos.0 =
            (self.cursor_pos.0 + dx as f64).clamp(0.0, (size.w - 1) as f64);
        self.cursor_pos.1 =
            (self.cursor_pos.1 + dy as f64).clamp(0.0, (size.h - 1) as f64);
    }
    self.process_pointer_move(dx, dy);
}
InputEvent::PointerMotionAbsolute { event } => {
    let pos = (event.x(), event.y());
    let (dx, dy) = if let Some((lx, ly)) = self.last_winit_pos {
        ((pos.0 - lx) as f32, (pos.1 - ly) as f32)
    } else {
        (0.0, 0.0)
    };
    self.last_winit_pos = Some(pos);
    if self.region_screenshot_active {
        let size = self.backend.size();
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 = pos.0.clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 = pos.1.clamp(0.0, (size.h - 1) as f64);
        }
        if self.region_screenshot_dragging {
            self.region_screenshot_end = self.cursor_pos;
        }
        return;
    }
    if self.ring_menu.open {
        let size = self.backend.size();
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 = pos.0.clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 = pos.1.clamp(0.0, (size.h - 1) as f64);
        }
        self.update_ring_slider_drag();
        return;
    }
    if self.radial_menu.open {
        let size = self.backend.size();
        if size.w > 0 && size.h > 0 {
            self.cursor_pos.0 = pos.0.clamp(0.0, (size.w - 1) as f64);
            self.cursor_pos.1 = pos.1.clamp(0.0, (size.h - 1) as f64);
        }
        self.update_radial_slider_drag();
        return;
    }
    self.cursor_pos = pos;
    self.process_pointer_move(dx, dy);
    }
    InputEvent::PointerButton { event } => {
        let code = event.button_code();
        let state = event.state();

        if self.region_screenshot_active {
            if state == ButtonState::Pressed {
                if code == 0x110 {
                    // лкм — начинаем тянуть рамку
                    self.region_screenshot_dragging = true;
                    self.region_screenshot_start = self.cursor_pos;
                    self.region_screenshot_end = self.cursor_pos;
                } else if code == 0x111 {
                    // пкм — отмена
                    self.region_screenshot_active = false;
                    self.region_screenshot_dragging = false;
                }
                self.swallowed_buttons.insert(code);
            } else {
                self.swallowed_buttons.remove(&code);
                self.held_buttons.remove(&code);
                if code == 0x110 && self.region_screenshot_dragging {
                    self.region_screenshot_dragging = false;
                    let win_size = self.backend.size();
                    if self.region_rect(win_size).is_some() {
                        // Captured (and selection cleared) by the main loop
                        // after the next render, so the overlay frame still
                        // on screen is not what gets read back.
                        self.screenshot_requested = true;
                    } else {
                        // Press-and-release without a real drag: stray click.
                        self.cancel_region_screenshot();
                    }
                }
            }
            return;
        }

        if self.ring_menu.open {
            self.handle_ring_button(code, state);
            return;
        }

        if self.radial_menu.open {
            self.handle_radial_button(code, state);
            return;
        }

        if self.overview_open {
            // Click a thumbnail to fly to that window; click elsewhere
            // (or right-click) to just leave the overview. The press is
            // swallowed either way so no stray click reaches a client.
            if state == ButtonState::Pressed {
                self.swallowed_buttons.insert(code);
                if code == 0x110 {
                    if let Some(RaycastHit::Window { idx, .. }) = self.raycast_target() {
                        self.focus_window_index(idx);
                    }
                    self.set_overview(false);
                } else if code == 0x111 {
                    self.set_overview(false);
                }
            } else {
                self.swallowed_buttons.remove(&code);
                self.held_buttons.remove(&code);
            }
            return;
        }
        if state == ButtonState::Released {
            self.ring_slider_drag = None;
        }

                let serial = SERIAL_COUNTER.next_serial();
                let time = InputTime::now();

                if state == ButtonState::Pressed {
                    // Track the pressed button so mouse_bind actions that require
                    // a button (move_freehand, move_orbit, rotate_*, ...) match
                    // while the button is held.
                    self.held_buttons.insert(code);
                    self.sync_grab_state();
                    if self.space_pressed {
                        // Compositor grabbed the pointer for a window drag:
                        // swallow the press so the client doesn't get an
                        // unmatched button press and focus the grabbed window.
                        self.swallowed_buttons.insert(code);
                        self.update_focus();
                        return;
                    }
                    // If region screenshot is active, swallow the click and track
                    if self.region_screenshot_active {
                        self.swallowed_buttons.insert(code);
                        return;
                    }
                    match self.raycast_target() {
                        Some(RaycastHit::Popup {
                            surf,
                            surf_origin,
                            coords: (sx, sy),
                        }) => {
                            if let Some(ptr) = self.seat.get_pointer() {
                                ptr.motion(
                                    self,
                                    Some((surf, surf_origin)),
                                    &MotionEvent {
                                        location: (sx, sy).into(),
                                        serial,
                                        time,
                                    },
                                );
                            }
                        }
                        Some(RaycastHit::Layer {
                            surf,
                            surf_origin,
                            coords: (sx, sy),
                        }) => {
                            for popup in self.popups.iter().rev() {
                                popup.surface.send_popup_done();
                            }
                            if let Some(ptr) = self.seat.get_pointer() {
                                ptr.motion(
                                    self,
                                    Some((surf, surf_origin)),
                                    &MotionEvent {
                                        location: (sx, sy).into(),
                                        serial,
                                        time,
                                    },
                                );
                            }
                        }
                        Some(RaycastHit::Window {
                            idx,
                            surf,
                            surf_origin,
                            coords: (sx, sy),
                            ..
                        }) => {
                            for popup in self.popups.iter().rev() {
                                popup.surface.send_popup_done();
                            }
                            self.hovered_idx = Some(idx);
                            if self.focused_idx != idx {
                                self.focused_idx = idx;
                                self.update_focus();
                            }
                            if let Some(ptr) = self.seat.get_pointer() {
                                ptr.motion(
                                    self,
                                    Some((surf, surf_origin)),
                                    &MotionEvent {
                                        location: (sx, sy).into(),
                                        serial,
                                        time,
                                    },
                                );
                            }
                        }
                        None => {
                            for popup in self.popups.iter().rev() {
                                popup.surface.send_popup_done();
                            }
                        }
                    }
                } else {
                    // If region screenshot was active, capture the screenshot on release
                    if self.region_screenshot_active {
                        self.screenshot_requested = true;
                        // Keep region_screenshot_active true; it will be
                        // reset in main.rs after the capture is done
                    }
                    let was_swallowed = self.swallowed_buttons.remove(&code);
                    let had_grab = self.manipulated_win.is_some();
                    self.held_buttons.remove(&code);
                    self.sync_grab_state();
                    if was_swallowed || had_grab {
                        return;
                    }
                }

                if let Some(ptr) = self.seat.get_pointer() {
                    ptr.button(
                        self,
                        &ButtonEvent {
                            button: code,
                            state,
                            serial,
                            time,
                        },
                    );
                    ptr.frame(self);
                }
            }
            InputEvent::PointerAxis { event } => {
                if self.region_screenshot_active {
                    // No scroll-zooming the scene behind the selection UI.
                    return;
                }
                if self.ring_menu.open {
                    let scroll_steps = if let Some(v120) = event.amount_v120(Axis::Vertical) {
                        (v120 as f32) / 120.0
                    } else if let Some(v) = event.amount(Axis::Vertical) {
                        (v as f32) / 15.0
                    } else {
                        0.0
                    };
                    if scroll_steps.abs() > 1e-4 {
                        self.ring_menu.scroll(if scroll_steps > 0.0 { 1 } else { -1 });
                    }
                    return;
                }
                if self.radial_menu.open {
                    let scroll_steps = if let Some(v120) = event.amount_v120(Axis::Vertical) {
                        (v120 as f32) / 120.0
                    } else if let Some(v) = event.amount(Axis::Vertical) {
                        (v as f32) / 15.0
                    } else {
                        0.0
                    };
                    if scroll_steps.abs() > 1e-4 {
                        self.radial_menu
                            .scroll_apps(if scroll_steps > 0.0 { 1 } else { -1 });
                    }
                    return;
                }
                if self.win_pressed {
                    let scroll_steps = if let Some(v120) = event.amount_v120(Axis::Vertical) {
                        -(v120 as f32) / 120.0
                    } else if let Some(v) = event.amount(Axis::Vertical) {
                        -(v as f32) / 15.0
                    } else {
                        0.0
                    };
                    if scroll_steps.abs() > 1e-4 {
                        // Move along the ray under the cursor instead of the
                        // camera center axis, so zooming happens around the
                        // point the cursor is aimed at.
                        let ray_dir = self.cursor_ray_dir();
                        let forward = self.cam_forward();
                        if self.shift_pressed {
                            let target_idx = match self.raycast_target() {
                                Some(RaycastHit::Window { idx, .. }) => idx,
                                _ => self.hovered_idx.unwrap_or(self.focused_idx),
                            };
                            let cam_pos = self.cam_pos;
                            if let Some(win) = self.windows.get_mut(target_idx) {
                                if !win.closing && !win.is_fullscreen {
                                    self.focused_idx = target_idx;
                                    let step = ray_dir * (scroll_steps * 0.22);
                                    let next_pos = win.pos + step;
                                    if (next_pos - cam_pos).dot(forward) > 0.55 {
                                        win.pos = next_pos;
                                        win.vel = (win.vel + ray_dir * (scroll_steps * 2.4))
                                            .clamp_length_max(14.0);
                                    } else {
                                        win.vel = Vec3::ZERO;
                                    }
                                }
                            }
                        } else {
                            self.target_pos += ray_dir * (scroll_steps * 0.45);
                        }
                    }
                    return;
                }

                let time = InputTime::now();
                let mut frame = AxisFrame::new(time).source(event.source());
                if let Some(v) = event.amount(Axis::Horizontal) {
                    frame = frame.value(Axis::Horizontal, v);
                }
                if let Some(v) = event.amount(Axis::Vertical) {
                    frame = frame.value(Axis::Vertical, v);
                }
                if let Some(v) = event.amount_v120(Axis::Horizontal) {
                    frame = frame.v120(Axis::Horizontal, v as i32);
                }
                if let Some(v) = event.amount_v120(Axis::Vertical) {
                    frame = frame.v120(Axis::Vertical, v as i32);
                }
                // Refresh pointer focus/location from the current cursor ray
                // before scrolling: Wayland axis events carry no coordinates,
                // clients use the last motion position to pick what to scroll.
                // Keeping focus stale makes scrolling affect the wrong pane or
                // the previously hovered window.
                let hit = self.raycast_target();
                self.hovered_idx = match &hit {
                    Some(RaycastHit::Window { idx, .. }) => Some(*idx),
                    _ => None,
                };
                let focus = match hit {
                    Some(RaycastHit::Layer {
                        surf,
                        surf_origin,
                        coords: (sx, sy),
                    })
                    | Some(RaycastHit::Popup {
                        surf,
                        surf_origin,
                        coords: (sx, sy),
                    })
                    | Some(RaycastHit::Window {
                        surf,
                        surf_origin,
                        coords: (sx, sy),
                        ..
                    }) => Some((surf, surf_origin, (sx, sy))),
                    None => None,
                };
                if let Some(ptr) = self.seat.get_pointer() {
                    let serial = SERIAL_COUNTER.next_serial();
                    if let Some((surf, surf_origin, (sx, sy))) = focus {
                        ptr.motion(
                            self,
                            Some((surf, surf_origin)),
                            &MotionEvent {
                                location: (sx, sy).into(),
                                serial,
                                time,
                            },
                        );
                        ptr.axis(self, frame);
                    } else {
                        ptr.motion(
                            self,
                            None,
                            &MotionEvent {
                                location: (0.0, 0.0).into(),
                                serial,
                                time,
                            },
                        );
                    }
                    ptr.frame(self);
                }
            }
            InputEvent::Keyboard { event } => {
                let serial = SERIAL_COUNTER.next_serial();
                let time = InputTime::now();
                let keycode = event.key_code();
                let key_state = event.state();
                let mut triggered_action: Option<Action> = None;

                if let Some(kbd) = self.seat.get_keyboard() {
                    kbd.input::<(), _>(
                        self,
                        keycode,
                        key_state,
                        serial,
                        time,
                        |state, modifiers, keysym| {
                            state.win_pressed = state.config.is_mod_active(modifiers);
                            state.ctrl_pressed = modifiers.ctrl;
                            state.shift_pressed = modifiers.shift;
                            state.alt_pressed = modifiers.alt;
                            state.logo_pressed = modifiers.logo;

                            let sym = normalize_sym(
                                keysym
                                    .raw_latin_sym_or_raw_current_sym()
                                    .unwrap_or_else(|| keysym.modified_sym()),
                            );

                            let cur_mods = ModMask::from_modifiers(modifiers);

                            // Intercept keys configured as modifiers inside mouse_bind
                            if key_state == KeyState::Pressed {
                                let is_mouse_mod_key = state
                                    .config
                                    .mouse_binds
                                    .iter()
                                    .any(|mb| mb.mods == cur_mods && mb.extra_key == Some(sym));
                                if is_mouse_mod_key {
                                    state.held_keys.insert(sym);
                                    state.swallowed_keys.insert(sym);
                                    state.sync_grab_state();
                                    return FilterResult::Intercept(());
                                }
                            } else {
                                let was_swallowed = state.swallowed_keys.remove(&sym);
                                let was_held = state.held_keys.remove(&sym);
                                if was_swallowed || was_held {
                                    state.sync_grab_state();
                                    return FilterResult::Intercept(());
                                }
                            }

                            state.sync_grab_state();

                            // Let modifier key transitions reach the focused
                            // client even while compositor UI/modal states are
                            // active; otherwise released Super/Alt stay stuck
                            // in the client's modifier state after closing the
                            // ring menu or region screenshot UI.
                            let raw_sym = sym.raw();
                            let is_modifier_key = matches!(
                                raw_sym,
                                0xffe1..=0xffee | 0xfe03 | 0xfe11 | 0xff7e
                            );
                            if is_modifier_key {
                                return FilterResult::Forward;
                            }

                            if state.bind_capture.is_some() {
                                if key_state == KeyState::Pressed {
                                    let action = state.bind_capture.take();
                                    state.swallowed_keys.insert(sym);
                                    if sym == Keysym::Escape {
                                        state.ring_menu.set_awaiting_bind(None);
                                        return FilterResult::Intercept(());
                                    }
                                    if let Some(action) = action {
                                        let key_label =
                                            smithay::input::keyboard::xkb::keysym_get_name(sym);
                                        let new_bind = Keybind {
                                            mods: cur_mods,
                                            keysym: sym,
                                            key_label,
                                            action: action.clone(),
                                        };
                                        if let Some(slot) = state
                                            .config
                                            .binds
                                            .iter_mut()
                                            .find(|b| b.action == action)
                                        {
                                            *slot = new_bind;
                                        } else {
                                            state.config.binds.push(new_bind);
                                        }
                                        let _ = config::save_binds_explicit(
                                            &state.config.binds,
                                            state.config.main_mod,
                                        );
                                        state.ring_menu.set_awaiting_bind(None);
                                    }
                                }
                                return FilterResult::Intercept(());
                            }

                            if state.ring_menu.open {
                                if key_state == KeyState::Pressed {
                                    let raw = sym.raw();
                                    if let Some(bind) = state
                                        .config
                                        .binds
                                        .iter()
                                        .find(|b| {
                                            matches!(
                                                b.action,
                                                Action::RingMenu
                                                    | Action::SettingsMenu
                                                    | Action::DisplayNext
                                                    | Action::DisplayPrev
                                                    | Action::VolumeUp
                                                    | Action::VolumeDown
                                                    | Action::VolumeMute
                                                    | Action::BrightnessUp
                                                    | Action::BrightnessDown
                                            ) && b.mods == cur_mods
                                                && b.keysym == sym
                                        })
                                    {
                                        triggered_action = Some(bind.action.clone());
                                        return FilterResult::Intercept(());
                                    }
                                    if sym == Keysym::Escape {
                                        state.ring_slider_drag = None;
                                        state.ring_menu.close();
                                    } else if raw == 0xff56 {
                                        state.ring_menu.change_page(1);
                                    } else if raw == 0xff55 {
                                        state.ring_menu.change_page(-1);
                                    }
                                }
                                return FilterResult::Intercept(());
                            }

                            if state.radial_menu.open {
                                if key_state == KeyState::Pressed {
                                    let raw = sym.raw();
                                    if let Some(bind) = state
                                        .config
                                        .binds
                                        .iter()
                                        .find(|b| {
                                            matches!(
                                                b.action,
                                                Action::RingMenu
                                                    | Action::SettingsMenu
                                                    | Action::DisplayNext
                                                    | Action::DisplayPrev
                                                    | Action::VolumeUp
                                                    | Action::VolumeDown
                                                    | Action::VolumeMute
                                                    | Action::BrightnessUp
                                                    | Action::BrightnessDown
                                            ) && b.mods == cur_mods
                                                && b.keysym == sym
                                        })
                                    {
                                        triggered_action = Some(bind.action.clone());
                                        return FilterResult::Intercept(());
                                    }
                                    if sym == Keysym::Escape {
                                        state.radial_slider_drag = None;
                                        state.radial_menu.close();
                                    } else if raw == 0xff56 {
                                        state.radial_menu.change_page(1);
                                    } else if raw == 0xff55 {
                                        state.radial_menu.change_page(-1);
                                    }
                                }
                                return FilterResult::Intercept(());
                            }

                            if key_state == KeyState::Pressed {
                                let raw = sym.raw();
                                if state.region_screenshot_active {
                                    // Selection UI owns the keyboard: Esc cancels,
                                    // Enter confirms the current rectangle, and
                                    // everything else (including the Mod+P bind
                                    // itself) is swallowed so nothing leaks to
                                    // the focused client or re-triggers binds.
                                    if sym == Keysym::Escape {
                                        state.cancel_region_screenshot();
                                    } else if sym == Keysym::Return {
                                        let win_size = state.backend.size();
                                        if state.region_rect(win_size).is_some() {
                                            state.screenshot_requested = true;
                                        }
                                    }
                                    return FilterResult::Intercept(());
                                }
                                if state.overview_open && sym == Keysym::Escape {
                                    state.set_overview(false);
                                    return FilterResult::Intercept(());
                                }
                                if (Keysym::XF86_Switch_VT_1.raw()..=Keysym::XF86_Switch_VT_12.raw())
                                    .contains(&raw)
                                {
                                    let vt = (raw - Keysym::XF86_Switch_VT_1.raw() + 1) as i32;
                                    if let ActiveBackend::Tty { session, .. } = &mut state.backend {
                                        let _ = session.change_vt(vt);
                                    }
                                    return FilterResult::Intercept(());
                                }

                                if let Some(bind) = state
                                    .config
                                    .binds
                                    .iter()
                                    .find(|b| b.mods == cur_mods && b.keysym == sym)
                                {
                                    triggered_action = Some(bind.action.clone());
                                    return FilterResult::Intercept(());
                                }
                            }
                            FilterResult::Forward
                        },
                    );
                }

                if let Some(action) = triggered_action {
                    self.execute_action(action);
                }
            }
            _ => {}
        }
    }
}

impl BufferHandler for State {
    fn buffer_destroyed(&mut self, _buffer: &wl_buffer::WlBuffer) {}
}

impl CompositorHandler for State {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }
    fn client_compositor_state<'a>(
        &self,
        client: &'a smithay::reexports::wayland_server::Client,
    ) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("ClientState missing from Wayland client")
            .compositor_state
    }
    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);

        let mut root = surface.clone();
        while let Some(parent) = smithay::wayland::compositor::get_parent(&root) {
            root = parent;
        }

        if self
            .dnd_icon
            .as_ref()
            .is_some_and(|icon| icon == surface || icon == &root)
        {
            self.dnd_icon_dirty = true;
        }

        if let Some(win) = self
            .windows
            .iter_mut()
            .find(|w| w.surface.wl_surface() == &root)
        {
            win.dirty = true;
            let initial_configure_sent = with_states(&root, |states| {
                states
                    .data_map
                    .get::<XdgToplevelSurfaceData>()
                    .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                    .unwrap_or(true)
            });
            if !initial_configure_sent {
                win.surface.send_configure();
            }
        }

        if let Some(layer) = self
            .layers
            .iter_mut()
            .find(|l| l.surface.wl_surface() == &root)
        {
            layer.dirty = true;
            let initial_configure_sent = with_states(&root, |states| {
                states
                    .data_map
                    .get::<LayerSurfaceData>()
                    .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                    .unwrap_or(true)
            });
            if !initial_configure_sent {
                layer.surface.send_configure();
            }
        }

        if let Some(popup) = self
            .popups
            .iter_mut()
            .find(|p| p.surface.wl_surface() == &root)
        {
            popup.dirty = true;
            let initial_configure_sent = with_states(&root, |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                    .unwrap_or(true)
            });
            if !initial_configure_sent {
                let _ = popup.surface.send_configure();
            }
        }
    }
}

impl XdgShellHandler for State {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }
    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        let (w, h) = self.config.window_size;
        self.enter_all_outputs(surface.wl_surface());
        surface.with_pending_state(|state| {
            state.size = Some((w, h).into());
            state.states.set(xdg_toplevel::State::Activated);
        });

        self.phase_counter += 1.37;
        let spawn_dir = dir_from_yaw_pitch(self.target_yaw, self.target_pitch);
        let spawn_pos = self.target_pos + spawn_dir * self.config.spawn_dist;
        let mut win = Window3D::new(
            surface,
            spawn_pos,
            self.target_yaw,
            self.target_pitch,
            w,
            h,
            self.phase_counter,
        );
        let right = {
            let r = spawn_dir.cross(Vec3::Y);
            if r.length_squared() > 1e-6 {
                r.normalize()
            } else {
                Vec3::X
            }
        };
        let up = right.cross(spawn_dir).normalize_or_zero();
        let new_half_w = (win.target_scale.0 * QUAD_HALF_W).max(0.08);
        let new_half_h = (win.target_scale.1 * QUAD_HALF_H).max(0.06);
        win.pos += self.spawn_offset(new_half_w, new_half_h, right, up);
        self.windows.push(win);
        self.focused_idx = self.windows.len() - 1;
        self.update_focus();
    }
    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        let geom = positioner.get_geometry();
        self.enter_all_outputs(surface.wl_surface());
        surface.with_pending_state(|state| {
            state.geometry = geom;
        });
        let _ = surface.send_configure();
        self.popups.push(Popup3D::new(surface, geom));
        self.update_focus();
    }
    fn grab(
        &mut self,
        _surface: PopupSurface,
        _seat: wl_seat::WlSeat,
        _serial: smithay::utils::Serial,
    ) {
    }
    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        let geom = positioner.get_geometry();
        surface.with_pending_state(|state| {
            state.geometry = geom;
        });
        surface.send_repositioned(token);
        let _ = surface.send_configure();
        if let Some(popup) = self.popups.iter_mut().find(|p| p.surface == surface) {
            popup.rel_rect = geom;
            popup.dirty = true;
        }
    }
}

impl XdgDecorationHandler for State {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        let configured = with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                .unwrap_or(false)
        });
        if configured {
            toplevel.send_configure();
        }
    }
    fn request_mode(
        &mut self,
        toplevel: ToplevelSurface,
        _mode: zxdg_toplevel_decoration_v1::Mode,
    ) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        let configured = with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                .unwrap_or(false)
        });
        if configured {
            toplevel.send_configure();
        }
    }
    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        toplevel.with_pending_state(|state| {
            state.decoration_mode = Some(zxdg_toplevel_decoration_v1::Mode::ServerSide);
        });
        let configured = with_states(toplevel.wl_surface(), |states| {
            states
                .data_map
                .get::<XdgToplevelSurfaceData>()
                .map(|data| data.lock().unwrap_or_else(|e| e.into_inner()).initial_configure_sent)
                .unwrap_or(false)
        });
        if configured {
            toplevel.send_configure();
        }
    }
    fn decoration_destroyed(&mut self, _toplevel: ToplevelSurface) {}
}

impl WlrLayerShellHandler for State {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }
    fn new_layer_surface(
        &mut self,
        surface: LayerSurface,
        _output: Option<WlOutput>,
        _layer: Layer,
        _namespace: String,
    ) {
        self.enter_all_outputs(surface.wl_surface());
        surface.send_configure();
        let mut l = Layer3D {
            surface,
            logical_size: (400.0, 200.0),
            tex_logical_size: (400.0, 200.0),
            tex_origin: (0.0, 0.0),
            quad_scale: (0.45, 0.30),
            offscreen: None,
            dirty: true,
            spawn_t: 0.0,
        };
        l.update_size(400, 200);
        self.layers.push(l);
        self.update_focus();
    }
    fn layer_destroyed(&mut self, surface: LayerSurface) {
        self.layers.retain(|l| l.surface != surface);
        self.update_focus();
    }
}

impl ShmHandler for State {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

impl DmabufHandler for State {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }
    fn dmabuf_imported(
        &mut self,
        _global: &DmabufGlobal,
        dmabuf: Dmabuf,
        notifier: ImportNotifier,
    ) {
        if self.backend.renderer().import_dmabuf(&dmabuf, None).is_ok() {
            let _ = notifier.successful::<State>();
        } else {
            notifier.failed();
        }
    }
}

impl XdgActivationHandler for State {
    fn activation_state(&mut self) -> &mut XdgActivationState {
        &mut self.xdg_activation_state
    }
    fn request_activation(
        &mut self,
        _token: XdgActivationToken,
        token_data: XdgActivationTokenData,
        surface: WlSurface,
    ) {
        if token_data.timestamp.elapsed().as_secs() < 10 {
            if let Some(idx) = self
                .windows
                .iter()
                .position(|w| w.surface.wl_surface() == &surface && !w.closing)
            {
                self.focused_idx = idx;
                self.update_focus();
            }
        }
    }
}

impl SelectionHandler for State {
    type SelectionUserData = ();
}

impl DndGrabHandler for State {
    fn dropped(
        &mut self,
        _target: Option<DndTarget<'_, Self>>,
        _validated: bool,
        _seat: Seat<Self>,
        _location: Point<f64, Logical>,
    ) {
        self.dnd_icon = None;
        self.dnd_icon_cache = None;
        self.dnd_icon_dirty = false;
        self.dnd_icon_physics_ready = false;
    }

    fn cancelled(&mut self, _seat: Seat<Self>, _location: Point<f64, Logical>) {
        self.dnd_icon = None;
        self.dnd_icon_cache = None;
        self.dnd_icon_dirty = false;
        self.dnd_icon_physics_ready = false;
    }
}

impl WaylandDndGrabHandler for State {
    fn dnd_requested<S: Source>(
        &mut self,
        source: S,
        icon: Option<WlSurface>,
        seat: Seat<Self>,
        serial: Serial,
        type_: GrabType,
    ) {
        self.dnd_icon_cache = None;
        self.dnd_icon_dirty = true;
        self.dnd_icon_physics_ready = false;
        self.dnd_icon = icon.clone();
        if let Some(ref icon) = icon {
            self.enter_all_outputs(icon);
        }
        match type_ {
            GrabType::Pointer => {
                let Some(pointer) = seat.get_pointer() else {
                    source.cancel();
                    return;
                };
                let Some(start_data) = pointer.grab_start_data() else {
                    source.cancel();
                    return;
                };
                let grab =
                    DnDGrab::new_pointer(&self.display_handle, start_data, source, seat.clone());
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
            _ => source.cancel(),
        }
    }
}

impl DataDeviceHandler for State {
    fn data_device_state(&mut self) -> &mut DataDeviceState {
        &mut self.data_device_state
    }
}

impl SeatHandler for State {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.seat_state
    }
    fn focus_changed(&mut self, seat: &Seat<Self>, focused: Option<&WlSurface>) {
        let client = focused.and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client);
    }
    fn cursor_image(
        &mut self,
        _seat: &Seat<Self>,
        _image: smithay::input::pointer::CursorImageStatus,
    ) {
    }
}

impl PointerConstraintsHandler for State {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {}
    fn cursor_position_hint(
        &mut self,
        _surface: &WlSurface,
        _pointer: &PointerHandle<Self>,
        _location: Point<f64, Logical>,
    ) {
    }
}

impl OutputHandler for State {}

smithay::delegate_dispatch2!(State);
