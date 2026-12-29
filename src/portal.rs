//! Minimal xdg-desktop-portal ScreenCast backend for dimwm.
//!
//! Discord (Chromium) and Firefox share the screen on Wayland through
//! `org.freedesktop.portal.ScreenCast`. There is no portal backend for dimwm
//! installed, so this module exposes `org.freedesktop.impl.portal.desktop.dimwm`
//! and publishes a PipeWire Video/Source node fed by the compositor's frames.

use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, SyncSender},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::Connection;

const PORTAL_BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.dimwm";
const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const CAST_FPS: u32 = 30;

struct ActiveCast {
    tx: SyncSender<Arc<Vec<u8>>>,
    child: Child,
    width: i32,
    height: i32,
    node_id: u32,
    serial: u64,
}

impl Drop for ActiveCast {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        // The writer thread notices the closed channel / killed stdin and exits.
    }
}

struct SessionData {
    cursor_mode: u32,
    source_type: u32,
    active: Option<ActiveCast>,
}

struct HubInner {
    sessions: HashMap<String, SessionData>,
    next_stream: u64,
}

#[derive(Clone)]
pub(crate) struct ScreenCastHub {
    inner: Arc<Mutex<HubInner>>,
    display_size: Arc<Mutex<(i32, i32)>>,
}

impl ScreenCastHub {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                sessions: HashMap::new(),
                next_stream: 0,
            })),
            display_size: Arc::new(Mutex::new((0, 0))),
        }
    }

    pub fn set_display_size(&self, w: i32, h: i32) {
        if w > 0 && h > 0 {
            *self.display_size.lock().unwrap_or_else(|e| e.into_inner()) = (w, h);
        }
    }

    pub fn active(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .values()
            .any(|s| s.active.is_some())
    }

    /// Size expected by the first active cast stream, if any.
    pub fn capture_size(&self) -> Option<(i32, i32)> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .sessions
            .values()
            .find_map(|s| s.active.as_ref().map(|a| (a.width, a.height)))
    }

    /// Push one captured RGBA frame to all active sessions matching its size.
    pub fn push_frame(&self, rgba: Vec<u8>, w: i32, h: i32) {
        let frame = Arc::new(rgba);
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for session in guard.sessions.values() {
            let Some(cast) = session.active.as_ref() else {
                continue;
            };
            if cast.width == w && cast.height == h {
                let _ = cast.tx.try_send(frame.clone());
            }
        }
    }

    fn create_session(&self, path: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.sessions.entry(path.to_string()).or_insert(SessionData {
            // Portals default to embedded cursor when not specified.
            cursor_mode: 2,
            source_type: 1,
            active: None,
        });
    }

    fn select_sources(&self, path: &str, cursor_mode: u32, source_type: u32) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(session) = guard.sessions.get_mut(path) else {
            return false;
        };
        // We advertise Hidden(1) and Embedded(2); metadata is not implemented,
        // so fall back to embedded for anything else.
        session.cursor_mode = if cursor_mode & 1 != 0 && cursor_mode & 2 == 0 {
            1
        } else {
            2
        };
        session.source_type = if source_type & 1 != 0 { 1 } else { source_type };
        true
    }

    fn start_session(&self, path: &str) -> Result<(u32, u64, i32, i32), String> {
        let (w, h, seq) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(session) = guard.sessions.get(path) else {
                return Err("unknown screencast session".into());
            };
            if let Some(cast) = session.active.as_ref() {
                return Ok((cast.node_id, cast.serial, cast.width, cast.height));
            }
            let (w, h) = *self.display_size.lock().unwrap_or_else(|e| e.into_inner());
            let (w, h) = if w > 0 && h > 0 { (w, h) } else { (1280, 720) };
            let seq = guard.next_stream;
            guard.next_stream += 1;
            (w, h, seq)
        };
        let node_name = format!("dimwm-screen-{}-{seq}", std::process::id());
        // Spawn without holding the hub lock: waiting for the PipeWire node
        // can take a few tens of ms and the compositor must keep rendering.
        let cast = spawn_cast_stream(&node_name, w, h, CAST_FPS)?;
        let info = (cast.node_id, cast.serial, cast.width, cast.height);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(session) = guard.sessions.get_mut(path) {
            if let Some(existing) = session.active.as_ref() {
                return Ok((existing.node_id, existing.serial, existing.width, existing.height));
            }
            session.active = Some(cast);
        }
        Ok(info)
    }

    fn close_session(&self, path: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.sessions.remove(path);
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

fn lookup_pipewire_node(name: &str) -> Option<(u32, u64)> {
    let out = command_output_timeout("pw-cli", &["info", name], Duration::from_millis(500))?;
    let mut id = None;
    let mut serial = None;
    for line in out.lines() {
        let t = line.trim().trim_start_matches('*').trim();
        if let Some(v) = t.strip_prefix("id:") {
            id = v.trim().parse::<u32>().ok();
        }
        if let Some((k, v)) = t.split_once('=') {
            if k.trim() == "object.serial" {
                serial = v.trim().trim_matches('"').parse::<u64>().ok();
            }
        }
    }
    let serial = serial?;
    if serial == 0 {
        return None;
    }
    Some((id?, serial))
}

fn spawn_cast_stream(
    node_name: &str,
    width: i32,
    height: i32,
    fps: u32,
) -> Result<ActiveCast, String> {
    let w = (width & !1).max(2);
    let h = (height & !1).max(2);
    let fps = fps.clamp(1, 60);
    let caps = format!(
        "video/x-raw,format=BGRx,width={w},height={h},framerate={fps}/1"
    );
    let framerate = format!("framerate={fps}/1");
    let stream_props = format!(
        "stream-properties=props,media.class=Video/Source,node.name={node_name},node.description=dimwm-screen-capture"
    );
    let log = fs::File::create("/tmp/dimwm_screencast.log")
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());
    let mut child = Command::new("gst-launch-1.0")
        .arg("-q")
        // gst-launch expects the pipeline split into individual argv tokens.
        .args([
            "fdsrc",
            "fd=0",
            "!",
            "rawvideoparse",
            &format!("width={w}"),
            &format!("height={h}"),
            "format=rgba",
            &framerate,
            "!",
            "videoconvert",
            "!",
            &caps,
            "!",
            "pipewiresink",
            "mode=provide",
            &stream_props,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|e| format!("failed to spawn gst-launch-1.0: {e}"))?;

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("gst-launch stdin unavailable".into());
    };

    // fdsrc does not produce caps until the first bytes arrive, so push one
    // black frame to make pipewiresink create and publish the PipeWire node.
    let black = vec![0u8; (w as usize) * (h as usize) * 4];
    if stdin.write_all(&black).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return Err("gst-launch exited before first frame".into());
    }
    let _ = stdin.flush();

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut found = None;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            let err = fs::read_to_string("/tmp/dimwm_screencast.log").unwrap_or_default();
            return Err(format!(
                "gst-launch exited on startup ({status}): {}",
                err.trim()
            ));
        }
        if let Some(info) = lookup_pipewire_node(node_name) {
            found = Some(info);
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    let Some((node_id, serial)) = found else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("timed out waiting for PipeWire screencast node".into());
    };

    let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(2);
    let writer_res = thread::Builder::new()
        .name("dimwm-cast-writer".into())
        .spawn(move || writer_loop(stdin, rx));
    if let Err(err) = writer_res {
        let _ = child.kill();
        let _ = child.wait();
        return Err(format!("failed to start cast writer: {err}"));
    }

    println!(
        "[dimwm] screencast stream ready: {}x{}@{} node {} serial {}",
        w, h, fps, node_id, serial
    );
    Ok(ActiveCast {
        tx,
        child,
        width: w,
        height: h,
        node_id,
        serial,
    })
}

