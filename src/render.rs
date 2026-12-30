use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::{Command, Stdio},
    sync::mpsc::{self, SyncSender},
    thread::{self, JoinHandle},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use glam::{Mat4, Quat, Vec2, Vec3, Vec4};
use glow::HasContext;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{
            element::{
                surface::{render_elements_from_surface_tree, WaylandSurfaceRenderElement},
                Element, Kind,
            },
            gles::GlesTexture,
            glow::GlowRenderer,
            utils::draw_render_elements,
            Bind, Color32F, Frame, Offscreen, Renderer,
        },
    },
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Buffer as BufferCoord, IsAlive, Logical, Physical, Point, Rectangle, Size, Transform},
};

use crate::config::AudioServer;
use crate::ring::{
    self, PanelView, RadialView, PANEL_TEXTURE_H, PANEL_TEXTURE_W, RADIAL_CANVAS,
};
use crate::scene::{
    camera_eye, compute_popup_model, Layer3D, Popup3D, Window3D, QUAD_HALF_H, QUAD_HALF_W,
};

const HUD_W: i32 = 416;
const HUD_H: i32 = 72;

static LAST_OUTPUT_STAMP: AtomicU64 = AtomicU64::new(0);

fn next_output_stamp() -> u64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut prev = LAST_OUTPUT_STAMP.load(Ordering::Relaxed);
    loop {
        let next = now.max(prev.saturating_add(1));
        match LAST_OUTPUT_STAMP.compare_exchange_weak(
            prev,
            next,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(actual) => prev = actual,
        }
    }
}

pub(crate) struct ScreenRecorder {
    tx: Option<SyncSender<Vec<u8>>>,
    worker: Option<JoinHandle<()>>,
    done_rx: Option<mpsc::Receiver<()>>,
    pub width: i32,
    pub height: i32,
    pub filename: String,
    pub paused: bool,
    recorded_duration: Duration,
    last_tick: Instant,
    pub frame_interval: Duration,
    next_frame_time: Instant,
    video_pid: Option<u32>,
    audio_pid: Option<u32>,
    audio_child: Option<std::process::Child>,
    audio_path: Option<PathBuf>,
    video_path: PathBuf,
    final_path: PathBuf,
    mux_audio: bool,
    max_size_mb: u32,
    stopped: bool,
    frames_sent: u64,
    owed_slots: u32,
}

impl ScreenRecorder {
    pub fn start(
        w: i32,
        h: i32,
        fps: u32,
        record_audio: bool,
        audio_server: AudioServer,
        max_size_mb: u32,
    ) -> Result<Self, String> {
        let even_w = w & !1;
        let even_h = h & !1;
        if even_w <= 0 || even_h <= 0 {
            return Err("invalid output resolution".into());
        }
        let capture_fps = fps.clamp(1, 60);
        let frame_interval = Duration::from_secs_f64(1.0 / capture_fps as f64);

        let vid_dir = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(|home| PathBuf::from(home).join("Videos"))
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let _ = fs::create_dir_all(&vid_dir);

        let ts = next_output_stamp();
        let filename = format!("dimwm_{ts}.mp4");
        let final_path = vid_dir.join(&filename);

        let audio_device = if record_audio {
            default_sink_monitor(audio_server)
        } else {
            None
        };
        if record_audio && audio_device.is_none() {
            eprintln!(
                "[dimwm] recording audio requested, but no default sink monitor found for {}",
                audio_server.as_str()
            );
        }
        let want_audio = audio_device.is_some();
        let audio_path = want_audio.then(|| vid_dir.join(format!(".dimwm_{ts}.pcm")));
        // Keep the video in a hidden temp file while audio capture is planned;
        // if parec fails to start, finalize simply renames it to the final path.
        let video_path = if want_audio {
            vid_dir.join(format!(".dimwm_{ts}.video.mp4"))
        } else {
            final_path.clone()
        };
        let size_arg = format!("{even_w}x{even_h}");
        let fps_arg = capture_fps.to_string();
        let mut child = spawn_recorder_ffmpeg(&size_arg, &fps_arg, &video_path)?;

        thread::sleep(Duration::from_millis(40));
        if let Ok(Some(status)) = child.try_wait() {
            let err_log = fs::read_to_string("/tmp/dimwm_ffmpeg.log").unwrap_or_default();
            return Err(format!("ffmpeg exited on startup ({status}):\n{err_log}"));
        }
        let video_pid = Some(child.id());

        // Start audio capture only after the video ffmpeg has come up, so the
        // average starts nearly simultaneously with the first captured frame.
        let mut audio_child: Option<std::process::Child> = None;
        let mut audio_pid: Option<u32> = None;
        let mut mux_audio = false;
        if want_audio {
            if let (Some(device), Some(ap)) = (audio_device.as_deref(), audio_path.as_ref()) {
                match spawn_audio_capture(audio_server, device, ap) {
                    Ok(achild) => {
                        audio_pid = Some(achild.id());
                        audio_child = Some(achild);
                        mux_audio = true;
                    }
                    Err(e) => {
                        eprintln!("[dimwm] failed to start audio capture: {e}");
                        let _ = fs::remove_file(ap);
                    }
                }
            }
        }
        if mux_audio {
            println!("[dimwm] recording with audio from default sink monitor");
        }

        let mut stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(mut ac) = audio_child {
                    let _ = ac.kill();
                    let _ = ac.wait();
                }
                if let Some(ap) = &audio_path {
                    let _ = fs::remove_file(ap);
                }
                return Err("failed to open ffmpeg stdin".to_string());
            }
        };

        // Bounded queue of full frames: a few queued + 1 in the writer thread
        // caps recording RAM while absorbing short encoder bursts.
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(3);
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let worker = thread::spawn(move || {
            while let Ok(frame) = rx.recv() {
                if stdin.write_all(&frame).is_err() {
                    break;
                }
            }
            drop(stdin);
            match child.wait() {
                Ok(st) if st.success() => {}
                Ok(st) => {
                    eprintln!(
                        "[dimwm] ffmpeg video recording exited with error ({st}), see /tmp/dimwm_ffmpeg.log"
                    );
                }
                Err(e) => {
                    eprintln!("[dimwm] failed waiting for ffmpeg: {e}");
                }
            }
            let _ = done_tx.send(());
        });

        println!("[dimwm] screen recording started -> {}", final_path.display());
        let now = Instant::now();

        Ok(Self {
            tx: Some(tx),
            worker: Some(worker),
            done_rx: Some(done_rx),
            width: even_w,
            height: even_h,
            filename,
            paused: false,
            recorded_duration: Duration::ZERO,
            last_tick: now,
            frame_interval,
            // Capture the first frame at the next rendered frame immediately.
            next_frame_time: now,
            video_pid,
            audio_pid,
            audio_child,
            audio_path,
            video_path,
            final_path,
            mux_audio,
            max_size_mb,
            stopped: false,
            frames_sent: 0,
            owed_slots: 0,
        })
    }

    pub fn elapsed(&self) -> Duration {
        if self.paused {
            self.recorded_duration
        } else {
            self.recorded_duration + self.last_tick.elapsed()
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.paused {
            let now = Instant::now();
            self.last_tick = now;
            self.paused = false;
            self.next_frame_time = now + self.frame_interval;
            signal_pid(self.video_pid, libc::SIGCONT);
            signal_pid(self.audio_pid, libc::SIGCONT);
            println!("[dimwm] recording resumed");
        } else {
            self.recorded_duration += self.last_tick.elapsed();
            self.paused = true;
            // Freeze video and audio capture so they stay in sync.
            signal_pid(self.video_pid, libc::SIGSTOP);
            signal_pid(self.audio_pid, libc::SIGSTOP);
            println!("[dimwm] recording paused");
        }
    }

    /// How many fixed-fps frame slots have become due by `now`.
    /// Uses a real deadline (not "time since last frame") so a 30 fps
    /// recording on a 60 Hz output captures every second vblank instead of
    /// occasionally skipping to every third vblank.
    pub fn due_capture_slots(&self, now: Instant) -> u32 {
        if self.paused {
            return 0;
        }
        let tolerance = Duration::from_millis(4);
        if now + tolerance < self.next_frame_time {
            return 0;
        }
        let mut slots = 0_u32;
        let mut deadline = self.next_frame_time;
        while now + tolerance >= deadline && slots < 6 {
            slots += 1;
            deadline += self.frame_interval;
        }
        // After a long stall don't try to replay minutes of duplicated
        // frames; resync the deadline (audio is paused/stopped together or
        // the stall is extreme).
        if now + tolerance > deadline + Duration::from_millis(200) {
            slots = slots.max(1);
        }
        slots
    }

    pub fn commit_capture_slots(&mut self, now: Instant, slots: u32) {
        self.next_frame_time += self.frame_interval * slots;
        if now > self.next_frame_time + Duration::from_millis(200) {
            self.next_frame_time = now + self.frame_interval;
        }
    }

    /// Push a captured frame, duplicating it for any missed fps slots so the
    /// video track's duration stays equal to real wall-clock time (prevents
    /// recordings from playing back accelerated when a frame was missed).
    pub fn push_captured(&mut self, rgba: Vec<u8>, slots: u32) {
        if self.paused {
            return;
        }
        let slots = slots.max(1) + self.owed_slots;
        self.owed_slots = 0;
        let mut frame = Some(rgba);
        for i in 0..slots {
            let data = if i + 1 == slots {
                match frame.take() {
                    Some(f) => f,
                    None => break,
                }
            } else {
                match frame.as_ref() {
                    Some(f) => f.clone(),
                    None => break,
                }
            };
            if let Some(ref tx) = self.tx {
                if tx.try_send(data).is_ok() {
                    self.frames_sent += 1;
                } else {
                    // Encoder is momentarily full: remember skipped slots
                    // and replay them as duplicates on the next capture so
                    // the video timeline stays in real time.
                    self.owed_slots += slots - i;
                    break;
                }
            } else {
                break;
            }
        }
    }

    pub fn stop(&mut self) -> String {
        if self.stopped {
            return self.filename.clone();
        }
        self.stopped = true;
        if !self.paused {
            self.recorded_duration += self.last_tick.elapsed();
            self.paused = true;
        }
        signal_pid(self.video_pid, libc::SIGCONT);
        signal_pid(self.audio_pid, libc::SIGCONT);
        let _ = self.tx.take();

        let worker = self.worker.take();
        let done_rx = self.done_rx.take();
        let video_pid = self.video_pid.take();
        let audio_pid = self.audio_pid.take();
        let audio_child = self.audio_child.take();
        let audio_path = self.audio_path.take();
        let video_path = self.video_path.clone();
        let final_path = self.final_path.clone();
        let mux_audio = self.mux_audio;
        let max_size_mb = self.max_size_mb;
        let frames_sent = self.frames_sent;
        let capture_fps = 1.0 / self.frame_interval.as_secs_f64().max(1e-6);

        // Finalization (waiting for ffmpeg, stopping parec, muxing audio) runs
        // off the compositor thread so stopping a long recording never freezes
        // the desktop even if ffmpeg is slow or stuck.
        thread::spawn(move || {
            finalize_recording(
                worker,
                done_rx,
                video_pid,
                audio_child,
                audio_pid,
                audio_path,
                video_path,
                final_path,
                mux_audio,
                max_size_mb,
                frames_sent,
                capture_fps,
            );
        });

        self.filename.clone()
    }
}

