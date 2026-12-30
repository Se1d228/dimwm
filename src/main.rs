mod ambient;
mod config;
mod portal;
mod render;
mod ring;
mod scene;
mod state;

use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use smithay::{
    backend::{
        allocator::{
            gbm::GbmDevice,
        },
        drm::{DrmDevice, DrmDeviceFd, DrmEvent},
        egl::{EGLContext, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            gles::GlesTexture, glow::GlowRenderer, Bind, Color32F, Frame, Renderer,
        },
        session::{libseat::LibSeatSession, Event as SessionEvent, Session},
        udev::{self, UdevBackend, UdevEvent},
        winit::{self, WinitEvent},
    },
    output::Mode,
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, Mode as TriggerMode, PostAction},
        drm::control::{connector, Device as ControlDevice},
        input::Libinput,
        rustix::fs::OFlags,
        wayland_server::{Display, ListeningSocket},
    },
    utils::{Buffer as BufferCoord, DeviceFd, Physical, Rectangle, Size, Transform},
    wayland::compositor::CompositorClientState,
};

use glam::{Mat4, Vec2, Vec3};

use crate::{
    config::Config,
    render::{
        prepare_dnd_icon, quad_visible, read_fbo_rgba_region, read_fbo_rgba_scaled,
        render_3d_offscreen, save_screenshot_and_copy, CamMotion, Gl3dPipeline, HudState,
        ScreenRecorder,
    },
    scene::{compute_popup_model, compute_view_proj, resolve_window_collisions},
    state::{
        choose_drm_mode, collect_available_modes, create_tty_surface, set_connector_max_bpc,
        ActiveBackend, ClientState, DisplayInit, DisplayModeInfo, State,
    },
};

static SIGUSR1_SCREENSHOT: AtomicBool = AtomicBool::new(false);
static SIGUSR2_RECORD: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigusr1(_: libc::c_int) {
    SIGUSR1_SCREENSHOT.store(true, Ordering::SeqCst);
}

extern "C" fn on_sigusr2(_: libc::c_int) {
    SIGUSR2_RECORD.store(true, Ordering::SeqCst);
}