fn writer_loop(mut stdin: ChildStdin, rx: mpsc::Receiver<Arc<Vec<u8>>>) {
    while let Ok(frame) = rx.recv() {
        if stdin.write_all(frame.as_slice()).is_err() {
            break;
        }
        let _ = stdin.flush();
    }
}

fn result_map(pairs: Vec<(&str, OwnedValue)>) -> HashMap<String, OwnedValue> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn option_u32(options: &HashMap<String, OwnedValue>, key: &str) -> Option<u32> {
    options.get(key).and_then(|v| u32::try_from(v).ok())
}

struct ScreenCastIface {
    hub: ScreenCastHub,
    conn: Arc<OnceLock<Connection>>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastIface {
    async fn create_session(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let path = session_handle.to_string();
        self.hub.create_session(&path);
        if let Some(conn) = self.conn.get() {
            let _ = conn
                .object_server()
                .at(
                    path.clone(),
                    SessionIface {
                        hub: self.hub.clone(),
                        path: path.clone(),
                    },
                )
                .await;
            let _ = conn
                .object_server()
                .at(_handle.to_string(), RequestIface)
                .await;
        }
        Ok((0, HashMap::new()))
    }

    async fn select_sources(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let path = session_handle.to_string();
        let types = option_u32(&options, "types").unwrap_or(1);
        if types != 0 && types & 1 == 0 {
            // Only monitor capture is supported.
            return Ok((1, HashMap::new()));
        }
        let cursor_mode = option_u32(&options, "cursor_mode").unwrap_or(2);
        if !self.hub.select_sources(&path, cursor_mode, types) {
            return Ok((2, HashMap::new()));
        }
        Ok((0, HashMap::new()))
    }

    async fn start(
        &self,
        _handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        _app_id: String,
        _parent_window: String,
        _options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<(u32, HashMap<String, OwnedValue>)> {
        let path = session_handle.to_string();
        let (node_id, serial, w, h) = match self.hub.start_session(&path) {
            Ok(v) => v,
            Err(err) => {
                eprintln!("[dimwm] screencast start failed: {err}");
                return Ok((2, HashMap::new()));
            }
        };
        let mut props: HashMap<String, Value<'static>> = HashMap::new();
        props.insert("position".into(), Value::new((0i32, 0i32)));
        props.insert("size".into(), Value::new((w, h)));
        props.insert("source_type".into(), Value::new(1u32));
        props.insert("pipewire-serial".into(), Value::new(serial));
        let streams: Vec<(u32, HashMap<String, Value<'static>>)> = vec![(node_id, props)];
        let streams = Value::new(streams)
            .try_to_owned()
            .map_err(|e| zbus::fdo::Error::Failed(format!("streams encode failed: {e}")))?;
        Ok((
            0,
            result_map(vec![
                ("streams", streams),
                ("persist_mode", OwnedValue::from(0u32)),
            ]),
        ))
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        1 // MONITOR
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        1 | 2 // HIDDEN | EMBEDDED
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        6
    }
}

struct SessionIface {
    hub: ScreenCastHub,
    path: String,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
impl SessionIface {
    async fn close(&self) -> zbus::fdo::Result<()> {
        self.hub.close_session(&self.path);
        Ok(())
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        1
    }
}

struct RequestIface;

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl RequestIface {
    async fn close(&self) -> zbus::fdo::Result<()> {
        Ok(())
    }
}

fn ensure_portal_files() {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let data_dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".local/share"));
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| home.join(".config"));

    let portals_dir = data_dir.join("xdg-desktop-portal/portals");
    if fs::create_dir_all(&portals_dir).is_ok() {
        let portal_file = portals_dir.join("dimwm.portal");
        let content = format!(
            "[portal]\nDBusName={PORTAL_BUS_NAME}\nInterfaces=org.freedesktop.impl.portal.ScreenCast;\n"
        );
        let old = fs::read_to_string(&portal_file).unwrap_or_default();
        if old != content {
            let _ = fs::write(&portal_file, content);
        }
    }

    let conf_dir = config_dir.join("xdg-desktop-portal");
    if fs::create_dir_all(&conf_dir).is_err() {
        return;
    }
    let conf_path = conf_dir.join("portals.conf");
    let old = fs::read_to_string(&conf_path).unwrap_or_default();
    let new = upsert_screencast_backend(&old);
    if new != old {
        let _ = fs::write(&conf_path, new);
    }
}

fn upsert_screencast_backend(existing: &str) -> String {
    let canonical = "org.freedesktop.impl.portal.ScreenCast=dimwm;";
    if existing.trim().is_empty() {
        return format!("[preferred]\ndefault=gtk\n{canonical}\n");
    }
    let mut out = String::new();
    let mut inserted = false;
    let mut seen_preferred = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("org.freedesktop.impl.portal.screencast")
            && trimmed.contains('=')
        {
            if !inserted {
                out.push_str(canonical);
                out.push('\n');
                inserted = true;
            }
            continue;
        }
        if lower == "[preferred]" {
            seen_preferred = true;
        }
        out.push_str(line);
        out.push('\n');
        if lower == "[preferred]" && !inserted {
            out.push_str(canonical);
            out.push('\n');
            inserted = true;
        }
    }
    if !inserted {
        if !seen_preferred {
            out.push_str("[preferred]\n");
        }
        out.push_str(canonical);
        out.push('\n');
    }
    out
}