impl Drop for ScreenRecorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn signal_pid(pid: Option<u32>, sig: i32) {
    if let Some(pid) = pid {
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
}

fn command_output_timeout(cmd: &str, args: &[&str], timeout: Duration) -> Option<String> {
    use std::io::Read;
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

fn default_sink_monitor(server: AudioServer) -> Option<String> {
    match server {
        AudioServer::PulseAudio => {
            let out = command_output_timeout(
                "pactl",
                &["get-default-sink"],
                Duration::from_millis(900),
            )?;
            let sink = out.trim().to_string();
            if sink.is_empty() {
                None
            } else {
                Some(format!("{sink}.monitor"))
            }
        }
        AudioServer::PipeWire => {
            // wpctl inspect gives the native PipeWire node.name of the
            // default sink. Native pw-record cannot address the pulse-style
            // "<node.name>.monitor" pseudo-source; instead it captures from
            // the sink itself with the stream.capture.sink property set.
            let out = command_output_timeout(
                "wpctl",
                &["inspect", "@DEFAULT_AUDIO_SINK@"],
                Duration::from_millis(900),
            )?;
            for line in out.lines() {
                if let Some((key, val)) = line.split_once('=') {
                    let key = key.trim().trim_start_matches('*').trim();
                    if key == "node.name" {
                        let name = val.trim().trim_matches('"');
                        if !name.is_empty() {
                            return Some(name.to_string());
                        }
                    }
                }
            }
            None
        }
    }
}

fn spawn_audio_capture(
    server: AudioServer,
    device: &str,
    path: &std::path::Path,
) -> Result<std::process::Child, String> {
    let file = fs::File::create(path).map_err(|e| format!("failed to create audio file: {e}"))?;
    match server {
        AudioServer::PulseAudio => Command::new("parec")
            .args([
                "--raw",
                "--format=s16le",
                "--rate=48000",
                "--channels=2",
                "--latency-msec=50",
                "-d",
                device,
            ])
            .stdout(Stdio::from(file))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn parec: {e}")),
        AudioServer::PipeWire => Command::new("pw-record")
            .args([
                "--raw",
                "--format=s16",
                "--rate=48000",
                "--channels=2",
                "--latency=50ms",
                // Capture the sink's monitor ports rather than its playback
                // inputs (without this pw-record silently falls back to the
                // default source/microphone).
                "-P",
                "{ stream.capture.sink=true }",
                "--target",
                device,
                "-",
            ])
            .stdout(Stdio::from(file))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn pw-record: {e}")),
    }
}

fn spawn_recorder_ffmpeg(
    size_arg: &str,
    fps_arg: &str,
    path: &PathBuf,
) -> Result<std::process::Child, String> {
    let stderr_cfg = fs::File::create("/tmp/dimwm_ffmpeg.log")
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "-s:v",
            size_arg,
            "-r",
            fps_arg,
            "-i",
            "-",
            "-c:v",
            "libx264",
            // Compact screen-recording defaults: fast enough to keep up live
            // while staying small enough for Discord demos.
            "-preset",
            "superfast",
            "-crf",
            "28",
            "-maxrate",
            "1200k",
            "-bufsize",
            "2400k",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(stderr_cfg)
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg: {e}"))
}

#[allow(clippy::too_many_arguments)]
fn finalize_recording(
    worker: Option<JoinHandle<()>>,
    done_rx: Option<mpsc::Receiver<()>>,
    video_pid: Option<u32>,
    mut audio_child: Option<std::process::Child>,
    audio_pid: Option<u32>,
    audio_path: Option<PathBuf>,
    video_path: PathBuf,
    final_path: PathBuf,
    mux_audio: bool,
    max_size_mb: u32,
    frames_sent: u64,
    capture_fps: f64,
) {
    let mut finished = false;
    if let Some(ref rx) = done_rx {
        if rx.recv_timeout(Duration::from_secs(3)).is_ok() {
            finished = true;
        }
        if !finished {
            signal_pid(video_pid, libc::SIGINT);
            finished = rx.recv_timeout(Duration::from_secs(3)).is_ok();
        }
        if !finished {
            signal_pid(video_pid, libc::SIGKILL);
            let _ = rx.recv_timeout(Duration::from_secs(1));
        }
    }
    if let Some(handle) = worker {
        let _ = handle.join();
    }

    if let Some(ref mut child) = audio_child {
        let pid = audio_pid.unwrap_or_else(|| child.id());
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
            libc::kill(pid as i32, libc::SIGTERM);
        }
        let mut exited = false;
        for _ in 0..100 {
            if let Ok(Some(_)) = child.try_wait() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        if !exited {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    let audio_bytes = audio_path
        .as_ref()
        .and_then(|p| fs::metadata(p).ok())
        .map(|m| m.len())
        .unwrap_or(0);
    let audio_ok = mux_audio && audio_bytes > 2048;
    let mut ready = false;

    if audio_ok {
        if let Some(ref ap) = audio_path {
            let stderr_cfg = fs::File::create("/tmp/dimwm_ffmpeg_mux.log")
                .map(Stdio::from)
                .unwrap_or_else(|_| Stdio::null());
            let video_duration = frames_sent as f64 / capture_fps.max(1.0);
            let audio_duration = audio_bytes as f64 / (48000.0 * 2.0 * 2.0);
            let trim_audio = audio_duration > video_duration + 0.05;
            let mut cmd = Command::new("ffmpeg");
            cmd.args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
            ])
            .arg(&video_path)
            .args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i"])
            .arg(ap)
            .args([
                "-c:v",
                "copy",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-movflags",
                "+faststart",
            ]);
            if trim_audio {
                cmd.arg("-shortest");
            }
            let status = cmd
                .arg(&final_path)
                .stdout(Stdio::null())
                .stderr(stderr_cfg)
                .status();
            match status {
                Ok(st) if st.success() => ready = true,
                Ok(st) => eprintln!(
                    "[dimwm] audio mux failed ({st}), keeping video-only recording"
                ),
                Err(e) => eprintln!("[dimwm] failed to run mux ffmpeg: {e}"),
            }
        }
    }

    if !ready && video_path != final_path {
        if fs::rename(&video_path, &final_path).is_ok() {
            ready = true;
        } else {
            eprintln!(
                "[dimwm] failed to finalize recording at {}",
                final_path.display()
            );
        }
    } else if video_path == final_path {
        ready = final_path.is_file();
    }

    if ready && max_size_mb > 0 {
        let limit = max_size_mb as u64 * 1024 * 1024;
        let current_size = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
        if current_size > limit {
            let duration = frames_sent as f64 / capture_fps.max(1.0);
            if shrink_recording_to_size(&final_path, duration, limit) {
                println!(
                    "[dimwm] recording re-encoded to fit {} MB limit",
                    max_size_mb
                );
            } else {
                eprintln!(
                    "[dimwm] could not shrink recording below {} MB; keeping larger file",
                    max_size_mb
                );
            }
        }
    }

    if video_path != final_path {
        let _ = fs::remove_file(&video_path);
    }
    if let Some(ap) = audio_path {
        let _ = fs::remove_file(ap);
    }

    if ready {
        println!("[dimwm] recording saved: {}", final_path.display());
    }
}

/// Re-encode an already finalized recording so it fits under `max_bytes`.
/// Uses a single-pass ABR encode with a 10% size margin and retries with a
/// lower video bitrate if the encoder overshoots. Runs only in the finalize
/// worker after stopping, never on the compositor thread.
fn shrink_recording_to_size(path: &std::path::Path, duration: f64, max_bytes: u64) -> bool {
    if duration <= 0.1 || max_bytes == 0 {
        return false;
    }
    let Some(file_name) = path.file_name() else {
        return false;
    };
    let tmp = path.with_file_name(format!(
        ".{}.fit.mp4",
        file_name.to_string_lossy()
    ));
    let audio_bps = 96_000.0;
    let total_bps = (max_bytes as f64 * 8.0 * 0.90 / duration).max(80_000.0);
    let mut video_kbps = ((total_bps - audio_bps) / 1000.0).max(32.0).round();
    for _ in 0..3 {
        let maxrate = (video_kbps * 1.15).ceil().max(video_kbps) as u32;
        let bufsize = maxrate.saturating_mul(2);
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
            ])
            .arg(path)
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-b:v",
                &format!("{video_kbps}k"),
                "-maxrate",
                &format!("{maxrate}k"),
                "-bufsize",
                &format!("{bufsize}k"),
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "96k",
                "-movflags",
                "+faststart",
            ])
            .arg(&tmp)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|s| s.success()) {
            let fits = fs::metadata(&tmp)
                .map(|m| m.len() <= max_bytes)
                .unwrap_or(false);
            if fits && fs::rename(&tmp, path).is_ok() {
                return true;
            }
        }
        let _ = fs::remove_file(&tmp);
        video_kbps = (video_kbps * 0.78).max(24.0).round();
    }
    let _ = fs::remove_file(&tmp);
    false
}

pub(crate) fn glyph_8x8(ch: char) -> [u8; 8] {
    match ch {
        '0' => [0x3C, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x3C, 0x00],
        '1' => [0x18, 0x38, 0x18, 0x18, 0x18, 0x18, 0x7E, 0x00],
        '2' => [0x3C, 0x66, 0x06, 0x0C, 0x30, 0x60, 0x7E, 0x00],
        '3' => [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00],
        '4' => [0x0C, 0x1C, 0x3C, 0x6C, 0x7E, 0x0C, 0x0C, 0x00],
        '5' => [0x7E, 0x60, 0x7C, 0x06, 0x06, 0x66, 0x3C, 0x00],
        '6' => [0x1C, 0x30, 0x60, 0x7C, 0x66, 0x66, 0x3C, 0x00],
        '7' => [0x7E, 0x66, 0x0C, 0x18, 0x18, 0x18, 0x18, 0x00],
        '8' => [0x3C, 0x66, 0x66, 0x3C, 0x66, 0x66, 0x3C, 0x00],
        '9' => [0x3C, 0x66, 0x66, 0x3E, 0x06, 0x0C, 0x38, 0x00],

        'A' | 'А' => [0x18, 0x3C, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x00],
        'B' | 'В' => [0x7C, 0x66, 0x66, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        'C' | 'С' => [0x3C, 0x66, 0x60, 0x60, 0x60, 0x66, 0x3C, 0x00],
        'D' => [0x78, 0x6C, 0x66, 0x66, 0x66, 0x6C, 0x78, 0x00],
        'E' | 'Е' | 'Ё' => [0x7E, 0x60, 0x60, 0x78, 0x60, 0x60, 0x7E, 0x00],
        'F' => [0x7E, 0x60, 0x60, 0x78, 0x60, 0x60, 0x60, 0x00],
        'G' => [0x3C, 0x66, 0x60, 0x6E, 0x66, 0x66, 0x3E, 0x00],
        'H' | 'Н' => [0x66, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x66, 0x00],
        'I' => [0x3C, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'J' => [0x1E, 0x0C, 0x0C, 0x0C, 0x6C, 0x6C, 0x38, 0x00],
        'K' | 'К' => [0x66, 0x6C, 0x78, 0x70, 0x78, 0x6C, 0x66, 0x00],
        'L' => [0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x7E, 0x00],
        'M' | 'М' => [0x63, 0x77, 0x7F, 0x6B, 0x63, 0x63, 0x63, 0x00],
        'N' => [0x66, 0x76, 0x7E, 0x7E, 0x6E, 0x66, 0x66, 0x00],
        'O' | 'О' => [0x3C, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'P' | 'Р' => [0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60, 0x60, 0x00],
        'Q' => [0x3C, 0x66, 0x66, 0x66, 0x6E, 0x3C, 0x0E, 0x00],
        'R' => [0x7C, 0x66, 0x66, 0x7C, 0x6C, 0x66, 0x66, 0x00],
        'S' => [0x3C, 0x66, 0x60, 0x3C, 0x06, 0x66, 0x3C, 0x00],
        'T' | 'Т' => [0x7E, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        'U' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'V' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        'W' => [0x63, 0x63, 0x63, 0x6B, 0x7F, 0x77, 0x63, 0x00],
        'X' | 'Х' => [0x66, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x66, 0x00],
        'Y' => [0x66, 0x66, 0x66, 0x3C, 0x18, 0x18, 0x18, 0x00],
        'Z' => [0x7E, 0x06, 0x0C, 0x18, 0x30, 0x60, 0x7E, 0x00],

        'Б' => [0x7E, 0x60, 0x60, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        'Г' => [0x7E, 0x60, 0x60, 0x60, 0x60, 0x60, 0x60, 0x00],
        'Д' => [0x1E, 0x36, 0x36, 0x36, 0x36, 0x7F, 0x63, 0x00],
        'Ж' => [0x6B, 0x6B, 0x3E, 0x1C, 0x3E, 0x6B, 0x6B, 0x00],
        'З' => [0x3C, 0x66, 0x06, 0x1C, 0x06, 0x66, 0x3C, 0x00],
        'И' | 'Й' => [0x66, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x66, 0x00],
        'Л' => [0x1E, 0x36, 0x36, 0x36, 0x36, 0x36, 0x66, 0x00],
        'П' => [0x7E, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x00],
        'У' => [0x66, 0x66, 0x66, 0x3E, 0x06, 0x66, 0x3C, 0x00],
        'Ф' => [0x18, 0x7E, 0xDB, 0xDB, 0x7E, 0x18, 0x18, 0x00],
        'Ц' => [0x66, 0x66, 0x66, 0x66, 0x66, 0x7F, 0x03, 0x00],
        'Ч' => [0x66, 0x66, 0x66, 0x3E, 0x06, 0x06, 0x06, 0x00],
        'Ш' => [0x6B, 0x6B, 0x6B, 0x6B, 0x6B, 0x6B, 0x7F, 0x00],
        'Щ' => [0x6B, 0x6B, 0x6B, 0x6B, 0x6B, 0x7F, 0x03, 0x00],
        'Ъ' => [0x70, 0x30, 0x30, 0x3C, 0x36, 0x36, 0x3C, 0x00],
        'Ы' => [0x63, 0x63, 0x63, 0x7B, 0x6F, 0x6F, 0x7B, 0x00],
        'Ь' => [0x60, 0x60, 0x60, 0x7C, 0x66, 0x66, 0x7C, 0x00],
        'Э' => [0x3C, 0x66, 0x06, 0x1E, 0x06, 0x66, 0x3C, 0x00],
        'Ю' => [0x6E, 0x7B, 0x7B, 0x7B, 0x7B, 0x7B, 0x6E, 0x00],
        'Я' => [0x3E, 0x66, 0x66, 0x3E, 0x1E, 0x36, 0x66, 0x00],

        'a' | 'а' => [0x00, 0x00, 0x3C, 0x06, 0x3E, 0x66, 0x3E, 0x00],
        'b' => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x7C, 0x00],
        'c' | 'с' => [0x00, 0x00, 0x3C, 0x66, 0x60, 0x66, 0x3C, 0x00],
        'd' => [0x06, 0x06, 0x3E, 0x66, 0x66, 0x66, 0x3E, 0x00],
        'e' | 'е' | 'ё' => [0x00, 0x00, 0x3C, 0x66, 0x7E, 0x60, 0x3C, 0x00],
        'f' => [0x1C, 0x30, 0x7C, 0x30, 0x30, 0x30, 0x30, 0x00],
        'g' => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x3C],
        'h' => [0x60, 0x60, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00],
        'i' => [0x18, 0x00, 0x38, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'j' => [0x0C, 0x00, 0x1C, 0x0C, 0x0C, 0x6C, 0x6C, 0x38],
        'k' | 'к' => [0x60, 0x60, 0x66, 0x6C, 0x78, 0x6C, 0x66, 0x00],
        'l' => [0x38, 0x18, 0x18, 0x18, 0x18, 0x18, 0x3C, 0x00],
        'm' => [0x00, 0x00, 0x76, 0x7F, 0x6B, 0x6B, 0x63, 0x00],
        'n' => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x66, 0x66, 0x00],
        'o' | 'о' => [0x00, 0x00, 0x3C, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'p' | 'р' => [0x00, 0x00, 0x7C, 0x66, 0x66, 0x7C, 0x60, 0x60],
        'q' => [0x00, 0x00, 0x3E, 0x66, 0x66, 0x3E, 0x06, 0x06],
        'r' => [0x00, 0x00, 0x6E, 0x70, 0x60, 0x60, 0x60, 0x00],
        's' => [0x00, 0x00, 0x3E, 0x60, 0x3C, 0x06, 0x7C, 0x00],
        't' => [0x30, 0x30, 0x7C, 0x30, 0x30, 0x34, 0x18, 0x00],
        'u' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x66, 0x3E, 0x00],
        'v' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3C, 0x18, 0x00],
        'w' => [0x00, 0x00, 0x63, 0x6B, 0x6B, 0x7F, 0x36, 0x00],
        'x' | 'х' => [0x00, 0x00, 0x66, 0x3C, 0x18, 0x3C, 0x66, 0x00],
        'y' | 'у' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x3E, 0x06, 0x3C],
        'z' => [0x00, 0x00, 0x7E, 0x0C, 0x18, 0x30, 0x7E, 0x00],

        'б' => [0x0E, 0x30, 0x7C, 0x66, 0x66, 0x66, 0x3C, 0x00],
        'в' => [0x00, 0x00, 0x7C, 0x66, 0x7C, 0x66, 0x7C, 0x00],
        'г' => [0x00, 0x00, 0x7E, 0x60, 0x60, 0x60, 0x60, 0x00],
        'д' => [0x00, 0x00, 0x1E, 0x36, 0x36, 0x7F, 0x63, 0x00],
        'ж' => [0x00, 0x00, 0x6B, 0x3E, 0x1C, 0x3E, 0x6B, 0x00],
        'з' => [0x00, 0x00, 0x3C, 0x06, 0x1C, 0x06, 0x3C, 0x00],
        'и' | 'й' => [0x00, 0x00, 0x66, 0x6E, 0x76, 0x66, 0x66, 0x00],
        'л' => [0x00, 0x00, 0x1E, 0x36, 0x36, 0x36, 0x66, 0x00],
        'м' => [0x00, 0x00, 0x63, 0x77, 0x6B, 0x63, 0x63, 0x00],
        'н' => [0x00, 0x00, 0x66, 0x66, 0x7E, 0x66, 0x66, 0x00],
        'п' => [0x00, 0x00, 0x7E, 0x66, 0x66, 0x66, 0x66, 0x00],
        'т' => [0x00, 0x00, 0x7E, 0x18, 0x18, 0x18, 0x18, 0x00],
        'ф' => [0x18, 0x18, 0x7E, 0xDB, 0x7E, 0x18, 0x18, 0x00],
        'ц' => [0x00, 0x00, 0x66, 0x66, 0x66, 0x7F, 0x03, 0x00],
        'ч' => [0x00, 0x00, 0x66, 0x66, 0x3E, 0x06, 0x06, 0x00],
        'ш' => [0x00, 0x00, 0x6B, 0x6B, 0x6B, 0x6B, 0x7F, 0x00],
        'щ' => [0x00, 0x00, 0x6B, 0x6B, 0x6B, 0x7F, 0x03, 0x00],
        'ъ' => [0x00, 0x00, 0x70, 0x30, 0x3C, 0x36, 0x3C, 0x00],
        'ы' => [0x00, 0x00, 0x63, 0x63, 0x7B, 0x6F, 0x7B, 0x00],
        'ь' => [0x00, 0x00, 0x60, 0x60, 0x7C, 0x66, 0x7C, 0x00],
        'э' => [0x00, 0x00, 0x3C, 0x06, 0x1E, 0x06, 0x3C, 0x00],
        'ю' => [0x00, 0x00, 0x6E, 0x7B, 0x7B, 0x7B, 0x6E, 0x00],
        'я' => [0x00, 0x00, 0x3E, 0x66, 0x3E, 0x1E, 0x66, 0x00],

        ':' => [0x00, 0x18, 0x18, 0x00, 0x18, 0x18, 0x00, 0x00],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x00],
        ',' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x18, 0x18, 0x30],
        '-' => [0x00, 0x00, 0x00, 0x7E, 0x00, 0x00, 0x00, 0x00],
        '+' => [0x00, 0x18, 0x18, 0x7E, 0x18, 0x18, 0x00, 0x00],
        '/' => [0x06, 0x0C, 0x18, 0x30, 0x60, 0x40, 0x00, 0x00],
        '_' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7E, 0x00],
        '[' => [0x3C, 0x30, 0x30, 0x30, 0x30, 0x30, 0x3C, 0x00],
        ']' => [0x3C, 0x0C, 0x0C, 0x0C, 0x0C, 0x0C, 0x3C, 0x00],
        '|' => [0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x18, 0x00],
        '~' => [0x00, 0x32, 0x4C, 0x00, 0x00, 0x00, 0x00, 0x00],
        '<' => [0x10, 0x30, 0x60, 0xC0, 0x60, 0x30, 0x10, 0x00],
        '>' => [0x08, 0x0C, 0x06, 0x03, 0x06, 0x0C, 0x08, 0x00],
        _ => [0x00; 8],
    }
}

