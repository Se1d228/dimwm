//! Optional per-shader ambient audio.
//!
//! For a shader at `dir/name.glsl`, dimwm looks for:
//!   - `dir/name.once.ogg` — played once when the shader becomes active
//!   - `dir/name.loop.ogg` — looped while the shader is active
//!
//! Missing files are simply skipped. Playback runs on a background thread so
//! the compositor loop never blocks on audio startup.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender},
    thread,
    time::{Duration, Instant},
};

use crate::config::AudioServer;

enum CommandMsg {
    Set {
        loop_path: Option<PathBuf>,
        once_path: Option<PathBuf>,
        server: AudioServer,
    },
}

pub(crate) struct AmbientPlayer {
    tx: Sender<CommandMsg>,
}

impl AmbientPlayer {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("dimwm-ambient".into())
            .spawn(move || ambient_thread(rx));
        Self { tx }
    }

    /// (Re)start ambient audio for `shader_path`; `None` stops current audio.
    pub fn activate(&self, shader_path: Option<&Path>, server: AudioServer) {
        let (loop_path, once_path) = shader_path
            .map(|p| {
                let l = sound_path(p, "loop");
                let o = sound_path(p, "once");
                (
                    l.is_file().then_some(l),
                    o.is_file().then_some(o),
                )
            })
            .unwrap_or((None, None));
        let _ = self.tx.send(CommandMsg::Set {
            loop_path,
            once_path,
            server,
        });
    }
}

fn sound_path(shader: &Path, kind: &str) -> PathBuf {
    let parent = shader.parent().unwrap_or_else(|| Path::new(""));
    let stem = shader
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    parent.join(format!("{stem}.{kind}.ogg"))
}

fn kill_child(slot: &mut Option<Child>) {
    if let Some(mut child) = slot.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

fn spawn_player(path: &Path, looping: bool, server: AudioServer) -> Option<Child> {
    // ffplay can loop a file gaplessly in one process and handles ogg well.
    let mut ffplay = Command::new("ffplay");
    ffplay.args(["-hide_banner", "-loglevel", "quiet", "-nodisp", "-autoexit"]);
    if looping {
        ffplay.arg("-loop").arg("0");
    }
    ffplay
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Ok(child) = ffplay.spawn() {
        return Some(child);
    }

    // Fallback to the configured audio backend's native player. For loops the
    // controller thread restarts the process whenever it exits.
    let mut fallback = match server {
        AudioServer::PipeWire => Command::new("pw-play"),
        AudioServer::PulseAudio => Command::new("paplay"),
    };
    fallback
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    fallback.spawn().ok()
}

fn ambient_thread(rx: Receiver<CommandMsg>) {
    let mut loop_path: Option<PathBuf> = None;
    let mut loop_child: Option<Child> = None;
    let mut once_child: Option<Child> = None;
    let mut server = AudioServer::PipeWire;
    let mut next_loop_attempt = Instant::now();

    loop {
        let timeout = if loop_path.is_some() {
            Duration::from_millis(85)
        } else {
            Duration::from_millis(500)
        };
        match rx.recv_timeout(timeout) {
            Ok(CommandMsg::Set {
                loop_path: new_loop,
                once_path,
                server: new_server,
            }) => {
                kill_child(&mut loop_child);
                kill_child(&mut once_child);
                loop_path = new_loop;
                server = new_server;
                next_loop_attempt = Instant::now();
                if let Some(path) = loop_path.as_ref() {
                    loop_child = spawn_player(path, true, server);
                    next_loop_attempt = Instant::now() + Duration::from_millis(250);
                }
                if let Some(path) = once_path.as_ref() {
                    once_child = spawn_player(path, false, server);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                kill_child(&mut loop_child);
                kill_child(&mut once_child);
                return;
            }
        }

        if let Some(ref mut child) = once_child {
            if let Ok(Some(_)) = child.try_wait() {
                once_child = None;
            }
        }
        if let Some(ref mut child) = loop_child {
            if let Ok(Some(_)) = child.try_wait() {
                loop_child = None;
            }
        }
        if loop_child.is_none() && loop_path.is_some() && Instant::now() >= next_loop_attempt {
            if let Some(path) = loop_path.as_ref() {
                loop_child = spawn_player(path, true, server);
            }
            next_loop_attempt = Instant::now() + Duration::from_millis(300);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sound_path;
    use std::path::Path;

    #[test]
    fn resolves_shader_ambient_paths() {
        let shader = Path::new("/tmp/shaders/aurora.glsl");
        assert_eq!(
            sound_path(shader, "once"),
            Path::new("/tmp/shaders/aurora.once.ogg")
        );
        assert_eq!(
            sound_path(shader, "loop"),
            Path::new("/tmp/shaders/aurora.loop.ogg")
        );
    }
}
