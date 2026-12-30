use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Physical, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::XdgToplevelSurfaceData,
    },
};
use zbus::{
    blocking::{Connection, Proxy},
    zvariant::{OwnedValue, Value},
};

use crate::{
    config::AudioServer,
    render::glyph_8x8,
    scene::Window3D,
};

// ---------------------------------------------------------------------------
// System state polled by worker threads
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RgbaIcon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TrayItem {
    pub service: String,
    pub path: String,
    pub interface: String,
    pub title: String,
    pub status: String,
    pub icon_name: Option<String>,
    pub icon_theme_path: Option<String>,
    pub pixmap: Option<RgbaIcon>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NetKind {
    None,
    Wifi,
    Ethernet,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct NetworkInfo {
    pub kind: NetKind,
    pub connected: bool,
    pub connecting: bool,
    pub connection: String,
}

impl Default for NetworkInfo {
    fn default() -> Self {
        Self {
            kind: NetKind::None,
            connected: false,
            connecting: false,
            connection: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct AudioInfo {
    pub available: bool,
    pub volume: i32,
    pub muted: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BatteryInfo {
    pub present: bool,
    pub percent: i32,
    pub charging: bool,
    pub status: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BrightnessInfo {
    pub available: bool,
    pub percent: i32,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SystemData {
    pub tray: Vec<TrayItem>,
    pub network: NetworkInfo,
    pub audio: AudioInfo,
    pub brightness: BrightnessInfo,
    pub battery: BatteryInfo,
}

#[derive(Clone, Debug)]
pub(crate) struct DesktopEntry {
    pub name: String,
    pub exec: String,
    pub icon: Option<String>,
    pub app_id: String,
    pub terminal: bool,
}

enum TrayCommand {
    Activate {
        service: String,
        path: String,
        interface: String,
        x: i32,
        y: i32,
    },
    ContextMenu {
        service: String,
        path: String,
        interface: String,
        x: i32,
        y: i32,
    },
}

pub(crate) struct RingMonitor {
    data: Arc<Mutex<SystemData>>,
    version: Arc<AtomicU64>,
    tray_tx: Sender<TrayCommand>,
    active: Arc<AtomicBool>,
    wake_poll: Sender<()>,
    audio_server: Arc<AtomicU8>,
}

impl RingMonitor {
    pub fn start(audio_server: AudioServer) -> Self {
        let data = Arc::new(Mutex::new(SystemData::default()));
        let version = Arc::new(AtomicU64::new(0));
        let active = Arc::new(AtomicBool::new(false));
        let audio_server = Arc::new(AtomicU8::new(audio_server.code()));
        let (tray_tx, tray_rx) = mpsc::channel();
        let (wake_poll, poll_rx) = mpsc::channel::<()>();

        {
            let data = data.clone();
            let version = version.clone();
            let active = active.clone();
            let audio_server = audio_server.clone();
            thread::spawn(move || {
                let mut first = true;
                loop {
                    if !first && !active.load(Ordering::Acquire) {
                        // Ring menu is closed: avoid spawning nmcli/pactl/etc.
                        // during games or idle desktop use. Block until opened.
                        match poll_rx.recv() {
                            Ok(()) => {}
                            Err(_) => return,
                        }
                        while poll_rx.try_recv().is_ok() {}
                        if !active.load(Ordering::Acquire) {
                            continue;
                        }
                    }
                    first = false;
                    // Poll independent sources separately and update the
                    // snapshot as soon as each result is available. External
                    // helpers (nmcli/pactl/wpctl) can occasionally hang; a
                    // hung audio daemon must not freeze brightness, battery
                    // and network values too.
                    let mut changed = false;
                    if let Some(network) = poll_network() {
                        let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.network != network {
                            guard.network = network;
                            changed = true;
                        }
                    }
                    if let Some(brightness) = poll_brightness() {
                        let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.brightness != brightness {
                            guard.brightness = brightness;
                            changed = true;
                        }
                    }
                    if let Some(battery) = poll_battery() {
                        let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.battery != battery {
                            guard.battery = battery;
                            changed = true;
                        }
                    }
                    if changed {
                        version.fetch_add(1, Ordering::Release);
                    }
                    let server = AudioServer::from_code(audio_server.load(Ordering::Acquire));
                    if let Some(audio) = poll_audio(server) {
                        let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.audio != audio {
                            guard.audio = audio;
                            version.fetch_add(1, Ordering::Release);
                        }
                    }
                    match poll_rx.recv_timeout(Duration::from_millis(1200)) {
                        Ok(()) => {
                            while poll_rx.try_recv().is_ok() {}
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        }

        {
            let data = data.clone();
            let version = version.clone();
            let active = active.clone();
            thread::spawn(move || tray_thread(data, version, tray_rx, active));
        }

        Self {
            data,
            version,
            tray_tx,
            active,
            wake_poll,
            audio_server,
        }
    }

    pub fn set_audio_server(&self, server: AudioServer) {
        self.audio_server.store(server.code(), Ordering::Release);
        let _ = self.wake_poll.send(());
    }

    pub fn set_active(&self, active: bool) {
        let was = self.active.swap(active, Ordering::AcqRel);
        if active && !was {
            let _ = self.wake_poll.send(());
        }
    }

    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> SystemData {
        self.data.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn send_tray(&self, service: &str, path: &str, interface: &str, right: bool, x: i32, y: i32) {
        let cmd = if right {
            TrayCommand::ContextMenu {
                service: service.to_string(),
                path: path.to_string(),
                interface: interface.to_string(),
                x,
                y,
            }
        } else {
            TrayCommand::Activate {
                service: service.to_string(),
                path: path.to_string(),
                interface: interface.to_string(),
                x,
                y,
            }
        };
        let _ = self.tray_tx.send(cmd);
    }
}

fn command_output(cmd: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(cmd)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_millis(900);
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

fn poll_network() -> Option<NetworkInfo> {
    let out = command_output(
        "nmcli",
        &["-t", "-f", "TYPE,STATE,CONNECTION", "device", "status"],
    )?;

    let mut best: Option<(u8, NetKind, String)> = None;
    let mut connecting = false;
    for line in out.lines() {
        let mut parts = line.splitn(3, ':');
        let dev_type = parts.next().unwrap_or("").to_ascii_lowercase();
        let state = parts.next().unwrap_or("").to_ascii_lowercase();
        let connection = parts.next().unwrap_or("").replace("\\:", ":");
        if state == "connecting" || state == "connected (externally)" || state.contains("configuring") {
            connecting = true;
        }
        if state != "connected" && state != "connected (externally)" {
            continue;
        }
        let kind = if dev_type.contains("wifi") || dev_type.contains("wireless") {
            NetKind::Wifi
        } else if dev_type.contains("ethernet") {
            NetKind::Ethernet
        } else {
            NetKind::Other
        };
        let priority = match kind {
            NetKind::Wifi => 3,
            NetKind::Ethernet => 2,
            NetKind::Other => 1,
            NetKind::None => 0,
        };
        if best.as_ref().map_or(true, |(p, _, _)| priority > *p) {
            best = Some((priority, kind, connection));
        }
    }

    if let Some((_, kind, connection)) = best {
        Some(NetworkInfo {
            kind,
            connected: true,
            connecting: false,
            connection,
        })
    } else {
        Some(NetworkInfo {
            kind: NetKind::None,
            connected: false,
            connecting,
            connection: String::new(),
        })
    }
}

fn parse_percent(out: &str) -> Option<i32> {
    let idx = out.find('%')?;
    let bytes = out.as_bytes();
    let mut start = idx;
    while start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
        start -= 1;
    }
    let text = &out[start..idx];
    text.parse::<f32>().ok().map(|v| v.round() as i32)
}

fn poll_audio(server: AudioServer) -> Option<AudioInfo> {
    match server {
        AudioServer::PulseAudio => {
            let vol = command_output("pactl", &["get-sink-volume", "@DEFAULT_SINK@"])?;
            let volume = parse_percent(&vol).unwrap_or(0).clamp(0, 150);
            let muted = command_output("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])
                .map(|s| s.to_ascii_lowercase().contains("mute: yes"))
                .unwrap_or(false);
            Some(AudioInfo {
                available: true,
                volume,
                muted,
            })
        }
        AudioServer::PipeWire => {
            let out = command_output("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"])?;
            let muted = out.to_ascii_uppercase().contains("MUTED");
            let volume = out
                .split(':')
                .nth(1)
                .and_then(|s| s.split_whitespace().next())
                .and_then(|s| s.parse::<f32>().ok())
                .map(|v| (v * 100.0).round() as i32)
                .unwrap_or(0)
                .clamp(0, 150);
            Some(AudioInfo {
                available: true,
                volume,
                muted,
            })
        }
    }
}

fn poll_brightness() -> Option<BrightnessInfo> {
    if let Some(out) = command_output("brightnessctl", &["-m"]) {
        let fields: Vec<&str> = out.trim().split(',').collect();
        if fields.len() >= 4 {
            if let (Ok(cur), Ok(max)) = (
                fields[2].trim().parse::<f32>(),
                fields[3].trim().parse::<f32>(),
            ) {
                if max > 0.0 {
                    return Some(BrightnessInfo {
                        available: true,
                        percent: ((cur / max) * 100.0).round().clamp(0.0, 100.0) as i32,
                    });
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir("/sys/class/backlight") else {
        return Some(BrightnessInfo::default());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(cur) = read_trimmed(&path.join("brightness")).and_then(|s| s.parse::<f32>().ok())
        else {
            continue;
        };
        let Some(max) = read_trimmed(&path.join("max_brightness"))
            .and_then(|s| s.parse::<f32>().ok())
        else {
            continue;
        };
        if max > 0.0 {
            return Some(BrightnessInfo {
                available: true,
                percent: ((cur / max) * 100.0).round().clamp(0.0, 100.0) as i32,
            });
        }
    }
    Some(BrightnessInfo::default())
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn poll_battery() -> Option<BatteryInfo> {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return Some(BatteryInfo::default());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if read_trimmed(&path.join("type")).as_deref() != Some("Battery") {
            continue;
        }
        let percent = read_trimmed(&path.join("capacity"))
            .and_then(|s| s.parse::<i32>().ok())
            .or_else(|| {
                let now = read_trimmed(&path.join("energy_now"))
                    .or_else(|| read_trimmed(&path.join("charge_now")))
                    .and_then(|s| s.parse::<f32>().ok())?;
                let full = read_trimmed(&path.join("energy_full"))
                    .or_else(|| read_trimmed(&path.join("charge_full")))
                    .and_then(|s| s.parse::<f32>().ok())?;
                if full > 0.0 {
                    Some(((now / full) * 100.0).round() as i32)
                } else {
                    None
                }
            });
        let Some(percent) = percent else { continue };
        let status = read_trimmed(&path.join("status")).unwrap_or_default();
        let charging = status.eq_ignore_ascii_case("Charging")
            || status.eq_ignore_ascii_case("Full");
        return Some(BatteryInfo {
            present: true,
            percent: percent.clamp(0, 100),
            charging,
            status,
        });
    }
    Some(BatteryInfo::default())
}

// ---------------------------------------------------------------------------
// StatusNotifierItem tray (zbus, background thread)
// ---------------------------------------------------------------------------

struct SniWatcher {
    items: Arc<Mutex<Vec<String>>>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl SniWatcher {
    fn register_status_notifier_item(
        &self,
        service: String,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let raw = service.trim();
        if raw.is_empty() {
            return Ok(());
        }
        let entry = if raw.starts_with('/') {
            let Some(sender) = header.sender() else {
                return Err(zbus::fdo::Error::Failed("missing sender".into()));
            };
            format!("{sender}{raw}")
        } else if raw.contains('/') {
            raw.to_string()
        } else {
            format!("{raw}/StatusNotifierItem")
        };
        let mut guard = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|e| e == &entry) {
            guard.push(entry);
        }
        Ok(())
    }

    fn register_status_notifier_host(&self, _service: String) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }
}

fn setup_sni_watcher(conn: &Connection) -> Option<Arc<Mutex<Vec<String>>>> {
    // RequestName returns InQueue as Ok too in zbus unless DoNotQueue is set.
    // Without checking the reply, a second monitor (RingMenu vs RadialMenu)
    // or a stale queued request could think it owns the watcher and end up
    // with an always-empty local item list.
    let reply = conn.request_name_with_flags(
        "org.kde.StatusNotifierWatcher",
        zbus::fdo::RequestNameFlags::DoNotQueue.into(),
    );
    if !matches!(
        reply,
        Ok(zbus::fdo::RequestNameReply::PrimaryOwner)
            | Ok(zbus::fdo::RequestNameReply::AlreadyOwner)
    ) {
        // Another watcher already owns the name; act as a host against it.
        return None;
    }
    let items = Arc::new(Mutex::new(Vec::new()));
    let watcher = SniWatcher {
        items: items.clone(),
    };
    if conn
        .object_server()
        .at("/StatusNotifierWatcher", watcher)
        .is_ok()
    {
        Some(items)
    } else {
        None
    }
}

fn tray_thread(
    data: Arc<Mutex<SystemData>>,
    version: Arc<AtomicU64>,
    rx: Receiver<TrayCommand>,
    active: Arc<AtomicBool>,
) {
    loop {
        let conn = match Connection::session() {
            Ok(c) => c,
            Err(_) => {
                thread::sleep(Duration::from_secs(3));
                if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                    return;
                }
                continue;
            }
        };
        let local_items = setup_sni_watcher(&conn);
        run_tray(&conn, &data, &version, &rx, &active, local_items.as_ref());
        thread::sleep(Duration::from_millis(500));
        if matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
            return;
        }
    }
}

fn run_tray(
    conn: &Connection,
    data: &Arc<Mutex<SystemData>>,
    version: &Arc<AtomicU64>,
    rx: &Receiver<TrayCommand>,
    active: &Arc<AtomicBool>,
    local_items: Option<&Arc<Mutex<Vec<String>>>>,
) {
    let Ok(watcher) = Proxy::new(
        conn,
        "org.kde.StatusNotifierWatcher",
        "/StatusNotifierWatcher",
        "org.kde.StatusNotifierWatcher",
    ) else {
        return;
    };
    if local_items.is_none() {
        // We own the watcher service ourselves, so only register as a host
        // when falling back to an external watcher.
        let _: Result<(), _> = watcher.call("RegisterStatusNotifierHost", &("dimwm",));
    }

    let mut last_poll = Instant::now() - Duration::from_secs(2);
    loop {
        while let Ok(cmd) = rx.try_recv() {
            handle_tray_command(conn, cmd);
        }
        let is_active = active.load(Ordering::Acquire);
        if is_active && last_poll.elapsed() >= Duration::from_millis(1000) {
            last_poll = Instant::now();
            let items = fetch_tray_items(conn, &watcher, local_items);
            let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
            if guard.tray != items {
                guard.tray = items;
                drop(guard);
                version.fetch_add(1, Ordering::Release);
            }
        }
        let wait_ms = if is_active { 100 } else { 250 };
        match rx.recv_timeout(Duration::from_millis(wait_ms)) {
            Ok(cmd) => handle_tray_command(conn, cmd),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn handle_tray_command(conn: &Connection, cmd: TrayCommand) {
    let (service, path, interface, method, x, y) = match cmd {
        TrayCommand::Activate {
            service,
            path,
            interface,
            x,
            y,
        } => (service, path, interface, "Activate", x, y),
        TrayCommand::ContextMenu {
            service,
            path,
            interface,
            x,
            y,
        } => (service, path, interface, "ContextMenu", x, y),
    };
    for iface in [interface.as_str(), "org.kde.StatusNotifierItem", "org.freedesktop.StatusNotifierItem"] {
        let Ok(proxy) = Proxy::new(conn, service.as_str(), path.as_str(), iface) else {
            continue;
        };
        let result: Result<(), _> = proxy.call(method, &(x, y));
        if result.is_ok() {
            break;
        }
    }
}

fn fetch_tray_items(
    conn: &Connection,
    watcher: &Proxy<'_>,
    local_items: Option<&Arc<Mutex<Vec<String>>>>,
) -> Vec<TrayItem> {
    let mut registered: Vec<String> = if let Some(local) = local_items {
        local.lock().unwrap_or_else(|e| e.into_inner()).clone()
    } else {
        watcher
            .get_property::<Vec<String>>("RegisteredStatusNotifierItems")
            .unwrap_or_default()
    };
    if registered.is_empty() && local_items.is_none() {
        if let Ok(val) = watcher.get_property::<OwnedValue>("RegisteredStatusNotifierItems") {
            if let Value::Array(arr) = &*val {
                for item in arr.inner() {
                    if let Value::Str(s) = item {
                        registered.push(s.to_string());
                    }
                }
            }
        }
    }

    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in registered {
        let (service, path) = match entry.split_once('/') {
            Some((service, rest)) => (service.to_string(), format!("/{rest}")),
            None => (entry.clone(), "/StatusNotifierItem".to_string()),
        };
        if service.is_empty() || !seen.insert((service.clone(), path.clone())) {
            continue;
        }
        let mut proxy = None;
        let mut used_iface = "org.kde.StatusNotifierItem";
        for iface in ["org.kde.StatusNotifierItem", "org.freedesktop.StatusNotifierItem"] {
            if let Ok(p) = Proxy::new(conn, service.as_str(), path.as_str(), iface) {
                if p.get_property::<String>("Id")
                    .or_else(|_| p.get_property::<String>("Title"))
                    .is_ok()
                {
                    proxy = Some(p);
                    used_iface = iface;
                    break;
                }
            }
        }
        let Some(proxy) = proxy else { continue };

        let title = proxy
            .get_property::<String>("Title")
            .unwrap_or_default()
            .trim()
            .to_string();
        let id = proxy.get_property::<String>("Id").unwrap_or_default();
        let title = if title.is_empty() { id } else { title };
        let status = proxy.get_property::<String>("Status").unwrap_or_default();
        let icon_name = proxy
            .get_property::<String>("IconName")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let icon_theme_path = proxy
            .get_property::<String>("IconThemePath")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let pixmap = proxy
            .get_property::<OwnedValue>("IconPixmap")
            .ok()
            .and_then(|v| parse_icon_pixmap(&v));
        if title.is_empty() && icon_name.is_none() && pixmap.is_none() {
            continue;
        }
        items.push(TrayItem {
            service: service.clone(),
            path: path.clone(),
            interface: used_iface.to_string(),
            title,
            status,
            icon_name,
            icon_theme_path,
            pixmap,
        });
    }
    // Keep the watcher's registration list intact: a transient D-Bus failure
    // (or an item still starting up) must not permanently erase a registered
    // tray client. Dead entries are simply skipped during rendering.
    items
}

fn parse_icon_pixmap(val: &OwnedValue) -> Option<RgbaIcon> {
    let Value::Array(arr) = &**val else {
        return None;
    };
    let mut best: Option<(u32, u32, Vec<u8>)> = None;
    for item in arr.inner() {
        let Value::Structure(st) = item else { continue };
        let fields = st.fields();
        if fields.len() < 3 {
            continue;
        }
        let Some(width) = value_as_i32(&fields[0]) else {
            continue;
        };
        let Some(height) = value_as_i32(&fields[1]) else {
            continue;
        };
        if width <= 0 || height <= 0 {
            continue;
        }
        let byte_val = fields.iter().rev().find_map(|v| match v {
            Value::Array(a) => a
                .inner()
                .iter()
                .map(value_as_u8)
                .collect::<Option<Vec<u8>>>(),
            _ => None,
        });
        let Some(bytes) = byte_val else { continue };
        let (w, h) = (width as u32, height as u32);
        let need = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        if bytes.len() < need {
            continue;
        }
        let mut rgba = Vec::with_capacity(need);
        let pixels = bytes.chunks_exact(4).take((w * h) as usize).collect::<Vec<_>>();
        // Spec says ARGB32 network order (A,R,G,B), but many toolkits send
        // native little-endian Qt ARGB32 (B,G,R,A). Guess which byte is the
        // alpha channel by looking for fully transparent/opaque samples.
        let first_alpha = pixels
            .iter()
            .filter(|px| px[0] == 0 || px[0] == 255)
            .count();
        let last_alpha = pixels
            .iter()
            .filter(|px| px[3] == 0 || px[3] == 255)
            .count();
        let bgra_native = last_alpha > first_alpha;
        for px in pixels {
            if bgra_native {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            } else {
                rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
            }
        }
        let area = w * h;
        if best.as_ref().map_or(true, |(bw, bh, _)| area > *bw * *bh) {
            best = Some((w, h, rgba));
        }
    }
    best.map(|(width, height, rgba)| RgbaIcon {
        width,
        height,
        rgba,
    })
}

fn value_as_i32(v: &Value<'_>) -> Option<i32> {
    match v {
        Value::I32(n) => Some(*n),
        Value::U32(n) => i32::try_from(*n).ok(),
        Value::I16(n) => Some(*n as i32),
        Value::I64(n) => i32::try_from(*n).ok(),
        _ => None,
    }
}

fn value_as_u8(v: &Value<'_>) -> Option<u8> {
    match v {
        Value::U8(n) => Some(*n),
        Value::I16(n) => u8::try_from(*n).ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Desktop entries + icon theme lookup
// ---------------------------------------------------------------------------

fn desktop_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            dirs.push(PathBuf::from(&home).join(".local/share/applications"));
        }
    }
    if let Ok(data_dirs) = std::env::var("XDG_DATA_DIRS") {
        for d in data_dirs.split(':').filter(|s| !s.is_empty()) {
            dirs.push(PathBuf::from(d).join("applications"));
        }
    }
    if dirs.is_empty() {
        dirs.push(PathBuf::from("/usr/local/share/applications"));
        dirs.push(PathBuf::from("/usr/share/applications"));
    }
    // Flatpak system/user exports are not always in XDG_DATA_DIRS.
    if let Ok(home) = std::env::var("HOME") {
        let flatpak = PathBuf::from(home).join(".local/share/flatpak/exports/share/applications");
        if flatpak.is_dir() {
            dirs.push(flatpak);
        }
    }
    let flatpak_sys = PathBuf::from("/var/lib/flatpak/exports/share/applications");
    if flatpak_sys.is_dir() {
        dirs.push(flatpak_sys);
    }
    dirs
}

pub(crate) fn load_desktop_entries() -> Vec<DesktopEntry> {
    let mut out = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    for dir in desktop_dirs() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("desktop") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let app_id = stem.to_string();
            if !seen_ids.insert(app_id.clone()) {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let mut in_entry = false;
            let mut name = None;
            let mut exec = None;
            let mut icon = None;
            let mut dtype = None;
            let mut hidden = false;
            let mut no_display = false;
            let mut terminal = false;
            for raw in content.lines() {
                let line = raw.trim();
                if line.starts_with('[') {
                    in_entry = line.eq_ignore_ascii_case("[Desktop Entry]");
                    continue;
                }
                if !in_entry {
                    continue;
                }
                let Some((k, v)) = line.split_once('=') else {
                    continue;
                };
                match k.trim() {
                    "Name" if name.is_none() => name = Some(v.trim().to_string()),
                    "Exec" if exec.is_none() => exec = Some(v.trim().to_string()),
                    "Icon" if icon.is_none() => {
                        let v = v.trim();
                        if !v.is_empty() {
                            icon = Some(v.to_string());
                        }
                    }
                    "Type" => dtype = Some(v.trim().to_string()),
                    "Hidden" => hidden = v.trim().eq_ignore_ascii_case("true"),
                    "NoDisplay" => no_display = v.trim().eq_ignore_ascii_case("true"),
                    "Terminal" => terminal = v.trim().eq_ignore_ascii_case("true"),
                    _ => {}
                }
            }
            if hidden || no_display {
                continue;
            }
            if let Some(t) = dtype.as_deref() {
                if !t.eq_ignore_ascii_case("Application") {
                    continue;
                }
            }
            let Some(name) = name.filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(exec) = exec.filter(|s| !s.is_empty()) else {
                continue;
            };
            out.push(DesktopEntry {
                name,
                exec: prepare_exec(&exec),
                icon,
                app_id,
                terminal,
            });
        }
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

fn prepare_exec(exec: &str) -> String {
    let mut out = String::with_capacity(exec.len());
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('%') => {
                chars.next();
                out.push('%');
            }
            Some(code)
                if matches!(
                    code,
                    'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm'
                ) =>
            {
                chars.next();
            }
            _ => out.push('%'),
        }
    }
    out.trim().to_string()
}

#[derive(Default)]
pub(crate) struct IconCache {
    icons: HashMap<String, Option<Arc<RgbaIcon>>>,
}

impl IconCache {
    pub fn resolve_path(&mut self, path: &str) -> Option<Arc<RgbaIcon>> {
        if path.is_empty() {
            return None;
        }
        if let Some(hit) = self.icons.get(path) {
            return hit.clone();
        }
        let loaded = load_icon_file(Path::new(path)).map(Arc::new);
        self.icons.insert(path.to_string(), loaded.clone());
        loaded
    }

    pub fn resolve_name(&mut self, name: &str) -> Option<Arc<RgbaIcon>> {
        if name.is_empty() {
            return None;
        }
        if let Some(hit) = self.icons.get(name) {
            return hit.clone();
        }
        let loaded = load_icon_by_name(name).map(Arc::new);
        self.icons.insert(name.to_string(), loaded.clone());
        loaded
    }
}

fn load_icon_file(path: &Path) -> Option<RgbaIcon> {
    let bytes = fs::read(path).ok()?;
    let img = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let (width, height) = img.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(RgbaIcon {
        width,
        height,
        rgba: img.into_raw(),
    })
}

fn candidate_icon_dirs() -> &'static [PathBuf] {
    static DIRS: std::sync::OnceLock<Vec<PathBuf>> = std::sync::OnceLock::new();
    DIRS.get_or_init(|| {
        let mut roots = Vec::new();
        if let Ok(home) = std::env::var("HOME") {
            if !home.is_empty() {
                let h = PathBuf::from(home);
                roots.push(h.join(".local/share/icons"));
                roots.push(h.join(".icons"));
                roots.push(h.join(".local/share/flatpak/exports/share/icons"));
            }
        }
        roots.push(PathBuf::from("/usr/share/icons"));
        roots.push(PathBuf::from("/usr/local/share/icons"));
        roots.push(PathBuf::from("/var/lib/flatpak/exports/share/icons"));

        let mut dirs = Vec::new();
        let sizes = [
            "48x48", "64x64", "32x32", "128x128", "256x256", "512x512", "96x96", "72x72",
            "symbolic",
        ];
        let categories = ["apps", "status", "devices", "places", "actions", "categories"];
        for root in &roots {
            let Ok(themes) = fs::read_dir(root) else {
                continue;
            };
            for theme in themes.flatten() {
                let theme_path = theme.path();
                if !theme_path.is_dir() {
                    continue;
                }
                for size in &sizes {
                    for cat in &categories {
                        let d = theme_path.join(size).join(cat);
                        if d.is_dir() {
                            dirs.push(d);
                        }
                    }
                }
                // Some themes keep PNGs directly in <theme>/apps or <theme>/48x48.
                for cat in &categories {
                    let d = theme_path.join(cat);
                    if d.is_dir() {
                        dirs.push(d);
                    }
                }
            }
        }
        for pix in ["/usr/share/pixmaps", "/usr/local/share/pixmaps"] {
            let p = PathBuf::from(pix);
            if p.is_dir() {
                dirs.push(p);
            }
        }
        dirs
    })
}

fn load_icon_by_name(name: &str) -> Option<RgbaIcon> {
    let path = Path::new(name);
    if path.is_absolute() {
        return load_icon_file(path);
    }
    let mut names = vec![name.to_string()];
    if !name.ends_with(".png") {
        names.push(format!("{name}.png"));
    }
    for dir in candidate_icon_dirs() {
        for n in &names {
            let candidate = dir.join(n);
            if candidate.is_file() {
                if let Some(icon) = load_icon_file(&candidate) {
                    return Some(icon);
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Floating 3D panel
// ---------------------------------------------------------------------------

use crate::config::{PanelSide, PanelWidthMode, PANEL_ELEMENTS};

pub(crate) const PANEL_TEXTURE_W: i32 = 2560;
pub(crate) const PANEL_TEXTURE_H: i32 = 1600;
/// Launcher app grid: always two columns (including vertical panels), 8 rows
/// per page. Keep app_page_count() in sync with build_apps_mode().
const PANEL_APPS_COLS: usize = 2;
const PANEL_APPS_ROWS: usize = 8;
/// Height of a single-row horizontal panel: 12px padding + 58px tallest
/// element + 12px padding. A vertical panel uses this same thickness as its
/// width so it is a slim bar instead of a square.
pub(crate) const PANEL_BAR_THICKNESS: i32 = 82;
pub(crate) const PANEL_VERTICAL_WIDTH: i32 = PANEL_BAR_THICKNESS;

/// Per-frame animation snapshot consumed by the rasterizer. All easings are
/// in "appear" space: 0 = hidden, 1 = settled final state, values slightly
/// above 1 mean the characteristic overshoot of a bounce.
#[derive(Clone, Debug)]
pub(crate) struct RingAnim {
    /// Scrim/panel fade-in (0..1, no overshoot).
    pub fade: f32,
    /// Staggered fly-in easings, one per panel element.
    pub open1: Vec<f32>,
    /// Hover springs (underdamped: overshoot = bounce), one per panel element.
    pub hover1: Vec<f32>,
    /// App-panel cell entrances, one per visible entry.
    pub panel_e: Vec<f32>,
    /// 0..1 pulse phase for attention (needs-attention) tray items.
    pub pulse: f32,
}

impl Default for RingAnim {
    fn default() -> Self {
        Self {
            fade: 1.0,
            open1: Vec::new(),
            hover1: Vec::new(),
            panel_e: Vec::new(),
            pulse: 0.5,
        }
    }
}

fn ease_out_back(x: f32) -> f32 {
    let c1 = 1.70158;
    let c3 = c1 + 1.0;
    let t = x.clamp(0.0, 1.0) - 1.0;
    1.0 + c3 * t * t * t + c1 * t * t
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelMode {
    Panel,
    Apps,
    Settings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    Appearance,
    Displays,
    Binds,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PanelStyle {
    pub side: PanelSide,
    pub width_mode: PanelWidthMode,
    pub width: i32,
    pub height: i32,
    pub opacity: f32,
    pub accent: [f32; 3],
    pub bg: [f32; 3],
    pub elements: Vec<String>,
    pub audio_server: AudioServer,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BindRowView {
    pub id: String,
    pub label: String,
    pub keys: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DisplayRowView {
    pub id: String,
    pub active: bool,
    pub mode_label: String,
    pub depth_label: String,
    pub mode_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingSliderKind {
    Audio,
    Brightness,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum PanelHit {
    Launcher,
    Tray(usize),
    Network,
    Audio,
    Brightness,
    Battery,
    Settings,
    SliderAudio,
    SliderBrightness,
    RunningApp(usize),
    AppEntry(usize),
    PagePrev,
    PageNext,
    Back,
    SettingsTab(SettingsTab),
    SetSide(PanelSide),
    SetWidthMode(PanelWidthMode),
    WidthDelta(i32),
    OpacityDelta(f32),
    AccentNext,
    BgNext,
    CycleAudioServer,
    ActivateDisplay(String),
    CycleDisplayMode(String, i32),
    CycleDisplayDepth(String),
    ToggleElement(String),
    MoveElement(String, i32),
    BindRow(usize),
    Panel,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelElementKind {
    Launcher,
    Clock,
    Tray,
    Network,
    Audio,
    Brightness,
    Battery,
    Apps,
    Settings,
}

#[derive(Clone)]
pub(crate) struct PanelElementView {
    pub kind: PanelElementKind,
    pub rect: Rect,
    pub label: String,
    pub title: String,
    pub icon: Option<Arc<RgbaIcon>>,
    pub slider: Option<f32>,
    pub slider_rect: Rect,
    pub hit: Option<PanelHit>,
    pub attention: bool,
    pub connected: bool,
    pub wifi: bool,
    pub muted: bool,
    pub available: bool,
    pub charging: bool,
}

pub(crate) struct TrayClickInfo {
    pub service: String,
    pub path: String,
    pub interface: String,
    pub title: String,
}

pub(crate) struct PanelAppView {
    pub window_idx: usize,
    pub title: String,
    pub app_id: String,
    pub icon: Option<Arc<RgbaIcon>>,
    pub focused: bool,
}

pub(crate) struct AppEntryView {
    pub app_index: usize,
    pub name: String,
    pub icon: Option<Arc<RgbaIcon>>,
}

pub(crate) struct PanelControl {
    pub rect: Rect,
    pub label: String,
    pub value: Option<String>,
    pub selected: bool,
    pub swatch: Option<[u8; 3]>,
    pub hit: Option<PanelHit>,
}

pub(crate) struct PanelView {
    pub panel_w: i32,
    pub panel_h: i32,
    pub mode: PanelMode,
    pub style: PanelStyle,
    pub clock: String,
    pub date: String,
    pub elements: Vec<PanelElementView>,
    pub tray_items: Vec<TrayClickInfo>,
    pub running_apps: Vec<PanelAppView>,
    pub running_app_rects: Vec<Rect>,
    pub app_page: usize,
    pub app_pages: usize,
    pub app_entries: Vec<AppEntryView>,
    pub app_entry_rects: Vec<Rect>,
    pub bind_rows: Vec<BindRowView>,
    pub settings_controls: Vec<PanelControl>,
    pub settings_page: usize,
    pub settings_pages: usize,
    pub audio_track: Rect,
    pub brightness_track: Rect,
    pub slider_audio: Option<f32>,
    pub slider_brightness: Option<f32>,
    pub hits: Vec<(Rect, PanelHit)>,
    pub hovered: Option<PanelHit>,
    pub hover_text: String,
    pub anim: RingAnim,
}

pub(crate) struct RingMenu {
    pub open: bool,
    pub mode: PanelMode,
    pub settings_tab: SettingsTab,
    pub app_page: usize,
    pub settings_page: usize,
    pub hovered: Option<PanelHit>,
    pub serial: u64,
    pub view: Option<PanelView>,
    pub apps: Vec<DesktopEntry>,
    pub style: PanelStyle,
    pub bind_rows: Vec<BindRowView>,
    pub display_rows: Vec<DisplayRowView>,
    pub awaiting_bind: Option<String>,
    icons: IconCache,
    data: SystemData,
    data_version: u64,
    monitor: RingMonitor,
    last_minute: i64,
    last_window_sig: Vec<(String, Option<String>, bool)>,
    last_win_size: (i32, i32),
    last_cursor_local: Option<(f32, f32)>,
    audio_pending: Option<(i32, Instant)>,
    brightness_pending: Option<(i32, Instant)>,
    dirty: bool,
    opened_at: Option<Instant>,
    panel_at: Option<Instant>,
    springs: HashMap<(u8, usize), (f32, f32)>,
    last_sync: Option<Instant>,
    anim_dt: f32,
}

fn short_label(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('~');
    }
    out.to_uppercase()
}

fn local_clock_date() -> (String, String, i64) {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        let clock = format!("{:02}:{:02}", tm.tm_hour, tm.tm_min);
        let date = format!(
            "{:02}.{:02}.{:04}",
            tm.tm_mday,
            tm.tm_mon + 1,
            tm.tm_year + 1900
        );
        let minute = (tm.tm_yday as i64) * 1440 + (tm.tm_hour as i64) * 60 + tm.tm_min as i64;
        (clock, date, minute)
    }
}

fn local_minute_id() -> i64 {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        (tm.tm_yday as i64) * 1440 + (tm.tm_hour as i64) * 60 + tm.tm_min as i64
    }
}

fn window_identity(surface: &WlSurface) -> (String, Option<String>) {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .map(|data| {
                let guard = data.lock().unwrap_or_else(|e| e.into_inner());
                (guard.title.clone().unwrap_or_default(), guard.app_id.clone())
            })
            .unwrap_or((String::new(), None))
    })
}

impl RingMenu {
    pub fn new(audio_server: AudioServer) -> Self {
        let monitor = RingMonitor::start(audio_server);
        let data = monitor.snapshot();
        let version = monitor.version();
        let apps = load_desktop_entries();
        Self {
            open: false,
            mode: PanelMode::Panel,
            settings_tab: SettingsTab::Appearance,
            app_page: 0,
            settings_page: 0,
            hovered: None,
            serial: 1,
            view: None,
            apps,
            style: PanelStyle {
                side: PanelSide::Top,
                width_mode: PanelWidthMode::Fixed,
                width: 760,
                height: 640,
                opacity: 0.94,
                accent: [0.62, 0.90, 0.98],
                bg: [0.066, 0.078, 0.118],
                elements: PANEL_ELEMENTS.iter().map(|s| s.to_string()).collect(),
                audio_server: AudioServer::PipeWire,
            },
            bind_rows: Vec::new(),
            display_rows: Vec::new(),
            awaiting_bind: None,
            icons: IconCache::default(),
            data,
            data_version: version,
            monitor,
            last_minute: i64::MIN,
            last_window_sig: Vec::new(),
            last_win_size: (0, 0),
            last_cursor_local: None,
            audio_pending: None,
            brightness_pending: None,
            dirty: true,
            opened_at: None,
            panel_at: None,
            springs: HashMap::new(),
            last_sync: None,
            anim_dt: 0.0,
        }
    }

    pub fn toggle(&mut self) {
        if self.open && self.mode == PanelMode::Panel {
            self.close();
            return;
        }
        let was_open = self.open;
        let old_mode = self.mode;
        self.open = true;
        self.mode = PanelMode::Panel;
        self.dirty = true;
        self.last_minute = i64::MIN;
        self.last_cursor_local = None;
        self.last_window_sig.clear();
        self.data_version = self.monitor.version().wrapping_sub(1);
        self.monitor.set_active(true);
        if !was_open {
            self.opened_at = Some(Instant::now());
            self.panel_at = None;
            self.springs.clear();
            self.last_sync = None;
        } else if old_mode != self.mode {
            self.panel_at = Some(Instant::now());
        }
    }

    pub fn toggle_settings(&mut self) {
        if self.open && self.mode == PanelMode::Settings {
            self.close();
            return;
        }
        let was_open = self.open;
        self.open = true;
        self.mode = PanelMode::Settings;
        self.settings_page = 0;
        self.dirty = true;
        self.last_minute = i64::MIN;
        self.last_cursor_local = None;
        self.last_window_sig.clear();
        self.data_version = self.monitor.version().wrapping_sub(1);
        self.monitor.set_active(true);
        if !was_open {
            self.opened_at = Some(Instant::now());
            self.springs.clear();
            self.last_sync = None;
        }
        self.panel_at = Some(Instant::now());
    }

    pub fn open_settings(&mut self) {
        let was_open = self.open;
        let changed_mode = self.mode != PanelMode::Settings;
        self.open = true;
        self.mode = PanelMode::Settings;
        self.settings_page = 0;
        self.dirty = true;
        self.monitor.set_active(true);
        if !was_open {
            self.opened_at = Some(Instant::now());
            self.springs.clear();
            self.last_sync = None;
        }
        if changed_mode {
            self.panel_at = Some(Instant::now());
        }
    }

    pub fn toggle_apps(&mut self) {
        if self.mode == PanelMode::Apps {
            self.mode = PanelMode::Panel;
        } else {
            self.mode = PanelMode::Apps;
            self.app_page = 0;
        }
        self.panel_at = Some(Instant::now());
        self.dirty = true;
    }

    pub fn back(&mut self) {
        self.mode = PanelMode::Panel;
        self.panel_at = Some(Instant::now());
        self.dirty = true;
    }

    pub fn set_settings_tab(&mut self, tab: SettingsTab) {
        if self.settings_tab != tab {
            self.settings_tab = tab;
            self.settings_page = 0;
            self.panel_at = Some(Instant::now());
            self.dirty = true;
        }
    }

    pub fn set_awaiting_bind(&mut self, id: Option<String>) {
        self.awaiting_bind = id;
        self.dirty = true;
    }

    pub fn close(&mut self) {
        self.open = false;
        self.mode = PanelMode::Panel;
        self.awaiting_bind = None;
        self.audio_pending = None;
        self.brightness_pending = None;
        self.hovered = None;
        self.opened_at = None;
        self.panel_at = None;
        self.springs.clear();
        self.last_sync = None;
        self.monitor.set_active(false);
        self.dirty = true;
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn set_audio_server(&mut self, server: AudioServer) {
        self.monitor.set_audio_server(server);
        self.data_version = self.monitor.version().wrapping_sub(1);
        self.dirty = true;
    }

    pub fn change_page(&mut self, delta: i32) {
        match self.mode {
            PanelMode::Apps => {
                let pages = self.app_page_count();
                let next = (self.app_page as i32 + delta).rem_euclid(pages as i32) as usize;
                if next != self.app_page {
                    self.app_page = next;
                    self.panel_at = Some(Instant::now());
                    self.dirty = true;
                }
            }
            PanelMode::Settings => {
                let pages = self.settings_page_count();
                if pages > 1 {
                    let next =
                        (self.settings_page as i32 + delta).rem_euclid(pages as i32) as usize;
                    if next != self.settings_page {
                        self.settings_page = next;
                        self.panel_at = Some(Instant::now());
                        self.dirty = true;
                    }
                }
            }
            PanelMode::Panel => {}
        }
    }

    pub fn scroll(&mut self, delta: i32) {
        self.change_page(delta);
    }

    fn app_page_count(&self) -> usize {
        let per = PANEL_APPS_COLS * PANEL_APPS_ROWS;
        self.apps.len().div_ceil(per).max(1)
    }

    fn settings_page_count(&self) -> usize {
        match self.settings_tab {
            SettingsTab::Binds => self.bind_rows.len().div_ceil(10).max(1),
            _ => 1,
        }
    }

    pub fn hit_test_local(&self, local: (f32, f32)) -> Option<PanelHit> {
        let view = self.view.as_ref()?;
        if local.0 < 0.0 || local.1 < 0.0 || local.0 > view.panel_w as f32 || local.1 > view.panel_h as f32 {
            return None;
        }
        for (rect, hit) in view.hits.iter().rev() {
            if rect.contains(local.0, local.1) {
                return Some(hit.clone());
            }
        }
        Some(PanelHit::Panel)
    }

    pub fn send_tray_click(&self, tray_idx: usize, right: bool, cursor: (f64, f64)) {
        let Some(view) = self.view.as_ref() else { return };
        let Some(item) = view.tray_items.get(tray_idx) else { return };
        self.monitor.send_tray(
            &item.service,
            &item.path,
            &item.interface,
            right,
            cursor.0 as i32,
            cursor.1 as i32,
        );
    }

    pub fn slider_fraction(&self, kind: RingSliderKind, local: (f32, f32)) -> f32 {
        let Some(view) = self.view.as_ref() else { return 0.0 };
        let rect = match kind {
            RingSliderKind::Audio => view.audio_track,
            RingSliderKind::Brightness => view.brightness_track,
        };
        if rect.h > rect.w {
            if rect.h <= 0.0 {
                return 0.0;
            }
            (1.0 - (local.1 - rect.y) / rect.h).clamp(0.0, 1.0)
        } else {
            if rect.w <= 0.0 {
                return 0.0;
            }
            ((local.0 - rect.x) / rect.w).clamp(0.0, 1.0)
        }
    }

    pub fn preview_slider(&mut self, kind: RingSliderKind, fraction: f32) -> bool {
        let now = Instant::now();
        match kind {
            RingSliderKind::Audio => {
                let pct = (fraction.clamp(0.0, 1.0) * 100.0).round() as i32;
                let prev = self
                    .audio_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.audio.volume);
                self.audio_pending = Some((pct, now));
                if pct != prev {
                    self.dirty = true;
                    true
                } else {
                    false
                }
            }
            RingSliderKind::Brightness => {
                let pct = ((fraction.clamp(0.0, 1.0) * 100.0).round() as i32).clamp(1, 100);
                let prev = self
                    .brightness_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.brightness.percent);
                self.brightness_pending = Some((pct, now));
                if pct != prev {
                    self.dirty = true;
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn commit_slider(&mut self, kind: RingSliderKind, socket_name: &str, audio_server: AudioServer) {
        let now = Instant::now();
        match kind {
            RingSliderKind::Audio => {
                let pct = self
                    .audio_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.audio.volume)
                    .clamp(0, 100);
                self.audio_pending = Some((pct, now));
                trigger_set_audio(pct, socket_name, audio_server);
            }
            RingSliderKind::Brightness => {
                let pct = self
                    .brightness_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.brightness.percent)
                    .clamp(1, 100);
                self.brightness_pending = Some((pct, now));
                trigger_set_brightness(pct, socket_name);
            }
        }
    }

    pub fn sync(
        &mut self,
        windows: &[Window3D],
        focused_idx: usize,
        cursor_local: Option<(f32, f32)>,
        win_size: Size<i32, Physical>,
        style: &PanelStyle,
        bind_rows: &[BindRowView],
        display_rows: &[DisplayRowView],
        awaiting_bind: Option<&str>,
    ) -> u64 {
        if !self.open {
            return 0;
        }
        let anim_now = Instant::now();
        self.anim_dt = self
            .last_sync
            .map_or(0.0, |t| anim_now.duration_since(t).as_secs_f32().min(0.05));
        self.last_sync = Some(anim_now);
        if self.style != *style {
            self.style = style.clone();
            self.dirty = true;
        }
        if self.bind_rows != bind_rows {
            self.bind_rows = bind_rows.to_vec();
            self.dirty = true;
        }
        if self.display_rows != display_rows {
            self.display_rows = display_rows.to_vec();
            self.dirty = true;
        }
        let new_awaiting = awaiting_bind.map(|s| s.to_string());
        if self.awaiting_bind != new_awaiting {
            self.awaiting_bind = new_awaiting;
            self.dirty = true;
        }
        let version = self.monitor.version();
        if version != self.data_version {
            self.data_version = version;
            self.data = self.monitor.snapshot();
            if let Some((pending, _)) = self.audio_pending {
                if (self.data.audio.volume - pending).abs() <= 2 {
                    self.audio_pending = None;
                }
            }
            if let Some((pending, _)) = self.brightness_pending {
                if (self.data.brightness.percent - pending).abs() <= 2 {
                    self.brightness_pending = None;
                }
            }
            self.dirty = true;
        }
        let now = Instant::now();
        if let Some((_, at)) = self.audio_pending {
            if now.duration_since(at) > Duration::from_millis(1800) {
                self.audio_pending = None;
                self.dirty = true;
            }
        }
        if let Some((_, at)) = self.brightness_pending {
            if now.duration_since(at) > Duration::from_millis(1800) {
                self.brightness_pending = None;
                self.dirty = true;
            }
        }
        let minute = local_minute_id();
        if minute != self.last_minute {
            self.last_minute = minute;
            self.dirty = true;
        }
        let mut win_sig = Vec::new();
        for (idx, win) in windows.iter().enumerate() {
            if win.closing || !win.surface.alive() {
                continue;
            }
            let (title, app_id) = window_identity(win.surface.wl_surface());
            win_sig.push((title, app_id, idx == focused_idx));
        }
        if win_sig != self.last_window_sig {
            self.last_window_sig = win_sig;
            self.dirty = true;
        }
        let size_key = (win_size.w, win_size.h);
        if size_key != self.last_win_size {
            self.last_win_size = size_key;
            self.dirty = true;
        }
        // Keep re-rasterizing while any bounce is still in flight: the
        // open stagger, hover springs, panel entrances, and the attention
        // pulse all animate for a few hundred ms after their trigger.
        if !self.dirty {
            let open_animating = self
                .opened_at
                .map_or(false, |t| t.elapsed().as_secs_f32() < 1.15);
            let panel_animating = self
                .panel_at
                .map_or(false, |t| t.elapsed().as_secs_f32() < 0.75);
            let spring_animating = self.springs.values().any(|&(x, v)| {
                (x.abs() > 0.002 && x.abs() < 0.998) || v.abs() > 0.02 || x < -0.002 || x > 1.002
            });
            let attention = self.view.as_ref().map_or(false, |v| {
                v.elements.iter().any(|e| e.attention)
                    || v.settings_controls.iter().any(|c| c.selected)
            });
            if open_animating || panel_animating || spring_animating || attention {
                self.dirty = true;
            }
        }
        if self.dirty {
            self.rebuild(windows, focused_idx, cursor_local, win_size);
            self.dirty = false;
            self.serial = self.serial.wrapping_add(1).max(1);
        } else if cursor_local != self.last_cursor_local {
            let new_hit = cursor_local.and_then(|l| self.hit_test_local(l));
            if new_hit != self.hovered {
                self.hovered = new_hit.clone();
                if let Some(view) = self.view.as_mut() {
                    view.hover_text = new_hit
                        .as_ref()
                        .map(|h| hover_text_for_view(view, h))
                        .unwrap_or_default();
                    view.hovered = new_hit;
                }
                self.serial = self.serial.wrapping_add(1).max(1);
            }
        }
        self.last_cursor_local = cursor_local;
        self.serial
    }

    fn rebuild(
        &mut self,
        windows: &[Window3D],
        focused_idx: usize,
        cursor_local: Option<(f32, f32)>,
        win_size: Size<i32, Physical>,
    ) {
        let (clock, date, _) = local_clock_date();
        let style = self.style.clone();
        let screen_w = win_size.w.max(1);
        let screen_h = win_size.h.max(1);
        let vertical = matches!(style.side, PanelSide::Left | PanelSide::Right);
        let initial_w = if vertical {
            match self.mode {
                PanelMode::Panel => PANEL_VERTICAL_WIDTH,
                // Settings/apps keep a content-derived width (analogous to the
                // content-derived height of the horizontal settings panel).
                PanelMode::Settings | PanelMode::Apps => {
                    settings_auto_width(&self.bind_rows, &self.display_rows, screen_w)
                }
            }
        } else if style.width_mode == PanelWidthMode::WholeScreen {
            screen_w.clamp(300, PANEL_TEXTURE_W)
        } else {
            style
                .width
                .clamp(300, PANEL_TEXTURE_W - 20)
                .min(screen_w.max(300))
        };
        let mut view = PanelView {
            panel_w: initial_w,
            panel_h: 80,
            mode: self.mode,
            style: style.clone(),
            clock,
            date,
            elements: Vec::new(),
            tray_items: Vec::new(),
            running_apps: Vec::new(),
            running_app_rects: Vec::new(),
            app_page: self.app_page,
            app_pages: 1,
            app_entries: Vec::new(),
            app_entry_rects: Vec::new(),
            bind_rows: self.bind_rows.clone(),
            settings_controls: Vec::new(),
            settings_page: self.settings_page,
            settings_pages: 1,
            audio_track: Rect::default(),
            brightness_track: Rect::default(),
            slider_audio: None,
            slider_brightness: None,
            hits: Vec::new(),
            hovered: None,
            hover_text: String::new(),
            anim: RingAnim::default(),
        };

        let mut running_apps = Vec::new();
        for (idx, win) in windows.iter().enumerate() {
            if win.closing || !win.surface.alive() {
                continue;
            }
            let (title, app_id) = window_identity(win.surface.wl_surface());
            let app_id_str = app_id.clone().unwrap_or_default();
            let icon = self
                .apps
                .iter()
                .find(|a| !app_id_str.is_empty() && a.app_id.eq_ignore_ascii_case(&app_id_str))
                .or_else(|| {
                    if title.is_empty() {
                        None
                    } else {
                        self.apps.iter().find(|a| {
                            title.to_lowercase().contains(&a.name.to_lowercase())
                        })
                    }
                })
                .and_then(|a| a.icon.as_deref())
                .and_then(|n| self.icons.resolve_name(n));
            let title = if title.is_empty() {
                if app_id_str.is_empty() {
                    "Window".to_string()
                } else {
                    app_id_str.clone()
                }
            } else {
                title
            };
            running_apps.push(PanelAppView {
                window_idx: idx,
                title,
                app_id: app_id_str,
                icon,
                focused: idx == focused_idx,
            });
        }
        view.running_apps = running_apps;

        match self.mode {
            PanelMode::Panel => build_panel_mode(
                &mut view,
                &self.data,
                &mut self.icons,
                &self.audio_pending,
                &self.brightness_pending,
                &style,
                (screen_w, screen_h),
            ),
            PanelMode::Apps => build_apps_mode(&mut view, &self.apps, &mut self.icons, self.app_page),
            PanelMode::Settings => build_settings_mode(
                &mut view,
                &style,
                &self.bind_rows,
                &self.display_rows,
                &self.awaiting_bind,
                self.settings_tab,
                self.settings_page,
            ),
        }

        if vertical
            && style.width_mode == PanelWidthMode::WholeScreen
            && self.mode != PanelMode::Panel
        {
            view.panel_h = screen_h.clamp(120, PANEL_TEXTURE_H);
        }

        let hit = cursor_local.and_then(|l| {
            if l.0 < 0.0 || l.1 < 0.0 || l.0 > view.panel_w as f32 || l.1 > view.panel_h as f32 {
                return None;
            }
            for (rect, hit) in view.hits.iter().rev() {
                if rect.contains(l.0, l.1) {
                    return Some(hit.clone());
                }
            }
            Some(PanelHit::Panel)
        });
        view.hovered = hit.clone();
        view.hover_text = hit
            .as_ref()
            .map(|h| hover_text_for_view(&view, h))
            .unwrap_or_default();
        self.hovered = hit;
        self.app_page = view.app_page;
        self.settings_page = view.settings_page;

        // Hover springs: underdamped, so a newly hovered element pops past
        // its hover size and bounces back to it (~0.4s settle). Integrated
        // here because sync() forces a rebuild every frame while any spring
        // is unsettled.
        let hovered_el = view.hovered.as_ref().and_then(|h| {
            view.elements.iter().position(|el| {
                el.hit.as_ref() == Some(h)
                    || matches!(
                        (h, &el.hit),
                        (PanelHit::SliderAudio, Some(PanelHit::Audio))
                            | (PanelHit::SliderBrightness, Some(PanelHit::Brightness))
                    )
            })
        });
        if let Some(i) = hovered_el {
            self.springs.entry((0u8, i)).or_insert((0.0, 0.0));
        }
        let dt = self.anim_dt.clamp(0.0, 0.05);
        if dt > 0.0 {
            let target_idx = hovered_el;
            self.springs.retain(|key, (x, v)| {
                let t = if key.0 == 0 && Some(key.1) == target_idx {
                    1.0
                } else {
                    0.0
                };
                *v += (220.0 * (t - *x) - 11.0 * *v) * dt;
                *x += *v * dt;
                if (t - *x).abs() < 0.002 && v.abs() < 0.02 {
                    *x = t;
                    *v = 0.0;
                }
                !(*x == 0.0 && *v == 0.0)
            });
        }

        // Animation snapshot for the rasterizer: staggered fly-in on open,
        // spring values, panel cell entrances, pulse phase.
        let open_elapsed = self
            .opened_at
            .map_or(99.0, |t| t.elapsed().as_secs_f32());
        let panel_elapsed = self
            .panel_at
            .map_or(99.0, |t| t.elapsed().as_secs_f32());
        let stag = |i: usize, base: f32, step: f32| {
            ease_out_back(((open_elapsed - base - i as f32 * step) / 0.55).clamp(0.0, 1.0))
        };
        let spring_at = |kind: u8, i: usize| {
            self.springs.get(&(kind, i)).map_or(0.0, |s| s.0)
        };
        view.anim = RingAnim {
            fade: (open_elapsed / 0.35).clamp(0.0, 1.0),
            open1: (0..view.elements.len()).map(|i| stag(i, 0.0, 0.045)).collect(),
            hover1: (0..view.elements.len()).map(|i| spring_at(0, i)).collect(),
            panel_e: (0..view.app_entries.len())
                .map(|i| {
                    ease_out_back(((panel_elapsed - i as f32 * 0.04) / 0.40).clamp(0.0, 1.0))
                })
                .collect(),
            pulse: 0.5 + 0.5 * (open_elapsed * 7.0).sin(),
        };

        self.view = Some(view);
    }
}

fn hover_text_for_view(view: &PanelView, hit: &PanelHit) -> String {
    match hit {
        PanelHit::Launcher => "Applications".into(),
        PanelHit::Tray(idx) => view
            .tray_items
            .get(*idx)
            .map(|t| t.title.clone())
            .unwrap_or_default(),
        PanelHit::Network => view
            .elements
            .iter()
            .find(|e| matches!(e.hit, Some(PanelHit::Network)))
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        PanelHit::Audio | PanelHit::SliderAudio => view
            .elements
            .iter()
            .find(|e| e.kind == PanelElementKind::Audio)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        PanelHit::Brightness | PanelHit::SliderBrightness => view
            .elements
            .iter()
            .find(|e| e.kind == PanelElementKind::Brightness)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        PanelHit::Battery => view
            .elements
            .iter()
            .find(|e| e.kind == PanelElementKind::Battery)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        PanelHit::Settings => "Settings".into(),
        PanelHit::RunningApp(idx) => view
            .running_apps
            .get(*idx)
            .map(|a| a.title.clone())
            .unwrap_or_default(),
        PanelHit::AppEntry(idx) => view
            .app_entries
            .get(*idx)
            .map(|a| a.name.clone())
            .unwrap_or_default(),
        PanelHit::BindRow(idx) => view
            .bind_rows
            .get(*idx)
            .map(|b| format!("{}: {} (click to rebind)", b.label, b.keys))
            .unwrap_or_default(),
        PanelHit::SettingsTab(tab) => match tab {
            SettingsTab::Appearance => "Panel appearance".into(),
            SettingsTab::Displays => "Connected displays".into(),
            SettingsTab::Binds => "Key bindings".into(),
        },
        PanelHit::SetSide(s) => format!("Place panel on {}", s.as_str()),
        PanelHit::SetWidthMode(m) => {
            if matches!(view.style.side, PanelSide::Left | PanelSide::Right) {
                format!("Panel height mode: {}", m.as_str())
            } else {
                format!("Panel width mode: {}", m.as_str())
            }
        }
        PanelHit::WidthDelta(d) => {
            let vertical = matches!(view.style.side, PanelSide::Left | PanelSide::Right);
            match (*d > 0, vertical) {
                (true, true) => "Increase panel height".into(),
                (false, true) => "Decrease panel height".into(),
                (true, false) => "Increase panel width".into(),
                (false, false) => "Decrease panel width".into(),
            }
        }
        PanelHit::OpacityDelta(d) => {
            if *d > 0.0 {
                "More opaque".into()
            } else {
                "More transparent".into()
            }
        }
        PanelHit::AccentNext => "Next accent color".into(),
        PanelHit::BgNext => "Next background color".into(),
        PanelHit::CycleAudioServer => "Audio backend: pulseaudio / pipewire".into(),
        PanelHit::ActivateDisplay(id) => format!("Make display {id} active"),
        PanelHit::CycleDisplayMode(id, dir) => {
            if *dir < 0 {
                format!("Previous resolution mode for {id}")
            } else {
                format!("Next resolution mode for {id}")
            }
        }
        PanelHit::CycleDisplayDepth(id) => format!("Color depth for display {id}"),
        PanelHit::ToggleElement(name) => format!("Toggle {name}"),
        PanelHit::MoveElement(name, dir) => {
            if *dir < 0 {
                format!("Move {name} earlier")
            } else {
                format!("Move {name} later")
            }
        }
        PanelHit::PagePrev => "Previous page".into(),
        PanelHit::PageNext => "Next page".into(),
        PanelHit::Back => "Back".into(),
        PanelHit::Panel => String::new(),
    }
}

fn settings_auto_width(bind_rows: &[BindRowView], display_rows: &[DisplayRowView], screen_w: i32) -> i32 {
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let mut need = 380.0_f32;
    // Three tabs must fit their labels plus padding.
    let tabs_need: f32 = ["LOOK", "DISPLAYS", "BINDS"]
        .iter()
        .map(|l| l.chars().count() as f32 * 8.0 + 22.0)
        .sum::<f32>()
        + gap * 2.0
        + pad * 2.0;
    need = need.max(tabs_need);
    // Binds rows: label on the left, key combo on the right.
    for row in bind_rows {
        let label_w = row.label.chars().count() as f32 * 8.0;
        let keys_w = row.keys.chars().count() as f32 * 8.0;
        need = need.max(label_w + keys_w + 46.0 + pad * 2.0);
    }
    // Displays rows: id/use, mode arrows + value, depth button.
    for row in display_rows {
        let id_w = row.id.chars().count() as f32 * 8.0 + 70.0 + 30.0;
        let mode_w = row.mode_label.chars().count() as f32 * 8.0 + 52.0 + 72.0 + 30.0;
        let depth_w = row.depth_label.chars().count() as f32 * 8.0 + 72.0 + 30.0;
        need = need.max(id_w.max(mode_w).max(depth_w));
    }
    (need.ceil() as i32)
        .clamp(380, 720)
        .min(screen_w.max(380))
}

fn build_panel_mode(
    view: &mut PanelView,
    data: &SystemData,
    icons: &mut IconCache,
    audio_pending: &Option<(i32, Instant)>,
    brightness_pending: &Option<(i32, Instant)>,
    style: &PanelStyle,
    screen: (i32, i32),
) {
    let pad = 12.0_f32;
    let gap = 8.0_f32;
    let vertical = matches!(style.side, PanelSide::Left | PanelSide::Right);
    let screen_w = screen.0.max(1) as f32;
    let screen_h = screen.1.max(1) as f32;

    let layout_w = if vertical {
        PANEL_VERTICAL_WIDTH as f32
    } else {
        match style.width_mode {
            PanelWidthMode::WholeScreen => screen_w.min(PANEL_TEXTURE_W as f32),
            PanelWidthMode::FitContent => screen_w.min(PANEL_TEXTURE_W as f32),
            PanelWidthMode::Fixed => (style.width as f32)
                .clamp(300.0, (PANEL_TEXTURE_W - 20) as f32)
                .min(screen_w.max(300.0)),
        }
    };
    let preliminary_max_row_w = (layout_w - pad * 2.0).max(100.0);

    struct Pending {
        kind: PanelElementKind,
        label: String,
        title: String,
        icon: Option<Arc<RgbaIcon>>,
        slider: Option<f32>,
        desired_w: f32,
        desired_h: f32,
        tray_idx: Option<usize>,
        attention: bool,
        connected: bool,
        wifi: bool,
        muted: bool,
        available: bool,
        charging: bool,
    }
    let mut pending: Vec<Pending> = Vec::new();
    let row_w = preliminary_max_row_w;
    for elem in &style.elements {
        match elem.as_str() {
            "launcher" => pending.push(Pending {
                kind: PanelElementKind::Launcher,
                label: "MENU".into(),
                title: "Applications".into(),
                icon: None,
                slider: None,
                desired_w: if vertical { row_w } else { 58.0 },
                desired_h: if vertical { 54.0 } else { 56.0 },
                tray_idx: None,
                attention: false,
                connected: false,
                wifi: false,
                muted: false,
                available: true,
                charging: false,
            }),
            "clock" => pending.push(Pending {
                kind: PanelElementKind::Clock,
                label: view.clock.clone(),
                title: format!("{} {}", view.clock, view.date),
                icon: None,
                slider: None,
                desired_w: if vertical { row_w } else { 172.0 },
                desired_h: 56.0,
                tray_idx: None,
                attention: false,
                connected: false,
                wifi: false,
                muted: false,
                available: true,
                charging: false,
            }),
            "tray" => {
                for item in &data.tray {
                    let theme_icon = item.icon_theme_path.as_deref().and_then(|dir| {
                        let name = item.icon_name.as_deref()?;
                        let p = if name.ends_with(".png") {
                            Path::new(dir).join(name)
                        } else {
                            Path::new(dir).join(format!("{name}.png"))
                        };
                        icons.resolve_path(&p.to_string_lossy())
                    });
                    let icon = theme_icon
                        .or_else(|| item.icon_name.as_deref().and_then(|n| icons.resolve_name(n)))
                        .or_else(|| item.pixmap.as_ref().map(|p| Arc::new(p.clone())));
                    let title = if item.title.is_empty() {
                        "Tray item".to_string()
                    } else {
                        item.title.clone()
                    };
                    let tray_idx = view.tray_items.len();
                    view.tray_items.push(TrayClickInfo {
                        service: item.service.clone(),
                        path: item.path.clone(),
                        interface: item.interface.clone(),
                        title: title.clone(),
                    });
                    pending.push(Pending {
                        kind: PanelElementKind::Tray,
                        label: short_label(&title, 6),
                        title,
                        icon,
                        slider: None,
                        desired_w: if vertical { row_w } else { 48.0 },
                        desired_h: 48.0,
                        tray_idx: Some(tray_idx),
                        attention: item.status.eq_ignore_ascii_case("NeedsAttention"),
                        connected: false,
                        wifi: false,
                        muted: false,
                        available: true,
                        charging: false,
                    });
                }
            }
            "network" => {
                let network = &data.network;
                let (label, wifi) = if network.connected {
                    let wifi = network.kind == NetKind::Wifi;
                    let lbl = if network.connection.is_empty() {
                        match network.kind {
                            NetKind::Wifi => "WIFI".to_string(),
                            NetKind::Ethernet => "ETH".to_string(),
                            _ => "NET".to_string(),
                        }
                    } else {
                        short_label(&network.connection, 10)
                    };
                    (lbl, wifi)
                } else if network.connecting {
                    ("WAIT".to_string(), false)
                } else {
                    ("OFFLINE".to_string(), false)
                };
                let title = if network.connected {
                    format!(
                        "Network: {} ({})",
                        if network.connection.is_empty() {
                            label.as_str()
                        } else {
                            network.connection.as_str()
                        },
                        if wifi { "Wi-Fi" } else { "Ethernet" }
                    )
                } else if network.connecting {
                    "Network: connecting...".into()
                } else {
                    "Network: disconnected (click to open editor)".into()
                };
                let label = if vertical {
                    short_label(&label, 6)
                } else {
                    label
                };
                pending.push(Pending {
                    kind: PanelElementKind::Network,
                    label,
                    title,
                    icon: None,
                    slider: None,
                    desired_w: if vertical { row_w } else { 108.0 },
                    desired_h: 56.0,
                    tray_idx: None,
                    attention: false,
                    connected: network.connected,
                    wifi,
                    muted: false,
                    available: true,
                    charging: false,
                });
            }
            "audio" => {
                let audio = &data.audio;
                let volume = audio_pending
                    .map(|(v, _)| v)
                    .unwrap_or(audio.volume)
                    .clamp(0, 100);
                let label = if audio.available {
                    format!("{}%", volume)
                } else {
                    "--".into()
                };
                let title = if audio.available {
                    format!(
                        "Volume: {}{} - drag slider, right-click to mute",
                        volume,
                        if audio.muted { "% (muted)" } else { "%" }
                    )
                } else {
                    "Audio: no sink found".into()
                };
                pending.push(Pending {
                    kind: PanelElementKind::Audio,
                    label,
                    title,
                    icon: None,
                    slider: audio.available.then_some(volume as f32 / 100.0),
                    desired_w: if vertical { row_w } else { 176.0 },
                    desired_h: if vertical { 84.0 } else { 58.0 },
                    tray_idx: None,
                    attention: false,
                    connected: false,
                    wifi: false,
                    muted: audio.muted,
                    available: audio.available,
                    charging: false,
                });
            }
            "brightness" => {
                let brightness = &data.brightness;
                let percent = brightness_pending
                    .map(|(v, _)| v)
                    .unwrap_or(brightness.percent)
                    .clamp(0, 100);
                let label = if brightness.available {
                    format!("{}%", percent)
                } else {
                    "--".into()
                };
                let title = if brightness.available {
                    format!("Brightness: {}% - drag slider", percent)
                } else {
                    "Brightness: no backlight found".into()
                };
                pending.push(Pending {
                    kind: PanelElementKind::Brightness,
                    label,
                    title,
                    icon: None,
                    slider: brightness.available.then_some(percent as f32 / 100.0),
                    desired_w: if vertical { row_w } else { 176.0 },
                    desired_h: if vertical { 84.0 } else { 58.0 },
                    tray_idx: None,
                    attention: false,
                    connected: false,
                    wifi: false,
                    muted: false,
                    available: brightness.available,
                    charging: false,
                });
            }
            "battery" => {
                let battery = &data.battery;
                let label = if battery.present {
                    format!("{}%", battery.percent)
                } else {
                    "--".into()
                };
                let title = if battery.present {
                    format!("Battery: {}% {}", battery.percent, battery.status)
                } else {
                    "Battery: not found".into()
                };
                pending.push(Pending {
                    kind: PanelElementKind::Battery,
                    label,
                    title,
                    icon: None,
                    slider: None,
                    desired_w: if vertical { row_w } else { 92.0 },
                    desired_h: 56.0,
                    tray_idx: None,
                    attention: battery.present && battery.percent <= 15 && !battery.charging,
                    connected: false,
                    wifi: false,
                    muted: false,
                    available: battery.present,
                    charging: battery.charging,
                });
            }
            "apps" => {
                let cols = ((row_w as i32 - 8) / 46).max(1) as usize;
                let count = view.running_apps.len();
                let rows = count.max(1).div_ceil(cols);
                let w = if vertical {
                    row_w
                } else if view.running_apps.is_empty() {
                    104.0
                } else {
                    ((count.min(cols) * 46 + 8) as f32).min(row_w)
                };
                let h = if count == 0 {
                    56.0
                } else {
                    (rows * 46 + 8) as f32
                };
                pending.push(Pending {
                    kind: PanelElementKind::Apps,
                    label: if view.running_apps.is_empty() {
                        "NO APPS".into()
                    } else {
                        String::new()
                    },
                    title: format!("Running apps: {}", count),
                    icon: None,
                    slider: None,
                    desired_w: w,
                    desired_h: h,
                    tray_idx: None,
                    attention: false,
                    connected: false,
                    wifi: false,
                    muted: false,
                    available: true,
                    charging: false,
                });
            }
            "settings" => pending.push(Pending {
                kind: PanelElementKind::Settings,
                label: "SET".into(),
                title: "Panel settings".into(),
                icon: None,
                slider: None,
                desired_w: if vertical { row_w } else { 58.0 },
                desired_h: if vertical { 54.0 } else { 56.0 },
                tray_idx: None,
                attention: false,
                connected: false,
                wifi: false,
                muted: false,
                available: true,
                charging: false,
            }),
            _ => {}
        }
    }

    // Resolve panel width / height according to width mode and orientation.
    if vertical {
        view.panel_w = layout_w.round().clamp(56.0, PANEL_TEXTURE_W as f32) as i32;
    } else if style.width_mode == PanelWidthMode::FitContent {
        if pending.is_empty() {
            view.panel_w = 140;
        } else {
            let total: f32 = pending
                .iter()
                .map(|p| p.desired_w.min(preliminary_max_row_w))
                .sum::<f32>()
                + gap * (pending.len() as f32 - 1.0)
                + pad * 2.0
                + 2.0;
            view.panel_w = total
                .ceil()
                .clamp(140.0, layout_w.min(PANEL_TEXTURE_W as f32)) as i32;
        }
    } else {
        view.panel_w = layout_w.round().clamp(300.0, PANEL_TEXTURE_W as f32) as i32;
    }
    let width = view.panel_w as f32;
    let max_row_w = if vertical {
        (width - pad * 2.0).max(24.0)
    } else {
        (width - pad * 2.0).max(100.0)
    };

    let mut placed: Vec<(Pending, Rect)> = Vec::new();
    if vertical {
        let mut y = pad;
        for p in pending {
            let h = p.desired_h.max(24.0);
            placed.push((
                p,
                Rect {
                    x: pad,
                    y,
                    w: max_row_w,
                    h,
                },
            ));
            y += h + gap;
        }
        let content_h = if placed.is_empty() {
            64.0
        } else {
            y - gap + pad
        };
        view.panel_h = match style.width_mode {
            PanelWidthMode::WholeScreen => {
                screen_h.clamp(120.0, PANEL_TEXTURE_H as f32).round() as i32
            }
            PanelWidthMode::Fixed => (style.height as f32)
                .clamp(120.0, screen_h.max(120.0).min(PANEL_TEXTURE_H as f32))
                .round() as i32,
            PanelWidthMode::FitContent => {
                content_h.ceil().clamp(56.0, PANEL_TEXTURE_H as f32) as i32
            }
        };
    } else {
        let mut x = pad;
        let mut y = pad;
        let mut row_h = 0.0_f32;
        for p in pending {
            let w = p.desired_w.min(max_row_w).max(24.0);
            let h = p.desired_h.max(24.0);
            if x + w > pad + max_row_w + 0.5 && x > pad {
                x = pad;
                y += row_h + gap;
                row_h = 0.0;
            }
            placed.push((p, Rect { x, y, w, h }));
            x += w + gap;
            row_h = row_h.max(h);
        }
        let content_h = if placed.is_empty() {
            72.0
        } else {
            y + row_h + pad
        };
        view.panel_h = (content_h.ceil() as i32).clamp(56, PANEL_TEXTURE_H);
    }

    for (p, rect) in placed {
        let mut slider_rect = Rect::default();
        let mut hit = None;
        match p.kind {
            PanelElementKind::Launcher => hit = Some(PanelHit::Launcher),
            PanelElementKind::Tray => {
                if let Some(idx) = p.tray_idx {
                    hit = Some(PanelHit::Tray(idx));
                }
            }
            PanelElementKind::Network => hit = Some(PanelHit::Network),
            PanelElementKind::Audio => {
                hit = Some(PanelHit::Audio);
                slider_rect = if vertical {
                    Rect {
                        x: rect.x + (rect.w - 10.0) * 0.5,
                        y: rect.y + 28.0,
                        w: 10.0,
                        h: (rect.h - 36.0).max(16.0),
                    }
                } else {
                    Rect {
                        x: rect.x + 10.0,
                        y: rect.y + rect.h - 18.0,
                        w: rect.w - 20.0,
                        h: 10.0,
                    }
                };
                if p.slider.is_some() {
                    view.audio_track = slider_rect;
                    view.slider_audio = p.slider;
                }
            }
            PanelElementKind::Brightness => {
                hit = Some(PanelHit::Brightness);
                slider_rect = if vertical {
                    Rect {
                        x: rect.x + (rect.w - 10.0) * 0.5,
                        y: rect.y + 28.0,
                        w: 10.0,
                        h: (rect.h - 36.0).max(16.0),
                    }
                } else {
                    Rect {
                        x: rect.x + 10.0,
                        y: rect.y + rect.h - 18.0,
                        w: rect.w - 20.0,
                        h: 10.0,
                    }
                };
                if p.slider.is_some() {
                    view.brightness_track = slider_rect;
                    view.slider_brightness = p.slider;
                }
            }
            PanelElementKind::Battery => hit = Some(PanelHit::Battery),
            PanelElementKind::Settings => hit = Some(PanelHit::Settings),
            PanelElementKind::Apps | PanelElementKind::Clock => {}
        }
        if let Some(ref h) = hit {
            view.hits.push((rect, h.clone()));
        }
        // Slider tracks are checked before the tile body (hits are iterated
        // in reverse), so clicking the rest of an audio/brightness tile does
        // not accidentally jump the volume/brightness to an arbitrary value.
        match p.kind {
            PanelElementKind::Audio if p.slider.is_some() => {
                view.hits.push((slider_rect, PanelHit::SliderAudio));
            }
            PanelElementKind::Brightness if p.slider.is_some() => {
                view.hits
                    .push((slider_rect, PanelHit::SliderBrightness));
            }
            _ => {}
        }
        if p.kind == PanelElementKind::Apps && !view.running_apps.is_empty() {
            let inner_cols = ((rect.w as i32 - 8) / 46).max(1) as usize;
            for (i, _app) in view.running_apps.iter().enumerate() {
                let col = i % inner_cols;
                let row = i / inner_cols;
                let ar = Rect {
                    x: rect.x + 4.0 + col as f32 * 46.0,
                    y: rect.y + 4.0 + row as f32 * 46.0,
                    w: 42.0,
                    h: 42.0,
                };
                view.running_app_rects.push(ar);
                view.hits.push((ar, PanelHit::RunningApp(i)));
            }
        }
        view.elements.push(PanelElementView {
            kind: p.kind,
            rect,
            label: p.label,
            title: p.title,
            icon: p.icon,
            slider: p.slider,
            slider_rect,
            hit,
            attention: p.attention,
            connected: p.connected,
            wifi: p.wifi,
            muted: p.muted,
            available: p.available,
            charging: p.charging,
        });
    }
}

fn build_apps_mode(view: &mut PanelView, apps: &[DesktopEntry], icons: &mut IconCache, app_page: usize) {
    let width = view.panel_w;
    let pad = 14.0_f32;
    let cols = PANEL_APPS_COLS;
    let gap = 10.0_f32;
    let rows_per_page = PANEL_APPS_ROWS;
    let per_page = cols * rows_per_page;
    let pages = apps.len().div_ceil(per_page).max(1);
    let page = app_page.min(pages - 1);
    view.app_page = page;
    view.app_pages = pages;
    let cell_w = ((width as f32 - pad * 2.0 - gap * (cols as f32 - 1.0)) / cols as f32).max(80.0);
    let cell_h = 48.0_f32;
    let header_h = 46.0_f32;
    let footer_h = 44.0_f32;
    let start = page * per_page;
    let end = (start + per_page).min(apps.len());
    for (idx, app) in apps.iter().enumerate().take(end).skip(start) {
        let icon = app.icon.as_deref().and_then(|n| icons.resolve_name(n));
        let pos = idx - start;
        let col = pos % cols;
        let row = pos / cols;
        let rect = Rect {
            x: pad + col as f32 * (cell_w + gap),
            y: pad + header_h + row as f32 * cell_h,
            w: cell_w,
            h: cell_h - 6.0,
        };
        let entry_idx = view.app_entries.len();
        view.app_entries.push(AppEntryView {
            app_index: idx,
            name: app.name.clone(),
            icon,
        });
        view.app_entry_rects.push(rect);
        view.hits.push((rect, PanelHit::AppEntry(entry_idx)));
    }
    let rows_used = view.app_entries.len().div_ceil(cols).max(1);
    let panel_h = pad + header_h + rows_used as f32 * cell_h + footer_h + pad;
    view.panel_h = (panel_h.ceil() as i32).clamp(160, PANEL_TEXTURE_H);
    let footer_y = view.panel_h as f32 - pad - footer_h + 4.0;
    let btn_w = 74.0_f32;
    let btn_h = 32.0_f32;
    let back_rect = Rect {
        x: pad,
        y: footer_y,
        w: btn_w,
        h: btn_h,
    };
    view.hits.push((back_rect, PanelHit::Back));
    view.settings_controls.push(PanelControl {
        rect: back_rect,
        label: "BACK".into(),
        value: None,
        selected: false,
        swatch: None,
        hit: Some(PanelHit::Back),
    });
    let next_rect = Rect {
        x: width as f32 - pad - btn_w,
        y: footer_y,
        w: btn_w,
        h: btn_h,
    };
    view.hits.push((next_rect, PanelHit::PageNext));
    view.settings_controls.push(PanelControl {
        rect: next_rect,
        label: ">".into(),
        value: None,
        selected: false,
        swatch: None,
        hit: Some(PanelHit::PageNext),
    });
    let prev_rect = Rect {
        x: next_rect.x - btn_w - 8.0,
        y: footer_y,
        w: btn_w,
        h: btn_h,
    };
    view.hits.push((prev_rect, PanelHit::PagePrev));
    view.settings_controls.push(PanelControl {
        rect: prev_rect,
        label: "<".into(),
        value: None,
        selected: false,
        swatch: None,
        hit: Some(PanelHit::PagePrev),
    });
}

fn push_control(
    view: &mut PanelView,
    rect: Rect,
    label: &str,
    value: Option<&str>,
    selected: bool,
    swatch: Option<[u8; 3]>,
    hit: Option<PanelHit>,
) {
    if let Some(ref h) = hit {
        view.hits.push((rect, h.clone()));
    }
    view.settings_controls.push(PanelControl {
        rect,
        label: label.to_string(),
        value: value.map(|s| s.to_string()),
        selected,
        swatch,
        hit,
    });
}

fn build_settings_mode(
    view: &mut PanelView,
    style: &PanelStyle,
    bind_rows: &[BindRowView],
    display_rows: &[DisplayRowView],
    awaiting_bind: &Option<String>,
    tab: SettingsTab,
    settings_page: usize,
) {
    let width = view.panel_w;
    let pad = 14.0_f32;
    let gap = 8.0_f32;
    let mut y = pad;
    let inner_w = width as f32 - pad * 2.0;
    let tab_h = 34.0_f32;
    let tab_w = (inner_w - gap * 2.0) / 3.0;
    let tabs = [
        (SettingsTab::Appearance, "LOOK"),
        (SettingsTab::Displays, "DISPLAYS"),
        (SettingsTab::Binds, "BINDS"),
    ];
    for (i, (tab_kind, label)) in tabs.iter().enumerate() {
        let rect = Rect {
            x: pad + i as f32 * (tab_w + gap),
            y,
            w: tab_w,
            h: tab_h,
        };
        push_control(
            view,
            rect,
            label,
            None,
            tab == *tab_kind,
            None,
            Some(PanelHit::SettingsTab(*tab_kind)),
        );
    }
    y += tab_h + 10.0;

    if tab == SettingsTab::Appearance {
        let row_h = 34.0_f32;
        let label_w = (inner_w * 0.28).max(72.0);
        let ctrl_x = pad + label_w + 6.0;
        let ctrl_w = (pad + inner_w - ctrl_x).max(60.0);
        // Side / mode row: full names, wrapping into rows if needed.
        push_control(
            view,
            Rect { x: pad, y, w: inner_w, h: 22.0 },
            "SIDE",
            None,
            false,
            None,
            None,
        );
        y += 24.0;
        let sides = [
            (PanelSide::Top, "TOP"),
            (PanelSide::Right, "RIGHT"),
            (PanelSide::Bottom, "BOTTOM"),
            (PanelSide::Left, "LEFT"),
            (PanelSide::Center, "CENTER"),
        ];
        let side_gap = 4.0_f32;
        let btn_min = 64.0_f32;
        let per_row = (((inner_w + side_gap) / (btn_min + side_gap)).floor() as usize)
            .clamp(1, sides.len());
        let sw = ((inner_w - side_gap * (per_row - 1) as f32) / per_row as f32).max(40.0);
        for (i, (side, label)) in sides.iter().enumerate() {
            let row = i / per_row;
            let col = i % per_row;
            let r = Rect {
                x: pad + col as f32 * (sw + side_gap),
                y: y + row as f32 * (row_h + side_gap),
                w: sw,
                h: row_h,
            };
            push_control(
                view,
                r,
                label,
                None,
                style.side == *side,
                None,
                Some(PanelHit::SetSide(*side)),
            );
        }
        let side_rows = sides.len().div_ceil(per_row) as f32;
        y += side_rows * row_h + (side_rows - 1.0) * side_gap + gap;
        // Width/height mode row (vertical panels use it for their length)
        let vertical_panel = matches!(style.side, PanelSide::Left | PanelSide::Right);
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            if vertical_panel { "HEIGHT MODE" } else { "WIDTH MODE" },
            None,
            false,
            None,
            None,
        );
        let modes = [
            (PanelWidthMode::Fixed, "FIXED"),
            (PanelWidthMode::FitContent, "FIT"),
            (PanelWidthMode::WholeScreen, "FULL"),
        ];
        let mw = (ctrl_w - gap * 2.0) / 3.0;
        for (i, (mode, lbl)) in modes.iter().enumerate() {
            let r = Rect {
                x: ctrl_x + i as f32 * (mw + gap),
                y,
                w: mw,
                h: row_h,
            };
            push_control(
                view,
                r,
                lbl,
                None,
                style.width_mode == *mode,
                None,
                Some(PanelHit::SetWidthMode(*mode)),
            );
        }
        y += row_h + gap;
        // Width (horizontal) / height (vertical) row
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            if vertical_panel { "HEIGHT" } else { "WIDTH" },
            None,
            false,
            None,
            None,
        );
        let btn = 34.0_f32;
        let minus = Rect { x: ctrl_x, y, w: btn, h: row_h };
        push_control(view, minus, "-", None, false, None, Some(PanelHit::WidthDelta(-40)));
        let plus = Rect {
            x: ctrl_x + ctrl_w - btn,
            y,
            w: btn,
            h: row_h,
        };
        push_control(view, plus, "+", None, false, None, Some(PanelHit::WidthDelta(40)));
        let val_rect = Rect {
            x: ctrl_x + btn + gap,
            y,
            w: ctrl_w - btn * 2.0 - gap * 2.0,
            h: row_h,
        };
        let size_val = if vertical_panel { style.height } else { style.width };
        push_control(
            view,
            val_rect,
            &format!("{}px", size_val),
            None,
            false,
            None,
            None,
        );
        y += row_h + gap;
        // Opacity row
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            "OPACITY",
            None,
            false,
            None,
            None,
        );
        let minus = Rect { x: ctrl_x, y, w: btn, h: row_h };
        push_control(view, minus, "-", None, false, None, Some(PanelHit::OpacityDelta(-0.05)));
        let plus = Rect { x: ctrl_x + ctrl_w - btn, y, w: btn, h: row_h };
        push_control(view, plus, "+", None, false, None, Some(PanelHit::OpacityDelta(0.05)));
        let val_rect = Rect {
            x: ctrl_x + btn + gap,
            y,
            w: ctrl_w - btn * 2.0 - gap * 2.0,
            h: row_h,
        };
        push_control(
            view,
            val_rect,
            &format!("{}%", (style.opacity * 100.0).round() as i32),
            None,
            false,
            None,
            None,
        );
        y += row_h + gap;
        // Accent row
        let accent_rgb = style_color(style.accent);
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            "ACCENT",
            None,
            false,
            Some(accent_rgb),
            None,
        );
        let next = Rect { x: ctrl_x + ctrl_w - 80.0, y, w: 80.0, h: row_h };
        push_control(view, next, "NEXT", None, false, Some(accent_rgb), Some(PanelHit::AccentNext));
        y += row_h + gap;
        // Background row
        let bg_rgb = style_color(style.bg);
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            "BG COLOR",
            None,
            false,
            Some(bg_rgb),
            None,
        );
        let next = Rect { x: ctrl_x + ctrl_w - 80.0, y, w: 80.0, h: row_h };
        push_control(view, next, "NEXT", None, false, Some(bg_rgb), Some(PanelHit::BgNext));
        y += row_h + gap;
        // Audio backend row
        push_control(
            view,
            Rect { x: pad, y, w: label_w, h: row_h },
            "AUDIO",
            None,
            false,
            None,
            None,
        );
        let audio_lbl = match style.audio_server {
            AudioServer::PulseAudio => "PULSEAUDIO",
            AudioServer::PipeWire => "PIPEWIRE",
        };
        let audio_btn = Rect {
            x: ctrl_x + ctrl_w - 118.0,
            y,
            w: 118.0,
            h: row_h,
        };
        push_control(
            view,
            audio_btn,
            audio_lbl,
            None,
            false,
            None,
            Some(PanelHit::CycleAudioServer),
        );
        y += row_h + 12.0;
        push_control(
            view,
            Rect { x: pad, y, w: inner_w, h: 26.0 },
            "ELEMENTS",
            None,
            false,
            None,
            None,
        );
        y += 30.0;
        let elem_row_h = 30.0_f32;
        for name in PANEL_ELEMENTS {
            let pos = style.elements.iter().position(|e| e == name);
            let enabled = pos.is_some();
            let toggle = Rect {
                x: pad,
                y,
                w: 34.0,
                h: elem_row_h,
            };
            push_control(
                view,
                toggle,
                if enabled { "x" } else { " " },
                None,
                enabled,
                None,
                Some(PanelHit::ToggleElement((*name).to_string())),
            );
            let name_rect = Rect {
                x: pad + 40.0,
                y,
                w: inner_w - 40.0 - 72.0,
                h: elem_row_h,
            };
            let label = if enabled {
                format!("{} #{}", name, pos.unwrap_or(0) + 1)
            } else {
                (*name).to_string()
            };
            push_control(view, name_rect, &label, None, enabled, None, None);
            let left = Rect {
                x: pad + inner_w - 68.0,
                y,
                w: 32.0,
                h: elem_row_h,
            };
            push_control(
                view,
                left,
                "<",
                None,
                false,
                None,
                Some(PanelHit::MoveElement((*name).to_string(), -1)),
            );
            let right = Rect {
                x: pad + inner_w - 32.0,
                y,
                w: 32.0,
                h: elem_row_h,
            };
            push_control(
                view,
                right,
                ">",
                None,
                false,
                None,
                Some(PanelHit::MoveElement((*name).to_string(), 1)),
            );
            y += elem_row_h + 2.0;
        }
        view.panel_h = (y + pad).ceil() as i32;
    } else if tab == SettingsTab::Displays {
        // Compact per-display rows: name/activate, resolution mode, depth.
        let row_h = 26.0_f32;
        let row_gap = 4.0_f32;
        let label_w = (inner_w * 0.26).max(56.0);
        let ctrl_x = pad + label_w + 6.0;
        let ctrl_w = (pad + inner_w - ctrl_x).max(80.0);
        if display_rows.is_empty() {
            push_control(
                view,
                Rect { x: pad, y, w: inner_w, h: row_h },
                "NO CONNECTED DISPLAYS",
                None,
                false,
                None,
                None,
            );
            y += row_h + row_gap;
        }
        for row in display_rows {
            let use_w = 70.0_f32;
            push_control(
                view,
                Rect { x: pad, y, w: inner_w - use_w - 4.0, h: row_h },
                &row.id,
                None,
                false,
                None,
                None,
            );
            push_control(
                view,
                Rect { x: pad + inner_w - use_w, y, w: use_w, h: row_h },
                if row.active { "ACTIVE" } else { "USE" },
                None,
                row.active,
                None,
                Some(PanelHit::ActivateDisplay(row.id.clone())),
            );
            y += row_h + row_gap;
            // Resolution / refresh row.
            push_control(
                view,
                Rect { x: pad, y, w: label_w, h: row_h },
                "MODE",
                None,
                false,
                None,
                None,
            );
            let arrow = 26.0_f32;
            push_control(
                view,
                Rect { x: ctrl_x, y, w: arrow, h: row_h },
                "<",
                None,
                false,
                None,
                Some(PanelHit::CycleDisplayMode(row.id.clone(), -1)),
            );
            push_control(
                view,
                Rect {
                    x: ctrl_x + arrow + 2.0,
                    y,
                    w: ctrl_w - arrow * 2.0 - 4.0,
                    h: row_h,
                },
                &row.mode_label,
                None,
                false,
                None,
                Some(PanelHit::CycleDisplayMode(row.id.clone(), 1)),
            );
            push_control(
                view,
                Rect {
                    x: ctrl_x + ctrl_w - arrow,
                    y,
                    w: arrow,
                    h: row_h,
                },
                ">",
                None,
                false,
                None,
                Some(PanelHit::CycleDisplayMode(row.id.clone(), 1)),
            );
            y += row_h + row_gap;
            // Color depth row.
            push_control(
                view,
                Rect { x: pad, y, w: label_w, h: row_h },
                "DEPTH",
                None,
                false,
                None,
                None,
            );
            push_control(
                view,
                Rect { x: ctrl_x, y, w: ctrl_w, h: row_h },
                &row.depth_label,
                None,
                false,
                None,
                Some(PanelHit::CycleDisplayDepth(row.id.clone())),
            );
            y += row_h + 10.0;
        }
        view.panel_h = (y + pad).ceil() as i32;
    } else {
        let pages = bind_rows.len().div_ceil(10).max(1);
        let page = settings_page.min(pages - 1);
        view.settings_page = page;
        view.settings_pages = pages;
        let start = page * 10;
        let end = (start + 10).min(bind_rows.len());
        let row_h = 34.0_f32;
        if bind_rows.is_empty() {
            push_control(
                view,
                Rect { x: pad, y, w: inner_w, h: 34.0 },
                "NO BINDINGS",
                None,
                false,
                None,
                None,
            );
            y += 42.0;
        }
        for (idx, row) in bind_rows.iter().enumerate().take(end).skip(start) {
            let rect = Rect { x: pad, y, w: inner_w, h: row_h };
            let keys = if awaiting_bind.as_deref() == Some(row.id.as_str()) {
                "PRESS KEYS... (Esc cancel)".to_string()
            } else {
                row.keys.clone()
            };
            push_control(
                view,
                rect,
                &row.label,
                Some(&keys),
                false,
                None,
                Some(PanelHit::BindRow(idx)),
            );
            y += row_h + 4.0;
        }
        y += 6.0;
        let btn_w = 74.0_f32;
        let btn_h = 32.0_f32;
        let back_rect = Rect { x: pad, y, w: btn_w, h: btn_h };
        push_control(view, back_rect, "BACK", None, false, None, Some(PanelHit::Back));
        let next_rect = Rect {
            x: pad + inner_w - btn_w,
            y,
            w: btn_w,
            h: btn_h,
        };
        push_control(view, next_rect, ">", None, false, None, Some(PanelHit::PageNext));
        let prev_rect = Rect {
            x: next_rect.x - btn_w - 8.0,
            y,
            w: btn_w,
            h: btn_h,
        };
        push_control(view, prev_rect, "<", None, false, None, Some(PanelHit::PagePrev));
        let page_lbl = Rect {
            x: pad + btn_w + 8.0,
            y,
            w: inner_w - btn_w * 2.0 - 32.0 - btn_w,
            h: btn_h,
        };
        push_control(
            view,
            page_lbl,
            &format!("PAGE {}/{}", page + 1, pages),
            None,
            false,
            None,
            None,
        );
        y += btn_h + pad;
        view.panel_h = y.ceil() as i32;
    }
    view.panel_h = view.panel_h.clamp(120, PANEL_TEXTURE_H);
}

fn style_color(c: [f32; 3]) -> [u8; 3] {
    [
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
    ]
}

fn hash_color(seed: &str) -> [u8; 3] {
    let mut h: u32 = 2166136261;
    for b in seed.bytes() {
        h ^= b as u32;
        h = h.wrapping_mul(16777619);
    }
    let palette = [
        [158, 230, 250],
        [245, 169, 184],
        [178, 225, 170],
        [250, 213, 145],
        [197, 170, 245],
        [135, 205, 225],
        [240, 160, 130],
    ];
    palette[(h as usize) % palette.len()]
}

// ---------------------------------------------------------------------------
// Panel rasterizer
// ---------------------------------------------------------------------------

struct Canvas {
    w: i32,
    h: i32,
    buf: Vec<u8>,
}

impl Canvas {
    fn new(w: i32, h: i32) -> Self {
        Self {
            w,
            h,
            buf: vec![0u8; (w.max(0) * h.max(0) * 4) as usize],
        }
    }

    #[inline]
    fn blend(&mut self, x: i32, y: i32, rgb: [u8; 3], alpha: f32) {
        if alpha <= 0.0 || x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let sa = alpha.clamp(0.0, 1.0);
        let idx = ((y * self.w + x) * 4) as usize;
        let buf = &mut self.buf;
        let da = buf[idx + 3] as f32 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0001 {
            return;
        }
        let inv = da * (1.0 - sa);
        for c in 0..3 {
            let val = (rgb[c] as f32 * sa + buf[idx + c] as f32 * inv) / out_a;
            buf[idx + c] = val.round().clamp(0.0, 255.0) as u8;
        }
        buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: [u8; 3], alpha: f32) {
        if r <= 0.0 {
            return;
        }
        for y in (cy - r - 1.0).floor() as i32..=(cy + r + 1.0).ceil() as i32 {
            for x in (cx - r - 1.0).floor() as i32..=(cx + r + 1.0).ceil() as i32 {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (r - d + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, rgb, alpha * cov);
                }
            }
        }
    }

    fn stroke_circle(&mut self, cx: f32, cy: f32, r: f32, thick: f32, rgb: [u8; 3], alpha: f32) {
        if r <= 0.0 || thick <= 0.0 {
            return;
        }
        let outer = r + thick * 0.5 + 1.0;
        for y in (cy - outer).floor() as i32..=(cy + outer).ceil() as i32 {
            for x in (cx - outer).floor() as i32..=(cx + outer).ceil() as i32 {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                let cov = (thick * 0.5 - (d - r).abs() + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, rgb, alpha * cov);
                }
            }
        }
    }

    fn arc(&mut self, cx: f32, cy: f32, r: f32, a0: f32, a1: f32, thick: f32, rgb: [u8; 3], alpha: f32) {
        let outer = r + thick * 0.5 + 1.0;
        for y in (cy - outer).floor() as i32..=(cy + outer).ceil() as i32 {
            for x in (cx - outer).floor() as i32..=(cx + outer).ceil() as i32 {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                let mut ang = dy.atan2(dx);
                while ang < a0 - 0.05 {
                    ang += std::f32::consts::TAU;
                }
                if ang < a0 || ang > a1 {
                    continue;
                }
                let cov = (thick * 0.5 - (d - r).abs() + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, rgb, alpha * cov);
                }
            }
        }
    }

    fn line(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, thick: f32, rgb: [u8; 3], alpha: f32) {
        let minx = x1.min(x2) - thick - 1.0;
        let maxx = x1.max(x2) + thick + 1.0;
        let miny = y1.min(y2) - thick - 1.0;
        let maxy = y1.max(y2) + thick + 1.0;
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len2 = dx * dx + dy * dy;
        if len2 <= 1e-6 {
            return;
        }
        for y in miny.floor() as i32..=maxy.ceil() as i32 {
            for x in minx.floor() as i32..=maxx.ceil() as i32 {
                let px = x as f32 + 0.5 - x1;
                let py = y as f32 + 0.5 - y1;
                let t = ((px * dx + py * dy) / len2).clamp(0.0, 1.0);
                let qx = px - dx * t;
                let qy = py - dy * t;
                let d = (qx * qx + qy * qy).sqrt();
                let cov = (thick * 0.5 - d + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(x, y, rgb, alpha * cov);
                }
            }
        }
    }

    fn fill_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, rgb: [u8; 3], alpha: f32) {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let cx = x + hw;
        let cy = y + hh;
        for py in y.floor() as i32..=(y + h).ceil() as i32 {
            for px in x.floor() as i32..=(x + w).ceil() as i32 {
                let qx = (px as f32 + 0.5 - cx).abs() - (hw - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (hh - r);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(px, py, rgb, alpha * cov);
                }
            }
        }
    }

    fn stroke_round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, thick: f32, rgb: [u8; 3], alpha: f32) {
        let hw = w * 0.5;
        let hh = h * 0.5;
        let cx = x + hw;
        let cy = y + hh;
        for py in (y - thick).floor() as i32..=(y + h + thick).ceil() as i32 {
            for px in (x - thick).floor() as i32..=(x + w + thick).ceil() as i32 {
                let qx = (px as f32 + 0.5 - cx).abs() - (hw - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (hh - r);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                let cov = (thick * 0.5 - dist.abs() + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(px, py, rgb, alpha * cov);
                }
            }
        }
    }

    fn draw_text(&mut self, x: i32, y: i32, scale: i32, text: &str, rgb: [u8; 3], alpha: f32, max_chars: usize) {
        let mut cx = x;
        for ch in text.chars().take(max_chars) {
            let rows = glyph_8x8(ch);
            for (ry, bits) in rows.iter().enumerate() {
                for rx in 0..8 {
                    if (bits & (1 << (7 - rx))) == 0 {
                        continue;
                    }
                    for sy in 0..scale {
                        for sx in 0..scale {
                            self.blend(cx + rx * scale + sx, y + ry as i32 * scale + sy, rgb, alpha);
                        }
                    }
                }
            }
            cx += 8 * scale;
        }
    }

    fn draw_text_centered(&mut self, cx: i32, y: i32, scale: i32, text: &str, rgb: [u8; 3], alpha: f32, max_width_px: i32) {
        let max_chars = (max_width_px / (8 * scale)).max(0) as usize;
        if max_chars == 0 {
            return;
        }
        let shown: String = text.chars().take(max_chars).collect();
        let w = shown.chars().count() as i32 * 8 * scale;
        self.draw_text(cx - w / 2, y, scale, &shown, rgb, alpha, max_chars);
    }

    fn draw_icon(&mut self, icon: &RgbaIcon, cx: f32, cy: f32, max_r: f32) {
        if icon.width == 0 || icon.height == 0 || max_r <= 0.0 {
            return;
        }
        let side = max_r * 2.0;
        let scale = (side / icon.width as f32).min(side / icon.height as f32);
        let dw = icon.width as f32 * scale;
        let dh = icon.height as f32 * scale;
        let left = cx - dw * 0.5;
        let top = cy - dh * 0.5;
        for py in top.floor() as i32..=(top + dh).ceil() as i32 {
            for px in left.floor() as i32..=(left + dw).ceil() as i32 {
                let fx = (px as f32 + 0.5 - left) / scale - 0.5;
                let fy = (py as f32 + 0.5 - top) / scale - 0.5;
                let ix = fx.floor() as i32;
                let iy = fy.floor() as i32;
                let tx = fx - ix as f32;
                let ty = fy - iy as f32;
                let mut premul = [0.0_f32; 3];
                let mut alpha_sum = 0.0_f32;
                for (ox, oy, wgt) in [
                    (0, 0, (1.0 - tx) * (1.0 - ty)),
                    (1, 0, tx * (1.0 - ty)),
                    (0, 1, (1.0 - tx) * ty),
                    (1, 1, tx * ty),
                ] {
                    let sx = (ix + ox).clamp(0, icon.width as i32 - 1) as u32;
                    let sy = (iy + oy).clamp(0, icon.height as i32 - 1) as u32;
                    let idx = ((sy * icon.width + sx) * 4) as usize;
                    let a = icon.rgba[idx + 3] as f32;
                    premul[0] += icon.rgba[idx] as f32 * a * wgt;
                    premul[1] += icon.rgba[idx + 1] as f32 * a * wgt;
                    premul[2] += icon.rgba[idx + 2] as f32 * a * wgt;
                    alpha_sum += a * wgt;
                }
                let dx = px as f32 + 0.5 - cx;
                let dy = py as f32 + 0.5 - cy;
                let clip = (max_r - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0);
                if clip <= 0.0 || alpha_sum <= 0.001 {
                    continue;
                }
                let rgb = [
                    (premul[0] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                    (premul[1] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                    (premul[2] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                ];
                self.blend(px, py, rgb, (alpha_sum / 255.0) * clip);
            }
        }
    }

    fn draw_glyph_icon(&mut self, text: &str, cx: f32, cy: f32, r: f32, rgb: [u8; 3], accent: [u8; 3]) {
        self.fill_circle(cx, cy, r, [24, 27, 40], 0.95);
        self.stroke_circle(cx, cy, r, 2.0, accent, 0.75);
        let ch = text.chars().next().unwrap_or('?').to_uppercase().to_string();
        let scale = if r >= 20.0 { 2 } else { 1 };
        let y = cy as i32 - (8 * scale) / 2;
        self.draw_text_centered(cx as i32, y, scale, &ch, rgb, 1.0, (r * 1.4) as i32);
    }

    fn draw_slider(&mut self, rect: Rect, fraction: f32, rgb: [u8; 3], hovered: bool) {
        let frac = fraction.clamp(0.0, 1.0);
        let kr = if hovered { 4.6 } else { 4.0 };
        if rect.h > rect.w {
            self.fill_round_rect(rect.x, rect.y, rect.w, rect.h, rect.w * 0.5, [58, 67, 92], 0.95);
            let fill_h = rect.h * frac;
            if fill_h > 0.5 {
                self.fill_round_rect(
                    rect.x,
                    rect.y + rect.h - fill_h,
                    rect.w,
                    fill_h,
                    rect.w * 0.5,
                    rgb,
                    1.0,
                );
            }
            let knob_x = rect.x + rect.w * 0.5;
            let knob_y = (rect.y + rect.h - fill_h).clamp(rect.y, rect.y + rect.h);
            self.fill_circle(knob_x, knob_y, kr + 1.0, [14, 17, 27], 0.85);
            self.fill_circle(knob_x, knob_y, kr, [245, 248, 255], 1.0);
            self.stroke_circle(knob_x, knob_y, kr, 1.1, rgb, 0.9);
        } else {
            self.fill_round_rect(rect.x, rect.y, rect.w, rect.h, rect.h * 0.5, [58, 67, 92], 0.95);
            let fill_w = rect.w * frac;
            if fill_w > 0.5 {
                self.fill_round_rect(rect.x, rect.y, fill_w, rect.h, rect.h * 0.5, rgb, 1.0);
            }
            let knob_x = rect.x + fill_w;
            let knob_y = rect.y + rect.h * 0.5;
            self.fill_circle(knob_x, knob_y, kr + 1.0, [14, 17, 27], 0.85);
            self.fill_circle(knob_x, knob_y, kr, [245, 248, 255], 1.0);
            self.stroke_circle(knob_x, knob_y, kr, 1.1, rgb, 0.9);
        }
    }
}

pub(crate) fn rasterize(view: &PanelView) -> Vec<u8> {
    let w = view.panel_w.clamp(1, PANEL_TEXTURE_W);
    let h = view.panel_h.clamp(1, PANEL_TEXTURE_H);
    let mut c = Canvas::new(w, h);
    let accent = style_color(view.style.accent);
    let bg = style_color(view.style.bg);
    let text_main = [238, 243, 255];
    let text_dim = [178, 190, 214];
    let card = [
        (bg[0] as f32 * 1.25 + 8.0).min(255.0) as u8,
        (bg[1] as f32 * 1.25 + 8.0).min(255.0) as u8,
        (bg[2] as f32 * 1.25 + 10.0).min(255.0) as u8,
    ];

    // Panel body.
    c.fill_round_rect(0.0, 0.0, w as f32, h as f32, 16.0, bg, 1.0);
    c.stroke_round_rect(0.0, 0.0, w as f32, h as f32, 16.0, 2.0, accent, 0.80);
    c.stroke_round_rect(3.0, 3.0, w as f32 - 6.0, h as f32 - 6.0, 13.0, 1.0, accent, 0.18);

    let narrow_vertical = view.mode == PanelMode::Panel && w < 160;
    if view.mode == PanelMode::Panel {
        // Header hint in the corner (hidden on a slim vertical bar).
        if !view.hover_text.is_empty() && !narrow_vertical {
            c.fill_round_rect(10.0, h as f32 - 22.0, (w - 20) as f32, 16.0, 5.0, [12, 14, 22], 0.78);
            c.draw_text(16, h - 19, 1, &view.hover_text, text_dim, 0.95, ((w - 32) / 8).max(1) as usize);
        }
        for (i, el) in view.elements.iter().enumerate() {
            // Open bounce: elements slide in from slightly below with a
            // stagger and overshoot, then settle. Hover spring adds glow.
            let e_open = view.anim.open1.get(i).copied().unwrap_or(1.0);
            let hs = view.anim.hover1.get(i).copied().unwrap_or(0.0);
            let hsc = hs.clamp(0.0, 1.0);
            let r = Rect {
                x: el.rect.x,
                y: el.rect.y + (1.0 - e_open) * 12.0,
                w: el.rect.w,
                h: el.rect.h,
            };
            let hovered = view
                .hovered
                .as_ref()
                .map_or(false, |h| el.hit.as_ref() == Some(h) || match (h, &el.hit) {
                    (PanelHit::SliderAudio, Some(PanelHit::Audio)) => true,
                    (PanelHit::SliderBrightness, Some(PanelHit::Brightness)) => true,
                    _ => false,
                });
            c.fill_round_rect(r.x, r.y, r.w, r.h, 10.0, card, 0.96);
            c.stroke_round_rect(
                r.x,
                r.y,
                r.w,
                r.h,
                10.0,
                (if hovered || el.attention { 2.2 } else { 1.4 }) + 0.8 * hs.max(0.0),
                if hovered {
                    [245, 169, 184]
                } else if el.attention {
                    [250, 200, 120]
                } else {
                    accent
                },
                if hovered {
                    0.95
                } else if el.attention {
                    0.55 + 0.35 * view.anim.pulse
                } else {
                    0.45
                },
            );
            if el.attention && !hovered {
                c.stroke_round_rect(
                    r.x - 3.0,
                    r.y - 3.0,
                    r.w + 6.0,
                    r.h + 6.0,
                    13.0,
                    1.8,
                    [250, 200, 120],
                    0.35 * view.anim.pulse,
                );
            }
            if hs > 0.01 {
                c.stroke_round_rect(
                    r.x - 3.0,
                    r.y - 3.0,
                    r.w + 6.0,
                    r.h + 6.0,
                    13.0,
                    2.0,
                    [245, 169, 184],
                    0.35 * hsc,
                );
            }
            let cx = r.x + r.w * 0.5;
            let cy = r.y + r.h * 0.5;
            match el.kind {
                PanelElementKind::Launcher => {
                    let gy = r.y + r.h * 0.40;
                    for row in 0..3 {
                        for col in 0..3 {
                            let cell = 6.0_f32;
                            let gap = 4.0_f32;
                            let x = cx + (col as f32 - 1.0) * (cell + gap) - cell * 0.5;
                            let y = gy + (row as f32 - 1.0) * (cell + gap) - cell * 0.5;
                            c.fill_round_rect(x, y, cell, cell, 1.5, accent, 0.95);
                        }
                    }
                    c.draw_text_centered(cx as i32, (r.y + r.h - 16.0) as i32, 1, "MENU", text_dim, 0.95, (r.w - 8.0) as i32);
                }
                PanelElementKind::Clock => {
                    if narrow_vertical {
                        c.draw_text_centered(cx as i32, (r.y + 10.0) as i32, 1, &view.clock, text_main, 1.0, (r.w - 8.0) as i32);
                        let short_date: String = view.date.chars().take(5).collect();
                        c.draw_text_centered(cx as i32, (r.y + 26.0) as i32, 1, &short_date, text_dim, 0.95, (r.w - 8.0) as i32);
                    } else {
                        c.draw_text_centered(cx as i32, (r.y + 10.0) as i32, 2, &view.clock, text_main, 1.0, (r.w - 18.0) as i32);
                        c.draw_text_centered(cx as i32, (r.y + 33.0) as i32, 1, &view.date, text_dim, 0.95, (r.w - 16.0) as i32);
                    }
                }
                PanelElementKind::Tray => {
                    if r.w > 100.0 {
                        let ix = r.x + r.h * 0.5;
                        if let Some(ref icon) = el.icon {
                            c.draw_icon(icon, ix, cy, r.h * 0.30);
                        } else {
                            let col = hash_color(&el.title);
                            c.draw_glyph_icon(&el.title, ix, cy, r.h * 0.28, col, accent);
                        }
                        let maxc = ((r.w - r.h - 16.0) / 8.0).max(1.0) as usize;
                        c.draw_text(
                            (r.x + r.h + 4.0) as i32,
                            (cy - 4.0) as i32,
                            1,
                            &el.title,
                            text_dim,
                            0.95,
                            maxc,
                        );
                    } else {
                        let icon_cy = if narrow_vertical { r.y + r.h * 0.40 } else { cy - 2.0 };
                        let icon_r = if narrow_vertical { r.w.min(r.h) * 0.25 } else { r.w.min(r.h) * 0.30 };
                        if let Some(ref icon) = el.icon {
                            c.draw_icon(icon, cx, icon_cy, icon_r);
                        } else {
                            let col = hash_color(&el.title);
                            c.draw_glyph_icon(&el.title, cx, icon_cy, icon_r, col, accent);
                        }
                        c.draw_text_centered(cx as i32, (r.y + r.h - 13.0) as i32, 1, &el.label, text_dim, 0.9, (r.w - 6.0) as i32);
                    }
                }
                PanelElementKind::Network => {
                    let icon_y = r.y + r.h * 0.40;
                    let fg = if el.connected { accent } else { [150, 158, 175] };
                    if el.connected && el.wifi {
                        let base_y = icon_y + r.h * 0.13;
                        for frac in [0.34_f32, 0.58, 0.82] {
                            let rr = r.h * frac * 0.5;
                            c.arc(cx, base_y, rr, -std::f32::consts::PI * 0.82, -std::f32::consts::PI * 0.18, 2.5, fg, 0.95);
                        }
                        c.fill_circle(cx, base_y, 2.6, fg, 0.95);
                    } else if el.connected {
                        c.stroke_circle(cx, icon_y, r.h * 0.18, 2.2, fg, 0.95);
                        c.line(cx - r.h * 0.18, icon_y, cx + r.h * 0.18, icon_y, 1.8, fg, 0.95);
                        c.line(cx, icon_y - r.h * 0.22, cx, icon_y + r.h * 0.22, 1.8, fg, 0.95);
                    } else {
                        c.stroke_circle(cx, icon_y, r.h * 0.18, 2.2, fg, 0.8);
                        c.line(cx - r.h * 0.15, icon_y - r.h * 0.15, cx + r.h * 0.15, icon_y + r.h * 0.15, 2.6, [240, 120, 145], 1.0);
                    }
                    c.draw_text_centered(cx as i32, (r.y + r.h - 16.0) as i32, 1, &el.label, text_dim, 0.95, (r.w - 8.0) as i32);
                }
                PanelElementKind::Audio => {
                    let m = if el.muted || !el.available { [240, 130, 150] } else { text_main };
                    let ix = if narrow_vertical { r.x + 14.0 } else { r.x + 22.0 };
                    let iy = if narrow_vertical { r.y + 15.0 } else { r.y + 22.0 };
                    c.fill_round_rect(ix - 8.0, iy - 4.5, 5.0, 9.0, 1.5, m, 1.0);
                    c.line(ix - 3.0, iy - 4.5, ix + 3.0, iy - 8.5, 2.4, m, 1.0);
                    c.line(ix + 3.0, iy - 8.5, ix + 3.0, iy + 8.5, 4.0, m, 1.0);
                    c.line(ix - 3.0, iy + 4.5, ix + 3.0, iy + 8.5, 2.4, m, 1.0);
                    if !el.muted && el.available {
                        c.arc(ix + 4.0, iy, 5.8, -std::f32::consts::FRAC_PI_3, std::f32::consts::FRAC_PI_3, 1.8, accent, 0.9);
                        c.arc(ix + 4.0, iy, 9.0, -std::f32::consts::FRAC_PI_3, std::f32::consts::FRAC_PI_3, 1.8, accent, 0.9);
                    } else if el.muted {
                        c.line(ix - 7.0, iy - 7.0, ix + 8.0, iy + 8.0, 2.4, [240, 130, 150], 1.0);
                    }
                    if narrow_vertical {
                        c.draw_text_centered((r.x + r.w - 17.0) as i32, (r.y + 11.0) as i32, 1, &el.label, text_main, 1.0, 34);
                    } else {
                        c.draw_text((r.x + 48.0) as i32, (r.y + 12.0) as i32, 1, "VOLUME", text_dim, 0.9, 10);
                        c.draw_text_centered(
                            (r.x + r.w - 26.0) as i32,
                            (r.y + 12.0) as i32,
                            1,
                            &el.label,
                            text_main,
                            1.0,
                            36,
                        );
                    }
                    let hovered_slider = matches!(view.hovered, Some(PanelHit::SliderAudio));
                    c.draw_slider(
                        el.slider_rect,
                        el.slider.unwrap_or(0.0),
                        if el.muted { [240, 130, 150] } else { accent },
                        hovered_slider,
                    );
                }
                PanelElementKind::Brightness => {
                    let col = if el.available { [250, 213, 145] } else { [130, 138, 155] };
                    let ix = if narrow_vertical { r.x + 14.0 } else { r.x + 22.0 };
                    let iy = if narrow_vertical { r.y + 15.0 } else { r.y + 21.0 };
                    c.fill_circle(ix, iy, 5.0, col, 1.0);
                    for k in 0..8 {
                        let a = k as f32 * std::f32::consts::TAU / 8.0;
                        c.line(
                            ix + a.cos() * 6.5,
                            iy + a.sin() * 6.5,
                            ix + a.cos() * 10.0,
                            iy + a.sin() * 10.0,
                            1.8,
                            col,
                            0.95,
                        );
                    }
                    if narrow_vertical {
                        c.draw_text_centered((r.x + r.w - 17.0) as i32, (r.y + 11.0) as i32, 1, &el.label, text_main, 1.0, 34);
                    } else {
                        c.draw_text((r.x + 48.0) as i32, (r.y + 12.0) as i32, 1, "BRIGHT", text_dim, 0.9, 10);
                        c.draw_text_centered(
                            (r.x + r.w - 26.0) as i32,
                            (r.y + 12.0) as i32,
                            1,
                            &el.label,
                            text_main,
                            1.0,
                            36,
                        );
                    }
                    let hovered_slider = matches!(view.hovered, Some(PanelHit::SliderBrightness));
                    c.draw_slider(el.slider_rect, el.slider.unwrap_or(0.0), col, hovered_slider);
                }
                PanelElementKind::Battery => {
                    let percent = el.label.trim_end_matches('%').parse::<i32>().unwrap_or(0).clamp(0, 100);
                    let bx = if narrow_vertical { r.x + 10.0 } else { r.x + 16.0 };
                    let by = r.y + 11.0;
                    let bw = if narrow_vertical { r.w - 24.0 } else { r.w - 36.0 };
                    let bh = 20.0;
                    c.stroke_round_rect(bx, by, bw, bh, 4.0, 2.0, text_main, 0.9);
                    c.fill_round_rect(bx + bw + 1.0, by + 5.0, 3.5, bh - 10.0, 1.0, text_main, 0.9);
                    let fill_col = if !el.available {
                        [130, 138, 155]
                    } else if percent <= 15 {
                        [240, 120, 145]
                    } else if percent <= 35 {
                        [250, 200, 120]
                    } else {
                        [150, 225, 180]
                    };
                    let inner = (bw - 6.0).max(0.0) * percent as f32 / 100.0;
                    if inner > 0.5 {
                        c.fill_round_rect(bx + 3.0, by + 3.0, inner, bh - 6.0, 2.0, fill_col, 0.95);
                    }
                    if el.charging {
                        c.line(cx + 1.0, by + 2.0, cx - 4.0, by + 10.0, 2.0, [255, 244, 180], 1.0);
                        c.line(cx - 4.0, by + 10.0, cx + 2.0, by + 10.0, 2.0, [255, 244, 180], 1.0);
                        c.line(cx + 2.0, by + 10.0, cx - 4.0, by + bh - 2.0, 2.0, [255, 244, 180], 1.0);
                    }
                    c.draw_text_centered(cx as i32, (r.y + r.h - 16.0) as i32, 1, &el.label, text_dim, 0.95, (r.w - 8.0) as i32);
                }
                PanelElementKind::Apps => {
                    if view.running_apps.is_empty() {
                        c.draw_text_centered(cx as i32, (cy - 4.0) as i32, 1, if narrow_vertical { "NO APPS" } else { "NO WINDOWS" }, text_dim, 0.9, (r.w - 8.0) as i32);
                    } else {
                        for (i, app) in view.running_apps.iter().enumerate() {
                            let Some(ar) = view.running_app_rects.get(i) else { continue };
                            let acx = ar.x + ar.w * 0.5;
                            let acy = ar.y + ar.h * 0.5;
                            let hovered_app = view.hovered == Some(PanelHit::RunningApp(i));
                            let ring_col = if hovered_app {
                                [245, 169, 184]
                            } else if app.focused {
                                [170, 240, 220]
                            } else {
                                accent
                            };
                            if let Some(ref icon) = app.icon {
                                c.draw_icon(icon, acx, acy, ar.w * 0.34);
                            } else {
                                let col = hash_color(if app.app_id.is_empty() { &app.title } else { &app.app_id });
                                c.draw_glyph_icon(&app.title, acx, acy, ar.w * 0.34, col, accent);
                            }
                            c.stroke_circle(acx, acy, ar.w * 0.42, if hovered_app || app.focused { 2.2 } else { 1.2 }, ring_col, 0.85);
                        }
                    }
                }
                PanelElementKind::Settings => {
                    let ix = cx;
                    let iy = r.y + r.h * 0.40;
                    c.stroke_circle(ix, iy, 10.0, 2.4, accent, 0.92);
                    c.fill_circle(ix, iy, 3.6, accent, 0.95);
                    for k in 0..8 {
                        let a = k as f32 * std::f32::consts::TAU / 8.0;
                        c.line(
                            ix + a.cos() * 10.5,
                            iy + a.sin() * 10.5,
                            ix + a.cos() * 14.5,
                            iy + a.sin() * 14.5,
                            2.4,
                            accent,
                            0.9,
                        );
                    }
                    c.draw_text_centered(cx as i32, (r.y + r.h - 16.0) as i32, 1, if narrow_vertical { "SET" } else { "SETTINGS" }, text_dim, 0.95, (r.w - 4.0) as i32);
                }
            }
            let _ = i;
        }
    } else if view.mode == PanelMode::Apps {
        c.draw_text(16, 18, 2, "APPLICATIONS", text_main, 1.0, 18);
        c.draw_text_centered(
            (w - 90) as i32,
            22,
            1,
            &format!("{}/{}", view.app_page + 1, view.app_pages.max(1)),
            text_dim,
            0.95,
            60,
        );
        for (i, entry) in view.app_entries.iter().enumerate() {
            let Some(rect) = view.app_entry_rects.get(i) else { continue };
            // Entrance: cells slide up into place with a slight overshoot,
            // staggered, and fade in.
            let e = view.anim.panel_e.get(i).copied().unwrap_or(1.0);
            let ea = e.clamp(0.0, 1.0);
            let rect = Rect {
                x: rect.x,
                y: rect.y + (1.0 - e) * 16.0,
                w: rect.w,
                h: rect.h,
            };
            let hovered = view.hovered == Some(PanelHit::AppEntry(i));
            if hovered {
                c.fill_round_rect(rect.x, rect.y, rect.w, rect.h, 9.0, [34, 41, 60], 0.96 * ea);
                c.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, 9.0, 1.6, [245, 169, 184], 0.85 * ea);
            } else {
                c.fill_round_rect(rect.x, rect.y, rect.w, rect.h, 9.0, card, 0.65 * ea);
            }
            let ico_cx = rect.x + 24.0;
            let ico_cy = rect.y + rect.h * 0.5;
            if let Some(ref icon) = entry.icon {
                c.draw_icon(icon, ico_cx, ico_cy, 16.0);
            } else {
                let col = hash_color(&entry.name);
                c.draw_glyph_icon(&entry.name, ico_cx, ico_cy, 15.0, col, accent);
            }
            c.draw_text(
                (rect.x + 48.0) as i32,
                (ico_cy - 8.0) as i32,
                2,
                &entry.name,
                if hovered { text_main } else { [225, 233, 247] },
                0.98,
                (((rect.w - 56.0) / 16.0).max(1.0)) as usize,
            );
        }
        if view.app_entries.is_empty() {
            c.draw_text_centered(w / 2, h / 2 - 8, 1, "NO APPLICATIONS FOUND", text_dim, 0.95, w - 40);
        }
        draw_controls(&mut c, view, &accent, &card);
    } else {
        draw_controls(&mut c, view, &accent, &card);
    }

    let opacity = view.style.opacity.clamp(0.0, 1.0)
        * view.anim.fade.clamp(0.0, 1.0);
    if opacity < 0.999 {
        for px in c.buf.chunks_exact_mut(4) {
            px[3] = (px[3] as f32 * opacity).round().clamp(0.0, 255.0) as u8;
        }
    }
    c.buf
}

fn draw_controls(c: &mut Canvas, view: &PanelView, accent: &[u8; 3], card: &[u8; 3]) {
    let text_main = [238, 243, 255];
    let text_dim = [178, 190, 214];
    for ctrl in &view.settings_controls {
        let r = ctrl.rect;
        let hovered = ctrl
            .hit
            .as_ref()
            .is_some_and(|h| view.hovered.as_ref() == Some(h));
        let is_label_only = ctrl.hit.is_none();
        if is_label_only && ctrl.swatch.is_none() {
            let y = (r.y + (r.h - 8.0) * 0.5) as i32;
            if let Some(ref val) = ctrl.value {
                c.draw_text((r.x + 4.0) as i32, y, 1, &ctrl.label, text_dim, 0.95, ((r.w / 8.0).max(1.0)) as usize);
                let chars = val.chars().count() as i32;
                let vx = (r.x + r.w - 4.0) as i32 - chars * 8;
                c.draw_text(vx, y, 1, val, text_main, 1.0, (r.w / 8.0).max(1.0) as usize);
            } else {
                c.draw_text((r.x + 4.0) as i32, y, 1, &ctrl.label, text_dim, 0.95, ((r.w / 8.0).max(1.0)) as usize);
            }
            continue;
        }
        let fill = if ctrl.selected {
            [
                (accent[0] as f32 * 0.22) as u8 + 18,
                (accent[1] as f32 * 0.22) as u8 + 20,
                (accent[2] as f32 * 0.22) as u8 + 30,
            ]
        } else if hovered {
            [42, 49, 70]
        } else {
            *card
        };
        c.fill_round_rect(r.x, r.y, r.w, r.h, 8.0, fill, 0.96);
        c.stroke_round_rect(
            r.x,
            r.y,
            r.w,
            r.h,
            8.0,
            if hovered || ctrl.selected { 2.0 } else { 1.2 },
            if hovered { [245, 169, 184] } else { *accent },
            if hovered { 1.0 } else if ctrl.selected { 0.85 } else { 0.35 },
        );
        let y = (r.y + (r.h - 8.0) * 0.5) as i32;
        let mut text_x = (r.x + 8.0) as i32;
        if let Some(swatch) = ctrl.swatch {
            let sw = Rect { x: r.x + 8.0, y: r.y + (r.h - 16.0) * 0.5, w: 20.0, h: 16.0 };
            c.fill_round_rect(sw.x, sw.y, sw.w, sw.h, 3.0, swatch, 1.0);
            c.stroke_round_rect(sw.x, sw.y, sw.w, sw.h, 3.0, 1.2, text_main, 0.7);
            text_x = (sw.x + sw.w + 8.0) as i32;
        }
        let max_chars = (((r.x + r.w - 8.0) as i32 - text_x) / 8).max(1) as usize;
        c.draw_text(text_x, y, 1, &ctrl.label, if ctrl.selected { text_main } else { [220, 228, 244] }, 0.98, max_chars);
        if let Some(ref val) = ctrl.value {
            let chars = val.chars().count() as i32;
            let vx = (r.x + r.w - 8.0) as i32 - chars * 8;
            if vx > text_x + 80 {
                c.draw_text(vx, y, 1, val, text_dim, 0.95, ((r.x + r.w - vx as f32 - 4.0) / 8.0).max(0.0) as usize);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Launch helpers
// ---------------------------------------------------------------------------

pub(crate) fn spawn_shell(cmd: &str, socket_name: &str) {
    match Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .env("WAYLAND_DISPLAY", socket_name)
        .spawn()
    {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(err) => eprintln!("[dimwm] failed to execute `{cmd}`: {err}"),
    }
}

pub(crate) fn launch_desktop(entry: &DesktopEntry, socket_name: &str) {
    let cmd = if entry.terminal {
        format!(
            "if command -v alacritty >/dev/null 2>&1; then alacritty -e sh -c '{}'; else sh -c '{}'; fi",
            entry.exec.replace('\'', "'\\''"),
            entry.exec.replace('\'', "'\\''")
        )
    } else {
        entry.exec.clone()
    };
    spawn_shell(&cmd, socket_name);
}

pub(crate) fn trigger_set_audio(percent: i32, socket_name: &str, server: AudioServer) {
    let pct = percent.clamp(0, 100);
    let frac = pct as f32 / 100.0;
    let cmd = match server {
        AudioServer::PulseAudio => {
            format!("pactl set-sink-volume @DEFAULT_SINK@ {pct}%")
        }
        AudioServer::PipeWire => {
            format!("wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ {frac:.2}")
        }
    };
    spawn_shell(&cmd, socket_name);
}

pub(crate) fn trigger_set_brightness(percent: i32, socket_name: &str) {
    let pct = percent.clamp(1, 100);
    spawn_shell(
        &format!(
            "if command -v brightnessctl >/dev/null 2>&1; then brightnessctl -q set {pct}%; else for f in /sys/class/backlight/*/brightness; do [ -e \"$f\" ] || continue; m=$(cat \"${{f%brightness}}max_brightness\" 2>/dev/null) || continue; [ \"$m\" -gt 0 ] || continue; v=$((m * {pct} / 100)); [ \"$v\" -lt 1 ] && v=1; echo \"$v\" > \"$f\" 2>/dev/null && break; done; fi"
        ),
        socket_name,
    );
}

pub(crate) fn step_audio(socket_name: &str, delta: i32, server: AudioServer) {
    let step = delta.abs().max(1);
    let sign = if delta >= 0 { "+" } else { "-" };
    let wp_step = if delta >= 0 {
        format!("{step}%+")
    } else {
        format!("{step}%-")
    };
    let cmd = match server {
        AudioServer::PulseAudio => {
            format!("pactl set-sink-volume @DEFAULT_SINK@ {sign}{step}%")
        }
        AudioServer::PipeWire => {
            format!("wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ {wp_step}")
        }
    };
    spawn_shell(&cmd, socket_name);
}

pub(crate) fn step_brightness(socket_name: &str, delta: i32) {
    let step = delta.abs().max(1);
    let bc_step = if delta >= 0 {
        format!("+{step}%")
    } else {
        format!("-{step}%")
    };
    let op = if delta >= 0 { "+" } else { "-" };
    spawn_shell(
        &format!(
            "if command -v brightnessctl >/dev/null 2>&1; then brightnessctl -q set {bc_step}; else for f in /sys/class/backlight/*/brightness; do [ -e \"$f\" ] || continue; m=$(cat \"${{f%brightness}}max_brightness\" 2>/dev/null) || continue; [ \"$m\" -gt 0 ] || continue; cur=$(cat \"$f\" 2>/dev/null) || continue; d=$(( (m * {step} + 50) / 100 )); [ \"$d\" -lt 1 ] && d=1; v=$(( cur {op} d )); [ \"$v\" -lt 1 ] && v=1; [ \"$v\" -gt \"$m\" ] && v=$m; echo \"$v\" > \"$f\" 2>/dev/null && break; done; fi"
        ),
        socket_name,
    );
}

pub(crate) fn trigger_audio_toggle(socket_name: &str, server: AudioServer) {
    let cmd = match server {
        AudioServer::PulseAudio => "pactl set-sink-mute @DEFAULT_SINK@ toggle",
        AudioServer::PipeWire => "wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle",
    };
    spawn_shell(cmd, socket_name);
}

pub(crate) fn trigger_network_editor(socket_name: &str) {
    spawn_shell(
        "if command -v nm-connection-editor >/dev/null 2>&1; then nm-connection-editor; elif command -v nmtui >/dev/null 2>&1 && command -v alacritty >/dev/null 2>&1; then alacritty -e nmtui; fi",
        socket_name,
    );
}


// ---------------------------------------------------------------------------
// Radial menu (Center panel mode)
// ---------------------------------------------------------------------------

pub(crate) const RADIAL_CANVAS: i32 = 1200;
const RADIAL_APPS_PER_PAGE: usize = 16;
const RADIAL_APP_PANEL_W: f32 = 760.0;
const RADIAL_APP_PANEL_H: f32 = 620.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ring1Kind {
    Tray { service: Option<String>, path: Option<String>, interface: Option<String> },
    Network,
    Audio,
    Brightness,
    Battery,
}

pub(crate) struct Ring1Entry {
    pub kind: Ring1Kind,
    pub title: String,
    pub label: String,
    pub icon: Option<Arc<RgbaIcon>>,
    pub attention: bool,
    /// 0.0..=1.0 for slider-backed items (audio/brightness).
    pub slider: Option<f32>,
}

pub(crate) struct Ring2Entry {
    pub window_idx: usize,
    pub title: String,
    pub app_id: String,
    pub icon: Option<Arc<RgbaIcon>>,
    pub focused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RadialHit {
    Center,
    Ring1(usize),
    Ring2(usize),
    AppEntry(usize),
    AppPrev,
    AppNext,
    Panel,
}

pub(crate) struct RadialLayout {
    pub used: i32,
    pub cx: f32,
    pub cy: f32,
    pub center_r: f32,
    pub ring1_r: f32,
    pub ring1_item_r: f32,
    pub ring2_r: f32,
    pub ring2_item_r: f32,
    pub ring1_pos: Vec<(f32, f32)>,
    pub ring2_pos: Vec<(f32, f32)>,
    pub panel: Rect,
    pub prev_rect: Rect,
    pub next_rect: Rect,
    pub app_cells: Vec<Rect>,
}

/// Per-frame animation snapshot consumed by the rasterizer. All easings are
/// in "appear" space: 0 = hidden/at-center, 1 = settled final state, values
/// slightly above 1 mean the characteristic overshoot of a bounce.
#[derive(Clone, Debug, Default)]
pub(crate) struct RadialAnim {
    /// Scrim fade-in (0..1, no overshoot).
    pub fade: f32,
    /// Center disc pop.
    pub center_e: f32,
    /// Hover spring value for the center disc.
    pub center_hover: f32,
    /// Staggered fly-out-from-center easings, one per ring item.
    pub open1: Vec<f32>,
    pub open2: Vec<f32>,
    /// Hover springs (underdamped: overshoot = bounce), one per ring item.
    pub hover1: Vec<f32>,
    pub hover2: Vec<f32>,
    /// App-panel cell entrances, one per visible entry.
    pub panel_e: Vec<f32>,
    /// 0..1 pulse phase for attention (needs-attention) tray items.
    pub pulse: f32,
}

pub(crate) struct RadialView {
    pub layout: RadialLayout,
    pub anim: RadialAnim,
    pub clock: String,
    pub date: String,
    pub ring1: Vec<Ring1Entry>,
    pub ring2: Vec<Ring2Entry>,
    pub app_menu_open: bool,
    pub app_page: usize,
    pub app_pages: usize,
    pub app_entries: Vec<AppEntryView>,
    pub hovered: Option<RadialHit>,
    pub hover_text: String,
}

pub(crate) struct RadialMenu {
    pub open: bool,
    pub app_menu_open: bool,
    pub app_page: usize,
    pub hovered: Option<RadialHit>,
    pub serial: u64,
    pub view: Option<RadialView>,
    pub apps: Vec<DesktopEntry>,
    icons: IconCache,
    data: SystemData,
    data_version: u64,
    monitor: RingMonitor,
    last_minute: i64,
    last_window_sig: Vec<(String, Option<String>, bool)>,
    last_cursor: (f64, f64),
    last_win_size: (i32, i32),
    audio_server: AudioServer,
    audio_pending: Option<(i32, Instant)>,
    brightness_pending: Option<(i32, Instant)>,
    dirty: bool,
    opened_at: Option<Instant>,
    panel_at: Option<Instant>,
    /// Hover springs keyed by (kind, index): kind 0 = ring1, 1 = ring2,
    /// 2 = center. Value = (spring position, spring velocity).
    springs: HashMap<(u8, usize), (f32, f32)>,
    last_sync: Option<Instant>,
    anim_dt: f32,
}

impl RadialMenu {
    pub fn new(audio_server: AudioServer) -> Self {
        let monitor = RingMonitor::start(audio_server);
        let data = monitor.snapshot();
        let version = monitor.version();
        let apps = load_desktop_entries();
        Self {
            open: false,
            app_menu_open: false,
            app_page: 0,
            hovered: None,
            serial: 1,
            view: None,
            apps,
            icons: IconCache::default(),
            data,
            data_version: version,
            monitor,
            last_minute: i64::MIN,
            last_window_sig: Vec::new(),
            last_cursor: (f64::NAN, f64::NAN),
            last_win_size: (0, 0),
            audio_server,
            audio_pending: None,
            brightness_pending: None,
            dirty: true,
            opened_at: None,
            panel_at: None,
            springs: HashMap::new(),
            last_sync: None,
            anim_dt: 0.0,
        }
    }

    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.app_menu_open = false;
        self.app_page = 0;
        self.audio_pending = None;
        self.brightness_pending = None;
        self.dirty = true;
        if self.open {
            self.last_minute = i64::MIN;
            self.last_cursor = (f64::NAN, f64::NAN);
            self.last_window_sig.clear();
            self.data_version = self.monitor.version().wrapping_sub(1);
            self.monitor.set_active(true);
            self.opened_at = Some(Instant::now());
            self.panel_at = None;
            self.springs.clear();
            self.last_sync = None;
            self.dirty = true;
        } else {
            self.monitor.set_active(false);
            self.opened_at = None;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.app_menu_open = false;
        self.audio_pending = None;
        self.brightness_pending = None;
        self.monitor.set_active(false);
        self.opened_at = None;
        self.dirty = true;
    }

    pub fn toggle_app_menu(&mut self) {
        self.app_menu_open = !self.app_menu_open;
        self.app_page = 0;
        if self.app_menu_open {
            self.panel_at = Some(Instant::now());
        }
        self.dirty = true;
    }

    pub fn set_app_menu_open(&mut self, open: bool) {
        if self.app_menu_open != open {
            self.app_menu_open = open;
            self.app_page = 0;
            if open {
                self.panel_at = Some(Instant::now());
            }
            self.dirty = true;
        }
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn set_audio_server(&mut self, server: AudioServer) {
        self.audio_server = server;
        self.monitor.set_audio_server(server);
        self.data_version = self.monitor.version().wrapping_sub(1);
        self.dirty = true;
    }

    pub fn change_page(&mut self, delta: i32) {
        if !self.app_menu_open {
            return;
        }
        let pages = self.app_page_count();
        let next = (self.app_page as i32 + delta).rem_euclid(pages as i32) as usize;
        if next != self.app_page {
            self.app_page = next;
            self.panel_at = Some(Instant::now());
            self.dirty = true;
        }
    }

    fn app_page_count(&self) -> usize {
        self.apps.len().div_ceil(RADIAL_APPS_PER_PAGE).max(1)
    }

    pub fn scroll_apps(&mut self, delta: i32) {
        if self.app_menu_open {
            self.change_page(if delta > 0 { 1 } else { -1 });
        }
    }

    pub fn slider_kind(&self, idx: usize) -> Option<RingSliderKind> {
        let view = self.view.as_ref()?;
        match &view.ring1.get(idx)?.kind {
            Ring1Kind::Audio => Some(RingSliderKind::Audio),
            Ring1Kind::Brightness => Some(RingSliderKind::Brightness),
            _ => None,
        }
    }

    pub fn slider_fraction_at(
        &self,
        idx: usize,
        cursor: (f64, f64),
        win_size: Size<i32, Physical>,
    ) -> Option<f32> {
        let view = self.view.as_ref()?;
        let entry = view.ring1.get(idx)?;
        entry.slider?;
        let &(px, _) = view.layout.ring1_pos.get(idx)?;
        let local = radial_local_coords(cursor, win_size.w, win_size.h, view.layout.used);
        let half_w = view.layout.ring1_item_r * 0.75;
        if half_w <= 0.0 {
            return None;
        }
        Some(((local.0 - px) / (half_w * 2.0) + 0.5).clamp(0.0, 1.0))
    }

    /// True when the cursor is actually on the small slider track under a
    /// radial item (not merely somewhere on the icon disc), so clicking an
    /// audio/brightness icon doesn't jump the value to a random amount.
    pub fn slider_track_at(
        &self,
        idx: usize,
        cursor: (f64, f64),
        win_size: Size<i32, Physical>,
    ) -> bool {
        let Some(view) = self.view.as_ref() else { return false };
        let Some(entry) = view.ring1.get(idx) else { return false };
        if entry.slider.is_none() {
            return false;
        }
        let Some(&(px, py)) = view.layout.ring1_pos.get(idx) else { return false };
        let local = radial_local_coords(cursor, win_size.w, win_size.h, view.layout.used);
        let r = view.layout.ring1_item_r;
        let slider_cy = py + r * 0.42;
        (local.0 - px).abs() <= r * 0.8 && (local.1 - slider_cy).abs() <= 11.0
    }

    pub fn preview_slider(&mut self, idx: usize, fraction: f32) -> bool {
        let Some(kind) = self.slider_kind(idx) else {
            return false;
        };
        let now = Instant::now();
        match kind {
            RingSliderKind::Audio => {
                let pct = (fraction.clamp(0.0, 1.0) * 100.0).round() as i32;
                let prev = self
                    .audio_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.audio.volume);
                self.audio_pending = Some((pct, now));
                if pct != prev {
                    self.dirty = true;
                    true
                } else {
                    false
                }
            }
            RingSliderKind::Brightness => {
                let pct = ((fraction.clamp(0.0, 1.0) * 100.0).round() as i32).clamp(1, 100);
                let prev = self
                    .brightness_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.brightness.percent);
                self.brightness_pending = Some((pct, now));
                if pct != prev {
                    self.dirty = true;
                    true
                } else {
                    false
                }
            }
        }
    }

    pub fn commit_slider(&mut self, idx: usize, socket_name: &str) {
        let Some(kind) = self.slider_kind(idx) else {
            return;
        };
        let now = Instant::now();
        match kind {
            RingSliderKind::Audio => {
                let pct = self
                    .audio_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.audio.volume)
                    .clamp(0, 100);
                self.audio_pending = Some((pct, now));
                trigger_set_audio(pct, socket_name, self.audio_server);
            }
            RingSliderKind::Brightness => {
                let pct = self
                    .brightness_pending
                    .map(|(v, _)| v)
                    .unwrap_or(self.data.brightness.percent)
                    .clamp(1, 100);
                self.brightness_pending = Some((pct, now));
                trigger_set_brightness(pct, socket_name);
            }
        }
    }

    pub fn send_tray_click(&self, hit: &RadialHit, right: bool, cursor: (f64, f64)) {
        let Some(view) = self.view.as_ref() else { return };
        let RadialHit::Ring1(idx) = hit else { return };
        let Some(entry) = view.ring1.get(*idx) else { return };
        if let Ring1Kind::Tray {
            service: Some(service),
            path: Some(path),
            interface,
        } = &entry.kind
        {
            self.monitor.send_tray(
                service,
                path,
                interface.as_deref().unwrap_or("org.kde.StatusNotifierItem"),
                right,
                cursor.0 as i32,
                cursor.1 as i32,
            );
        }
    }

    pub fn tray_service_for(&self, idx: usize) -> Option<(String, String, String)> {
        let view = self.view.as_ref()?;
        let entry = view.ring1.get(idx)?;
        match &entry.kind {
            Ring1Kind::Tray {
                service: Some(service),
                path: Some(path),
                interface,
            } => Some((
                service.clone(),
                path.clone(),
                interface
                    .clone()
                    .unwrap_or_else(|| "org.kde.StatusNotifierItem".to_string()),
            )),
            _ => None,
        }
    }

    /// Syncs system/window state and re-rasterizes the cached view when
    /// anything visible changed. Returns the current render serial.
    pub fn sync(
        &mut self,
        windows: &[Window3D],
        focused_idx: usize,
        cursor: (f64, f64),
        win_size: Size<i32, Physical>,
    ) -> u64 {
        if !self.open {
            return 0;
        }
        let now = Instant::now();
        self.anim_dt = self
            .last_sync
            .map_or(0.0, |t| now.duration_since(t).as_secs_f32().min(0.05));
        self.last_sync = Some(now);
        let version = self.monitor.version();
        if version != self.data_version {
            self.data_version = version;
            self.data = self.monitor.snapshot();
            if let Some((pending, _)) = self.audio_pending {
                if (self.data.audio.volume - pending).abs() <= 2 {
                    self.audio_pending = None;
                }
            }
            if let Some((pending, _)) = self.brightness_pending {
                if (self.data.brightness.percent - pending).abs() <= 2 {
                    self.brightness_pending = None;
                }
            }
            self.dirty = true;
        }
        let now = Instant::now();
        if let Some((_, at)) = self.audio_pending {
            if now.duration_since(at) > Duration::from_millis(1800) {
                self.audio_pending = None;
                self.dirty = true;
            }
        }
        if let Some((_, at)) = self.brightness_pending {
            if now.duration_since(at) > Duration::from_millis(1800) {
                self.brightness_pending = None;
                self.dirty = true;
            }
        }
        let minute = local_minute_id();
        if minute != self.last_minute {
            self.last_minute = minute;
            self.dirty = true;
        }
        let mut win_sig = Vec::new();
        for (idx, win) in windows.iter().enumerate() {
            if win.closing || !win.surface.alive() {
                continue;
            }
            let (title, app_id) = window_identity(win.surface.wl_surface());
            win_sig.push((title, app_id, idx == focused_idx));
        }
        if win_sig != self.last_window_sig {
            self.last_window_sig = win_sig;
            self.dirty = true;
        }
        let size_key = (win_size.w, win_size.h);
        if cursor != self.last_cursor || size_key != self.last_win_size {
            self.last_cursor = cursor;
            self.last_win_size = size_key;
            self.dirty = true;
        }
        // Keep re-rasterizing while any bounce is still in flight: the
        // open stagger, hover springs, panel entrances, and the attention
        // pulse all animate for a few hundred ms after their trigger.
        if !self.dirty {
            let open_animating = self
                .opened_at
                .map_or(false, |t| t.elapsed().as_secs_f32() < 1.15);
            let panel_animating = self.app_menu_open
                && self
                    .panel_at
                    .map_or(false, |t| t.elapsed().as_secs_f32() < 0.75);
            let spring_animating = self.springs.values().any(|&(x, v)| {
                (x.abs() > 0.002 && x.abs() < 0.998) || v.abs() > 0.02 || x < -0.002 || x > 1.002
            });
            let attention = self
                .view
                .as_ref()
                .map_or(false, |v| v.ring1.iter().any(|e| e.attention));
            if open_animating || panel_animating || spring_animating || attention {
                self.dirty = true;
            }
        }
        if self.dirty {
            self.rebuild(windows, focused_idx, cursor, win_size);
            self.dirty = false;
            self.serial = self.serial.wrapping_add(1).max(1);
        }
        self.serial
    }

    fn rebuild(
        &mut self,
        windows: &[Window3D],
        focused_idx: usize,
        cursor: (f64, f64),
        win_size: Size<i32, Physical>,
    ) {
        let (clock, date, _) = local_clock_date();

        let mut ring1 = Vec::new();
        for item in &self.data.tray {
            let theme_path_icon = item.icon_theme_path.as_deref().and_then(|dir| {
                let name = item.icon_name.as_deref()?;
                let p = if name.ends_with(".png") {
                    Path::new(dir).join(name)
                } else {
                    Path::new(dir).join(format!("{name}.png"))
                };
                self.icons.resolve_path(&p.to_string_lossy())
            });
            let icon = theme_path_icon
                .or_else(|| {
                    item.icon_name
                        .as_deref()
                        .and_then(|n| self.icons.resolve_name(n))
                })
                .or_else(|| item.pixmap.as_ref().map(|p| Arc::new(p.clone())));
            let title = if item.title.is_empty() {
                "Tray item".to_string()
            } else {
                item.title.clone()
            };
            ring1.push(Ring1Entry {
                kind: Ring1Kind::Tray {
                    service: Some(item.service.clone()),
                    path: Some(item.path.clone()),
                    interface: Some(item.interface.clone()),
                },
                label: short_label(&title, 8),
                title,
                icon,
                attention: item.status.eq_ignore_ascii_case("NeedsAttention"),
                slider: None,
            });
        }

        let network = &self.data.network;
        let net_label = if network.connected {
            if network.connection.is_empty() {
                match network.kind {
                    NetKind::Wifi => "WIFI".to_string(),
                    NetKind::Ethernet => "ETH".to_string(),
                    _ => "NET".to_string(),
                }
            } else {
                short_label(&network.connection, 9)
            }
        } else if network.connecting {
            "WAIT".to_string()
        } else {
            "OFF".to_string()
        };
        let net_title = if network.connected {
            format!(
                "Network: {} ({})",
                if network.connection.is_empty() {
                    net_label.as_str()
                } else {
                    network.connection.as_str()
                },
                match network.kind {
                    NetKind::Wifi => "Wi-Fi",
                    NetKind::Ethernet => "Ethernet",
                    NetKind::Other => "Connected",
                    NetKind::None => "Network",
                }
            )
        } else if network.connecting {
            "Network: connecting...".to_string()
        } else {
            "Network: disconnected (click to open editor)".to_string()
        };
        ring1.push(Ring1Entry {
            kind: Ring1Kind::Network,
            title: net_title,
            label: net_label,
            icon: None,
            attention: false,
            slider: None,
        });

        let audio = &self.data.audio;
        let audio_volume = self
            .audio_pending
            .map(|(v, _)| v)
            .unwrap_or(audio.volume)
            .clamp(0, 100);
        let audio_label = if audio.available {
            format!("{audio_volume}%")
        } else {
            "--".to_string()
        };
        let audio_title = if audio.available {
            format!(
                "Volume: {}{} - drag slider, right-click to mute",
                audio_volume,
                if audio.muted { "% (muted)" } else { "%" }
            )
        } else {
            "Audio: no sink found".to_string()
        };
        ring1.push(Ring1Entry {
            kind: Ring1Kind::Audio,
            title: audio_title,
            label: audio_label,
            icon: None,
            attention: false,
            slider: audio.available.then_some(audio_volume as f32 / 100.0),
        });

        let brightness = &self.data.brightness;
        let brightness_percent = self
            .brightness_pending
            .map(|(v, _)| v)
            .unwrap_or(brightness.percent)
            .clamp(0, 100);
        let bright_label = if brightness.available {
            format!("{brightness_percent}%")
        } else {
            "--".to_string()
        };
        let bright_title = if brightness.available {
            format!("Brightness: {brightness_percent}% - drag slider")
        } else {
            "Brightness: no backlight found".to_string()
        };
        ring1.push(Ring1Entry {
            kind: Ring1Kind::Brightness,
            title: bright_title,
            label: bright_label,
            icon: None,
            attention: false,
            slider: brightness
                .available
                .then_some(brightness_percent as f32 / 100.0),
        });

        let battery = &self.data.battery;
        let bat_label = if battery.present {
            format!("{}%", battery.percent)
        } else {
            "--".to_string()
        };
        let bat_title = if battery.present {
            format!("Battery: {}% {}", battery.percent, battery.status)
        } else {
            "Battery: not found".to_string()
        };
        ring1.push(Ring1Entry {
            kind: Ring1Kind::Battery,
            title: bat_title,
            label: bat_label,
            icon: None,
            attention: battery.present && battery.percent <= 15 && !battery.charging,
            slider: None,
        });

        let mut ring2 = Vec::new();
        for (idx, win) in windows.iter().enumerate() {
            if win.closing || !win.surface.alive() {
                continue;
            }
            let (title, app_id) = window_identity(win.surface.wl_surface());
            let app_id_str = app_id.clone().unwrap_or_default();
            let icon_name = self
                .apps
                .iter()
                .find(|a| {
                    !app_id_str.is_empty() && a.app_id.eq_ignore_ascii_case(&app_id_str)
                })
                .or_else(|| {
                    if title.is_empty() {
                        None
                    } else {
                        self.apps.iter().find(|a| {
                            title.to_lowercase().contains(&a.name.to_lowercase())
                        })
                    }
                })
                .and_then(|a| a.icon.as_deref())
                .and_then(|n| self.icons.resolve_name(n));
            let title = if title.is_empty() {
                if app_id_str.is_empty() {
                    "Window".to_string()
                } else {
                    app_id_str.clone()
                }
            } else {
                title
            };
            ring2.push(Ring2Entry {
                window_idx: idx,
                title,
                app_id: app_id_str,
                icon: icon_name,
                focused: idx == focused_idx,
            });
        }

        let page_count = self.apps.len().div_ceil(RADIAL_APPS_PER_PAGE).max(1);
        self.app_page = self.app_page.min(page_count - 1);
        let start = self.app_page * RADIAL_APPS_PER_PAGE;
        let end = (start + RADIAL_APPS_PER_PAGE).min(self.apps.len());
        let mut app_entries = Vec::new();
        for (app_index, app) in self.apps.iter().enumerate().take(end).skip(start) {
            let icon = app
                .icon
                .as_deref()
                .and_then(|n| self.icons.resolve_name(n));
            app_entries.push(AppEntryView {
                app_index,
                name: app.name.clone(),
                icon,
            });
        }

        let layout = radial_compute_layout(
            ring1.len(),
            ring2.len(),
            self.app_menu_open,
            app_entries.len(),
        );
        let hovered = radial_hit_test_local(
            &layout,
            ring1.len(),
            ring2.len(),
            self.app_menu_open,
            app_entries.len(),
            radial_local_coords(
                cursor,
                win_size.w,
                win_size.h,
                layout.used,
            ),
        );
        let hover_text = hovered
            .map(|hit| hover_label(hit, &ring1, &ring2, &app_entries))
            .unwrap_or_default();
        self.hovered = hovered;

        // Hover springs: underdamped, so a newly hovered item pops past its
        // hover size and bounces back to it (~0.4s settle). Integrated in
        // rebuild() because sync() forces a rebuild every frame while any
        // spring is unsettled.
        if let Some(hit) = hovered {
            let key = match hit {
                RadialHit::Center => Some((2u8, 0usize)),
                RadialHit::Ring1(i) => Some((0u8, i)),
                RadialHit::Ring2(i) => Some((1u8, i)),
                _ => None,
            };
            if let Some(key) = key {
                self.springs.entry(key).or_insert((0.0, 0.0));
            }
        }
        let spring_target = |key: &(u8, usize)| -> f32 {
            match (key.0, hovered) {
                (0, Some(RadialHit::Ring1(i))) if i == key.1 => 1.0,
                (1, Some(RadialHit::Ring2(i))) if i == key.1 => 1.0,
                (2, Some(RadialHit::Center)) if key.1 == 0 => 1.0,
                _ => 0.0,
            }
        };
        let dt = self.anim_dt.clamp(0.0, 0.05);
        if dt > 0.0 {
            self.springs.retain(|key, (x, v)| {
                let t = spring_target(key);
                *v += (220.0 * (t - *x) - 11.0 * *v) * dt;
                *x += *v * dt;
                if (t - *x).abs() < 0.002 && v.abs() < 0.02 {
                    *x = t;
                    *v = 0.0;
                }
                !(*x == 0.0 && *v == 0.0)
            });
        }

        // Animation snapshot for the rasterizer: staggered fly-out from the
        // center on open, spring values, panel cell entrances, pulse phase.
        let open_elapsed = self
            .opened_at
            .map_or(99.0, |t| t.elapsed().as_secs_f32());
        let panel_elapsed = self
            .panel_at
            .map_or(99.0, |t| t.elapsed().as_secs_f32());
        let stag = |i: usize, base: f32, step: f32| {
            ease_out_back(((open_elapsed - base - i as f32 * step) / 0.55).clamp(0.0, 1.0))
        };
        let spring_at = |kind: u8, i: usize| {
            self.springs.get(&(kind, i)).map_or(0.0, |s| s.0)
        };
        let anim = RadialAnim {
            fade: (open_elapsed / 0.35).clamp(0.0, 1.0),
            center_e: ease_out_back((open_elapsed / 0.45).clamp(0.0, 1.0)),
            center_hover: spring_at(2, 0),
            open1: (0..ring1.len()).map(|i| stag(i, 0.0, 0.045)).collect(),
            open2: (0..ring2.len()).map(|i| stag(i, 0.10, 0.030)).collect(),
            hover1: (0..ring1.len()).map(|i| spring_at(0, i)).collect(),
            hover2: (0..ring2.len()).map(|i| spring_at(1, i)).collect(),
            panel_e: (0..app_entries.len())
                .map(|i| {
                    ease_out_back(
                        ((panel_elapsed - i as f32 * 0.04) / 0.40).clamp(0.0, 1.0),
                    )
                })
                .collect(),
            pulse: 0.5 + 0.5 * (open_elapsed * 7.0).sin(),
        };

        self.view = Some(RadialView {
            layout,
            anim,
            clock,
            date,
            ring1,
            ring2,
            app_menu_open: self.app_menu_open,
            app_page: self.app_page,
            app_pages: page_count,
            app_entries,
            hovered,
            hover_text,
        });
    }

    pub fn hit_test(&self, cursor: (f64, f64), win_size: Size<i32, Physical>) -> Option<RadialHit> {
        let view = self.view.as_ref()?;
        let local = radial_local_coords(cursor, win_size.w, win_size.h, view.layout.used);
        radial_hit_test_local(
            &view.layout,
            view.ring1.len(),
            view.ring2.len(),
            view.app_menu_open,
            view.app_entries.len(),
            local,
        )
    }
}

fn hover_label(
    hit: RadialHit,
    ring1: &[Ring1Entry],
    ring2: &[Ring2Entry],
    apps: &[AppEntryView],
) -> String {
    match hit {
        RadialHit::Center => "APPS".to_string(),
        RadialHit::Ring1(i) => ring1
            .get(i)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        RadialHit::Ring2(i) => ring2
            .get(i)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        RadialHit::AppEntry(i) => apps
            .get(i)
            .map(|e| e.name.clone())
            .unwrap_or_default(),
        RadialHit::AppPrev | RadialHit::AppNext => "PAGE".to_string(),
        RadialHit::Panel => String::new(),
    }
}


fn needed_ring_radius(n: usize, base: f32, item_r: f32, gap: f32) -> f32 {
    if n < 2 {
        return base;
    }
    let half_angle = std::f32::consts::PI / n as f32;
    let needed = (item_r + gap * 0.5) / half_angle.sin();
    base.max(needed)
}

fn radial_compute_layout(n1: usize, n2: usize, app_menu_open: bool, app_count: usize) -> RadialLayout {
    let center_r = 86.0_f32;
    let ring1_item_r = 30.0_f32;
    let ring2_item_r = 26.0_f32;
    let r1 = needed_ring_radius(n1.max(1), 176.0, ring1_item_r, 14.0);
    let r2_base = (r1 + 108.0).max(282.0);
    let r2 = needed_ring_radius(n2.max(1), r2_base, ring2_item_r, 16.0);
    let r2_capped = r2.min((RADIAL_CANVAS as f32) * 0.5 - ring2_item_r - 10.0);
    let ring_used = ((r2_capped + ring2_item_r + 16.0) * 2.0).ceil() as i32;
    let panel_used = ((RADIAL_APP_PANEL_W.max(RADIAL_APP_PANEL_H) + 52.0).ceil()) as i32;
    let used = if app_menu_open {
        panel_used.min(RADIAL_CANVAS)
    } else {
        ring_used.max(520).min(RADIAL_CANVAS)
    };
    let cx = used as f32 * 0.5;
    let cy = used as f32 * 0.5;

    let mut ring1_pos = Vec::with_capacity(n1);
    for i in 0..n1 {
        let a = -std::f32::consts::FRAC_PI_2
            + (i as f32) * std::f32::consts::TAU / n1.max(1) as f32;
        ring1_pos.push((cx + a.cos() * r1, cy + a.sin() * r1));
    }
    let mut ring2_pos = Vec::with_capacity(n2);
    for i in 0..n2 {
        let a = -std::f32::consts::FRAC_PI_2
            + (i as f32) * std::f32::consts::TAU / n2.max(1) as f32;
        ring2_pos.push((cx + a.cos() * r2_capped, cy + a.sin() * r2_capped));
    }

    let panel = Rect {
        x: cx - RADIAL_APP_PANEL_W * 0.5,
        y: cy - RADIAL_APP_PANEL_H * 0.5,
        w: RADIAL_APP_PANEL_W,
        h: RADIAL_APP_PANEL_H,
    };
    let prev_rect = Rect {
        x: panel.x + panel.w - 138.0,
        y: panel.y + 14.0,
        w: 40.0,
        h: 36.0,
    };
    let next_rect = Rect {
        x: panel.x + panel.w - 54.0,
        y: panel.y + 14.0,
        w: 40.0,
        h: 36.0,
    };
    let mut app_cells = Vec::new();
    if app_menu_open {
        let pad_x = 22.0;
        let gap_x = 12.0;
        let cell_w = (panel.w - pad_x * 2.0 - gap_x) * 0.5;
        let cell_h = 58.0_f32;
        let grid_top = panel.y + 66.0;
        let cols = 2usize;
        for i in 0..app_count {
            let col = i % cols;
            let row = i / cols;
            app_cells.push(Rect {
                x: panel.x + pad_x + col as f32 * (cell_w + gap_x),
                y: grid_top + row as f32 * cell_h,
                w: cell_w,
                h: cell_h - 6.0,
            });
        }
    }

    RadialLayout {
        used,
        cx,
        cy,
        center_r,
        ring1_r: r1,
        ring1_item_r,
        ring2_r: r2_capped,
        ring2_item_r,
        ring1_pos,
        ring2_pos,
        panel,
        prev_rect,
        next_rect,
        app_cells,
    }
}

pub(crate) fn radial_overlay_rect(used: i32, win_w: i32, win_h: i32) -> (f32, f32, f32) {
    let used_f = used.max(1) as f32;
    let fit = ((win_w as f32 * 0.96) / used_f)
        .min((win_h as f32 * 0.96) / used_f)
        .min(1.0)
        .max(0.05);
    // Snap to whole output pixels so the overlay's pixel-art text and edges
    // stay crisp instead of shimmering between texels.
    let disp = (used_f * fit).round().max(1.0);
    let scale = disp / used_f;
    (
        ((win_w as f32 - disp) * 0.5).round(),
        ((win_h as f32 - disp) * 0.5).round(),
        scale,
    )
}

fn radial_local_coords(cursor: (f64, f64), win_w: i32, win_h: i32, used: i32) -> (f32, f32) {
    let (left, top, scale) = radial_overlay_rect(used, win_w.max(1), win_h.max(1));
    (
        ((cursor.0 as f32) - left) / scale,
        ((cursor.1 as f32) - top) / scale,
    )
}

fn radial_hit_test_local(
    layout: &RadialLayout,
    n1: usize,
    n2: usize,
    app_menu_open: bool,
    app_count: usize,
    local: (f32, f32),
) -> Option<RadialHit> {
    if app_menu_open {
        if layout.prev_rect.contains(local.0, local.1) {
            return Some(RadialHit::AppPrev);
        }
        if layout.next_rect.contains(local.0, local.1) {
            return Some(RadialHit::AppNext);
        }
        for (i, cell) in layout.app_cells.iter().enumerate().take(app_count) {
            if cell.contains(local.0, local.1) {
                return Some(RadialHit::AppEntry(i));
            }
        }
        if layout.panel.contains(local.0, local.1) {
            return Some(RadialHit::Panel);
        }
        return None;
    }

    let dist = |p: (f32, f32)| ((local.0 - p.0).powi(2) + (local.1 - p.1).powi(2)).sqrt();
    if dist((layout.cx, layout.cy)) <= layout.center_r {
        return Some(RadialHit::Center);
    }
    for i in 0..n1 {
        if let Some(&p) = layout.ring1_pos.get(i) {
            if dist(p) <= layout.ring1_item_r + 4.0 {
                return Some(RadialHit::Ring1(i));
            }
        }
    }
    for i in 0..n2 {
        if let Some(&p) = layout.ring2_pos.get(i) {
            if dist(p) <= layout.ring2_item_r + 4.0 {
                return Some(RadialHit::Ring2(i));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// CPU rasterizer
// ---------------------------------------------------------------------------


const BG_ITEM: [u8; 3] = [21, 24, 36];
const BORDER_COLOR: [u8; 3] = [158, 230, 250];
const HOVER_COLOR: [u8; 3] = [245, 169, 184];
const TEXT_MAIN: [u8; 3] = [240, 245, 255];
const TEXT_DIM: [u8; 3] = [180, 192, 214];

pub(crate) fn radial_rasterize(view: &RadialView) -> Vec<u8> {
    let used = view.layout.used.clamp(1, RADIAL_CANVAS);
    let mut c = Canvas::new(used, used);
    let l = &view.layout;

    if view.app_menu_open {
        draw_app_menu(&mut c, view);
        return c.buf;
    }

    let fade = view.anim.fade.clamp(0.0, 1.0);
    // Subtle dotted ring guides (fade in with the menu).
    for (ring_r, base_alpha) in [(l.ring1_r, 0.22_f32), (l.ring2_r, 0.18_f32)] {
        if ring_r <= 0.0 {
            continue;
        }
        let dots = 56usize;
        for k in 0..dots {
            let a = k as f32 * std::f32::consts::TAU / dots as f32;
            c.fill_circle(
                l.cx + a.cos() * ring_r,
                l.cy + a.sin() * ring_r,
                1.5,
                BORDER_COLOR,
                base_alpha * fade,
            );
        }
    }

    // --- Center circle -----------------------------------------------------
    let center_hover = view.hovered == Some(RadialHit::Center);
    let hs = view.anim.center_hover;
    // Pop-in scale from the open bounce (overshoots slightly past 1).
    let cr = l.center_r * (0.35 + 0.65 * view.anim.center_e).max(0.05) * (1.0 + 0.06 * hs);
    let ca = fade.min(1.0);
    c.fill_circle(l.cx + 3.0, l.cy + 6.0, cr, [0, 0, 0], 0.38 * ca);
    c.fill_circle(l.cx, l.cy, cr, [17, 20, 31], 0.94 * ca);
    c.fill_circle(l.cx, l.cy - cr * 0.16, cr * 0.82, [34, 41, 60], 0.45 * ca);
    c.stroke_circle(
        l.cx,
        l.cy,
        cr,
        2.2 + 1.3 * hs.max(0.0),
        if center_hover { HOVER_COLOR } else { BORDER_COLOR },
        (if center_hover { 1.0 } else { 0.72 }) * ca,
    );
    // Inner decorative ring.
    c.stroke_circle(l.cx, l.cy, cr - 11.0, 1.2, BORDER_COLOR, 0.28 * ca);
    if hs > 0.01 {
        c.stroke_circle(l.cx, l.cy, cr + 4.5, 2.0, HOVER_COLOR, 0.45 * hs.clamp(0.0, 1.0) * ca);
        c.stroke_circle(l.cx, l.cy, cr + 9.0, 1.6, HOVER_COLOR, 0.16 * hs.clamp(0.0, 1.0) * ca);
    }

    // App menu grid button.
    let gx = l.cx;
    let gy = l.cy - 54.0;
    let cell = 5.0_f32;
    let gap = 3.0_f32;
    for row in 0..3 {
        for col in 0..3 {
            let x = gx + (col as f32 - 1.0) * (cell + gap) - cell * 0.5;
            let y = gy + (row as f32 - 1.0) * (cell + gap) - cell * 0.5;
            c.fill_round_rect(x, y, cell, cell, 1.2, if center_hover { HOVER_COLOR } else { BORDER_COLOR }, 0.95 * ca);
        }
    }
    let cx_i = l.cx as i32;
    c.draw_text_centered(
        cx_i,
        (l.cy - 36.0) as i32,
        1,
        if view.app_menu_open { "CLOSE APPS" } else { "APPS" },
        TEXT_DIM,
        0.95 * ca,
        (l.center_r * 1.7) as i32,
    );
    c.draw_text_centered(
        cx_i,
        (l.cy - 19.0) as i32,
        2,
        &view.clock,
        TEXT_MAIN,
        1.0 * ca,
        (l.center_r * 1.7) as i32,
    );
    c.draw_text_centered(
        cx_i,
        (l.cy + 3.0) as i32,
        1,
        &view.date,
        TEXT_DIM,
        0.95 * ca,
        (l.center_r * 1.7) as i32,
    );
    if !view.hover_text.is_empty() && view.hovered != Some(RadialHit::Center) {
        c.draw_text_centered(
            cx_i,
            (l.cy + 17.0) as i32,
            1,
            &view.hover_text,
            [210, 225, 240],
            0.9 * ca,
            (l.center_r * 1.7) as i32,
        );
    }

    // --- First ring: tray + system indicators ------------------------------
    for (i, entry) in view.ring1.iter().enumerate() {
        let Some(&(fx, fy)) = l.ring1_pos.get(i) else { continue };
        let hovered = view.hovered == Some(RadialHit::Ring1(i));
        // Open bounce: items fly out from the center with a stagger and
        // overshoot, then settle. Hover spring scales the disc up (+glow).
        let e = view.anim.open1.get(i).copied().unwrap_or(1.0);
        let hs = view.anim.hover1.get(i).copied().unwrap_or(0.0);
        let x = l.cx + (fx - l.cx) * e;
        let y = l.cy + (fy - l.cy) * e;
        let ia = e.clamp(0.0, 1.0);
        let r = l.ring1_item_r * (0.35 + 0.65 * e).max(0.05) * (1.0 + 0.20 * hs);
        let hsc = hs.clamp(0.0, 1.0);
        // Soft shadow + face with a lighter top (cheap vertical gradient).
        c.fill_circle(x + 2.5, y + 4.5, r, [0, 0, 0], 0.34 * ia);
        c.fill_circle(x, y, r, BG_ITEM, 0.94 * ia);
        c.fill_circle(x, y - r * 0.18, r * 0.80, [38, 45, 66], 0.50 * ia);
        c.arc(x, y, r * 0.76, -2.35, -0.79, 2.0, [255, 255, 255], 0.16 * ia);
        let (border, border_a) = if hovered {
            (HOVER_COLOR, 1.0)
        } else if entry.attention {
            ([250, 200, 120], 0.60 + 0.40 * view.anim.pulse)
        } else {
            (BORDER_COLOR, 0.62)
        };
        c.stroke_circle(x, y, r, 2.0 + 1.2 * hs.max(0.0), border, border_a * ia);
        if entry.attention && !hovered {
            c.stroke_circle(x, y, r + 4.0, 1.8, [250, 200, 120], 0.35 * view.anim.pulse * ia);
        }
        if hs > 0.01 {
            c.stroke_circle(x, y, r + 3.5, 2.2, HOVER_COLOR, 0.45 * hsc * ia);
            c.stroke_circle(x, y, r + 8.0, 1.6, HOVER_COLOR, 0.16 * hsc * ia);
        }
        c.draw_system_icon(entry, x, y, r, hovered);
        if !entry.label.is_empty() && ia > 0.05 {
            // Readable pill behind the label.
            let label_w = Canvas::text_width(&entry.label, 1, entry.label.chars().count()) as f32;
            let label_y = y + r + 6.0;
            c.fill_round_rect(
                x - label_w * 0.5 - 6.0,
                label_y - 2.0,
                label_w + 12.0,
                12.0,
                6.0,
                [10, 12, 20],
                0.55 * ia,
            );
            c.draw_text_centered(
                x as i32,
                label_y as i32,
                1,
                &entry.label,
                if hovered { TEXT_MAIN } else { TEXT_DIM },
                0.95 * ia,
                (r * 3.2) as i32,
            );
        }
    }

    // --- Second ring: running application icons ----------------------------
    for (i, entry) in view.ring2.iter().enumerate() {
        let Some(&(fx, fy)) = l.ring2_pos.get(i) else { continue };
        let hovered = view.hovered == Some(RadialHit::Ring2(i));
        let e = view.anim.open2.get(i).copied().unwrap_or(1.0);
        let hs = view.anim.hover2.get(i).copied().unwrap_or(0.0);
        let x = l.cx + (fx - l.cx) * e;
        let y = l.cy + (fy - l.cy) * e;
        let ia = e.clamp(0.0, 1.0);
        let r = l.ring2_item_r * (0.35 + 0.65 * e).max(0.05) * (1.0 + 0.22 * hs);
        let hsc = hs.clamp(0.0, 1.0);
        let ring_col = if hovered {
            HOVER_COLOR
        } else if entry.focused {
            [170, 240, 220]
        } else {
            BORDER_COLOR
        };
        c.fill_circle(x + 2.5, y + 4.5, r, [0, 0, 0], 0.34 * ia);
        c.fill_circle(x, y, r, BG_ITEM, 0.95 * ia);
        c.fill_circle(x, y - r * 0.18, r * 0.80, [38, 45, 66], 0.50 * ia);
        c.arc(x, y, r * 0.76, -2.35, -0.79, 2.0, [255, 255, 255], 0.16 * ia);
        c.stroke_circle(
            x,
            y,
            r,
            (if hovered || entry.focused { 2.6 } else { 1.8 }) + 1.1 * hs.max(0.0),
            ring_col,
            (if hovered || entry.focused { 1.0 } else { 0.55 }) * ia,
        );
        if hs > 0.01 {
            c.stroke_circle(x, y, r + 3.5, 2.2, HOVER_COLOR, 0.45 * hsc * ia);
            c.stroke_circle(x, y, r + 8.0, 1.6, HOVER_COLOR, 0.16 * hsc * ia);
        }
        if entry.focused && ia > 0.05 {
            // Marker dot for the focused window, just outside its disc.
            c.fill_circle(x, y + r + 6.0, 2.6, [170, 240, 220], 0.9 * ia);
        }
        if let Some(ref icon) = entry.icon {
            c.draw_icon(icon, x, y, r * 0.74);
        } else {
            let seed = if entry.app_id.is_empty() {
                entry.title.as_str()
            } else {
                entry.app_id.as_str()
            };
            let col = hash_color(seed);
            c.draw_glyph_icon(&entry.title, x, y, r * 0.78, col, [158, 230, 250]);
        }
    }

    c.buf
}

fn draw_app_menu(c: &mut Canvas, view: &RadialView) {
    let l = &view.layout;
    let p = l.panel;
    // Drop shadow + a soft top sheen for depth.
    c.fill_round_rect(p.x + 5.0, p.y + 9.0, p.w, p.h, 18.0, [0, 0, 0], 0.40);
    c.fill_round_rect(p.x, p.y, p.w, p.h, 18.0, [17, 20, 31], 0.97);
    c.fill_round_rect(p.x + 3.0, p.y + 3.0, p.w - 6.0, 54.0, 15.0, [36, 43, 62], 0.35);
    c.stroke_round_rect(p.x, p.y, p.w, p.h, 18.0, 2.2, BORDER_COLOR, 0.82);
    c.line(p.x + 24.0, p.y + 58.0, p.x + 200.0, p.y + 58.0, 2.0, BORDER_COLOR, 0.45);

    c.draw_text(
        (p.x + 24.0) as i32,
        (p.y + 22.0) as i32,
        2,
        "APPLICATIONS",
        TEXT_MAIN,
        1.0,
        16,
    );
    let page_txt = format!("{}/{}", view.app_page + 1, view.app_pages.max(1));
    c.draw_text_centered(
        (p.x + p.w - 116.0) as i32,
        (p.y + 30.0) as i32,
        1,
        &page_txt,
        TEXT_DIM,
        0.95,
        80,
    );

    for (rect, prev) in [(&l.prev_rect, true), (&l.next_rect, false)] {
        let hovered = if prev {
            view.hovered == Some(RadialHit::AppPrev)
        } else {
            view.hovered == Some(RadialHit::AppNext)
        };
        c.fill_round_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            8.0,
            if hovered { [46, 55, 78] } else { BG_ITEM },
            0.95,
        );
        c.stroke_round_rect(
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            8.0,
            1.8,
            if hovered { HOVER_COLOR } else { BORDER_COLOR },
            if hovered { 1.0 } else { 0.62 },
        );
        let label = if prev { "<" } else { ">" };
        c.draw_text_centered(
            (rect.x + rect.w * 0.5) as i32,
            (rect.y + rect.h * 0.5 - 8.0) as i32,
            2,
            label,
            TEXT_MAIN,
            1.0,
            30,
        );
    }

    if view.app_entries.is_empty() {
        c.draw_text_centered(
            l.cx as i32,
            l.cy as i32 - 8,
            1,
            "NO APPLICATIONS FOUND",
            TEXT_DIM,
            0.95,
            300,
        );
    }

    for (i, entry) in view.app_entries.iter().enumerate() {
        let Some(cell) = l.app_cells.get(i) else { continue };
        let hovered = view.hovered == Some(RadialHit::AppEntry(i));
        // Entrance: cells slide up into place with a slight overshoot and
        // fade in, staggered. Hovered cells lift a touch with a shadow.
        let e = view.anim.panel_e.get(i).copied().unwrap_or(1.0);
        let ea = e.clamp(0.0, 1.0);
        let dy = (1.0 - e) * 16.0 - if hovered { 2.0 } else { 0.0 };
        let cell = Rect { x: cell.x, y: cell.y + dy, w: cell.w, h: cell.h };
        if hovered {
            c.fill_round_rect(cell.x + 2.0, cell.y + 5.0, cell.w, cell.h, 10.0, [0, 0, 0], 0.35 * ea);
            c.fill_round_rect(cell.x, cell.y, cell.w, cell.h, 10.0, [46, 55, 78], 0.95 * ea);
            c.stroke_round_rect(cell.x, cell.y, cell.w, cell.h, 10.0, 1.8, HOVER_COLOR, 0.85 * ea);
        } else {
            c.fill_round_rect(cell.x, cell.y, cell.w, cell.h, 10.0, [24, 28, 42], 0.55 * ea);
        }
        let icon_cx = cell.x + 30.0;
        let icon_cy = cell.y + cell.h * 0.5;
        let icon_r = if hovered { 21.5 } else { 19.0 };
        if let Some(ref icon) = entry.icon {
            c.draw_icon(icon, icon_cx, icon_cy, icon_r);
        } else {
            let col = hash_color(&entry.name);
            c.draw_glyph_icon(&entry.name, icon_cx, icon_cy, icon_r - 1.0, col, [158, 230, 250]);
        }
        c.draw_text(
            (cell.x + 58.0) as i32,
            (icon_cy - 8.0) as i32,
            2,
            &entry.name,
            if hovered { TEXT_MAIN } else { [225, 233, 247] },
            0.98 * ea,
            (((cell.w - 68.0) / 16.0).max(1.0)) as usize,
        );
    }

    c.draw_text_centered(
        l.cx as i32,
        (p.y + p.h - 30.0) as i32,
        1,
        "SCROLL OR CLICK ARROWS - ESC CLOSE",
        TEXT_DIM,
        0.85,
        500,
    );
}


impl Canvas {
    fn text_width(text: &str, scale: i32, max_chars: usize) -> i32 {
        text.chars().take(max_chars).count() as i32 * 8 * scale
    }

    fn draw_radial_slider(
        &mut self,
        cx: f32,
        cy: f32,
        width: f32,
        fraction: f32,
        rgb: [u8; 3],
        hovered: bool,
    ) {
        let frac = fraction.clamp(0.0, 1.0);
        let h = 4.0_f32;
        let x = cx - width * 0.5;
        let y = cy - h * 0.5;
        self.fill_round_rect(x, y, width, h, h * 0.5, [58, 67, 92], 0.95);
        let fill_w = width * frac;
        if fill_w > 0.5 {
            self.fill_round_rect(x, y, fill_w, h, h * 0.5, rgb, 1.0);
        }
        let knob_x = x + fill_w;
        let kr = if hovered { 5.6 } else { 4.8 };
        if hovered {
            self.stroke_circle(knob_x, cy, kr + 2.6, 1.8, rgb, 0.45);
        }
        self.fill_circle(knob_x, cy, kr + 1.2, [14, 17, 27], 0.85);
        self.fill_circle(knob_x, cy, kr, [245, 248, 255], 1.0);
        self.stroke_circle(knob_x, cy, kr, 1.2, rgb, 0.9);
    }

    fn draw_system_icon(&mut self, entry: &Ring1Entry, cx: f32, cy: f32, r: f32, hovered: bool) {
        let fg = [230, 240, 252];
        let accent = [158, 230, 250];
        match &entry.kind {
            Ring1Kind::Network => {
                let connected = entry.label != "OFF" && entry.label != "WAIT";
                let (icon_fg, alpha) = if connected { (accent, 1.0) } else { ([150, 158, 175], 0.75) };
                // Infer wifi vs ethernet from title/label
                let wifi = entry.title.contains("Wi-Fi") || entry.label == "WIFI";
                if wifi || (connected && !entry.title.contains("Ethernet")) {
                    let base_y = cy + r * 0.34;
                    let base_x = cx;
                    for (idx, frac) in [0.38_f32, 0.64, 0.90].iter().enumerate() {
                        let rr = r * *frac;
                        self.arc(
                            base_x,
                            base_y,
                            rr,
                            -std::f32::consts::PI * 0.82,
                            -std::f32::consts::PI * 0.18,
                            3.0,
                            icon_fg,
                            alpha,
                        );
                        let _ = idx;
                    }
                    self.fill_circle(base_x, base_y, 3.0, icon_fg, alpha);
                } else if connected {
                    // Ethernet/globe: monitor + stand.
                    self.stroke_circle(cx, cy - r * 0.08, r * 0.38, 2.5, icon_fg, alpha);
                    self.line(cx - r * 0.38, cy - r * 0.08, cx + r * 0.38, cy - r * 0.08, 2.0, icon_fg, alpha);
                    self.line(cx, cy - r * 0.46, cx, cy + r * 0.30, 2.0, icon_fg, alpha);
                    self.line(cx - r * 0.28, cy + r * 0.50, cx + r * 0.28, cy + r * 0.50, 2.5, icon_fg, alpha);
                    self.line(cx, cy + r * 0.30, cx, cy + r * 0.50, 2.5, icon_fg, alpha);
                } else {
                    self.stroke_circle(cx, cy, r * 0.42, 2.5, icon_fg, alpha);
                    self.line(cx - r * 0.40, cy - r * 0.40, cx + r * 0.40, cy + r * 0.40, 3.0, [240, 120, 145], 1.0);
                }
            }
            Ring1Kind::Audio => {
                let available = entry.slider.is_some();
                let muted = entry.title.contains("(muted)");
                let col = if !available {
                    [130, 138, 155]
                } else if muted {
                    [240, 130, 150]
                } else {
                    fg
                };
                let ir = r * 0.62;
                let iy = cy - r * 0.22;
                // Speaker body.
                self.fill_round_rect(cx - ir * 0.52, iy - ir * 0.18, ir * 0.28, ir * 0.36, 2.0, col, 1.0);
                for i in 0..(ir * 0.42) as i32 {
                    let t = i as f32 / (ir * 0.42).max(1.0);
                    let half = (ir * 0.12) + t * ir * 0.30;
                    let x = (cx - ir * 0.26 + i as f32).round() as i32;
                    let y0 = (iy - half).floor() as i32;
                    let y1 = (iy + half).ceil() as i32;
                    for y in y0..=y1 {
                        self.blend(x, y, col, 1.0);
                        self.blend(x + 1, y, col, 0.9);
                    }
                }
                if available && !muted {
                    for frac in [0.34_f32, 0.56] {
                        self.arc(
                            cx + ir * 0.12,
                            iy,
                            ir * frac,
                            -std::f32::consts::FRAC_PI_3,
                            std::f32::consts::FRAC_PI_3,
                            2.0,
                            accent,
                            0.95,
                        );
                    }
                } else if muted {
                    self.line(
                        cx - ir * 0.42,
                        iy - ir * 0.42,
                        cx + ir * 0.42,
                        iy + ir * 0.42,
                        2.6,
                        [240, 130, 150],
                        1.0,
                    );
                }
                let slider_col = if !available {
                    [100, 108, 126]
                } else if muted {
                    [240, 130, 150]
                } else {
                    accent
                };
                self.draw_radial_slider(
                    cx,
                    cy + r * 0.42,
                    r * 1.5,
                    entry.slider.unwrap_or(0.0),
                    slider_col,
                    hovered,
                );
            }
            Ring1Kind::Brightness => {
                let available = entry.slider.is_some();
                let col = if available { [250, 213, 145] } else { [130, 138, 155] };
                let ir = r * 0.29;
                let iy = cy - r * 0.22;
                self.fill_circle(cx, iy, ir, col, 1.0);
                for k in 0..8 {
                    let a = k as f32 * std::f32::consts::TAU / 8.0;
                    let r0 = ir + 3.0;
                    let r1 = ir + 4.5 + r * 0.13;
                    self.line(
                        cx + a.cos() * r0,
                        iy + a.sin() * r0,
                        cx + a.cos() * r1,
                        iy + a.sin() * r1,
                        2.0,
                        col,
                        0.95,
                    );
                }
                self.draw_radial_slider(
                    cx,
                    cy + r * 0.42,
                    r * 1.5,
                    entry.slider.unwrap_or(0.0),
                    if available { col } else { [100, 108, 126] },
                    hovered,
                );
            }
            Ring1Kind::Battery => {
                let percent = entry
                    .label
                    .trim_end_matches('%')
                    .parse::<i32>()
                    .unwrap_or(0)
                    .clamp(0, 100);
                let body_w = r * 1.05;
                let body_h = r * 0.62;
                let bx = cx - body_w * 0.5 - 2.0;
                let by = cy - body_h * 0.5;
                self.stroke_round_rect(bx, by, body_w, body_h, 4.0, 2.4, fg, 0.95);
                self.fill_round_rect(
                    bx + body_w + 1.0,
                    cy - r * 0.16,
                    4.0,
                    r * 0.32,
                    1.5,
                    fg,
                    0.95,
                );
                let fill_col = if entry.label == "--" {
                    [130, 138, 155]
                } else if percent <= 15 {
                    [240, 120, 145]
                } else if percent <= 35 {
                    [250, 200, 120]
                } else {
                    [150, 225, 180]
                };
                let inner_w = (body_w - 7.0).max(0.0) * percent as f32 / 100.0;
                if inner_w > 0.5 {
                    self.fill_round_rect(bx + 3.5, by + 3.5, inner_w, body_h - 7.0, 2.0, fill_col, 0.95);
                }
                if entry.title.contains("Charging") || entry.title.contains("Full") {
                    // Small charging bolt.
                    self.line(cx + 1.0, cy - r * 0.42, cx - r * 0.12, cy, 2.5, [255, 244, 180], 1.0);
                    self.line(cx - r * 0.12, cy, cx + r * 0.04, cy, 2.5, [255, 244, 180], 1.0);
                    self.line(cx + r * 0.04, cy, cx - r * 0.04, cy + r * 0.42, 2.5, [255, 244, 180], 1.0);
                }
            }
            Ring1Kind::Tray { .. } => {
                if let Some(ref icon) = entry.icon {
                    self.draw_icon(icon, cx, cy, r * 0.80);
                } else {
                    let col = hash_color(&entry.title);
                    self.draw_glyph_icon(&entry.title, cx, cy, r * 0.74, col, accent);
                }
            }
        }
    }
}