fn draw_text_rgba(
    buf: &mut [u8],
    w: i32,
    h: i32,
    mut x: i32,
    y: i32,
    scale: i32,
    text: &str,
    color: [u8; 4],
) {
    let step = 8 * scale;
    for ch in text.chars() {
        if x + step > w - 10 {
            break;
        }
        let rows = glyph_8x8(ch);
        for (ry, row_bits) in rows.iter().enumerate() {
            for rx in 0..8 {
                if (row_bits & (1 << (7 - rx))) != 0 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + rx * scale + sx;
                            let py = y + (ry as i32) * scale + sy;
                            if px >= 0 && px < w && py >= 0 && py < h {
                                let idx = ((py * w + px) * 4) as usize;
                                buf[idx..idx + 4].copy_from_slice(&color);
                            }
                        }
                    }
                }
            }
        }
        x += step;
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum HudState {
    Recording {
        paused: bool,
        secs: u64,
        pause_key: String,
        stop_key: String,
    },
    Saved {
        filename: String,
    },
    Screenshot {
        filename: String,
        w: u32,
        h: u32,
    },
    Display {
        text: String,
    },
}

fn rasterize_hud_rgba(state: &HudState) -> Vec<u8> {
    let w = HUD_W;
    let h = HUD_H;
    let mut buf = vec![0u8; (w * h * 4) as usize];

    let border_col: [u8; 3] = match state {
        HudState::Recording { paused: false, .. } => [245, 169, 184],
        HudState::Recording { paused: true, .. } => [91, 206, 250],
        HudState::Saved { .. } | HudState::Screenshot { .. } | HudState::Display { .. } => {
            [158, 230, 250]
        }
    };

    let half_w = w as f32 * 0.5;
    let half_h = h as f32 * 0.5;
    let r = 14.0_f32;
    let bx = half_w - r - 1.0;
    let by = half_h - r - 1.0;

    for py in 0..h {
        for px in 0..w {
            let x = px as f32 + 0.5 - half_w;
            let y = py as f32 + 0.5 - half_h;
            let qx = x.abs() - bx;
            let qy = y.abs() - by;
            let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;

            let mask = (0.5 - dist).clamp(0.0, 1.0);
            if mask <= 0.0 {
                continue;
            }

            let is_border = dist > -2.0;
            let (rgb, base_a) = if is_border {
                (border_col, 0.92)
            } else {
                ([23, 25, 35], 0.86)
            };

            let idx = ((py * w + px) * 4) as usize;
            buf[idx] = rgb[0];
            buf[idx + 1] = rgb[1];
            buf[idx + 2] = rgb[2];
            buf[idx + 3] = (mask * base_a * 255.0) as u8;
        }
    }

    match state {
        HudState::Recording {
            paused,
            secs,
            pause_key,
            stop_key,
        } => {
            let mins = secs / 60;
            let rem_secs = secs % 60;

            if *paused {
                for py in 16..32 {
                    for px in 18..22 {
                        let idx = ((py * w + px) * 4) as usize;
                        buf[idx..idx + 4].copy_from_slice(&[91, 206, 250, 255]);
                    }
                    for px in 26..30 {
                        let idx = ((py * w + px) * 4) as usize;
                        buf[idx..idx + 4].copy_from_slice(&[91, 206, 250, 255]);
                    }
                }
                let title = format!("PAUSED {mins:02}:{rem_secs:02}");
                draw_text_rgba(&mut buf, w, h, 40, 16, 2, &title, [158, 230, 250, 255]);
                let hint = format!("[{pause_key}] resume  [{stop_key}] stop");
                draw_text_rgba(&mut buf, w, h, 16, 46, 1, &hint, [215, 222, 240, 240]);
            } else {
                let pulse = if secs % 2 == 0 { 255 } else { 150 };
                let cx = 24.0_f32;
                let cy = 24.0_f32;
                for py in 14..34 {
                    for px in 14..34 {
                        let d = (px as f32 + 0.5 - cx).hypot(py as f32 + 0.5 - cy);
                        let a = (7.5 - d).clamp(0.0, 1.0);
                        if a > 0.0 {
                            let idx = ((py * w + px) * 4) as usize;
                            buf[idx] = 255;
                            buf[idx + 1] = 92;
                            buf[idx + 2] = 124;
                            buf[idx + 3] = (a * pulse as f32) as u8;
                        }
                    }
                }
                let title = format!("REC    {mins:02}:{rem_secs:02}");
                draw_text_rgba(&mut buf, w, h, 40, 16, 2, &title, [255, 245, 250, 255]);
                let hint = format!("[{pause_key}] pause   [{stop_key}] stop");
                draw_text_rgba(&mut buf, w, h, 16, 46, 1, &hint, [225, 215, 230, 240]);
            }
        }
        HudState::Saved { filename } => {
            draw_text_rgba(&mut buf, w, h, 18, 15, 2, "SAVED", [158, 230, 250, 255]);
            let path_line = format!("~/Videos/{filename}");
            draw_text_rgba(&mut buf, w, h, 18, 46, 1, &path_line, [245, 245, 255, 240]);
        }
        HudState::Screenshot {
            filename,
            w: shot_w,
            h: shot_h,
        } => {
            draw_text_rgba(&mut buf, w, h, 18, 15, 2, "SAVED", [158, 230, 250, 255]);
            let path_line = format!("~/Pictures/{filename} {shot_w}x{shot_h}");
            draw_text_rgba(&mut buf, w, h, 18, 46, 1, &path_line, [245, 245, 255, 240]);
        }
        HudState::Display { text } => {
            draw_text_rgba(&mut buf, w, h, 18, 15, 2, "DISPLAY SWITCHED", [158, 230, 250, 255]);
            draw_text_rgba(&mut buf, w, h, 18, 46, 1, text, [245, 245, 255, 240]);
        }
    }

    buf
}

/// Fixed backing texture for the region-selection label; only the used
/// top-left sub-rectangle is sampled (see `u_uv_rect` in the quad shader).
const REGION_LABEL_W: i32 = 512;
const REGION_LABEL_H: i32 = 128;

/// Rasterizes the selection label into a fixed-size RGBA buffer and returns
/// `(buffer, used_w, used_h)`. Before a drag starts this is the hint pill;
/// while dragging it is the live `W x H` readout.
fn rasterize_region_label_rgba(
    dragging: bool,
    sel_w: i32,
    sel_h: i32,
) -> (Vec<u8>, i32, i32) {
    let (lines, used_w, used_h): (Vec<(String, i32, i32, [u8; 4])>, i32, i32) = if dragging {
        let text = format!("{sel_w} x {sel_h}");
        let tw = text.chars().count() as i32 * 8 * 2;
        (
            vec![(text, 10, 8, [245, 245, 255, 255])],
            tw + 20,
            8 * 2 + 16,
        )
    } else {
        let title = "DRAG TO SELECT".to_string();
        let hint = "ESC OR RMB CANCEL - ENTER CONFIRMS".to_string();
        let tw = title.chars().count() as i32 * 8 * 2;
        let hw = hint.chars().count() as i32 * 8;
        (
            vec![
                (title, 10, 8, [158, 230, 250, 255]),
                (hint, 10, 8 * 2 + 12, [215, 222, 240, 240]),
            ],
            tw.max(hw) + 20,
            8 * 2 + 8 + 12 + 8,
        )
    };
    let (used_w, used_h) = (used_w.min(REGION_LABEL_W), used_h.min(REGION_LABEL_H));

    let mut buf = vec![0u8; (REGION_LABEL_W * REGION_LABEL_H * 4) as usize];
    let r = 10.0_f32;
    for py in 0..used_h {
        for px in 0..used_w {
            let x = px as f32 + 0.5 - used_w as f32 * 0.5;
            let y = py as f32 + 0.5 - used_h as f32 * 0.5;
            let qx = x.abs() - (used_w as f32 * 0.5 - r - 1.0);
            let qy = y.abs() - (used_h as f32 * 0.5 - r - 1.0);
            let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
            let mask = (0.5 - dist).clamp(0.0, 1.0);
            if mask <= 0.0 {
                continue;
            }
            let (rgb, base_a) = if dist > -2.0 {
                ([158, 230, 250], 0.92)
            } else {
                ([23, 25, 35], 0.86)
            };
            let idx = ((py * REGION_LABEL_W + px) * 4) as usize;
            buf[idx] = rgb[0];
            buf[idx + 1] = rgb[1];
            buf[idx + 2] = rgb[2];
            buf[idx + 3] = (mask * base_a * 255.0) as u8;
        }
    }
    for (text, x, y, color) in &lines {
        draw_text_rgba(&mut buf, REGION_LABEL_W, REGION_LABEL_H, *x, *y, if *y == 8 { 2 } else { 1 }, text, *color);
    }
    (buf, used_w, used_h)
}

