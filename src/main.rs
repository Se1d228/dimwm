mod config;
mod render;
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

use crate::{
    config::Config,
    render::{
        read_fbo_rgba, render_3d_offscreen, save_screenshot_and_copy, Gl3dPipeline, HudState,
        ScreenRecorder,
    },
    scene::resolve_window_collisions,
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
    let mut last_frame = Instant::now();

    while state.running {
        if SIGUSR1_SCREENSHOT.swap(false, Ordering::SeqCst) {
            state.screenshot_requested = true;
        }
        if SIGUSR2_RECORD.swap(false, Ordering::SeqCst) {
            state.record_toggle_requested = true;
        }

        if state.shader_dirty {
            state.shader_dirty = false;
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

        let win_size = state.backend.size();
        let vp = state.view_proj();
        let bg = state.config.bg_color;
        let elapsed_secs = state.start_time.elapsed().as_secs_f32();
        let is_tty = state.backend.is_tty();

        if win_size.w > 0 && win_size.h > 0 {
            if state.record_toggle_requested {
                state.record_toggle_requested = false;
                if let Some(mut rec) = recorder.take() {
                    let filename = rec.stop();
                    saved_toast = Some((filename, Instant::now()));
                } else {
                    let capture_fps = state.effective_fps().min(60);
                    match ScreenRecorder::start(win_size.w, win_size.h, capture_fps) {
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

            let hud_state = if let Some(ref rec) = recorder {
                let (pause_key, stop_key) = state.config.recording_bind_labels();
                Some(HudState::Recording {
                    paused: rec.paused,
                    secs: rec.elapsed().as_secs(),
                    pause_key,
                    stop_key,
                })
            } else {
                saved_toast
                    .as_ref()
                    .map(|(filename, _)| HudState::Saved {
                        filename: filename.clone(),
                    })
            };

            let buf_size: Size<i32, BufferCoord> = (win_size.w, win_size.h).into();
            let dst_rect = Rectangle::from_size(win_size);
            let src_rect = Rectangle::from_size(buf_size).to_f64();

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
                        bg,
                        elapsed_secs,
                        state.cursor_pos,
                        false,
                        win_size,
                    )?;

                    {
                        let (renderer, mut fb) = winit_backend.bind()?;
                        let mut frame = renderer.render(&mut fb, win_size, Transform::Normal)?;
                        frame.clear(Color32F::new(bg[0], bg[1], bg[2], 1.0), &[dst_rect])?;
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
                        }
                        let _ = frame.finish()?;
                        if let Some(ref hud) = hud_state {
                            pipeline.render_hud(renderer, hud, win_size, false);
                        }
                    }
                    winit_backend.submit(None)?;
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
                            bg,
                            elapsed_secs,
                            state.cursor_pos,
                            true,
                            win_size,
                        )?;

                        if let Ok((mut dmabuf, _age)) = surface.next_buffer() {
                            {
                                let mut fb = renderer.bind(&mut dmabuf)?;
                                let mut frame =
                                    renderer.render(&mut fb, win_size, Transform::Normal)?;
                                frame.clear(Color32F::new(bg[0], bg[1], bg[2], 1.0), &[dst_rect])?;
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
                                }
                                let _ = frame.finish()?;
                                if let Some(ref hud) = hud_state {
                                    pipeline.render_hud(renderer, hud, win_size, true);
                                }
                            }
                            if surface.queue_buffer(None, None, ()).is_ok() {
                                *waiting_for_vblank = true;
                            }
                        }
                    }
                }
            }

            if state.screenshot_requested {
                if let Some(tex_id) = offscreen_tex.as_ref().map(|(_, t)| t.tex_id()) {
                    state.screenshot_requested = false;
                    if let Some(rgba) = read_fbo_rgba(
                        state.backend.renderer(),
                        &pipeline,
                        tex_id,
                        win_size.w,
                        win_size.h,
                        !is_tty,
                    ) {
                        save_screenshot_and_copy(
                            rgba,
                            win_size.w as u32,
                            win_size.h as u32,
                            &state.socket_name,
                        );
                    }
                }
            }

            if let Some(ref mut rec) = recorder {
                if !rec.paused && rec.last_frame_time.elapsed() >= rec.frame_interval {
                    if let Some(tex_id) = offscreen_tex.as_ref().map(|(_, t)| t.tex_id()) {
                        rec.last_frame_time = Instant::now();
                        if let Some(rgba) = read_fbo_rgba(
                            state.backend.renderer(),
                            &pipeline,
                            tex_id,
                            rec.width,
                            rec.height,
                            !is_tty,
                        ) {
                            rec.push_frame(rgba);
                        }
                    }
                }
            }
        }

        let elapsed = state.start_time.elapsed();
        for win in &state.windows {
            if !win.closing {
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
            smithay::desktop::utils::send_frames_surface_tree(
                popup.surface.wl_surface(),
                &state.output,
                elapsed,
                Some(Duration::ZERO),
                |_, _| Some(state.output.clone()),
            );
        }

        let target_fps = state.effective_fps();
        let frame_budget = Duration::from_micros(1_000_000 / target_fps as u64);
        event_loop.dispatch(Some(frame_budget), &mut state)?;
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