fn sysfs_connector_status() -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/drm") else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || !name.contains('-') {
            continue;
        }
        let Some((_, conn)) = name.split_once('-') else {
            continue;
        };
        let status = fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        out.push((conn.to_string(), status.trim() == "connected"));
    }
    out.sort();
    out
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();

    unsafe {
        libc::signal(libc::SIGUSR1, on_sigusr1 as *const () as libc::sighandler_t);
        libc::signal(libc::SIGUSR2, on_sigusr2 as *const () as libc::sighandler_t);
    }

    let config = Config::load_or_create();

    let is_nested = std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var_os("DISPLAY").is_some();

    let mut event_loop: EventLoop<State> = EventLoop::try_new()?;
    let mut display: Display<State> = Display::new()?;
    let dh = display.handle();

    let socket = ListeningSocket::bind_auto("wayland", 1..33)?;
    let socket_name = socket.socket_name().unwrap().to_string_lossy().into_owned();

    let mut winit_evt_loop = None;

    let (mut backend, display_inits) = if is_nested {
        let (backend, evt_loop) = winit::init::<GlowRenderer>()?;
        let size = backend.window_size();
        winit_evt_loop = Some(evt_loop);
        let hz = if config.fps > 0 { config.fps } else { 180 };
        let mode = Mode {
            size,
            refresh: (hz * 1000) as i32,
        };
        (
            ActiveBackend::Winit(backend),
            vec![DisplayInit {
                id: "winit".to_string(),
                mode,
                mode_info: DisplayModeInfo {
                    w: size.w,
                    h: size.h,
                    refresh: hz,
                },
                refresh_hz: hz,
                available_modes: vec![DisplayModeInfo {
                    w: size.w,
                    h: size.h,
                    refresh: hz,
                }],
            }],
        )
    } else {
        let (mut session, session_notifier) = LibSeatSession::new()?;
        let gpu_path = udev::primary_gpu(session.seat())?
            .ok_or("no primary GPU found via udev")?;

        let fd = session.open(
            &gpu_path,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
        )?;
        let drm_fd = DrmDeviceFd::new(DeviceFd::from(fd));

        let (mut drm, drm_notifier) = DrmDevice::new(drm_fd.clone(), true)?;
        let gbm = GbmDevice::new(drm_fd.clone())?;
        let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
        let egl_context = EGLContext::new(&egl_display)?;
        let mut renderer = unsafe { GlowRenderer::new(egl_context)? };

        let res = drm.resource_handles()?;
        let connectors: Vec<_> = res
            .connectors()
            .iter()
            .filter_map(|&c| drm.get_connector(c, true).ok())
            .filter(|c| c.state() == connector::State::Connected && !c.modes().is_empty())
            .collect();
        if connectors.is_empty() {
            return Err("no connected display found".into());
        }
        let mut used_crtcs: HashSet<_> = HashSet::new();
        let mut tty_displays = Vec::new();
        let mut inits: Vec<DisplayInit> = Vec::new();
        for conn in connectors.into_iter() {
            let Some(crtc) = conn
                .encoders()
                .iter()
                .filter_map(|&e| drm.get_encoder(e).ok())
                .find_map(|enc| {
                    res.filter_crtcs(enc.possible_crtcs())
                        .into_iter()
                        .find(|c| !used_crtcs.contains(c))
                })
                .or_else(|| {
                    res.crtcs()
                        .iter()
                        .copied()
                        .find(|c| !used_crtcs.contains(c))
                })
            else {
                eprintln!(
                    "[dimwm] no free CRTC for connector {}, skipping",
                    conn
                );
                continue;
            };
            used_crtcs.insert(crtc);

            let id = conn.to_string();
            let out_cfg = config.outputs.get(&id).cloned().unwrap_or_default();
            let Some(drm_mode) = choose_drm_mode(&conn, &out_cfg, config.fps) else {
                continue;
            };
            let depth = out_cfg.color_depth;
            if depth > 0 {
                match set_connector_max_bpc(&drm_fd, conn.handle(), depth) {
                    Ok(effective) => {
                        if effective != depth {
                            eprintln!(
                                "[dimwm] connector {}: requested color depth {} clamped to {} bpc by driver",
                                id, depth, effective
                            );
                        }
                    }
                    Err(err) => eprintln!(
                        "[dimwm] connector {}: could not set color depth {} ({}); leaving driver default",
                        id, depth, err
                    ),
                }
            }
            let surface = match create_tty_surface(
                &mut drm,
                &gbm,
                &mut renderer,
                id.clone(),
                crtc,
                conn.handle(),
                drm_mode,
            ) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("[dimwm] connector {id}: could not create surface: {err}");
                    continue;
                }
            };
            let mode = Mode::from(drm_mode);
            let size = mode.size;
            let hz = drm_mode.vrefresh().max(60);
            inits.push(DisplayInit {
                id: id.clone(),
                mode,
                mode_info: DisplayModeInfo {
                    w: size.w,
                    h: size.h,
                    refresh: drm_mode.vrefresh(),
                },
                refresh_hz: hz,
                available_modes: collect_available_modes(&conn),
            });
            tty_displays.push(surface);
        }
        if tty_displays.is_empty() {
            return Err("no usable connected display found".into());
        }

        let mut libinput = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(
            session.clone().into(),
        );
        libinput
            .udev_assign_seat(&session.seat())
            .map_err(|_| "failed to assign seat for libinput")?;
        let libinput_backend = LibinputInputBackend::new(libinput.clone());

        event_loop
            .handle()
            .insert_source(libinput_backend, |event, _, state| {
                state.handle_input(event);
            })?;

        event_loop
            .handle()
            .insert_source(drm_notifier, |event, _, state| {
                if let DrmEvent::VBlank(ev_crtc) = event {
                    if let ActiveBackend::Tty { displays, .. } = &mut state.backend {
                        if let Some(d) = displays.iter_mut().find(|d| d.crtc == ev_crtc) {
                            let _ = d.surface.frame_submitted();
                            d.waiting_for_vblank = false;
                        }
                    }
                }
            })?;

        let drm_dev_id = drm.device_id();
        match UdevBackend::new(session.seat()) {
            Ok(udev_backend) => {
                event_loop.handle().insert_source(
                    udev_backend,
                    move |event, _, state| {
                        if let UdevEvent::Changed { device_id } = event {
                            if device_id == drm_dev_id {
                                state.outputs_dirty = true;
                                state.outputs_force_probe = true;
                            }
                        }
                    },
                )?;
            }
            Err(err) => eprintln!("[dimwm] udev hotplug monitor unavailable: {err}"),
        }

        event_loop
            .handle()
            .insert_source(session_notifier, |event, _, state| match event {
                SessionEvent::PauseSession => {
                    if let ActiveBackend::Tty { drm, libinput, .. } = &mut state.backend {
                        libinput.suspend();
                        drm.pause();
                    }
                }
                SessionEvent::ActivateSession => {
                    if let ActiveBackend::Tty {
                        drm,
                        libinput,
                        displays,
                        ..
                    } = &mut state.backend
                    {
                        let _ = libinput.resume();
                        let _ = drm.activate(false);
                        for d in displays.iter_mut() {
                            d.waiting_for_vblank = false;
                            d.needs_redraw = true;
                        }
                    }
                    state.outputs_dirty = true;
                }
            })?;

        (
            ActiveBackend::Tty {
                displays: tty_displays,
                active_display: 0,
                renderer,
                drm,
                gbm,
                libinput,
                session,
            },
            inits,
        )
    };

    let bg_src = config.bg_shader_source.clone();
    let mut pipeline = backend
        .renderer()
        .with_context(|gl| unsafe { Gl3dPipeline::new(gl, bg_src.as_deref()) })?;

    let display_count = display_inits.len();
    let first_mode = display_inits[0].mode;
    let first_hz = display_inits[0].refresh_hz;
    let mut state = State::new(&dh, socket_name.clone(), config, backend, display_inits);
    state.start_autostart();
    state.start_shader_ambient();

    println!(
        "dimwm started ({}, {} display{}, {}x{} @ {}Hz)! WAYLAND_DISPLAY={}",
        if is_nested { "winit" } else { "TTY/DRM" },
        display_count,
        if display_count == 1 { "" } else { "s" },
        first_mode.size.w,
        first_mode.size.h,
        first_hz,
        socket_name
    );

    event_loop.handle().insert_source(
        Generic::new(socket, Interest::READ, TriggerMode::Level),
        |_, socket, state| {
            loop {
                let stream = match socket.accept() {
                    Ok(Some(s)) => s,
                    Ok(None) => break,
                    Err(e) => {
                        tracing::warn!(?e, "socket accept failed");
                        break;
                    }
                };
                if let Err(e) = state.display_handle.insert_client(
                    stream,
                    Arc::new(ClientState {
                        compositor_state: CompositorClientState::default(),
                    }),
                ) {
                    tracing::warn!(?e, "failed to insert wayland client");
                }
            }
            Ok(PostAction::Continue)
        },
    )?;

    let mut offscreen_textures: HashMap<String, Option<(Size<i32, BufferCoord>, GlesTexture)>> =
        HashMap::new();
    let mut last_render_display = usize::MAX;
    let mut recorder: Option<ScreenRecorder> = None;
    let screencast = portal::start();
    let mut last_screencast_capture = Instant::now() - Duration::from_secs(1);
    let mut saved_toast: Option<(String, Instant)> = None;
    let mut screenshot_toast: Option<(String, u32, u32, Instant)> = None;
    let mut last_frame = Instant::now();

    // Snapshot of the last presented frame, for idle frame-skip: when the
    // scene is completely static the previous buffer stays on screen and
    // no GPU work happens at all. Time-dependent effects (background
    // shader u_time, window float wobble, border shimmer) are NOT
    // throttled: while any of them is live we present every loop at the
    // configured fps, and stay fast by making those frames cheap
    // (quarter-res background shader, dirty-gated surface textures,
    // frustum-culled windows) instead of by capping the animation rate.
    let mut rendered_once = false;
    let mut last_render_size: Option<Size<i32, Physical>> = None;
    let mut last_render_cursor: (f64, f64) = (f64::NAN, f64::NAN);
    let mut last_render_focused: usize = usize::MAX;
    let mut last_render_counts: (usize, usize, usize) = (usize::MAX, usize::MAX, usize::MAX);
    let mut last_render_hud: Option<HudState> = None;
    let mut last_render_bg: [f32; 3] = [f32::NAN; 3];
    let mut last_render_ring_open = false;
    let mut last_render_ring_serial = 0_u64;
    let mut last_render_radial_open = false;
    let mut last_render_radial_serial = 0_u64;
    let mut last_render_region_active = false;

    // Camera-motion tracking for the background shader API (u_cam_vel /
    // u_cam_speed / u_cam_ang_vel / u_cam_dist_vel). Raw per-frame deltas
    // are exponentially smoothed so shaders see a stable speed instead
    // of frame-rate jitter, then snapped to exactly zero once settled.
    let mut prev_cam_pos = Vec3::ZERO;
    let mut prev_cam_yaw = 0.0_f32;
    let mut prev_cam_pitch = 0.0_f32;
    let mut prev_cam_dist = 0.0_f32;
    let mut cam_motion = CamMotion::default();
    let mut last_hotplug_check = Instant::now();
    let mut last_conn_status = sysfs_connector_status();

    while state.running {
        if SIGUSR1_SCREENSHOT.swap(false, Ordering::SeqCst) {
            state.screenshot_requested = true;
        }
        if SIGUSR2_RECORD.swap(false, Ordering::SeqCst) {
            state.record_toggle_requested = true;
        }

        let mut force_frame = false;
        // Cheap sysfs fallback for connector hotplug in addition to the udev
        // event source. It only triggers a DRM force-probe when status changed.
        if matches!(state.backend, ActiveBackend::Tty { .. })
            && last_hotplug_check.elapsed() > Duration::from_millis(800)
        {
            last_hotplug_check = Instant::now();
            let cur = sysfs_connector_status();
            if cur != last_conn_status {
                last_conn_status = cur;
                state.outputs_dirty = true;
                state.outputs_force_probe = true;
            }
        }
        if state.outputs_dirty {
            let force_probe = state.outputs_force_probe;
            state.outputs_dirty = false;
            state.outputs_force_probe = false;
            state.refresh_displays(force_probe);
            offscreen_textures.retain(|id, _| {
                id == "winit" || state.displays.iter().any(|d| &d.id == id)
            });
            force_frame = true;
        }
        if let Some((_, shown_at)) = &state.display_toast {
            if shown_at.elapsed() > Duration::from_millis(1800) {
                state.display_toast = None;
            }
        }
        if state.shader_dirty {
            state.shader_dirty = false;
            force_frame = true;
            let src = state.config.bg_shader_source.clone();
            let _ = state.backend.renderer().with_context(|gl| unsafe {
                pipeline.reload_bg_shader(gl, src.as_deref());
            });
        }

        if let Some(ref mut winit_loop) = winit_evt_loop {
            winit_loop.dispatch_new_events(|event| match event {
                WinitEvent::Resized { size, .. } => {
                    let hz = state.effective_fps();
                    let new_mode = Mode {
                        size,
                        refresh: (hz * 1000) as i32,
                    };
                    state.output.change_current_state(Some(new_mode), None, None, None);
                    if let Some(d) = state.displays.get_mut(0) {
                        d.mode = new_mode;
                    }
                }
                WinitEvent::Input(ev) => state.handle_input(ev),
                WinitEvent::CloseRequested => state.running = false,
                _ => {}
            });
        }

        let now = Instant::now();
        let dt = now.duration_since(last_frame).as_secs_f32().min(0.1);
        last_frame = now;
        let smooth = 1.0 - (-14.0 * dt).exp();
        state.cam_pos += (state.target_pos - state.cam_pos) * smooth;
        state.cam_yaw += (state.target_yaw - state.cam_yaw) * smooth;
        state.cam_pitch += (state.target_pitch - state.cam_pitch) * smooth;
        state.cam_dist += (state.target_dist - state.cam_dist) * smooth;
        // Snap the (invisible) asymptotic tail so a settled camera is
        // exactly at its target and the scene can become fully static.
        if (state.target_pos - state.cam_pos).length() < 1e-5 {
            state.cam_pos = state.target_pos;
        }
        if (state.target_yaw - state.cam_yaw).abs() < 1e-5 {
            state.cam_yaw = state.target_yaw;
        }
        if (state.target_pitch - state.cam_pitch).abs() < 1e-5 {
            state.cam_pitch = state.target_pitch;
        }
        if (state.target_dist - state.cam_dist).abs() < 1e-5 {
            state.cam_dist = state.target_dist;
        }
        // Smooth the cameras of all other displays independently.
        for i in 0..state.displays.len() {
            if i == state.active_display {
                continue;
            }
            let c = &mut state.displays[i].camera;
            c.cam_pos += (c.target_pos - c.cam_pos) * smooth;
            c.cam_yaw += (c.target_yaw - c.cam_yaw) * smooth;
            c.cam_pitch += (c.target_pitch - c.cam_pitch) * smooth;
            c.cam_dist += (c.target_dist - c.cam_dist) * smooth;
            if (c.target_pos - c.cam_pos).length() < 1e-5 {
                c.cam_pos = c.target_pos;
            }
            if (c.target_yaw - c.cam_yaw).abs() < 1e-5 {
                c.cam_yaw = c.target_yaw;
            }
            if (c.target_pitch - c.cam_pitch).abs() < 1e-5 {
                c.cam_pitch = c.target_pitch;
            }
            if (c.target_dist - c.cam_dist).abs() < 1e-5 {
                c.cam_dist = c.target_dist;
            }
        }
        state.save_active_camera_to_slot();

        // Derive this frame's camera velocity (units/sec, rad/sec for
        // yaw/pitch) from the smoothed positions above.
        if dt > 1e-6 {
            let alpha = 1.0 - (-12.0 * dt).exp();
            let raw_vel = (state.cam_pos - prev_cam_pos) / dt;
            let raw_ang = Vec2::new(
                (state.cam_yaw - prev_cam_yaw) / dt,
                (state.cam_pitch - prev_cam_pitch) / dt,
            );
            let raw_dist_vel = (state.cam_dist - prev_cam_dist) / dt;
            cam_motion.vel += (raw_vel - cam_motion.vel) * alpha;
            cam_motion.ang_vel += (raw_ang - cam_motion.ang_vel) * alpha;
            cam_motion.dist_vel += (raw_dist_vel - cam_motion.dist_vel) * alpha;
            if cam_motion.vel.length_squared() < 1e-8 {
                cam_motion.vel = Vec3::ZERO;
            }
            if cam_motion.ang_vel.length_squared() < 1e-10 {
                cam_motion.ang_vel = Vec2::ZERO;
            }
            if cam_motion.dist_vel.abs() < 1e-5 {
                cam_motion.dist_vel = 0.0;
            }
        }
        prev_cam_pos = state.cam_pos;
        prev_cam_yaw = state.cam_yaw;
        prev_cam_pitch = state.cam_pitch;
        prev_cam_dist = state.cam_dist;

        state.step_dnd_icon(dt);
        state.step_panel(dt);

        // 1. Step window inertia physics
        let grabbed_idx = if state.space_pressed {
            state.manipulated_win
        } else {
            None
        };

        for i in 0..state.windows.len() {
            let is_grabbed = grabbed_idx == Some(i);
            state.windows[i].step_physics(dt, is_grabbed);
        }

        // 2. Resolve 3D OBB collisions and transfer impulse between windows
        resolve_window_collisions(&mut state.windows, grabbed_idx);

        // 3. Pin theater-fullscreen windows in front of the camera
        state.update_fullscreen_windows();

        if state.overview_open {
            state.refresh_overview_layout();
        }

        let mut focus_needs_update = false;
        for (i, win) in state.windows.iter_mut().enumerate() {
            if !win.surface.alive() && !win.closing {
                win.start_closing();
                if i == state.focused_idx {
                    focus_needs_update = true;
                }
            }
            let is_focused = i == state.focused_idx;
            let is_hovered = state.hovered_idx == Some(i);
            win.step_anim(dt, is_focused, is_hovered, state.overview_open);
        }

        let prev_win_len = state.windows.len();
        state.windows.retain(|w| !w.is_dead());
        if state.windows.len() != prev_win_len {
            focus_needs_update = true;
        }

        for layer in &mut state.layers {
            layer.step_anim(dt);
        }
        for popup in &mut state.popups {
            popup.step_anim(dt);
        }

        let prev_layers = state.layers.len();
        let prev_popups = state.popups.len();
        state.layers.retain(|l| l.surface.alive());
        state.popups.retain(|p| p.surface.alive());
        if prev_layers != state.layers.len()
            || prev_popups != state.popups.len()
            || focus_needs_update
        {
            state.update_focus();
        }

        state.auto_focus_visible();
        let panel_style = state.panel_style_snapshot();
        let panel_bind_rows = if state.ring_menu.open {
            state.panel_bind_rows_snapshot()
        } else {
            Vec::new()
        };
        let awaiting_bind = state.bind_capture.as_ref().map(config::action_config_text);
        let panel_display_rows = if state.ring_menu.open {
            state.display_rows_snapshot()
        } else {
            Vec::new()
        };
        let panel_cursor_local = state.panel_local_cursor();
        let ring_serial = state.ring_menu.sync(
            &state.windows,
            state.focused_idx,
            panel_cursor_local,
            state.backend.size(),
            &panel_style,
            &panel_bind_rows,
            &panel_display_rows,
            awaiting_bind.as_deref(),
        );

        let radial_serial = state.radial_menu.sync(
            &state.windows,
            state.focused_idx,
            state.cursor_pos,
            state.backend.size(),
        );
        let panel_visible = state.panel_overlay_visible();

        let mut loop_idle = false;
        let win_size = state.backend.size();
        screencast.set_display_size(win_size.w, win_size.h);
        let vp = state.view_proj();
        let bg = state.config.bg_color;
        let elapsed_secs = state.start_time.elapsed().as_secs_f32();
        let shader_time_secs = state.shader_time_secs();
        let is_tty = state.backend.is_tty();
        let mut presented_frame = false;

        if win_size.w > 0 && win_size.h > 0 {
            if state.record_toggle_requested {
                state.record_toggle_requested = false;
                if let Some(mut rec) = recorder.take() {
                    let filename = rec.stop();
                    saved_toast = Some((filename, Instant::now()));
                } else {
                    let (rw, rh) = if state.config.record_resolution.0 > 0
                        && state.config.record_resolution.1 > 0
                    {
                        state.config.record_resolution
                    } else {
                        (win_size.w, win_size.h)
                    };
                    let capture_fps = if state.config.record_fps > 0 {
                        state.config.record_fps.clamp(1, 60)
                    } else {
                        state.effective_fps().min(60)
                    };
                    match ScreenRecorder::start(
                        rw,
                        rh,
                        capture_fps,
                        state.config.record_audio,
                        state.config.audio_server,
                        state.config.record_max_size_mb,
                    ) {
                        Ok(rec) => {
                            saved_toast = None;
                            recorder = Some(rec);
                        }
                        Err(e) => eprintln!("[dimwm] {e}"),
                    }
                }
            }

            if state.record_pause_requested {
                state.record_pause_requested = false;
                if let Some(ref mut rec) = recorder {
                    rec.toggle_pause();
                }
            }

            if let Some((_, shown_at)) = &saved_toast {
                if shown_at.elapsed() > Duration::from_millis(2500) {
                    saved_toast = None;
                }
            }
            if let Some((_, _, _, shown_at)) = &screenshot_toast {
                if shown_at.elapsed() > Duration::from_millis(2500) {
                    screenshot_toast = None;
                }
            }

            let hud_state = if let Some(ref rec) = recorder {
                let (pause_key, stop_key) = state.config.recording_bind_labels();
                Some(HudState::Recording {
                    paused: rec.paused,
                    secs: rec.elapsed().as_secs(),
                    pause_key,
                    stop_key,
                })
            } else if let Some((filename, w, h, _)) = &screenshot_toast {
                Some(HudState::Screenshot {
                    filename: filename.clone(),
                    w: *w,
                    h: *h,
                })
            } else if let Some((filename, _)) = saved_toast.as_ref() {
                Some(HudState::Saved {
                    filename: filename.clone(),
                })
            } else {
                state
                    .display_toast
                    .as_ref()
                    .map(|(text, _)| HudState::Display { text: text.clone() })
            };

            // --- Idle frame-skip -------------------------------------
            // A frame must be presented iff anything visible changed since
            // the last presented frame. Dirty surfaces belonging to
            // off-screen windows don't count (they re-render on becoming
            // visible, which itself flips camera/visibility state).
            let camera_settled = state.cam_pos == state.target_pos
                && state.cam_yaw == state.target_yaw
                && state.cam_pitch == state.target_pitch
                && state.cam_dist == state.target_dist
                && state.displays.iter().all(|d| {
                    d.camera.cam_pos == d.camera.target_pos
                        && d.camera.cam_yaw == d.camera.target_yaw
                        && d.camera.cam_pitch == d.camera.target_pitch
                        && d.camera.cam_dist == d.camera.target_dist
                });
            let mut scene_changed = force_frame
                || !rendered_once
                || state.region_screenshot_active
                || !camera_settled
                || last_render_size != Some(win_size)
                || state.active_display != last_render_display
                // The cursor quad is only drawn from cursor_pos on TTY;
                // on winit the host draws the cursor, so moves are free
                // (hover effects are covered by is_settled below).
                || (is_tty && state.cursor_pos != last_render_cursor)
                || state.focused_idx != last_render_focused
                || (state.windows.len(), state.layers.len(), state.popups.len())
                    != last_render_counts
                || hud_state != last_render_hud
                || bg != last_render_bg
                || panel_visible != last_render_ring_open
                || (panel_visible && ring_serial != last_render_ring_serial)
                || state.radial_menu.open != last_render_radial_open
                || (state.radial_menu.open && radial_serial != last_render_radial_serial)
                || state.region_screenshot_active != last_render_region_active;
            if !scene_changed {
                'scene_scan: {
                    for (i, win) in state.windows.iter().enumerate() {
                        let hovered = state.hovered_idx == Some(i);
                        if !win.is_settled(i == state.focused_idx, hovered) {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                        if win.dirty && win.is_visible(vp, elapsed_secs) {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                    }
                    for layer in &state.layers {
                        if layer.dirty || !layer.is_settled() {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                    }
                    for (p_idx, popup) in state.popups.iter().enumerate() {
                        if !popup.is_settled() {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                        if !popup.dirty {
                            continue;
                        }
                        // A dirty popup merged into an off-screen parent is
                        // not re-rendered by the render pass (its dirty flag
                        // stays set), so counting it unconditionally would
                        // force full-rate frames forever. Count it only
                        // when actually on screen; becoming visible flips
                        // camera/visibility state and renders next frame.
                        let on_screen = popup.offscreen.is_none()
                            || !popup.visible
                            || compute_popup_model(
                                p_idx,
                                &state.popups,
                                &state.windows,
                                &state.layers,
                                state.focused_idx,
                                scene::camera_eye(
                                    state.cam_pos,
                                    state.cam_yaw,
                                    state.cam_pitch,
                                    state.cam_dist,
                                ),
                                state.cam_yaw,
                                state.cam_pitch,
                                elapsed_secs,
                            )
                            .is_some_and(|(model, _, _)| quad_visible(vp * model));
                        if on_screen {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                    }
                }
            }
            // Perpetual time-based animation (bg u_time, window wobble and
            // border shimmer) renders at the full configured fps: the
            // event-loop dispatch timeout below paces it, exactly like an
            // actively-changing scene. Only a completely static scene
            // (no windows, static/no bg shader, no recorder) skips frames.
            let time_dependent = !state.windows.is_empty()
                || pipeline.bg_uses_time()
                || recorder.is_some()
                || state.screenshot_requested
                || state.region_screenshot_active
                || state.dnd_icon.is_some()
                || state.ring_menu.open
                || state.radial_menu.open
                || screencast.active();
            let content_changed = scene_changed || time_dependent;
            // On TTY an output that was waiting for vblank when the scene
            // changed still owes us a frame after its vblank arrives. Track
            // that explicitly so the update is not lost when the global
            // dirty flags have already been consumed by the other outputs.
            let any_tty_pending = matches!(
                &state.backend,
                ActiveBackend::Tty { displays, .. }
                    if displays
                        .iter()
                        .any(|d| d.needs_redraw && !d.waiting_for_vblank)
            );
            let should_render = content_changed || any_tty_pending;
            loop_idle = !should_render;
            let mut presented = false;

            let buf_size: Size<i32, BufferCoord> = (win_size.w, win_size.h).into();
            let dst_rect = Rectangle::from_size(win_size);
            let src_rect = Rectangle::from_size(buf_size).to_f64();

            // Snapshot selection UI state before the mutable backend borrow.
            let region_overlay = if state.region_screenshot_active {
                Some((
                    state.region_rect(win_size).unwrap_or((0, 0, 0, 0)),
                    state.region_screenshot_dragging,
                    state.cursor_pos,
                ))
            } else {
                None
            };

            let mut offscreen_rendered = false;
            let panel_model = if panel_visible {
                state.ring_menu.view.as_ref().map(|v| state.panel_model(v))
            } else {
                None
            };
            if should_render {
            match &mut state.backend {
                ActiveBackend::Winit(winit_backend) => {
                    let winit_tex_slot = offscreen_textures
                        .entry("winit".to_string())
                        .or_insert(None);
                    render_3d_offscreen(
                        winit_backend.renderer(),
                        &mut pipeline,
                        winit_tex_slot,
                        &mut state.windows,
                        &mut state.layers,
                        &mut state.popups,
                        state.focused_idx,
                        vp,
                        state.cam_pos,
                        state.cam_yaw,
                        state.cam_pitch,
                        state.cam_dist,
                        cam_motion,
                        bg,
                        state.config.bg_shader_scale,
                        elapsed_secs,
                        shader_time_secs,
                        state.cursor_pos,
                        false,
                        false,
                        win_size,
                    )?;
                    offscreen_rendered = true;

                    {
                        let (renderer, mut fb) = winit_backend.bind()?;
                        let dnd_surface = state.dnd_icon.clone();
                        if let Some(icon) = dnd_surface {
                            let _ = prepare_dnd_icon(
                                renderer,
                                &icon,
                                &mut state.dnd_icon_cache,
                                &mut state.dnd_icon_origin,
                                &mut state.dnd_icon_dirty,
                            );
                        }
                        let mut frame = renderer.render(&mut fb, win_size, Transform::Normal)?;
                        if let Some((_, ref tex)) = offscreen_textures
                            .get("winit")
                            .and_then(|o| o.as_ref())
                        {
                            frame.render_texture_from_to(
                                tex,
                                src_rect,
                                dst_rect,
                                &[dst_rect],
                                &[],
                                Transform::Flipped180,
                                1.0,
                            )?;
                        } else {
                            frame.clear(Color32F::new(bg[0], bg[1], bg[2], 1.0), &[dst_rect])?;
                        }
                        {
                            let cursor_pos = state.cursor_pos;
                            let ring_view = if panel_visible {
                                state.ring_menu.view.as_ref()
                            } else {
                                None
                            };
                            let radial_view = if state.radial_menu.open {
                                state.radial_menu.view.as_ref()
                            } else {
                                None
                            };
                            let dnd_draw = if state.dnd_icon.is_some() {
                                state
                                    .dnd_icon_cache
                                    .as_ref()
                                    .map(|(sz, tex)| (tex.tex_id(), sz.w, sz.h))
                            } else {
                                None
                            };
                            let dnd_pos = state.dnd_icon_pos;
                            let dnd_angle = state.dnd_icon_angle;
                            let _ = frame.with_context(|gl| {
                                if let Some((tex_id, iw, ih)) = dnd_draw {
                                    pipeline.render_dnd_icon(
                                        gl,
                                        tex_id,
                                        dnd_pos,
                                        (iw as f32, ih as f32),
                                        dnd_angle,
                                        win_size,
                                        false,
                                    );
                                }
                                if let Some(ref hud) = hud_state {
                                    pipeline.render_hud(gl, hud, win_size, false);
                                }
                                if let (Some(view), Some(model)) = (ring_view, panel_model) {
                                    pipeline.render_panel(
                                        gl,
                                        ring_serial,
                                        view,
                                        vp,
                                        model,
                                        win_size,
                                        false,
                                        cursor_pos,
                                    );
                                }
                                if let Some(view) = radial_view {
                                    pipeline.render_ring_menu(
                                        gl,
                                        radial_serial,
                                        view,
                                        win_size,
                                        false,
                                        cursor_pos,
                                    );
                                }
                                if let Some((rect, dragging, cursor)) = region_overlay {
                                    pipeline.render_region_overlay(
                                        gl, rect, dragging, cursor, win_size, false,
                                    );
                                }
                            });
                        }
                        let _ = frame.finish()?;
                    }
                    winit_backend.submit(None)?;
                    presented = true;
                }
                ActiveBackend::Tty {
                    displays,
                    active_display,
                    renderer,
                    ..
                } => {
                    if content_changed {
                        for d in displays.iter_mut() {
                            d.needs_redraw = true;
                        }
                    }
                    let active_di = (*active_display).min(displays.len().saturating_sub(1));
                    for di in 0..displays.len() {
                        if displays[di].waiting_for_vblank || !displays[di].needs_redraw {
                            continue;
                        }
                        let disp_size = displays[di].size;
                        if disp_size.w <= 0 || disp_size.h <= 0 {
                            continue;
                        }
                        let is_active = di == active_di;
                        let disp_id = displays[di].id.clone();
                        let (d_cam_pos, d_cam_yaw, d_cam_pitch, d_cam_dist, d_cam_motion) =
                            if is_active {
                                (
                                    state.cam_pos,
                                    state.cam_yaw,
                                    state.cam_pitch,
                                    state.cam_dist,
                                    cam_motion,
                                )
                            } else {
                                let c = state
                                    .displays
                                    .get(di)
                                    .map(|d| d.camera)
                                    .unwrap_or_default();
                                (
                                    c.cam_pos,
                                    c.cam_yaw,
                                    c.cam_pitch,
                                    c.cam_dist,
                                    CamMotion::default(),
                                )
                            };
                        let disp_vp = compute_view_proj(
                            disp_size,
                            d_cam_pos,
                            d_cam_yaw,
                            d_cam_pitch,
                            d_cam_dist,
                            true,
                        );
                        let disp_tex_slot = offscreen_textures
                            .entry(disp_id.clone())
                            .or_insert(None);
                        render_3d_offscreen(
                            renderer,
                            &mut pipeline,
                            disp_tex_slot,
                            &mut state.windows,
                            &mut state.layers,
                            &mut state.popups,
                            state.focused_idx,
                            disp_vp,
                            d_cam_pos,
                            d_cam_yaw,
                            d_cam_pitch,
                            d_cam_dist,
                            d_cam_motion,
                            bg,
                            state.config.bg_shader_scale,
                            elapsed_secs,
                            shader_time_secs,
                            state.cursor_pos,
                            true,
                            is_active
                                && !state.region_screenshot_active
                                && !panel_visible
                                && !state.radial_menu.open,
                            disp_size,
                        )?;
                        if is_active {
                            offscreen_rendered = true;
                        }

                        if let Ok((mut dmabuf, _age)) = displays[di].surface.next_buffer() {
                            {
                                if is_active {
                                    let dnd_surface = state.dnd_icon.clone();
                                    if let Some(icon) = dnd_surface {
                                        let _ = prepare_dnd_icon(
                                            renderer,
                                            &icon,
                                            &mut state.dnd_icon_cache,
                                            &mut state.dnd_icon_origin,
                                            &mut state.dnd_icon_dirty,
                                        );
                                    }
                                }
                                let mut fb = renderer.bind(&mut dmabuf)?;
                                let mut frame =
                                    renderer.render(&mut fb, disp_size, Transform::Normal)?;
                                let disp_buf_size: Size<i32, BufferCoord> =
                                    (disp_size.w, disp_size.h).into();
                                let disp_dst_rect = Rectangle::from_size(disp_size);
                                let disp_src_rect =
                                    Rectangle::from_size(disp_buf_size).to_f64();
                                if let Some((_, ref tex)) = offscreen_textures
                                    .get(&disp_id)
                                    .and_then(|o| o.as_ref())
                                {
                                    frame.render_texture_from_to(
                                        tex,
                                        disp_src_rect,
                                        disp_dst_rect,
                                        &[disp_dst_rect],
                                        &[],
                                        Transform::Normal,
                                        1.0,
                                    )?;
                                } else {
                                    frame.clear(
                                        Color32F::new(bg[0], bg[1], bg[2], 1.0),
                                        &[disp_dst_rect],
                                    )?;
                                }
                                if is_active {
                                    let cursor_pos = state.cursor_pos;
                                    let ring_view = if panel_visible {
                                        state.ring_menu.view.as_ref()
                                    } else {
                                        None
                                    };
                                    let radial_view = if state.radial_menu.open {
                                        state.radial_menu.view.as_ref()
                                    } else {
                                        None
                                    };
                                    let dnd_draw = if state.dnd_icon.is_some() {
                                        state
                                            .dnd_icon_cache
                                            .as_ref()
                                            .map(|(sz, tex)| (tex.tex_id(), sz.w, sz.h))
                                    } else {
                                        None
                                    };
                                    let dnd_pos = state.dnd_icon_pos;
                                    let dnd_angle = state.dnd_icon_angle;
                                    let _ = frame.with_context(|gl| {
                                        if let Some((tex_id, iw, ih)) = dnd_draw {
                                            pipeline.render_dnd_icon(
                                                gl,
                                                tex_id,
                                                dnd_pos,
                                                (iw as f32, ih as f32),
                                                dnd_angle,
                                                disp_size,
                                                true,
                                            );
                                        }
                                        if let Some(ref hud) = hud_state {
                                            pipeline.render_hud(gl, hud, disp_size, true);
                                        }
                                        if let (Some(view), Some(model)) = (ring_view, panel_model) {
                                            pipeline.render_panel(
                                                gl,
                                                ring_serial,
                                                view,
                                                disp_vp,
                                                model,
                                                disp_size,
                                                true,
                                                cursor_pos,
                                            );
                                        }
                                        if let Some(view) = radial_view {
                                            pipeline.render_ring_menu(
                                                gl,
                                                radial_serial,
                                                view,
                                                disp_size,
                                                true,
                                                cursor_pos,
                                            );
                                        }
                                        if let Some((rect, dragging, cursor)) = region_overlay {
                                            pipeline.render_region_overlay(
                                                gl, rect, dragging, cursor, disp_size, true,
                                            );
                                        }
                                    });
                                }
                                let _ = frame.finish()?;
                            }
                            if displays[di].surface.queue_buffer(None, None, ()).is_ok() {
                                displays[di].waiting_for_vblank = true;
                                displays[di].needs_redraw = false;
                                presented = true;
                            }
                        }
                    }
                }
            }
            } // if should_render

            if presented {
                rendered_once = true;
                last_render_size = Some(win_size);
                last_render_display = state.active_display;
                last_render_cursor = state.cursor_pos;
                last_render_focused = state.focused_idx;
                last_render_counts = (
                    state.windows.len(),
                    state.layers.len(),
                    state.popups.len(),
                );
                last_render_hud.clone_from(&hud_state);
                last_render_bg = bg;
                last_render_ring_open = panel_visible;
                last_render_ring_serial = if panel_visible { ring_serial } else { 0 };
                last_render_radial_open = state.radial_menu.open;
                last_render_radial_serial = if state.radial_menu.open { radial_serial } else { 0 };
                last_render_region_active = state.region_screenshot_active;
                presented_frame = true;
            }

            let active_tex_key = if is_tty {
                state
                    .displays
                    .get(state.active_display)
                    .map(|d| d.id.clone())
            } else {
                Some("winit".to_string())
            };
            if state.screenshot_requested && offscreen_rendered {
                // Full-screen captures read from the origin; region captures
                // use the clamped selection rectangle. (Previously the
                // full-screen path passed the stale selection start as the
                // read offset, reading out of bounds.)
                let (cap_x, cap_y, cap_w, cap_h) = match state.region_rect(win_size) {
                    Some(rect) if state.region_screenshot_active => rect,
                    _ => (0, 0, win_size.w, win_size.h),
                };

                if let Some(tex_id) = active_tex_key
                    .as_ref()
                    .and_then(|k| offscreen_textures.get(k))
                    .and_then(|o| o.as_ref())
                    .map(|(_, t)| t.tex_id())
                {
                    state.screenshot_requested = false;
                    state.cancel_region_screenshot();
                    if let Some(rgba) = read_fbo_rgba_region(
                        state.backend.renderer(),
                        &mut pipeline,
                        tex_id,
                        cap_w,
                        cap_h,
                        cap_x,
                        cap_y,
                    ) {
                        let filename = save_screenshot_and_copy(
                            rgba,
                            cap_w as u32,
                            cap_h as u32,
                            &state.socket_name,
                        );
                        screenshot_toast = Some((
                            filename,
                            cap_w as u32,
                            cap_h as u32,
                            Instant::now(),
                        ));
                    }
                }
            }

            if screencast.active() && offscreen_rendered {
                let now = Instant::now();
                if now.duration_since(last_screencast_capture) >= Duration::from_millis(33) {
                    if let Some((sw, sh)) = screencast.capture_size() {
                        if let Some((src_size, tex)) = active_tex_key
                            .as_ref()
                            .and_then(|k| offscreen_textures.get(k))
                            .and_then(|o| o.as_ref())
                        {
                            let rgba = if sw == src_size.w && sh == src_size.h {
                                read_fbo_rgba_region(
                                    state.backend.renderer(),
                                    &mut pipeline,
                                    tex.tex_id(),
                                    sw,
                                    sh,
                                    0,
                                    0,
                                )
                            } else {
                                read_fbo_rgba_scaled(
                                    state.backend.renderer(),
                                    &mut pipeline,
                                    tex.tex_id(),
                                    src_size.w,
                                    src_size.h,
                                    sw,
                                    sh,
                                )
                            };
                            if let Some(rgba) = rgba {
                                screencast.push_frame(rgba, sw, sh);
                                last_screencast_capture = now;
                            }
                        }
                    }
                }
            }

            if let Some(ref mut rec) = recorder {
                if !rec.paused && offscreen_rendered {
                    let now = Instant::now();
                    let slots = rec.due_capture_slots(now);
                    if slots > 0 {
                        if let Some((src_size, tex)) = active_tex_key
                            .as_ref()
                            .and_then(|k| offscreen_textures.get(k))
                            .and_then(|o| o.as_ref())
                        {
                            if let Some(rgba) = read_fbo_rgba_scaled(
                                state.backend.renderer(),
                                &mut pipeline,
                                tex.tex_id(),
                                src_size.w,
                                src_size.h,
                                rec.width,
                                rec.height,
                            ) {
                                rec.commit_capture_slots(now, slots);
                                rec.push_captured(rgba, slots);
                            }
                        }
                    }
                }
            }
        }

        if presented_frame {
            let elapsed = state.start_time.elapsed();
            let fullscreen_cover = state
                .windows
                .iter()
                .any(|w| w.is_fullscreen && !w.closing && w.alpha() > 0.9);
            let active_output = state
                .displays
                .get(state.active_display)
                .map(|d| d.output.clone())
                .unwrap_or_else(|| state.output.clone());
            let mut display_views: Vec<Mat4> = Vec::with_capacity(state.displays.len());
            for di in 0..state.displays.len() {
                let size = state.displays[di].mode.size;
                let (cp, cy, cpitch, cdist) = if di == state.active_display {
                    (state.cam_pos, state.cam_yaw, state.cam_pitch, state.cam_dist)
                } else {
                    let c = state.displays[di].camera;
                    (c.cam_pos, c.cam_yaw, c.cam_pitch, c.cam_dist)
                };
                display_views.push(compute_view_proj(size, cp, cy, cpitch, cdist, is_tty));
            }
            // Only advance frame callbacks of surfaces that were actually
            // presented (and visible from at least one display camera).
            for win in &state.windows {
                let visible = display_views
                    .iter()
                    .any(|d_vp| win.is_visible(*d_vp, elapsed_secs));
                if !win.closing
                    && (win.is_fullscreen || !fullscreen_cover)
                    && visible
                {
                    smithay::desktop::utils::send_frames_surface_tree(
                        win.surface.wl_surface(),
                        &active_output,
                        elapsed,
                        Some(Duration::ZERO),
                        |_, _| Some(active_output.clone()),
                    );
                }
            }
            for layer in &state.layers {
                smithay::desktop::utils::send_frames_surface_tree(
                    layer.surface.wl_surface(),
                    &active_output,
                    elapsed,
                    Some(Duration::ZERO),
                    |_, _| Some(active_output.clone()),
                );
            }
            for popup in &state.popups {
                if popup.visible {
                    smithay::desktop::utils::send_frames_surface_tree(
                        popup.surface.wl_surface(),
                        &active_output,
                        elapsed,
                        Some(Duration::ZERO),
                        |_, _| Some(active_output.clone()),
                    );
                }
            }
        }

        let target_fps = state.effective_fps();
        let frame_budget = Duration::from_micros(1_000_000 / target_fps as u64);
        // Fully static scene on TTY: sleep longer between iterations.
        // libinput/DRM/session are calloop sources, so input still wakes
        // dispatch instantly. On winit events are polled per iteration,
        // so lengthening the timeout there would add input latency.
        let dispatch_timeout = if state.backend.is_tty()
            && (loop_idle || !state.backend.any_ready())
        {
            // VBlank/input events still wake calloop immediately; this only
            // stops the loop from spinning at config.fps while waiting.
            Duration::from_millis(50)
        } else {
            frame_budget
        };
        event_loop.dispatch(Some(dispatch_timeout), &mut state)?;
        display.dispatch_clients(&mut state)?;
        display.flush_clients()?;
    }

    Ok(())
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("[dimwm PANIC] {info}\n");
        let _ = fs::write("/tmp/dimwm_panic.log", &msg);
        eprintln!("{msg}");
    }));

    if let Err(err) = run() {
        let msg = format!("[dimwm ERROR] {err}\n");
        let _ = fs::write("/tmp/dimwm_error.log", &msg);
        eprintln!("{msg}");
        std::process::exit(1);
    }
}