struct BgShaderProgram {
    program: glow::Program,
    uses_time: bool,
    /// Shader reads a camera-movement uniform, so its output depends on
    /// motion (not just camera position) and must bypass the cache.
    uses_cam_speed: bool,
    u_time: Option<glow::UniformLocation>,
    u_resolution: Option<glow::UniformLocation>,
    u_cam_yaw: Option<glow::UniformLocation>,
    u_cam_pitch: Option<glow::UniformLocation>,
    u_cam_dist: Option<glow::UniformLocation>,
    u_cam_pos: Option<glow::UniformLocation>,
    u_y_sign: Option<glow::UniformLocation>,
    u_cam_vel: Option<glow::UniformLocation>,
    u_cam_speed: Option<glow::UniformLocation>,
    u_move_speed: Option<glow::UniformLocation>,
    u_cam_ang_vel: Option<glow::UniformLocation>,
    u_cam_dist_vel: Option<glow::UniformLocation>,
}

/// Smoothed camera motion for this frame, exposed to background shaders.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CamMotion {
    /// Camera velocity in world units/second.
    pub vel: Vec3,
    /// Yaw/pitch rates in radians/second.
    pub ang_vel: Vec2,
    /// Zoom (`cam_dist`) rate in units/second.
    pub dist_vel: f32,
}

/// Identity of a cached background render. Camera floats are compared with a
/// small epsilon (see `matches`) so sub-pixel camera settling does not
/// invalidate the cache every frame.
struct BgCacheKey {
    w: i32,
    h: i32,
    generation: u64,
    yaw: f32,
    pitch: f32,
    dist: f32,
    pos: Vec3,
}

impl BgCacheKey {
    fn matches(&self, w: i32, h: i32, generation: u64, yaw: f32, pitch: f32, dist: f32, pos: Vec3) -> bool {
        self.w == w
            && self.h == h
            && self.generation == generation
            && (self.yaw - yaw).abs() <= 1e-5
            && (self.pitch - pitch).abs() <= 1e-5
            && (self.dist - dist).abs() <= 1e-4
            && (self.pos - pos).abs().max_element() <= 1e-4
    }
}

pub(crate) struct Gl3dPipeline {
    program: glow::Program,
    bg_shader: Option<BgShaderProgram>,
    vao: glow::VertexArray,
    bg_vao: glow::VertexArray,
    fbo: glow::Framebuffer,
    bg_fbo: glow::Framebuffer,
    bg_cache: Option<(Size<i32, BufferCoord>, GlesTexture)>,
    bg_cache_key: Option<BgCacheKey>,
    bg_generation: u64,
    /// Texture id each FBO was last attached to. At full refresh rate we
    /// re-render every frame; re-attaching identical textures each time
    /// is pure driver validation overhead, so only attach on change.
    /// New textures are always allocated while the old one is still
    /// alive, so a recycled id cannot alias a stale entry here.
    fbo_attached_tex: Option<u32>,
    bg_fbo_attached_tex: Option<u32>,
    hud_tex: glow::Texture,
    hud_cached: Option<HudState>,
    panel_tex: glow::Texture,
    panel_cached_serial: Option<u64>,
    panel_uploaded_size: (i32, i32),
    ring_tex: glow::Texture,
    ring_cached_serial: Option<u64>,
    ring_uploaded_used: i32,
    region_tex: glow::Texture,
    /// `(sel_w, sel_h, dragging, label_w, label_h)` last uploaded to `region_tex`.
    region_cached: Option<(i32, i32, bool, i32, i32)>,
    capture_fbo: glow::Framebuffer,
    capture_tex: glow::Texture,
    capture_tex_size: Option<(i32, i32)>,
    u_mvp: Option<glow::UniformLocation>,
    u_flip_v: Option<glow::UniformLocation>,
    u_tex: Option<glow::UniformLocation>,
    u_mode: Option<glow::UniformLocation>,
    u_alpha: Option<glow::UniformLocation>,
    u_focus: Option<glow::UniformLocation>,
    u_hover: Option<glow::UniformLocation>,
    u_time: Option<glow::UniformLocation>,
    u_aspect: Option<glow::UniformLocation>,
    u_color: Option<glow::UniformLocation>,
    u_uv_rect: Option<glow::UniformLocation>,
}

impl Gl3dPipeline {
    unsafe fn compile_bg_shader(gl: &glow::Context, fs_src: &str) -> Option<BgShaderProgram> {
        let vs_src = r#"#version 300 es
        layout(location = 0) in vec2 a_pos;
        uniform float u_cam_yaw;
        uniform float u_cam_pitch;
        uniform vec2 u_resolution;
        uniform float u_y_sign;
        out vec2 v_uv;
        out vec3 v_ray_dir;

        void main() {
            v_uv = a_pos * 0.5 + 0.5;
            float aspect = max(u_resolution.x, 1.0) / max(u_resolution.y, 1.0);
            float tan_half_fov = tan(radians(45.0) * 0.5);

            // Keep the ray direction unnormalized: it is linear in a_pos, so
            // GPU interpolation across the oversized fullscreen triangle is
            // exact. Normalizing per vertex here warped the ray field and
            // shifted the shader's vanishing point off-center. Fragment
            // shaders normalize v_ray_dir per pixel.
            vec3 local_dir = vec3(
                a_pos.x * aspect * tan_half_fov,
                (-u_y_sign * a_pos.y) * tan_half_fov,
                -1.0
            );

            float cp = cos(u_cam_pitch);
            float sp = sin(u_cam_pitch);
            vec3 pitched = vec3(
                local_dir.x,
                local_dir.y * cp - local_dir.z * sp,
                local_dir.y * sp + local_dir.z * cp
            );

            float cy = cos(-u_cam_yaw);
            float sy = sin(-u_cam_yaw);
            v_ray_dir = vec3(
                pitched.x * cy + pitched.z * sy,
                pitched.y,
                -pitched.x * sy + pitched.z * cy
            );

            gl_Position = vec4(a_pos, 0.0, 1.0);
        }"#;

        let vs = gl.create_shader(glow::VERTEX_SHADER).ok()?;
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        if !gl.get_shader_compile_status(vs) {
            eprintln!("[dimwm] bg vertex shader error: {}", gl.get_shader_info_log(vs));
            gl.delete_shader(vs);
            return None;
        }

        let fs = gl.create_shader(glow::FRAGMENT_SHADER).ok()?;
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        if !gl.get_shader_compile_status(fs) {
            eprintln!("[dimwm] bg fragment shader error: {}", gl.get_shader_info_log(fs));
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            return None;
        }

        let program = gl.create_program().ok()?;
        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        gl.delete_shader(vs);
        gl.delete_shader(fs);

        if !gl.get_program_link_status(program) {
            eprintln!("[dimwm] bg shader link error: {}", gl.get_program_info_log(program));
            gl.delete_program(program);
            return None;
        }

        Some(BgShaderProgram {
            program,
            // A shader that reads u_time changes every frame and can never
            // be served from the background cache.
            uses_time: fs_src.contains("u_time"),
            uses_cam_speed: [
                "u_cam_vel",
                "u_cam_speed",
                "u_move_speed",
                "u_cam_ang_vel",
                "u_cam_dist_vel",
            ]
            .iter()
            .any(|name| fs_src.contains(name)),
            u_time: gl.get_uniform_location(program, "u_time"),
            u_resolution: gl.get_uniform_location(program, "u_resolution"),
            u_cam_yaw: gl.get_uniform_location(program, "u_cam_yaw"),
            u_cam_pitch: gl.get_uniform_location(program, "u_cam_pitch"),
            u_cam_dist: gl.get_uniform_location(program, "u_cam_dist"),
            u_cam_pos: gl.get_uniform_location(program, "u_cam_pos"),
            u_y_sign: gl.get_uniform_location(program, "u_y_sign"),
            u_cam_vel: gl.get_uniform_location(program, "u_cam_vel"),
            u_cam_speed: gl.get_uniform_location(program, "u_cam_speed"),
            u_move_speed: gl.get_uniform_location(program, "u_move_speed"),
            u_cam_ang_vel: gl.get_uniform_location(program, "u_cam_ang_vel"),
            u_cam_dist_vel: gl.get_uniform_location(program, "u_cam_dist_vel"),
        })
    }

    pub unsafe fn reload_bg_shader(&mut self, gl: &glow::Context, src: Option<&str>) {
        match src {
            Some(code) => {
                if let Some(new_shader) = Self::compile_bg_shader(gl, code) {
                    if let Some(old) = self.bg_shader.replace(new_shader) {
                        gl.delete_program(old.program);
                    }
                    self.bg_generation = self.bg_generation.wrapping_add(1);
                } else {
                    eprintln!("[dimwm] keeping previous background shader after compile error");
                }
            }
            None => {
                if let Some(old) = self.bg_shader.take() {
                    gl.delete_program(old.program);
                    self.bg_generation = self.bg_generation.wrapping_add(1);
                    // Free the cached background texture; keeping a
                    // quarter/full-res texture alive with no shader is
                    // pure VRAM waste.
                    self.bg_cache = None;
                    self.bg_cache_key = None;
                }
            }
        }
    }

    /// Whether the current background shader animates with time (and thus
    /// the frame can never be fully static while it is visible).
    pub fn bg_uses_time(&self) -> bool {
        self.bg_shader.as_ref().is_some_and(|bg| bg.uses_time)
    }