pub(crate) fn start() -> ScreenCastHub {
    let hub = ScreenCastHub::new();
    let thread_hub = hub.clone();
    thread::Builder::new()
        .name("dimwm-portal".into())
        .spawn(move || {
            ensure_portal_files();
            loop {
                let res = async_io::block_on(portal_main(thread_hub.clone()));
                if let Err(err) = res {
                    eprintln!("[dimwm] screencast portal backend error: {err}");
                }
                thread::sleep(Duration::from_secs(2));
            }
        })
        .ok();
    hub
}

async fn portal_main(hub: ScreenCastHub) -> zbus::Result<()> {
    let conn = Connection::session().await?;
    let conn_cell = Arc::new(OnceLock::new());
    conn.object_server()
        .at(
            PORTAL_OBJECT_PATH,
            ScreenCastIface {
                hub,
                conn: conn_cell.clone(),
            },
        )
        .await?;
    conn.request_name(PORTAL_BUS_NAME).await?;
    let _ = conn_cell.set(conn);
    std::future::pending::<()>().await;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::upsert_screencast_backend;

    #[test]
    fn portal_config_replaces_bad_screencast_key() {
        let old = "[preferred]\ndefault=gtk\norg.freedesktop.impl.portal.Screencast=gnome;gtk;\norg.freedesktop.impl.portal.Screenshot=gnome;gtk;\n";
        let new = upsert_screencast_backend(old);
        assert!(new.contains("org.freedesktop.impl.portal.ScreenCast=dimwm;"));
        assert!(!new.to_ascii_lowercase().contains("screencast=gnome"));
        assert!(new.contains("Screenshot=gnome;gtk;"));
    }

    #[test]
    fn portal_config_inserts_backend_when_missing() {
        let old = "[preferred]\ndefault=gtk\n";
        let new = upsert_screencast_backend(old);
        assert!(new.starts_with("[preferred]\n"));
        assert!(new.contains("default=gtk\n"));
        assert!(new.contains("org.freedesktop.impl.portal.ScreenCast=dimwm;\n"));
        assert_eq!(new.matches("org.freedesktop.impl.portal.ScreenCast").count(), 1);
    }
}
