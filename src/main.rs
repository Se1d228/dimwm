mod config;
mod render;
mod ring;
mod scene;
mod state;

use std::{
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
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
            Fourcc,
        },
        drm::{DrmDevice, DrmDeviceFd, DrmEvent, GbmBufferedSurface},
        egl::{EGLContext, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{
            gles::GlesTexture, glow::GlowRenderer, Bind, Color32F, Frame, Renderer,
        },
        session::{libseat::LibSeatSession, Event as SessionEvent, Session},
        udev,
        winit::{self, WinitEvent},
    },
    output::Mode,
    reexports::{
        calloop::{generic::Generic, EventLoop, Interest, Mode as TriggerMode, PostAction},
        drm::control::{connector, Device as ControlDevice, ModeTypeFlags},
        input::Libinput,
        rustix::fs::OFlags,
        wayland_server::{Display, ListeningSocket},
    },
    utils::{Buffer as BufferCoord, DeviceFd, Physical, Rectangle, Size, Transform},
    wayland::compositor::CompositorClientState,
};

use glam::{Vec2, Vec3};

use crate::{
    config::Config,
    render::{
        prepare_dnd_icon, quad_visible, read_fbo_rgba_region, read_fbo_rgba_scaled,
        render_3d_offscreen, save_screenshot_and_copy, CamMotion, Gl3dPipeline, HudState,
        ScreenRecorder,
    },
    scene::{compute_popup_model, resolve_window_collisions},
    state::{ActiveBackend, ClientState, State},
};

static SIGUSR1_SCREENSHOT: AtomicBool = AtomicBool::new(false);
static SIGUSR2_RECORD: AtomicBool = AtomicBool::new(false);

extern "C" fn on_sigusr1(_: libc::c_int) {
    SIGUSR1_SCREENSHOT.store(true, Ordering::SeqCst);
}