    pub unsafe fn new(gl: &glow::Context, bg_src: Option<&str>) -> Self {
        let vs_src = r#"#version 300 es
        layout(location = 0) in vec3 a_pos;
        layout(location = 1) in vec2 a_uv;
        uniform mat4 u_mvp;
        uniform float u_flip_v;
        out vec2 v_uv;
        out vec2 v_raw_uv;
        void main() {
            v_raw_uv = a_uv;
            v_uv = vec2(a_uv.x, mix(a_uv.y, 1.0 - a_uv.y, u_flip_v));
            gl_Position = u_mvp * vec4(a_pos, 1.0);
        }"#;

        let fs_src = r#"#version 300 es
        precision mediump float;
        in vec2 v_uv;
        in vec2 v_raw_uv;
        uniform sampler2D u_tex;
        uniform int u_mode;
        uniform float u_alpha;
        uniform float u_focus;
        uniform float u_hover;
        uniform float u_time;
        uniform float u_aspect;
        uniform vec3 u_color;
        uniform vec4 u_uv_rect;
        out vec4 frag_color;

        float sd_round_box(vec2 p, vec2 b, float r) {
            vec2 q = abs(p) - b + r;
            return length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
        }

        void main() {
            if (u_mode == 1) {
                vec2 p = (v_raw_uv * 2.0 - 1.0) * vec2(u_aspect, 1.0);
                vec2 half_b = vec2(u_aspect, 1.0);
                float radius = 0.032;
                float d = sd_round_box(p, half_b, radius);

                float aa = fwidth(d);
                float mask = 1.0 - smoothstep(-aa, aa, d);
                if (mask <= 0.005) discard;

                vec4 tex_col = texture(u_tex, v_uv);

                float glow_strength = clamp(u_focus * 0.85 + u_hover * 0.45, 0.0, 1.0);
                float border_w = mix(0.004, 0.014, glow_strength);
                float border_band = smoothstep(-border_w - aa, -border_w * 0.35, d) * mask;

                // The animated rim (atan + 3x sin + pow) is only visible in
                // the thin border band where border_band > 0 (smoothstep is
                // exactly 0 in the window interior). Skip the transcendentals
                // everywhere else; output is identical there.
                float border_mix = border_band * (0.25 + 0.75 * glow_strength);
                vec3 final_rgb = tex_col.rgb;
                if (border_mix > 0.0) {
                    float angle = atan(p.y, p.x);
                    float shimmer = sin(angle * 2.0 + u_time * 2.6) * 0.5 + 0.5;
                    vec3 col_blue = vec3(0.36, 0.81, 0.98);
                    vec3 col_pink = vec3(0.96, 0.66, 0.72);
                    vec3 col_white = vec3(1.0, 0.98, 1.0);
                    vec3 rim_col = mix(col_blue, col_pink, shimmer);
                    float w = sin(angle * 3.0 - u_time * 3.4) * 0.5 + 0.5;
                    rim_col = mix(rim_col, col_white, w * w * w * 0.65);
                    final_rgb = mix(tex_col.rgb, rim_col, border_mix);
                }
                float final_a = max(tex_col.a, border_band * (0.35 + 0.65 * glow_strength)) * mask * u_alpha;
                frag_color = vec4(final_rgb, final_a);
            } else if (u_mode == 2) {
                vec2 p = v_raw_uv * 2.0 - 1.0;
                float d = length(p);
                if (d > 1.0) discard;
                frag_color = d > 0.65 ? vec4(0.1, 0.1, 0.15, 0.95) : vec4(1.0, 0.95, 1.0, 1.0);
            } else if (u_mode == 3) {
                // u_uv_rect.zw scales the sampled sub-rectangle (xy offset is
                // always 0); (1,1) samples the whole texture like the HUD.
                frag_color = texture(u_tex, vec2(v_uv.x * u_uv_rect.z, v_uv.y * u_uv_rect.w));
            } else if (u_mode == 4) {
                frag_color = vec4(u_color, u_alpha);
            } else {
                frag_color = vec4(0.85, 0.25, 0.55, u_alpha);
            }
        }"#;

        let program = gl.create_program().unwrap();
        let vs = gl.create_shader(glow::VERTEX_SHADER).unwrap();
        gl.shader_source(vs, vs_src);
        gl.compile_shader(vs);
        assert!(gl.get_shader_compile_status(vs), "{}", gl.get_shader_info_log(vs));

        let fs = gl.create_shader(glow::FRAGMENT_SHADER).unwrap();
        gl.shader_source(fs, fs_src);
        gl.compile_shader(fs);
        assert!(gl.get_shader_compile_status(fs), "{}", gl.get_shader_info_log(fs));

        gl.attach_shader(program, vs);
        gl.attach_shader(program, fs);
        gl.link_program(program);
        assert!(gl.get_program_link_status(program), "{}", gl.get_program_info_log(program));

        gl.delete_shader(vs);
        gl.delete_shader(fs);

        let vertices: [f32; 20] = [
            -QUAD_HALF_W, -QUAD_HALF_H, 0.0,  0.0, 0.0,
             QUAD_HALF_W, -QUAD_HALF_H, 0.0,  1.0, 0.0,
             QUAD_HALF_W,  QUAD_HALF_H, 0.0,  1.0, 1.0,
            -QUAD_HALF_W,  QUAD_HALF_H, 0.0,  0.0, 1.0,
        ];
        let indices: [u32; 6] = [0, 1, 2, 2, 3, 0];

        let vao = gl.create_vertex_array().unwrap();
        let vbo = gl.create_buffer().unwrap();
        let ebo = gl.create_buffer().unwrap();

        gl.bind_vertex_array(Some(vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
        gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            std::slice::from_raw_parts(vertices.as_ptr() as *const u8, vertices.len() * 4),
            glow::STATIC_DRAW,
        );

        gl.bind_buffer(glow::ELEMENT_ARRAY_BUFFER, Some(ebo));
        gl.buffer_data_u8_slice(
            glow::ELEMENT_ARRAY_BUFFER,
            std::slice::from_raw_parts(indices.as_ptr() as *const u8, indices.len() * 4),
            glow::STATIC_DRAW,
        );

        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 3, glow::FLOAT, false, 20, 0);
        gl.enable_vertex_attrib_array(1);
        gl.vertex_attrib_pointer_f32(1, 2, glow::FLOAT, false, 20, 12);
        gl.bind_vertex_array(None);

        let bg_verts: [f32; 6] = [-1.0, -1.0, 3.0, -1.0, -1.0, 3.0];
        let bg_vao = gl.create_vertex_array().unwrap();
        let bg_vbo = gl.create_buffer().unwrap();
        gl.bind_vertex_array(Some(bg_vao));
        gl.bind_buffer(glow::ARRAY_BUFFER, Some(bg_vbo));
        gl.buffer_data_u8_slice(
            glow::ARRAY_BUFFER,
            std::slice::from_raw_parts(bg_verts.as_ptr() as *const u8, bg_verts.len() * 4),
            glow::STATIC_DRAW,
        );
        gl.enable_vertex_attrib_array(0);
        gl.vertex_attrib_pointer_f32(0, 2, glow::FLOAT, false, 8, 0);
        gl.bind_vertex_array(None);

        let fbo = gl.create_framebuffer().unwrap();
        let bg_fbo = gl.create_framebuffer().unwrap();

        let hud_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(hud_tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        let empty = vec![0u8; (HUD_W * HUD_H * 4) as usize];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            HUD_W,
            HUD_H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&empty)),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);

        let panel_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(panel_tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        let panel_empty = vec![0u8; (PANEL_TEXTURE_W * PANEL_TEXTURE_H * 4) as usize];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            PANEL_TEXTURE_W,
            PANEL_TEXTURE_H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&panel_empty)),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);

        let ring_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(ring_tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        let ring_empty = vec![0u8; (RADIAL_CANVAS * RADIAL_CANVAS * 4) as usize];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            RADIAL_CANVAS,
            RADIAL_CANVAS,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&ring_empty)),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);

        let region_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(region_tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        let empty_label = vec![0u8; (REGION_LABEL_W * REGION_LABEL_H * 4) as usize];
        gl.tex_image_2d(
            glow::TEXTURE_2D,
            0,
            glow::RGBA as i32,
            REGION_LABEL_W,
            REGION_LABEL_H,
            0,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelUnpackData::Slice(Some(&empty_label)),
        );
        gl.bind_texture(glow::TEXTURE_2D, None);

        let capture_fbo = gl.create_framebuffer().unwrap();
        let capture_tex = gl.create_texture().unwrap();
        gl.bind_texture(glow::TEXTURE_2D, Some(capture_tex));
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
        gl.tex_parameter_i32(glow::TEXTURE_2D, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
        gl.bind_texture(glow::TEXTURE_2D, None);
        let u_mvp = gl.get_uniform_location(program, "u_mvp");
        let u_flip_v = gl.get_uniform_location(program, "u_flip_v");
        let u_tex = gl.get_uniform_location(program, "u_tex");
        let u_mode = gl.get_uniform_location(program, "u_mode");
        let u_alpha = gl.get_uniform_location(program, "u_alpha");
        let u_focus = gl.get_uniform_location(program, "u_focus");
        let u_hover = gl.get_uniform_location(program, "u_hover");
        let u_time = gl.get_uniform_location(program, "u_time");
        let u_aspect = gl.get_uniform_location(program, "u_aspect");
        let u_color = gl.get_uniform_location(program, "u_color");
        let u_uv_rect = gl.get_uniform_location(program, "u_uv_rect");

        let bg_shader = bg_src.and_then(|s| Self::compile_bg_shader(gl, s));

        Self {
            program,
            bg_shader,
            vao,
            bg_vao,
            fbo,
            bg_fbo,
            bg_cache: None,
            bg_cache_key: None,
            bg_generation: 0,
            fbo_attached_tex: None,
            bg_fbo_attached_tex: None,
            hud_tex,
            hud_cached: None,
            panel_tex,
            panel_cached_serial: None,
            panel_uploaded_size: (0, 0),
            ring_tex,
            ring_cached_serial: None,
            ring_uploaded_used: 0,
            region_tex,
            region_cached: None,
            capture_fbo,
            capture_tex,
            capture_tex_size: None,
            u_mvp,
            u_flip_v,
            u_tex,
            u_mode,
            u_alpha,
            u_focus,
            u_hover,
            u_time,
            u_aspect,
            u_color,
            u_uv_rect,
        }
    }

    pub fn render_hud(
        &mut self,
        gl: &glow::Context,
        hud_state: &HudState,
        win_size: Size<i32, Physical>,
        is_tty: bool,
    ) {
        if win_size.w < HUD_W + 32 || win_size.h < HUD_H + 32 {
            return;
        }

        let needs_upload = self.hud_cached.as_ref() != Some(hud_state);
        let rgba_opt = if needs_upload {
            self.hud_cached = Some(hud_state.clone());
            Some(rasterize_hud_rgba(hud_state))
        } else {
            None
        };

        let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
        let flip_v = if is_tty { 0.0_f32 } else { 1.0_f32 };
        let margin = 20.0_f32;
        let cx = win_size.w as f32 - margin - (HUD_W as f32 * 0.5);
        let cy = margin + (HUD_H as f32 * 0.5);

        let ndc_x = (2.0 * cx / win_size.w as f32) - 1.0;
        let ndc_y = y_sign * ((2.0 * cy / win_size.h as f32) - 1.0);
        let scale = Vec3::new(
            (HUD_W as f32 / win_size.w as f32) / QUAD_HALF_W,
            (HUD_H as f32 / win_size.h as f32) / QUAD_HALF_H,
            1.0,
        );
        let mvp = Mat4::from_scale_rotation_translation(
            scale,
            Quat::IDENTITY,
            Vec3::new(ndc_x, ndc_y, 0.0),
        );

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.hud_tex));

            if let Some(ref rgba) = rgba_opt {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    HUD_W,
                    HUD_H,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(rgba)),
                );
                // UNPACK_ALIGNMENT is global GL state; restore the default
                // so smithay's own texture uploads are not perturbed.
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }

            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            if let Some(ref loc) = self.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(ref loc) = self.u_flip_v {
                gl.uniform_1_f32(Some(loc), flip_v);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &mvp.to_cols_array());
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 3);
            }
            if let Some(ref loc) = self.u_uv_rect {
                gl.uniform_4_f32_slice(Some(loc), &[0.0, 0.0, 1.0, 1.0]);
            }

            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }

    /// Region-screenshot selection UI, drawn into the presented frame (like
    /// the HUD, but before `frame.finish()` so the EGL surface stays bound and
    /// the draws are covered by the frame's flush/fence). It never appears in
    /// captures, which are read back from the clean offscreen texture.
    ///
    /// `rect` is the normalized selection `(x, y, w, h)` in output pixels
    /// (top-left origin), or a zero-sized rect before the drag starts.
    #[allow(clippy::too_many_arguments)]
    pub fn render_region_overlay(
        &mut self,
        gl: &glow::Context,
        rect: (i32, i32, i32, i32),
        dragging: bool,
        cursor_pos: (f64, f64),
        win_size: Size<i32, Physical>,
        is_tty: bool,
    ) {
        if win_size.w <= 0 || win_size.h <= 0 {
            return;
        }
        let (rx, ry, rw, rh) = rect;
        let has_rect = rw > 0 && rh > 0;

        // Label texture: re-rasterize only when the readout/hint changes.
        let cache_key = (rw, rh, dragging);
        let (label_rgba, label_w, label_h) = match self.region_cached {
            Some((w, h, d, lw, lh)) if (w, h, d) == cache_key => (None, lw, lh),
            _ => {
                let (buf, lw, lh) = rasterize_region_label_rgba(dragging, rw, rh);
                self.region_cached = Some((rw, rh, dragging, lw, lh));
                (Some(buf), lw, lh)
            }
        };

        // Label placement: centered above the selection (below it when the
        // selection hugs the top edge); the hint pill sits top-center.
        let (label_cx, label_cy) = if has_rect {
            let cx = rx + rw / 2;
            let above = ry - label_h - 10;
            let cy = if above >= 4 {
                above + label_h / 2
            } else {
                (ry + rh + 10 + label_h / 2).min(win_size.h - label_h / 2 - 4)
            };
            (cx.clamp(label_w / 2 + 4, (win_size.w - label_w / 2 - 4).max(label_w / 2 + 4)), cy)
        } else {
            (win_size.w / 2, label_h / 2 + 12)
        };

        // Screen-space quads: (x, y, w, h, rgb, alpha), top-left origin.
        let dim = [0.02_f32, 0.02, 0.05];
        let edge = [0.62_f32, 0.90, 0.98];
        let mut quads: Vec<(f32, f32, f32, f32, [f32; 3], f32)> = Vec::new();
        if has_rect {
            // Dim everything outside the selection.
            quads.push((0.0, 0.0, win_size.w as f32, ry as f32, dim, 0.55));
            quads.push((0.0, (ry + rh) as f32, win_size.w as f32, (win_size.h - ry - rh) as f32, dim, 0.55));
            quads.push((0.0, ry as f32, rx as f32, rh as f32, dim, 0.55));
            quads.push(((rx + rw) as f32, ry as f32, (win_size.w - rx - rw) as f32, rh as f32, dim, 0.55));
            // 2px selection border.
            let t = 2.0_f32;
            quads.push((rx as f32, ry as f32, rw as f32, t, edge, 1.0));
            quads.push((rx as f32, (ry + rh) as f32 - t, rw as f32, t, edge, 1.0));
            quads.push((rx as f32, ry as f32, t, rh as f32, edge, 1.0));
            quads.push(((rx + rw) as f32 - t, ry as f32, t, rh as f32, edge, 1.0));
            // Corner handles.
            let s = 10.0_f32;
            for &(hx, hy) in &[(rx, ry), (rx + rw, ry), (rx, ry + rh), (rx + rw, ry + rh)] {
                quads.push((hx as f32 - s / 2.0, hy as f32 - s / 2.0, s, s, [0.96, 0.66, 0.72], 1.0));
            }
        } else {
            quads.push((0.0, 0.0, win_size.w as f32, win_size.h as f32, dim, 0.45));
            // Full-screen crosshair at the cursor before the drag starts.
            let cx = cursor_pos.0 as f32;
            let cy = cursor_pos.1 as f32;
            quads.push((cx - 0.5, 0.0, 1.0, win_size.h as f32, [1.0, 1.0, 1.0], 0.30));
            quads.push((0.0, cy - 0.5, win_size.w as f32, 1.0, [1.0, 1.0, 1.0], 0.30));
        }

        let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
        let flip_v = if is_tty { 0.0_f32 } else { 1.0_f32 };
        let quad_mvp = |px: f32, py: f32, pw: f32, ph: f32| {
            let cx = px + pw * 0.5;
            let cy = py + ph * 0.5;
            let ndc_x = (2.0 * cx / win_size.w as f32) - 1.0;
            let ndc_y = y_sign * ((2.0 * cy / win_size.h as f32) - 1.0);
            let scale = Vec3::new(
                (pw.max(0.0) / win_size.w as f32) / QUAD_HALF_W,
                (ph.max(0.0) / win_size.h as f32) / QUAD_HALF_H,
                1.0,
            );
            Mat4::from_scale_rotation_translation(scale, Quat::IDENTITY, Vec3::new(ndc_x, ndc_y, 0.0))
        };

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            if let Some(ref loc) = self.u_flip_v {
                gl.uniform_1_f32(Some(loc), flip_v);
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 4);
            }
            for (px, py, pw, ph, rgb, alpha) in &quads {
                if *pw <= 0.0 || *ph <= 0.0 {
                    continue;
                }
                if let Some(ref loc) = self.u_mvp {
                    gl.uniform_matrix_4_f32_slice(Some(loc), false, &quad_mvp(*px, *py, *pw, *ph).to_cols_array());
                }
                if let Some(ref loc) = self.u_color {
                    gl.uniform_3_f32(Some(loc), rgb[0], rgb[1], rgb[2]);
                }
                if let Some(ref loc) = self.u_alpha {
                    gl.uniform_1_f32(Some(loc), *alpha);
                }
                gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
            }

            // Size readout / hint pill.
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.region_tex));
            if let Some(ref rgba) = label_rgba {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    REGION_LABEL_W,
                    REGION_LABEL_H,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(rgba)),
                );
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }
            if let Some(ref loc) = self.u_mvp {
                let mvp = quad_mvp(
                    label_cx as f32 - label_w as f32 * 0.5,
                    label_cy as f32 - label_h as f32 * 0.5,
                    label_w as f32,
                    label_h as f32,
                );
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &mvp.to_cols_array());
            }
            if let Some(ref loc) = self.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 1.0);
            }
            if let Some(ref loc) = self.u_uv_rect {
                gl.uniform_4_f32_slice(
                    Some(loc),
                    &[
                        0.0,
                        0.0,
                        label_w as f32 / REGION_LABEL_W as f32,
                        label_h as f32 / REGION_LABEL_H as f32,
                    ],
                );
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 3);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }

    /// Drag-and-drop icon overlay: raw surface texture drawn in screen space
    /// with pixel-accurate position and rotation (for the springy wobble).
    #[allow(clippy::too_many_arguments)]
    pub fn render_dnd_icon(
        &mut self,
        gl: &glow::Context,
        tex_id: u32,
        pos: (f32, f32),
        size: (f32, f32),
        angle: f32,
        win_size: Size<i32, Physical>,
        is_tty: bool,
    ) {
        if win_size.w <= 0 || win_size.h <= 0 || size.0 <= 0.0 || size.1 <= 0.0 {
            return;
        }
        let Some(nz) = std::num::NonZeroU32::new(tex_id) else {
            return;
        };
        let w = win_size.w as f32;
        let h = win_size.h as f32;
        let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
        let flip_v = if is_tty { 0.0_f32 } else { 1.0_f32 };

        let cx = pos.0 + size.0 * 0.5;
        let cy = pos.1 + size.1 * 0.5;
        let ndc_x = (2.0 * cx / w) - 1.0;
        let ndc_y = y_sign * ((2.0 * cy / h) - 1.0);
        let hw = size.0 * 0.5;
        let hh = size.1 * 0.5;
        let sx = hw / QUAD_HALF_W;
        let sy = hh / QUAD_HALF_H;
        let (sin, cos) = angle.sin_cos();
        let c0 = Vec4::new(
            (2.0 / w) * sx * cos,
            y_sign * (2.0 / h) * sx * sin,
            0.0,
            0.0,
        );
        let c1 = Vec4::new(
            -(2.0 / w) * sy * sin,
            y_sign * (2.0 / h) * sy * cos,
            0.0,
            0.0,
        );
        let c2 = Vec4::new(0.0, 0.0, 1.0, 0.0);
        let c3 = Vec4::new(ndc_x, ndc_y, 0.0, 1.0);
        let mvp = Mat4::from_cols(c0, c1, c2, c3);

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(glow::NativeTexture(nz)));
            if let Some(ref loc) = self.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(ref loc) = self.u_flip_v {
                gl.uniform_1_f32(Some(loc), flip_v);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &mvp.to_cols_array());
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 3);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 1.0);
            }
            if let Some(ref loc) = self.u_uv_rect {
                gl.uniform_4_f32_slice(Some(loc), &[0.0, 0.0, 1.0, 1.0]);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }

    /// Floating 3D panel drawn into the presented frame using a world-space
    /// model/view-projection matrix (so it follows the camera, wobbles and
    /// lives in 3D instead of being a static screen overlay).
    #[allow(clippy::too_many_arguments)]
    pub fn render_panel(
        &mut self,
        gl: &glow::Context,
        serial: u64,
        view: &PanelView,
        vp: Mat4,
        model: Mat4,
        win_size: Size<i32, Physical>,
        is_tty: bool,
        cursor_pos: (f64, f64),
    ) {
        if win_size.w <= 0 || win_size.h <= 0 {
            return;
        }
        let pw = view.panel_w.clamp(1, PANEL_TEXTURE_W);
        let ph = view.panel_h.clamp(1, PANEL_TEXTURE_H);
        let needs_upload = self.panel_cached_serial != Some(serial)
            || self.panel_uploaded_size != (pw, ph);
        let rgba = if needs_upload {
            let buf = ring::rasterize(view);
            self.panel_cached_serial = Some(serial);
            self.panel_uploaded_size = (pw, ph);
            Some(buf)
        } else {
            None
        };

        let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
        let flip_v = if is_tty { 0.0_f32 } else { 1.0_f32 };
        let quad_mvp = |px: f32, py: f32, pw: f32, ph: f32| {
            let cx = px + pw * 0.5;
            let cy = py + ph * 0.5;
            let ndc_x = (2.0 * cx / win_size.w as f32) - 1.0;
            let ndc_y = y_sign * ((2.0 * cy / win_size.h as f32) - 1.0);
            let scale = Vec3::new(
                (pw.max(0.0) / win_size.w as f32) / QUAD_HALF_W,
                (ph.max(0.0) / win_size.h as f32) / QUAD_HALF_H,
                1.0,
            );
            Mat4::from_scale_rotation_translation(
                scale,
                Quat::IDENTITY,
                Vec3::new(ndc_x, ndc_y, 0.0),
            )
        };
        let mvp = vp * model;

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            if let Some(ref loc) = self.u_flip_v {
                gl.uniform_1_f32(Some(loc), flip_v);
            }

            // Dim the scene behind the menu.
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 4);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(
                    Some(loc),
                    false,
                    &quad_mvp(0.0, 0.0, win_size.w as f32, win_size.h as f32).to_cols_array(),
                );
            }
            if let Some(ref loc) = self.u_color {
                gl.uniform_3_f32(Some(loc), 0.02, 0.02, 0.05);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 0.40 * view.anim.fade.clamp(0.0, 1.0));
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.panel_tex));
            if let Some(ref bytes) = rgba {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    pw,
                    ph,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(bytes)),
                );
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }
            if let Some(ref loc) = self.u_flip_v {
                // CPU-rasterized top row at v=0 drawn in world space.
                gl.uniform_1_f32(Some(loc), 1.0);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &mvp.to_cols_array());
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 3);
            }
            if let Some(ref loc) = self.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 1.0);
            }
            if let Some(ref loc) = self.u_uv_rect {
                gl.uniform_4_f32_slice(
                    Some(loc),
                    &[
                        0.0,
                        0.0,
                        pw as f32 / PANEL_TEXTURE_W as f32,
                        ph as f32 / PANEL_TEXTURE_H as f32,
                    ],
                );
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            if is_tty {
                let ndc_x = (2.0 * cursor_pos.0 as f32 / win_size.w as f32) - 1.0;
                let ndc_y = y_sign * ((2.0 * cursor_pos.1 as f32 / win_size.h as f32) - 1.0);
                let cursor_r = 9.0_f32;
                let cursor_scale = Vec3::new(
                    (cursor_r / win_size.w as f32) / QUAD_HALF_W,
                    (cursor_r / win_size.h as f32) / QUAD_HALF_H,
                    1.0,
                );
                let cursor_mvp = Mat4::from_scale_rotation_translation(
                    cursor_scale,
                    Quat::IDENTITY,
                    Vec3::new(ndc_x, ndc_y, 0.0),
                );
                if let Some(ref loc) = self.u_mvp {
                    gl.uniform_matrix_4_f32_slice(Some(loc), false, &cursor_mvp.to_cols_array());
                }
                if let Some(ref loc) = self.u_mode {
                    gl.uniform_1_i32(Some(loc), 2);
                }
                if let Some(ref loc) = self.u_alpha {
                    gl.uniform_1_f32(Some(loc), 1.0);
                }
                gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
            }

            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }

    /// Ring menu overlay: dim scrim + CPU-rasterized radial menu centered on
    /// the output. Drawn into the presented frame before `frame.finish()`
    /// (like the HUD) so it is not part of offscreen screenshots/recordings.
    pub fn render_ring_menu(
        &mut self,
        gl: &glow::Context,
        serial: u64,
        view: &RadialView,
        win_size: Size<i32, Physical>,
        is_tty: bool,
        cursor_pos: (f64, f64),
    ) {
        if win_size.w <= 0 || win_size.h <= 0 {
            return;
        }
        let used = view.layout.used.clamp(1, RADIAL_CANVAS);
        let needs_upload = self.ring_cached_serial != Some(serial)
            || self.ring_uploaded_used != used;
        let rgba = if needs_upload {
            let buf = ring::radial_rasterize(view);
            self.ring_cached_serial = Some(serial);
            self.ring_uploaded_used = used;
            Some(buf)
        } else {
            None
        };

        let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
        let flip_v = if is_tty { 0.0_f32 } else { 1.0_f32 };
        let quad_mvp = |px: f32, py: f32, pw: f32, ph: f32| {
            let cx = px + pw * 0.5;
            let cy = py + ph * 0.5;
            let ndc_x = (2.0 * cx / win_size.w as f32) - 1.0;
            let ndc_y = y_sign * ((2.0 * cy / win_size.h as f32) - 1.0);
            let scale = Vec3::new(
                (pw.max(0.0) / win_size.w as f32) / QUAD_HALF_W,
                (ph.max(0.0) / win_size.h as f32) / QUAD_HALF_H,
                1.0,
            );
            Mat4::from_scale_rotation_translation(
                scale,
                Quat::IDENTITY,
                Vec3::new(ndc_x, ndc_y, 0.0),
            )
        };

        let (left, top, scale) = ring::radial_overlay_rect(used, win_size.w, win_size.h);
        let disp = used as f32 * scale;

        unsafe {
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::CULL_FACE);
            gl.disable(glow::DEPTH_TEST);
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.enable(glow::BLEND);
            gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            if let Some(ref loc) = self.u_flip_v {
                gl.uniform_1_f32(Some(loc), flip_v);
            }

            // Dim the scene behind the menu.
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 4);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(
                    Some(loc),
                    false,
                    &quad_mvp(0.0, 0.0, win_size.w as f32, win_size.h as f32).to_cols_array(),
                );
            }
            if let Some(ref loc) = self.u_color {
                gl.uniform_3_f32(Some(loc), 0.02, 0.02, 0.05);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 0.40 * view.anim.fade.clamp(0.0, 1.0));
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(self.ring_tex));
            if let Some(ref bytes) = rgba {
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    used,
                    used,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(bytes)),
                );
                gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 4);
            }
            if let Some(ref loc) = self.u_mvp {
                gl.uniform_matrix_4_f32_slice(
                    Some(loc),
                    false,
                    &quad_mvp(left, top, disp, disp).to_cols_array(),
                );
            }
            if let Some(ref loc) = self.u_mode {
                gl.uniform_1_i32(Some(loc), 3);
            }
            if let Some(ref loc) = self.u_tex {
                gl.uniform_1_i32(Some(loc), 0);
            }
            if let Some(ref loc) = self.u_alpha {
                gl.uniform_1_f32(Some(loc), 1.0);
            }
            if let Some(ref loc) = self.u_uv_rect {
                let frac = used as f32 / RADIAL_CANVAS as f32;
                gl.uniform_4_f32_slice(Some(loc), &[0.0, 0.0, frac, frac]);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);

            if is_tty {
                // The composited cursor lives in the offscreen texture, so
                // it is covered by the overlay; redraw it on top.
                let ndc_x = (2.0 * cursor_pos.0 as f32 / win_size.w as f32) - 1.0;
                let ndc_y = y_sign * ((2.0 * cursor_pos.1 as f32 / win_size.h as f32) - 1.0);
                let cursor_r = 9.0_f32;
                let cursor_scale = Vec3::new(
                    (cursor_r / win_size.w as f32) / QUAD_HALF_W,
                    (cursor_r / win_size.h as f32) / QUAD_HALF_H,
                    1.0,
                );
                let cursor_mvp = Mat4::from_scale_rotation_translation(
                    cursor_scale,
                    Quat::IDENTITY,
                    Vec3::new(ndc_x, ndc_y, 0.0),
                );
                if let Some(ref loc) = self.u_mvp {
                    gl.uniform_matrix_4_f32_slice(
                        Some(loc),
                        false,
                        &cursor_mvp.to_cols_array(),
                    );
                }
                if let Some(ref loc) = self.u_mode {
                    gl.uniform_1_i32(Some(loc), 2);
                }
                if let Some(ref loc) = self.u_alpha {
                    gl.uniform_1_f32(Some(loc), 1.0);
                }
                gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
            }

            gl.bind_texture(glow::TEXTURE_2D, None);
            gl.bind_vertex_array(None);
            gl.use_program(None);
        }
    }

}

pub(crate) fn prepare_dnd_icon(
    renderer: &mut GlowRenderer,
    surface: &WlSurface,
    cache: &mut Option<(Size<i32, BufferCoord>, GlesTexture)>,
    origin: &mut (f64, f64),
    dirty: &mut bool,
) -> bool {
    if !surface.alive() {
        return false;
    }
    match render_surface_to_tex2d(renderer, surface, cache, origin, dirty, false) {
        Ok(Some(_)) => cache.is_some(),
        _ => false,
    }
}

fn render_surface_to_tex2d(
    renderer: &mut GlowRenderer,
    surface: &WlSurface,
    cache: &mut Option<(Size<i32, BufferCoord>, GlesTexture)>,
    saved_origin: &mut (f64, f64),
    dirty: &mut bool,
    closing: bool,
) -> Result<Option<(u32, Size<i32, Logical>, Point<i32, Logical>)>, Box<dyn std::error::Error>> {
    if closing || !*dirty {
        if let Some((buf_sz, ref tex)) = cache {
            let orig = Point::from((saved_origin.0 as i32, saved_origin.1 as i32));
            return Ok(Some((tex.tex_id(), (buf_sz.w, buf_sz.h).into(), orig)));
        }
        if closing {
            return Ok(None);
        }
        if !*dirty {
            // Clean but never rendered: the surface is known-empty (see the
            // empty-elements path below). The next commit sets dirty again.
            return Ok(None);
        }
    }

    let mut elements = render_elements_from_surface_tree::<
        GlowRenderer,
        WaylandSurfaceRenderElement<GlowRenderer>,
    >(
        renderer,
        surface,
        (0, 0),
        1.0,
        1.0,
        Kind::Unspecified,
    );

    if elements.is_empty() {
        // No content to render right now. With no cached texture, clear
        // dirty so this does not rebuild the surface tree every frame
        // (the next commit sets dirty again). With a cached texture the
        // surface had content before: keep dirty so we keep noticing
        // when content returns instead of resurrecting the stale texture
        // via the clean-cache path above.
        if cache.is_none() {
            *dirty = false;
        }
        return Ok(None);
    }

    let mut min_x = i32::MAX;
    let mut min_y = i32::MAX;
    let mut max_x = i32::MIN;
    let mut max_y = i32::MIN;
    for elem in &elements {
        let g = elem.geometry(1.0.into());
        min_x = min_x.min(g.loc.x);
        min_y = min_y.min(g.loc.y);
        max_x = max_x.max(g.loc.x + g.size.w);
        max_y = max_y.max(g.loc.y + g.size.h);
    }
    if min_x > max_x || min_y > max_y {
        if cache.is_none() {
            *dirty = false;
        }
        return Ok(None);
    }

    let origin_x = min_x.min(0);
    let origin_y = min_y.min(0);
    if origin_x != 0 || origin_y != 0 {
        elements = render_elements_from_surface_tree::<
            GlowRenderer,
            WaylandSurfaceRenderElement<GlowRenderer>,
        >(
            renderer,
            surface,
            (-origin_x, -origin_y),
            1.0,
            1.0,
            Kind::Unspecified,
        );
    }

    let tex_w = (max_x - origin_x).max(1);
    let tex_h = (max_y - origin_y).max(1);
    let buf_size: Size<i32, BufferCoord> = (tex_w, tex_h).into();

    if cache.as_ref().map(|(s, _)| *s) != Some(buf_size) {
        let tex: GlesTexture = renderer.create_buffer(Fourcc::Abgr8888, buf_size)?;
        if let Some(nz_id) = std::num::NonZeroU32::new(tex.tex_id()) {
            if let Err(err) = renderer.with_context(|gl| unsafe {
                gl.active_texture(glow::TEXTURE0);
                let native_tex = glow::NativeTexture(nz_id);
                gl.bind_texture(glow::TEXTURE_2D, Some(native_tex));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.bind_texture(glow::TEXTURE_2D, None);
            }) {
                tracing::warn!(?err, "failed to configure surface cache texture params");
            }
        }
        *cache = Some((buf_size, tex));
    }

    let Some((_, ref mut tex)) = cache.as_mut() else { return Ok(None); };
    let phys_size: Size<i32, Physical> = (tex_w, tex_h).into();
    let damage = Rectangle::from_size(phys_size);

    {
        let mut fb = renderer.bind(tex)?;
        let mut frame = renderer.render(&mut fb, phys_size, Transform::Normal)?;
        frame.clear(Color32F::TRANSPARENT, &[damage])?;
        draw_render_elements(&mut frame, 1.0, &elements, &[damage])?;
        let _ = frame.finish()?;
    }

    *saved_origin = (origin_x as f64, origin_y as f64);
    *dirty = false;
    Ok(Some((
        tex.tex_id(),
        (tex_w, tex_h).into(),
        (origin_x, origin_y).into(),
    )))
}