extern "C" fn on_sigusr2(_: libc::c_int) {
    SIGUSR2_RECORD.store(true, Ordering::SeqCst);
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

    let (mut backend, initial_mode, refresh_hz) = if is_nested {
        let (backend, evt_loop) = winit::init::<GlowRenderer>()?;
        let size = backend.window_size();
        winit_evt_loop = Some(evt_loop);
        let hz = if config.fps > 0 { config.fps } else { 180 };
        (
            ActiveBackend::Winit(backend),
            Mode {
                size,
                refresh: (hz * 1000) as i32,
            },
            hz,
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
        let gbm = GbmDevice::new(drm_fd)?;
        let egl_display = unsafe { EGLDisplay::new(gbm.clone())? };
        let egl_context = EGLContext::new(&egl_display)?;
        let renderer = unsafe { GlowRenderer::new(egl_context)? };

        let res = drm.resource_handles()?;
        let conn = res
            .connectors()
            .iter()
            .filter_map(|&c| drm.get_connector(c, true).ok())
            .find(|c| c.state() == connector::State::Connected)
            .ok_or("no connected display found")?;

        let target_fps = config.fps;
        let drm_mode = if target_fps > 0 {
            conn.modes()
                .iter()
                .max_by_key(|m| {
                    let (w, h) = m.size();
                    let hz = m.vrefresh();
                    let fps_diff = (hz as i32 - target_fps as i32).abs();
                    (w as u64 * h as u64, -fps_diff)
                })
                .copied()
        } else {
            conn.modes()
                .iter()
                .max_by_key(|m| {
                    let (w, h) = m.size();
                    (w as u64 * h as u64, m.vrefresh())
                })
                .copied()
        }
        .or_else(|| {
            conn.modes()
                .iter()
                .find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))
                .copied()
        })
        .ok_or("display has no available video modes")?;

        let crtc = conn
            .encoders()
            .iter()
            .filter_map(|&e| drm.get_encoder(e).ok())
            .find_map(|enc| res.filter_crtcs(enc.possible_crtcs()).into_iter().next())
            .ok_or("no available CRTC found")?;

        let drm_surface = drm.create_surface(crtc, drm_mode, &[conn.handle()])?;
        let allocator = GbmAllocator::new(
            gbm,
            GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT,
        );
        let render_formats = renderer.egl_context().dmabuf_render_formats().clone();
        let surface = GbmBufferedSurface::new(
            drm_surface,
            allocator,
            &[Fourcc::Argb8888, Fourcc::Xrgb8888],
            render_formats,
        )?;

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
                if let DrmEvent::VBlank(_) = event {
                    if let ActiveBackend::Tty {
                        surface,
                        waiting_for_vblank,
                        ..
                    } = &mut state.backend
                    {
                        let _ = surface.frame_submitted();
                        *waiting_for_vblank = false;
                    }
                }
            })?;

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
                        waiting_for_vblank,
                        ..
                    } = &mut state.backend
                    {
                        let _ = libinput.resume();
                        let _ = drm.activate(false);
                        *waiting_for_vblank = false;
                    }
                }
            })?;

        let (w, h) = drm_mode.size();
        let hz = drm_mode.vrefresh().max(60);
        let size: Size<i32, Physical> = (w as i32, h as i32).into();
        let mode = Mode::from(drm_mode);

        (
            ActiveBackend::Tty {
                surface,
                renderer,
                drm,
                libinput,
                session,
                size,
                waiting_for_vblank: false,
            },
            mode,
            hz,
        )
    };

    let bg_src = config.bg_shader_source.clone();
    let mut pipeline = backend
        .renderer()
        .with_context(|gl| unsafe { Gl3dPipeline::new(gl, bg_src.as_deref()) })?;

    let mut state = State::new(
        &dh,
        socket_name.clone(),
        config,
        backend,
        initial_mode,
        refresh_hz,
    );
    state.start_autostart();

    println!(
        "dimwm started ({}, {}x{} @ {}Hz)! WAYLAND_DISPLAY={}",
        if is_nested { "winit" } else { "TTY/DRM" },
        initial_mode.size.w,
        initial_mode.size.h,
        refresh_hz,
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

    let mut offscreen_tex: Option<(Size<i32, BufferCoord>, GlesTexture)> = None;
    let mut recorder: Option<ScreenRecorder> = None;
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

    while state.running {
        if SIGUSR1_SCREENSHOT.swap(false, Ordering::SeqCst) {
            state.screenshot_requested = true;
        }
        if SIGUSR2_RECORD.swap(false, Ordering::SeqCst) {
            state.record_toggle_requested = true;
        }

        let mut force_frame = false;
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
                    state.output.change_current_state(
                        Some(Mode {
                            size,
                            refresh: (hz * 1000) as i32,
                        }),
                        None,
                        None,
                        None,
                    );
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
            win.step_anim(dt, is_focused, is_hovered);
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
        let ring_serial = state.ring_menu.sync(
            &state.windows,
            state.focused_idx,
            state.cursor_pos,
            state.backend.size(),
        );

        let mut loop_idle = false;
        let win_size = state.backend.size();
        let vp = state.view_proj();
        let bg = state.config.bg_color;
        let elapsed_secs = state.start_time.elapsed().as_secs_f32();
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
                    match ScreenRecorder::start(rw, rh, capture_fps, state.config.record_audio) {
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
            } else {
                saved_toast
                    .as_ref()
                    .map(|(filename, _)| HudState::Saved {
                        filename: filename.clone(),
                    })
            };

            // --- Idle frame-skip -------------------------------------
            // A frame must be presented iff anything visible changed since
            // the last presented frame. Dirty surfaces belonging to
            // off-screen windows don't count (they re-render on becoming
            // visible, which itself flips camera/visibility state).
            let camera_settled = state.cam_pos == state.target_pos
                && state.cam_yaw == state.target_yaw
                && state.cam_pitch == state.target_pitch
                && state.cam_dist == state.target_dist;
            let mut scene_changed = force_frame
                || !rendered_once
                || state.region_screenshot_active
                || !camera_settled
                || last_render_size != Some(win_size)
                // The cursor quad is only drawn from cursor_pos on TTY;
                // on winit the host draws the cursor, so moves are free
                // (hover effects are covered by is_settled below).
                || (is_tty && state.cursor_pos != last_render_cursor)
                || state.focused_idx != last_render_focused
                || (state.windows.len(), state.layers.len(), state.popups.len())
                    != last_render_counts
                || hud_state != last_render_hud
                || bg != last_render_bg
                || state.ring_menu.open != last_render_ring_open
                || (state.ring_menu.open && ring_serial != last_render_ring_serial)
                || state.region_screenshot_active != last_render_region_active;
            if !scene_changed {
                'scene_scan: {
                    for (i, win) in state.windows.iter().enumerate() {
                        let hovered = state.hovered_idx == Some(i);
                        if !win.is_settled(i == state.focused_idx, hovered) {
                            scene_changed = true;
                            break 'scene_scan;
                        }
                        if win.dirty && win.is_visible(vp, state.cam_dist, elapsed_secs) {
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
                                state.cam_pos,
                                state.cam_yaw,
                                state.cam_pitch,
                                state.cam_dist,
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
                || state.dnd_icon.is_some();
            let should_render = scene_changed || time_dependent;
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
            if should_render {
            match &mut state.backend {
                ActiveBackend::Winit(winit_backend) => {
                    render_3d_offscreen(
                        winit_backend.renderer(),
                        &mut pipeline,
                        &mut offscreen_tex,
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
                        // The offscreen texture covers dst_rect completely,
                        // so clearing first would be a wasted full-screen fill.
                        if let Some((_, ref tex)) = offscreen_tex {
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
                            let ring_open = state.ring_menu.open;
                            let ring_view = state.ring_menu.view.as_ref();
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
                                if ring_open {
                                    if let Some(view) = ring_view {
                                        pipeline.render_ring_menu(
                                            gl,
                                            ring_serial,
                                            view,
                                            win_size,
                                            false,
                                            cursor_pos,
                                        );
                                    }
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
                    renderer,
                    surface,
                    waiting_for_vblank,
                    ..
                } => {
                    if !*waiting_for_vblank {
                        render_3d_offscreen(
                            renderer,
                            &mut pipeline,
                            &mut offscreen_tex,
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
                            state.cursor_pos,
                            true,
                            // Selection/ring overlays draw their own cursor on
                            // top (and keep it out of captures).
                            !state.region_screenshot_active && !state.ring_menu.open,
                            win_size,
                        )?;
                        offscreen_rendered = true;

                        if let Ok((mut dmabuf, _age)) = surface.next_buffer() {
                            {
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
                                let mut fb = renderer.bind(&mut dmabuf)?;
                                let mut frame =
                                    renderer.render(&mut fb, win_size, Transform::Normal)?;
                                if let Some((_, ref tex)) = offscreen_tex {
                                    frame.render_texture_from_to(
                                        tex,
                                        src_rect,
                                        dst_rect,
                                        &[dst_rect],
                                        &[],
                                        Transform::Normal,
                                        1.0,
                                    )?;
                                } else {
                                    frame.clear(Color32F::new(bg[0], bg[1], bg[2], 1.0), &[dst_rect])?;
                                }
                                {
                                    let cursor_pos = state.cursor_pos;
                                    let ring_open = state.ring_menu.open;
                                    let ring_view = state.ring_menu.view.as_ref();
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
                                                true,
                                            );
                                        }
                                        if let Some(ref hud) = hud_state {
                                            pipeline.render_hud(gl, hud, win_size, true);
                                        }
                                        if ring_open {
                                            if let Some(view) = ring_view {
                                                pipeline.render_ring_menu(
                                                    gl,
                                                    ring_serial,
                                                    view,
                                                    win_size,
                                                    true,
                                                    cursor_pos,
                                                );
                                            }
                                        }
                                        if let Some((rect, dragging, cursor)) = region_overlay {
                                            pipeline.render_region_overlay(
                                                gl, rect, dragging, cursor, win_size, true,
                                            );
                                        }
                                    });
                                }
                                let _ = frame.finish()?;
                            }
                            if surface.queue_buffer(None, None, ()).is_ok() {
                                *waiting_for_vblank = true;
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
                last_render_cursor = state.cursor_pos;
                last_render_focused = state.focused_idx;
                last_render_counts = (
                    state.windows.len(),
                    state.layers.len(),
                    state.popups.len(),
                );
                last_render_hud.clone_from(&hud_state);
                last_render_bg = bg;
                last_render_ring_open = state.ring_menu.open;
                last_render_ring_serial = if state.ring_menu.open { ring_serial } else { 0 };
                last_render_region_active = state.region_screenshot_active;
                presented_frame = true;
            }

            if state.screenshot_requested {
                // Full-screen captures read from the origin; region captures
                // use the clamped selection rectangle. (Previously the
                // full-screen path passed the stale selection start as the
                // read offset, reading out of bounds.)
                let (cap_x, cap_y, cap_w, cap_h) = match state.region_rect(win_size) {
                    Some(rect) if state.region_screenshot_active => rect,
                    _ => (0, 0, win_size.w, win_size.h),
                };

                if let Some(tex_id) = offscreen_tex.as_ref().map(|(_, t)| t.tex_id()) {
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

            if let Some(ref mut rec) = recorder {
                if !rec.paused && offscreen_rendered {
                    let now = Instant::now();
                    let slots = rec.due_capture_slots(now);
                    if slots > 0 {
                        if let Some((src_size, tex)) = offscreen_tex.as_ref() {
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
            // Only advance frame callbacks of surfaces that were actually
            // presented (and visible). Sending them on skipped iterations or
            // to hidden windows makes games/apps render ahead of the display
            // at full CPU/GPU load and causes input lag.
            for win in &state.windows {
                if !win.closing
                    && (win.is_fullscreen || !fullscreen_cover)
                    && win.is_visible(vp, state.cam_dist, elapsed_secs)
                {
                    smithay::desktop::utils::send_frames_surface_tree(
                        win.surface.wl_surface(),
                        &state.output,
                        elapsed,
                        Some(Duration::ZERO),
                        |_, _| Some(state.output.clone()),
                    );
                }
            }
            for layer in &state.layers {
                smithay::desktop::utils::send_frames_surface_tree(
                    layer.surface.wl_surface(),
                    &state.output,
                    elapsed,
                    Some(Duration::ZERO),
                    |_, _| Some(state.output.clone()),
                );
            }
            for popup in &state.popups {
                if popup.visible {
                    smithay::desktop::utils::send_frames_surface_tree(
                        popup.surface.wl_surface(),
                        &state.output,
                        elapsed,
                        Some(Duration::ZERO),
                        |_, _| Some(state.output.clone()),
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
            && (loop_idle || state.backend.waiting_for_vblank())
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