struct DrawCall {
    sort_depth: f32,
    tex_id: Option<std::num::NonZeroU32>,
    mvp: Mat4,
    alpha: f32,
    focus: f32,
    hover: f32,
    aspect: f32,
}

/// Scaled screen capture: GPU-blits the offscreen texture into a
/// destination-sized FBO and reads that back.
pub(crate) fn read_fbo_rgba_scaled(
    renderer: &mut GlowRenderer,
    pipeline: &mut Gl3dPipeline,
    target_tex_id: u32,
    src_w: i32,
    src_h: i32,
    dst_w: i32,
    dst_h: i32,
) -> Option<Vec<u8>> {
    if src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return None;
    }
    let native_target = glow::NativeTexture(std::num::NonZeroU32::new(target_tex_id)?);
    let native_capture = glow::NativeTexture(pipeline.capture_tex.0);
    let mut raw = vec![0u8; (dst_w as usize) * (dst_h as usize) * 4];

    let res = renderer.with_context(|gl| unsafe {
        gl.active_texture(glow::TEXTURE0);
        gl.bind_texture(glow::TEXTURE_2D, Some(pipeline.capture_tex));
        if pipeline.capture_tex_size != Some((dst_w, dst_h)) {
            gl.tex_image_2d(
                glow::TEXTURE_2D,
                0,
                glow::RGBA as i32,
                dst_w,
                dst_h,
                0,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelUnpackData::Slice(None),
            );
            pipeline.capture_tex_size = Some((dst_w, dst_h));
        }
        gl.bind_texture(glow::TEXTURE_2D, None);

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(native_target),
            0,
        );
        pipeline.fbo_attached_tex = Some(target_tex_id);

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.capture_fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(native_capture),
            0,
        );

        gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(pipeline.fbo));
        gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(pipeline.capture_fbo));
        gl.blit_framebuffer(
            0,
            0,
            src_w,
            src_h,
            0,
            0,
            dst_w,
            dst_h,
            glow::COLOR_BUFFER_BIT,
            glow::LINEAR,
        );

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.capture_fbo));
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
        gl.read_pixels(
            0,
            0,
            dst_w,
            dst_h,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut raw)),
        );
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    });

    if res.is_err() {
        return None;
    }
    Some(raw)
}

pub(crate) fn read_fbo_rgba_region(
    renderer: &mut GlowRenderer,
    pipeline: &mut Gl3dPipeline,
    target_tex_id: u32,
    w: i32,
    h: i32,
    x: i32,
    y: i32,
) -> Option<Vec<u8>> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let native_target = glow::NativeTexture(std::num::NonZeroU32::new(target_tex_id)?);
    let row_bytes = (w * 4) as usize;
    let mut raw = vec![0u8; row_bytes * h as usize];

    let res = renderer.with_context(|gl| unsafe {
        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.fbo));
        gl.framebuffer_texture_2d(
            glow::FRAMEBUFFER,
            glow::COLOR_ATTACHMENT0,
            glow::TEXTURE_2D,
            Some(native_target),
            0,
        );
        pipeline.fbo_attached_tex = Some(target_tex_id);
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 1);
        gl.read_pixels(
            x,
            y,
            w,
            h,
            glow::RGBA,
            glow::UNSIGNED_BYTE,
            glow::PixelPackData::Slice(Some(&mut raw)),
        );
        // PACK_ALIGNMENT is global GL state; restore the default.
        gl.pixel_store_i32(glow::PACK_ALIGNMENT, 4);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
    });

    if res.is_err() {
        return None;
    }

    // No axis flip: smithay renders the offscreen texture in display
    // order, so glReadPixels rows/columns already match the presented
    // frame on both backends. (The vertical flip previously applied on
    // the winit path left winit screenshots/recordings upside-down.)
    Some(raw)
}

/// Conservative quad-vs-frustum test in clip space. Samples the quad's
/// corners, edge midpoints and center against an frustum expanded by 25%
/// (so an edge just clipping the screen edge still counts as visible).
/// A window failing this is fully behind the camera or off-screen and
/// rasterizing it (or re-rendering its surface texture) would be invisible.
pub(crate) fn quad_visible(mvp: Mat4) -> bool {
    let hw = QUAD_HALF_W;
    let hh = QUAD_HALF_H;
    let pts: [(f32, f32); 9] = [
        (0.0, 0.0),
        (-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh),
        (0.0, -hh), (hw, 0.0), (0.0, hh), (-hw, 0.0),
    ];
    for &(x, y) in &pts {
        let clip = mvp * Vec3::new(x, y, 0.0).extend(1.0);
        if clip.w > 0.05 {
            let nx = clip.x / clip.w;
            let ny = clip.y / clip.w;
            let nz = clip.z / clip.w;
            if nx.abs() <= 1.25 && ny.abs() <= 1.25 && nz.abs() <= 1.25 {
                return true;
            }
        }
    }
    false
}

pub(crate) fn save_screenshot_and_copy(rgba: Vec<u8>, w: u32, h: u32, socket_name: &str) -> String {
    let socket_name = socket_name.to_owned();
    let ts = next_output_stamp();
    let filename = format!("dimwm_{ts}.png");
    let thread_filename = filename.clone();
    thread::spawn(move || {
        let pic_dir = std::env::var("HOME")
            .map(|home| PathBuf::from(home).join("Pictures"))
            .unwrap_or_else(|_| PathBuf::from("/tmp"));
        let _ = fs::create_dir_all(&pic_dir);

        let path = pic_dir.join(&thread_filename);

        if let Some(img) = image::RgbaImage::from_raw(w, h, rgba) {
            // Encode once in memory and reuse the bytes for both the file
            // and wl-copy, instead of writing the PNG then re-reading the
            // whole file back into RAM.
            let mut png_bytes = Vec::new();
            let encoded = {
                use image::ImageEncoder;
                let mut cursor = std::io::Cursor::new(&mut png_bytes);
                image::codecs::png::PngEncoder::new(&mut cursor).write_image(
                    img.as_raw(),
                    w,
                    h,
                    image::ExtendedColorType::Rgba8,
                )
            };
            if encoded.is_ok() && fs::write(&path, &png_bytes).is_ok() {
                println!("[dimwm] screenshot saved: {}", path.display());
                if let Ok(mut child) = Command::new("wl-copy")
                    .arg("-t")
                    .arg("image/png")
                    .env("WAYLAND_DISPLAY", &socket_name)
                    .stdin(Stdio::piped())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(&png_bytes);
                    }
                    let _ = child.wait();
                }
            }
        }
    });
    filename
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_3d_offscreen(
    renderer: &mut GlowRenderer,
    pipeline: &mut Gl3dPipeline,
    offscreen_tex: &mut Option<(Size<i32, BufferCoord>, GlesTexture)>,
    windows: &mut [Window3D],
    layers: &mut [Layer3D],
    popups: &mut [Popup3D],
    focused_idx: usize,
    vp: Mat4,
    cam_pos: Vec3,
    cam_yaw: f32,
    cam_pitch: f32,
    cam_dist: f32,
    cam_motion: CamMotion,
    bg_color: [f32; 3],
    bg_shader_scale: f32,
    elapsed_secs: f32,
    shader_time_secs: f32,
    cursor_pos: (f64, f64),
    is_tty: bool,
    draw_cursor: bool,
    win_size: Size<i32, Physical>,
) -> Result<(), Box<dyn std::error::Error>> {
    let buf_size: Size<i32, BufferCoord> = (win_size.w, win_size.h).into();
    // Zoom moves the view eye, not the windows, so all displays share one
    // world geometry. HUD layers stay anchored to this display's eye.
    let eye = camera_eye(cam_pos, cam_yaw, cam_pitch, cam_dist);
    let mut draw_calls = Vec::with_capacity(windows.len() + popups.len() + layers.len());
    // A theater-fullscreen window covers the whole viewport; while it is on
    // screen we can skip the expensive animated background shader and any
    // windows fully hidden behind it.
    // In the overview every window is on screen as a thumbnail, so a
    // theater-fullscreen window must not cover/hide the rest of the grid.
    let overview_fade = windows
        .iter()
        .map(|w| w.ov_x.clamp(0.0, 1.0))
        .fold(0.0_f32, f32::max);
    let fullscreen_cover = overview_fade <= 0.02
        && windows
            .iter()
            .any(|w| w.is_fullscreen && !w.closing && w.alpha() > 0.9);

    for win in windows.iter_mut() {
        if fullscreen_cover && !win.is_fullscreen {
            continue;
        }
        let alpha = win.alpha();
        let (world_pos, rot, scale) = win.transform_parts(elapsed_secs);
        let model = Mat4::from_scale_rotation_translation(scale, rot, world_pos);
        let mvp = vp * model;

        // Fully transparent or off-screen/behind-camera windows rasterize
        // to nothing. Skip both the surface-texture render and the draw;
        // `dirty` is deliberately left set so the texture is rendered on
        // the first frame the window becomes visible again.
        if alpha <= 0.003 || !quad_visible(mvp) {
            continue;
        }

        let surf = win.surface.wl_surface().clone();
        // A single surface failing to render must not kill the compositor.
        let tex_info = match render_surface_to_tex2d(
            renderer,
            &surf,
            &mut win.offscreen,
            &mut win.tex_origin,
            &mut win.dirty,
            win.closing,
        ) {
            Ok(info) => info,
            Err(err) => {
                tracing::warn!(?err, "failed to render window surface texture");
                None
            }
        };
        let tex_id = if let Some((id, sz, _orig)) = tex_info {
            win.tex_logical_size = (sz.w as f64, sz.h as f64);
            Some(id)
        } else {
            None
        };

        draw_calls.push(DrawCall {
            sort_depth: (world_pos - eye).length(),
            tex_id: tex_id.and_then(std::num::NonZeroU32::new),
            mvp,
            alpha,
            focus: win.focus_anim,
            hover: win.hover_anim,
            aspect: win.aspect(),
        });
    }

    for p_idx in 0..popups.len() {
        // Skip re-rendering the surface texture of a popup that is fully
        // transparent or off-screen (`dirty` stays set for when it returns).
        // A never-rendered (or currently content-less, `visible == false`)
        // popup has no usable model yet, so it always renders to
        // establish `visible`/size; culling it would stick it invisible.
        if popups[p_idx].offscreen.is_some() && popups[p_idx].visible {
            let culled = match compute_popup_model(
                p_idx,
                popups,
                windows,
                layers,
                focused_idx,
                eye,
                cam_yaw,
                cam_pitch,
                elapsed_secs,
            ) {
                Some((model, _, _)) => {
                    popups[p_idx].spawn_t.clamp(0.0, 1.0) <= 0.003 || !quad_visible(vp * model)
                }
                None => true,
            };
            if culled {
                continue;
            }
        }
        let surf = popups[p_idx].surface.wl_surface().clone();
        let rendered = match render_surface_to_tex2d(
            renderer,
            &surf,
            &mut popups[p_idx].offscreen,
            &mut popups[p_idx].tex_origin,
            &mut popups[p_idx].dirty,
            false,
        ) {
            Ok(info) => info,
            Err(err) => {
                tracing::warn!(?err, "failed to render popup surface texture");
                None
            }
        };
        if let Some((_id, sz, _orig)) = rendered {
            popups[p_idx].tex_logical_size = (sz.w as f64, sz.h as f64);
            popups[p_idx].visible = true;
        } else {
            popups[p_idx].visible = false;
        }
    }

    for p_idx in 0..popups.len() {
        let Some((_, ref tex)) = popups[p_idx].offscreen else {
            continue;
        };
        let tex_id = tex.tex_id();
        if let Some((model, depth, aspect)) = compute_popup_model(
            p_idx,
            popups,
            windows,
            layers,
            focused_idx,
            eye,
            cam_yaw,
            cam_pitch,
            elapsed_secs,
        ) {
            let alpha = popups[p_idx].spawn_t.clamp(0.0, 1.0);
            let mvp = vp * model;
            if alpha <= 0.003 || !quad_visible(mvp) {
                continue;
            }
            draw_calls.push(DrawCall {
                sort_depth: depth,
                tex_id: std::num::NonZeroU32::new(tex_id),
                mvp,
                alpha,
                focus: 1.0,
                hover: 0.0,
                aspect,
            });
        }
    }

    draw_calls.sort_by(|a, b| b.sort_depth.total_cmp(&a.sort_depth));

    for (i, layer) in layers.iter_mut().enumerate() {
        let alpha = layer.spawn_t.clamp(0.0, 1.0);
        if alpha <= 0.003 {
            continue;
        }
        // Layers are camera-facing HUD quads, so this only culls the
        // (rare) case of a degenerate/off-screen stack position; the
        // model uses last frame's scale, which the 25% frustum margin
        // in quad_visible absorbs.
        if !quad_visible(vp * layer.model_matrix(eye, cam_yaw, cam_pitch, i)) {
            continue;
        }
        let surf = layer.surface.wl_surface().clone();
        let rendered = match render_surface_to_tex2d(
            renderer,
            &surf,
            &mut layer.offscreen,
            &mut layer.tex_origin,
            &mut layer.dirty,
            false,
        ) {
            Ok(info) => info,
            Err(err) => {
                tracing::warn!(?err, "failed to render layer surface texture");
                None
            }
        };
        if let Some((id, sz, _orig)) = rendered {
            layer.tex_logical_size = (sz.w as f64, sz.h as f64);
            layer.update_size(sz.w, sz.h);
            let model = layer.model_matrix(eye, cam_yaw, cam_pitch, i);
            draw_calls.push(DrawCall {
                sort_depth: 1.5,
                tex_id: std::num::NonZeroU32::new(id),
                mvp: vp * model,
                alpha,
                focus: 1.0,
                hover: 0.0,
                aspect: layer.aspect(),
            });
        }
    }

    if offscreen_tex.as_ref().map(|(s, _)| *s) != Some(buf_size) {
        let tex = renderer.create_buffer(Fourcc::Abgr8888, buf_size)?;
        *offscreen_tex = Some((buf_size, tex));
    }

    // Truncation (not rounding) keeps the default 0.25 scale bit-identical
    // to the historical integer `w / 4`.
    let bg_w = ((win_size.w as f32 * bg_shader_scale) as i32).max(1);
    let bg_h = ((win_size.h as f32 * bg_shader_scale) as i32).max(1);
    let bg_buf_size: Size<i32, BufferCoord> = (bg_w, bg_h).into();
    // Only allocate the background texture when a shader actually uses it.
    let bg_tex_id = if pipeline.bg_shader.is_some() {
        if pipeline.bg_cache.as_ref().map(|(s, _)| *s) != Some(bg_buf_size) {
            let tex = renderer.create_buffer(Fourcc::Abgr8888, bg_buf_size)?;
            pipeline.bg_cache = Some((bg_buf_size, tex));
        }
        pipeline.bg_cache.as_ref().map(|(_, t)| t.tex_id())
    } else {
        None
    };

    let y_sign = if is_tty { 1.0_f32 } else { -1.0_f32 };
    let flip_v = if is_tty { 1.0_f32 } else { 0.0_f32 };

    let ndc_x = (2.0 * cursor_pos.0 as f32 / win_size.w as f32) - 1.0;
    let ndc_y = y_sign * ((2.0 * cursor_pos.1 as f32 / win_size.h as f32) - 1.0);
    let cursor_r = 9.0_f32;
    let cursor_scale = Vec3::new(
        (cursor_r / win_size.w as f32) / QUAD_HALF_W,
        (cursor_r / win_size.h as f32) / QUAD_HALF_H,
        1.0,
    );
    let cursor_mvp = Mat4::from_scale_rotation_translation(
        cursor_scale,
        Quat::IDENTITY,
        Vec3::new(ndc_x, ndc_y, 0.0),
    );

    let Some(target_tex_id) = offscreen_tex.as_ref().map(|(_, t)| t.tex_id()) else { return Ok(()); };

    // A background shader that does not read u_time produces identical
    // output until the camera, size or shader itself changes; cache its
    // quarter-res render and only re-blit it (the expensive fbm/noise
    // fragment pass is skipped). Time-based shaders always redraw.
    let bg_needs_draw = !fullscreen_cover
        && match pipeline.bg_shader {
            Some(ref bg) if bg.uses_time || bg.uses_cam_speed => true,
            Some(_) => !pipeline.bg_cache_key.as_ref().is_some_and(|k| {
                k.matches(
                    bg_buf_size.w,
                    bg_buf_size.h,
                    pipeline.bg_generation,
                    cam_yaw,
                    cam_pitch,
                    cam_dist,
                    cam_pos,
                )
            }),
            None => false,
        };
    if bg_needs_draw {
        pipeline.bg_cache_key = Some(BgCacheKey {
            w: bg_buf_size.w,
            h: bg_buf_size.h,
            generation: pipeline.bg_generation,
            yaw: cam_yaw,
            pitch: cam_pitch,
            dist: cam_dist,
            pos: cam_pos,
        });
    }

    renderer.with_context(|gl| unsafe {
        gl.disable(glow::SCISSOR_TEST);
        gl.disable(glow::CULL_FACE);
        gl.disable(glow::DEPTH_TEST);

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.fbo));
        let Some(nz_target) = std::num::NonZeroU32::new(target_tex_id) else { gl.bind_framebuffer(glow::FRAMEBUFFER, None); return; };
        if pipeline.fbo_attached_tex != Some(target_tex_id) {
            let native_target = glow::NativeTexture(nz_target);
            gl.framebuffer_texture_2d(
                glow::FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(native_target),
                0,
            );
            pipeline.fbo_attached_tex = Some(target_tex_id);
        }

        if !fullscreen_cover && pipeline.bg_shader.is_some() {
            let bg = pipeline.bg_shader.as_ref().unwrap();
            if bg_needs_draw {
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.bg_fbo));
            let Some(nz_bg) = bg_tex_id.and_then(std::num::NonZeroU32::new) else { gl.bind_framebuffer(glow::FRAMEBUFFER, None); return; };
            if pipeline.bg_fbo_attached_tex != bg_tex_id {
                let native_bg = glow::NativeTexture(nz_bg);
                gl.framebuffer_texture_2d(
                    glow::FRAMEBUFFER,
                    glow::COLOR_ATTACHMENT0,
                    glow::TEXTURE_2D,
                    Some(native_bg),
                    0,
                );
                pipeline.bg_fbo_attached_tex = bg_tex_id;
            }
            gl.viewport(0, 0, bg_buf_size.w, bg_buf_size.h);
            gl.disable(glow::BLEND);

            gl.use_program(Some(bg.program));
            gl.bind_vertex_array(Some(pipeline.bg_vao));
            if let Some(ref loc) = bg.u_time {
                gl.uniform_1_f32(Some(loc), shader_time_secs);
            }
            if let Some(ref loc) = bg.u_resolution {
                gl.uniform_2_f32(Some(loc), bg_buf_size.w as f32, bg_buf_size.h as f32);
            }
            if let Some(ref loc) = bg.u_cam_yaw {
                gl.uniform_1_f32(Some(loc), cam_yaw);
            }
            if let Some(ref loc) = bg.u_cam_pitch {
                gl.uniform_1_f32(Some(loc), cam_pitch);
            }
            if let Some(ref loc) = bg.u_cam_dist {
                gl.uniform_1_f32(Some(loc), cam_dist);
            }
            if let Some(ref loc) = bg.u_cam_pos {
                // Use the effective view eye so zoom stays consistent with
                // the 3D scene and picking.
                gl.uniform_3_f32(Some(loc), eye.x, eye.y, eye.z);
            }
            if let Some(ref loc) = bg.u_y_sign {
                gl.uniform_1_f32(Some(loc), y_sign);
            }
            if let Some(ref loc) = bg.u_cam_vel {
                gl.uniform_3_f32(Some(loc), cam_motion.vel.x, cam_motion.vel.y, cam_motion.vel.z);
            }
            if let Some(ref loc) = bg.u_cam_speed {
                gl.uniform_1_f32(Some(loc), cam_motion.vel.length());
            }
            if let Some(ref loc) = bg.u_move_speed {
                gl.uniform_1_f32(Some(loc), cam_motion.vel.length());
            }
            if let Some(ref loc) = bg.u_cam_ang_vel {
                gl.uniform_2_f32(Some(loc), cam_motion.ang_vel.x, cam_motion.ang_vel.y);
            }
            if let Some(ref loc) = bg.u_cam_dist_vel {
                gl.uniform_1_f32(Some(loc), cam_motion.dist_vel);
            }
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
            gl.bind_vertex_array(None);
            }

            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(pipeline.bg_fbo));
            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(pipeline.fbo));
            gl.blit_framebuffer(
                0,
                0,
                bg_buf_size.w,
                bg_buf_size.h,
                0,
                0,
                win_size.w,
                win_size.h,
                glow::COLOR_BUFFER_BIT,
                glow::LINEAR,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, None);
        } else {
            gl.viewport(0, 0, win_size.w, win_size.h);
            gl.clear_color(bg_color[0], bg_color[1], bg_color[2], 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
        }

        gl.bind_framebuffer(glow::FRAMEBUFFER, Some(pipeline.fbo));
        gl.viewport(0, 0, win_size.w, win_size.h);
        gl.enable(glow::BLEND);
        gl.blend_func(glow::SRC_ALPHA, glow::ONE_MINUS_SRC_ALPHA);

        gl.use_program(Some(pipeline.program));
        gl.bind_vertex_array(Some(pipeline.vao));
        gl.active_texture(glow::TEXTURE0);
        if let Some(ref loc) = pipeline.u_tex {
            gl.uniform_1_i32(Some(loc), 0);
        }
        if let Some(ref loc) = pipeline.u_flip_v {
            gl.uniform_1_f32(Some(loc), flip_v);
        }
        if let Some(ref loc) = pipeline.u_time {
            gl.uniform_1_f32(Some(loc), elapsed_secs);
        }

        // Overview: dim only the backdrop (drawn here, under the windows)
        // so the thumbnails stay bright like in classic exposé views.
        if overview_fade > 0.003 {
            let scrim_mvp = Mat4::from_scale_rotation_translation(
                Vec3::new(1.0 / QUAD_HALF_W, 1.0 / QUAD_HALF_H, 1.0),
                Quat::IDENTITY,
                Vec3::ZERO,
            );
            if let Some(ref loc) = pipeline.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &scrim_mvp.to_cols_array());
            }
            if let Some(ref loc) = pipeline.u_mode {
                gl.uniform_1_i32(Some(loc), 4);
            }
            if let Some(ref loc) = pipeline.u_color {
                gl.uniform_3_f32(Some(loc), 0.01, 0.01, 0.03);
            }
            if let Some(ref loc) = pipeline.u_alpha {
                gl.uniform_1_f32(Some(loc), 0.55 * overview_fade);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
        }

        for dc in draw_calls {
            if let Some(ref loc) = pipeline.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &dc.mvp.to_cols_array());
            }
            if let Some(ref loc) = pipeline.u_alpha {
                gl.uniform_1_f32(Some(loc), dc.alpha);
            }
            if let Some(ref loc) = pipeline.u_focus {
                gl.uniform_1_f32(Some(loc), dc.focus);
            }
            if let Some(ref loc) = pipeline.u_hover {
                gl.uniform_1_f32(Some(loc), dc.hover);
            }
            if let Some(ref loc) = pipeline.u_aspect {
                gl.uniform_1_f32(Some(loc), dc.aspect);
            }

            if let Some(nz_id) = dc.tex_id {
                let native_tex = glow::NativeTexture(nz_id);
                gl.bind_texture(glow::TEXTURE_2D, Some(native_tex));
                if let Some(ref loc) = pipeline.u_mode {
                    gl.uniform_1_i32(Some(loc), 1);
                }
            } else if let Some(ref loc) = pipeline.u_mode {
                gl.uniform_1_i32(Some(loc), 0);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
        }

        if is_tty && draw_cursor {
            if let Some(ref loc) = pipeline.u_mvp {
                gl.uniform_matrix_4_f32_slice(Some(loc), false, &cursor_mvp.to_cols_array());
            }
            if let Some(ref loc) = pipeline.u_mode {
                gl.uniform_1_i32(Some(loc), 2);
            }
            gl.draw_elements(glow::TRIANGLES, 6, glow::UNSIGNED_INT, 0);
        }

        gl.bind_texture(glow::TEXTURE_2D, None);
        gl.bind_vertex_array(None);
        gl.use_program(None);
        gl.bind_framebuffer(glow::FRAMEBUFFER, None);
        // Deliberately no glGetError polling here: on many drivers a
        // synchronous error query stalls the pipeline until the GPU
        // drains, which was a significant per-frame cost at high fps.
    })?;

    Ok(())
}