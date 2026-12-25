use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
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
    render::glyph_8x8,
    scene::Window3D,
};

pub(crate) const CANVAS: i32 = 1200;
const APPS_PER_PAGE: usize = 16;
const APP_PANEL_W: f32 = 760.0;
const APP_PANEL_H: f32 = 620.0;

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
}

impl RingMonitor {
    pub fn start() -> Self {
        let data = Arc::new(Mutex::new(SystemData::default()));
        let version = Arc::new(AtomicU64::new(0));
        let active = Arc::new(AtomicBool::new(false));
        let (tray_tx, tray_rx) = mpsc::channel();
        let (wake_poll, poll_rx) = mpsc::channel::<()>();

        {
            let data = data.clone();
            let version = version.clone();
            let active = active.clone();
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
                    let network = poll_network();
                    let audio = poll_audio();
                    let brightness = poll_brightness();
                    let battery = poll_battery();
                    let mut guard = data.lock().unwrap_or_else(|e| e.into_inner());
                    let mut changed = false;
                    if guard.network != network {
                        guard.network = network;
                        changed = true;
                    }
                    if guard.audio != audio {
                        guard.audio = audio;
                        changed = true;
                    }
                    if guard.brightness != brightness {
                        guard.brightness = brightness;
                        changed = true;
                    }
                    if guard.battery != battery {
                        guard.battery = battery;
                        changed = true;
                    }
                    drop(guard);
                    if changed {
                        version.fetch_add(1, Ordering::Release);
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
        }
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
    let output = Command::new(cmd).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn poll_network() -> NetworkInfo {
    let Some(out) = command_output(
        "nmcli",
        &["-t", "-f", "TYPE,STATE,CONNECTION", "device", "status"],
    ) else {
        return NetworkInfo::default();
    };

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
        NetworkInfo {
            kind,
            connected: true,
            connecting: false,
            connection,
        }
    } else {
        NetworkInfo {
            kind: NetKind::None,
            connected: false,
            connecting,
            connection: String::new(),
        }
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

fn poll_audio() -> AudioInfo {
    if let Some(vol) = command_output("pactl", &["get-sink-volume", "@DEFAULT_SINK@"]) {
        let volume = parse_percent(&vol).unwrap_or(0).clamp(0, 150);
        let muted = command_output("pactl", &["get-sink-mute", "@DEFAULT_SINK@"])
            .map(|s| s.to_ascii_lowercase().contains("mute: yes"))
            .unwrap_or(false);
        return AudioInfo {
            available: true,
            volume,
            muted,
        };
    }
    if let Some(out) = command_output("wpctl", &["get-volume", "@DEFAULT_AUDIO_SINK@"]) {
        let muted = out.to_ascii_uppercase().contains("MUTED");
        let volume = out
            .split(':')
            .nth(1)
            .and_then(|s| s.split_whitespace().next())
            .and_then(|s| s.parse::<f32>().ok())
            .map(|v| (v * 100.0).round() as i32)
            .unwrap_or(0)
            .clamp(0, 150);
        return AudioInfo {
            available: true,
            volume,
            muted,
        };
    }
    AudioInfo::default()
}

fn poll_brightness() -> BrightnessInfo {
    if let Some(out) = command_output("brightnessctl", &["-m"]) {
        let fields: Vec<&str> = out.trim().split(',').collect();
        if fields.len() >= 4 {
            if let (Ok(cur), Ok(max)) = (
                fields[2].trim().parse::<f32>(),
                fields[3].trim().parse::<f32>(),
            ) {
                if max > 0.0 {
                    return BrightnessInfo {
                        available: true,
                        percent: ((cur / max) * 100.0).round().clamp(0.0, 100.0) as i32,
                    };
                }
            }
        }
    }
    let Ok(entries) = fs::read_dir("/sys/class/backlight") else {
        return BrightnessInfo::default();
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
            return BrightnessInfo {
                available: true,
                percent: ((cur / max) * 100.0).round().clamp(0.0, 100.0) as i32,
            };
        }
    }
    BrightnessInfo::default()
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn poll_battery() -> BatteryInfo {
    let Ok(entries) = fs::read_dir("/sys/class/power_supply") else {
        return BatteryInfo::default();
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
        return BatteryInfo {
            present: true,
            percent: percent.clamp(0, 100),
            charging,
            status,
        };
    }
    BatteryInfo::default()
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
    if conn.request_name("org.kde.StatusNotifierWatcher").is_err() {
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
    if let Some(local) = local_items {
        let live: Vec<String> = items
            .iter()
            .map(|it| format!("{}{}", it.service, it.path))
            .collect();
        *local.lock().unwrap_or_else(|e| e.into_inner()) = live;
    }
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
// Ring menu model
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ring1Kind {
    Tray { service: Option<String>, path: Option<String>, interface: Option<String> },
    Network,
    Audio,
    Brightness,
    Battery,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingSliderKind {
    Audio,
    Brightness,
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

pub(crate) struct AppEntryView {
    pub app_index: usize,
    pub name: String,
    pub icon: Option<Arc<RgbaIcon>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RingHit {
    Center,
    Ring1(usize),
    Ring2(usize),
    AppEntry(usize),
    AppPrev,
    AppNext,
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

pub(crate) struct RingLayout {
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

pub(crate) struct RingView {
    pub layout: RingLayout,
    pub clock: String,
    pub date: String,
    pub ring1: Vec<Ring1Entry>,
    pub ring2: Vec<Ring2Entry>,
    pub app_menu_open: bool,
    pub app_page: usize,
    pub app_pages: usize,
    pub app_entries: Vec<AppEntryView>,
    pub hovered: Option<RingHit>,
    pub hover_text: String,
}

pub(crate) struct RingMenu {
    pub open: bool,
    pub app_menu_open: bool,
    pub app_page: usize,
    pub hovered: Option<RingHit>,
    pub serial: u64,
    pub view: Option<RingView>,
    pub apps: Vec<DesktopEntry>,
    icons: IconCache,
    data: SystemData,
    data_version: u64,
    monitor: RingMonitor,
    last_minute: i64,
    last_window_sig: Vec<(String, Option<String>, bool)>,
    last_cursor: (f64, f64),
    last_win_size: (i32, i32),
    audio_pending: Option<(i32, Instant)>,
    brightness_pending: Option<(i32, Instant)>,
    dirty: bool,
}

impl RingMenu {
    pub fn new() -> Self {
        let monitor = RingMonitor::start();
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
            audio_pending: None,
            brightness_pending: None,
            dirty: true,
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
        } else {
            self.monitor.set_active(false);
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.app_menu_open = false;
        self.audio_pending = None;
        self.brightness_pending = None;
        self.monitor.set_active(false);
        self.dirty = true;
    }

    pub fn toggle_app_menu(&mut self) {
        self.app_menu_open = !self.app_menu_open;
        self.app_page = 0;
        self.dirty = true;
    }

    pub fn set_app_menu_open(&mut self, open: bool) {
        if self.app_menu_open != open {
            self.app_menu_open = open;
            self.app_page = 0;
            self.dirty = true;
        }
    }

    pub fn mark_dirty(&mut self) {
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
            self.dirty = true;
        }
    }

    fn app_page_count(&self) -> usize {
        self.apps.len().div_ceil(APPS_PER_PAGE).max(1)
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
        let local = local_coords(cursor, win_size.w, win_size.h, view.layout.used);
        let half_w = view.layout.ring1_item_r * 0.75;
        if half_w <= 0.0 {
            return None;
        }
        Some(((local.0 - px) / (half_w * 2.0) + 0.5).clamp(0.0, 1.0))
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
                trigger_set_audio(pct, socket_name);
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

    pub fn send_tray_click(&self, hit: &RingHit, right: bool, cursor: (f64, f64)) {
        let Some(view) = self.view.as_ref() else { return };
        let RingHit::Ring1(idx) = hit else { return };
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

        let page_count = self.apps.len().div_ceil(APPS_PER_PAGE).max(1);
        self.app_page = self.app_page.min(page_count - 1);
        let start = self.app_page * APPS_PER_PAGE;
        let end = (start + APPS_PER_PAGE).min(self.apps.len());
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

        let layout = compute_layout(
            ring1.len(),
            ring2.len(),
            self.app_menu_open,
            app_entries.len(),
        );
        let hovered = hit_test_local(
            &layout,
            ring1.len(),
            ring2.len(),
            self.app_menu_open,
            app_entries.len(),
            local_coords(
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
        self.view = Some(RingView {
            layout,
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

    pub fn hit_test(&self, cursor: (f64, f64), win_size: Size<i32, Physical>) -> Option<RingHit> {
        let view = self.view.as_ref()?;
        let local = local_coords(cursor, win_size.w, win_size.h, view.layout.used);
        hit_test_local(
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
    hit: RingHit,
    ring1: &[Ring1Entry],
    ring2: &[Ring2Entry],
    apps: &[AppEntryView],
) -> String {
    match hit {
        RingHit::Center => "APPS".to_string(),
        RingHit::Ring1(i) => ring1
            .get(i)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        RingHit::Ring2(i) => ring2
            .get(i)
            .map(|e| e.title.clone())
            .unwrap_or_default(),
        RingHit::AppEntry(i) => apps
            .get(i)
            .map(|e| e.name.clone())
            .unwrap_or_default(),
        RingHit::AppPrev | RingHit::AppNext => "PAGE".to_string(),
        RingHit::Panel => String::new(),
    }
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

// ---------------------------------------------------------------------------
// Layout + hit testing
// ---------------------------------------------------------------------------

fn needed_ring_radius(n: usize, base: f32, item_r: f32, gap: f32) -> f32 {
    if n < 2 {
        return base;
    }
    let half_angle = std::f32::consts::PI / n as f32;
    let needed = (item_r + gap * 0.5) / half_angle.sin();
    base.max(needed)
}

fn compute_layout(n1: usize, n2: usize, app_menu_open: bool, app_count: usize) -> RingLayout {
    let center_r = 86.0_f32;
    let ring1_item_r = 30.0_f32;
    let ring2_item_r = 26.0_f32;
    let r1 = needed_ring_radius(n1.max(1), 176.0, ring1_item_r, 14.0);
    let r2_base = (r1 + 108.0).max(282.0);
    let r2 = needed_ring_radius(n2.max(1), r2_base, ring2_item_r, 16.0);
    let r2_capped = r2.min((CANVAS as f32) * 0.5 - ring2_item_r - 10.0);
    let ring_used = ((r2_capped + ring2_item_r + 16.0) * 2.0).ceil() as i32;
    let panel_used = ((APP_PANEL_W.max(APP_PANEL_H) + 52.0).ceil()) as i32;
    let used = if app_menu_open {
        panel_used.min(CANVAS)
    } else {
        ring_used.max(520).min(CANVAS)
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
        x: cx - APP_PANEL_W * 0.5,
        y: cy - APP_PANEL_H * 0.5,
        w: APP_PANEL_W,
        h: APP_PANEL_H,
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

    RingLayout {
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

pub(crate) fn overlay_rect(used: i32, win_w: i32, win_h: i32) -> (f32, f32, f32) {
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

fn local_coords(cursor: (f64, f64), win_w: i32, win_h: i32, used: i32) -> (f32, f32) {
    let (left, top, scale) = overlay_rect(used, win_w.max(1), win_h.max(1));
    (
        ((cursor.0 as f32) - left) / scale,
        ((cursor.1 as f32) - top) / scale,
    )
}

fn hit_test_local(
    layout: &RingLayout,
    n1: usize,
    n2: usize,
    app_menu_open: bool,
    app_count: usize,
    local: (f32, f32),
) -> Option<RingHit> {
    if app_menu_open {
        if layout.prev_rect.contains(local.0, local.1) {
            return Some(RingHit::AppPrev);
        }
        if layout.next_rect.contains(local.0, local.1) {
            return Some(RingHit::AppNext);
        }
        for (i, cell) in layout.app_cells.iter().enumerate().take(app_count) {
            if cell.contains(local.0, local.1) {
                return Some(RingHit::AppEntry(i));
            }
        }
        if layout.panel.contains(local.0, local.1) {
            return Some(RingHit::Panel);
        }
        return None;
    }

    let dist = |p: (f32, f32)| ((local.0 - p.0).powi(2) + (local.1 - p.1).powi(2)).sqrt();
    if dist((layout.cx, layout.cy)) <= layout.center_r {
        return Some(RingHit::Center);
    }
    for i in 0..n1 {
        if let Some(&p) = layout.ring1_pos.get(i) {
            if dist(p) <= layout.ring1_item_r + 4.0 {
                return Some(RingHit::Ring1(i));
            }
        }
    }
    for i in 0..n2 {
        if let Some(&p) = layout.ring2_pos.get(i) {
            if dist(p) <= layout.ring2_item_r + 4.0 {
                return Some(RingHit::Ring2(i));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// CPU rasterizer
// ---------------------------------------------------------------------------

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
            let src = rgb[c] as f32;
            let dst = buf[idx + c] as f32;
            let val = (src * sa + dst * inv) / out_a;
            buf[idx + c] = val.round().clamp(0.0, 255.0) as u8;
        }
        buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn fill_circle(&mut self, cx: f32, cy: f32, r: f32, rgb: [u8; 3], alpha: f32) {
        if r <= 0.0 {
            return;
        }
        let x0 = (cx - r - 1.0).floor() as i32;
        let x1 = (cx + r + 1.0).ceil() as i32;
        let y0 = (cy - r - 1.0).floor() as i32;
        let y1 = (cy + r + 1.0).ceil() as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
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
        let x0 = (cx - outer).floor() as i32;
        let x1 = (cx + outer).ceil() as i32;
        let y0 = (cy - outer).floor() as i32;
        let y1 = (cy + outer).ceil() as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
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

    fn arc(
        &mut self,
        cx: f32,
        cy: f32,
        r: f32,
        a0: f32,
        a1: f32,
        thick: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) {
        let outer = r + thick * 0.5 + 1.0;
        let x0 = (cx - outer).floor() as i32;
        let x1 = (cx + outer).ceil() as i32;
        let y0 = (cy - outer).floor() as i32;
        let y1 = (cy + outer).ceil() as i32;
        for y in y0..=y1 {
            for x in x0..=x1 {
                let dx = x as f32 + 0.5 - cx;
                let dy = y as f32 + 0.5 - cy;
                let d = (dx * dx + dy * dy).sqrt();
                let mut ang = dy.atan2(dx);
                // normalize near the arc start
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
        let half_w = w * 0.5;
        let half_h = h * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        for py in y.floor() as i32..=(y + h).ceil() as i32 {
            for px in x.floor() as i32..=(x + w).ceil() as i32 {
                let qx = (px as f32 + 0.5 - cx).abs() - (half_w - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (half_h - r);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                let cov = (0.5 - dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(px, py, rgb, alpha * cov);
                }
            }
        }
    }

    fn stroke_round_rect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        r: f32,
        thick: f32,
        rgb: [u8; 3],
        alpha: f32,
    ) {
        let half_w = w * 0.5;
        let half_h = h * 0.5;
        let cx = x + half_w;
        let cy = y + half_h;
        for py in (y - thick).floor() as i32..=(y + h + thick).ceil() as i32 {
            for px in (x - thick).floor() as i32..=(x + w + thick).ceil() as i32 {
                let qx = (px as f32 + 0.5 - cx).abs() - (half_w - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (half_h - r);
                let dist = qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r;
                let cov = (thick * 0.5 - dist.abs() + 0.5).clamp(0.0, 1.0);
                if cov > 0.0 {
                    self.blend(px, py, rgb, alpha * cov);
                }
            }
        }
    }

    fn text_width(text: &str, scale: i32, max_chars: usize) -> i32 {
        text.chars().take(max_chars).count() as i32 * 8 * scale
    }

    fn draw_text(
        &mut self,
        x: i32,
        y: i32,
        scale: i32,
        text: &str,
        rgb: [u8; 3],
        alpha: f32,
        max_chars: usize,
    ) {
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
                            self.blend(
                                cx + rx * scale + sx,
                                y + ry as i32 * scale + sy,
                                rgb,
                                alpha,
                            );
                        }
                    }
                }
            }
            cx += 8 * scale;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_text_centered(
        &mut self,
        cx: i32,
        y: i32,
        scale: i32,
        text: &str,
        rgb: [u8; 3],
        alpha: f32,
        max_width_px: i32,
    ) {
        let max_chars = (max_width_px / (8 * scale)).max(0) as usize;
        if max_chars == 0 {
            return;
        }
        let shown: String = text.chars().take(max_chars).collect();
        let w = Self::text_width(&shown, scale, max_chars);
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
        let x0 = left.floor() as i32;
        let x1 = (left + dw).ceil() as i32;
        let y0 = top.floor() as i32;
        let y1 = (top + dh).ceil() as i32;
        for py in y0..=y1 {
            for px in x0..=x1 {
                let fx = (px as f32 + 0.5 - left) / scale - 0.5;
                let fy = (py as f32 + 0.5 - top) / scale - 0.5;
                let ix = fx.floor() as i32;
                let iy = fy.floor() as i32;
                let tx = fx - ix as f32;
                let ty = fy - iy as f32;
                // Interpolate premultiplied colour, otherwise transparent
                // texels bleed dark fringes around downscaled app/tray icons.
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
                let dist = (dx * dx + dy * dy).sqrt();
                let clip = (max_r - dist + 0.5).clamp(0.0, 1.0);
                if clip <= 0.0 || alpha_sum <= 0.001 {
                    continue;
                }
                let rgb = [
                    (premul[0] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                    (premul[1] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                    (premul[2] / alpha_sum).round().clamp(0.0, 255.0) as u8,
                ];
                let a = (alpha_sum / 255.0) * clip;
                self.blend(px, py, rgb, a);
            }
        }
    }

    fn draw_glyph_icon(&mut self, text: &str, cx: f32, cy: f32, r: f32, rgb: [u8; 3]) {
        self.fill_circle(cx, cy, r, [24, 27, 40], 0.95);
        self.stroke_circle(cx, cy, r, 2.0, rgb, 0.75);
        let ch = text.chars().next().unwrap_or('?').to_uppercase().to_string();
        let scale = if r >= 22.0 { 2 } else { 1 };
        let y = cy as i32 - (8 * scale) / 2;
        self.draw_text_centered(cx as i32, y, scale, &ch, rgb, 1.0, (r * 1.4) as i32);
    }

    fn draw_slider(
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
                self.draw_slider(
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
                self.draw_slider(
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
                    self.draw_glyph_icon(&entry.title, cx, cy, r * 0.74, col);
                }
            }
        }
    }
}

const BG_ITEM: [u8; 3] = [21, 24, 36];
const BORDER_COLOR: [u8; 3] = [158, 230, 250];
const HOVER_COLOR: [u8; 3] = [245, 169, 184];
const TEXT_MAIN: [u8; 3] = [240, 245, 255];
const TEXT_DIM: [u8; 3] = [180, 192, 214];

pub(crate) fn rasterize(view: &RingView) -> Vec<u8> {
    let used = view.layout.used.clamp(1, CANVAS);
    let mut c = Canvas::new(used, used);
    let l = &view.layout;

    if view.app_menu_open {
        draw_app_menu(&mut c, view);
        return c.buf;
    }

    // Subtle ring guides.
    c.stroke_circle(l.cx, l.cy, l.ring1_r, 1.5, BORDER_COLOR, 0.16);
    if !view.ring2.is_empty() {
        c.stroke_circle(l.cx, l.cy, l.ring2_r, 1.5, BORDER_COLOR, 0.14);
    }

    // --- Center circle -----------------------------------------------------
    let center_hover = view.hovered == Some(RingHit::Center);
    c.fill_circle(l.cx, l.cy, l.center_r, [17, 20, 31], 0.94);
    c.stroke_circle(
        l.cx,
        l.cy,
        l.center_r,
        if center_hover { 3.5 } else { 2.2 },
        if center_hover { HOVER_COLOR } else { BORDER_COLOR },
        if center_hover { 1.0 } else { 0.72 },
    );
    if center_hover {
        c.stroke_circle(l.cx, l.cy, l.center_r + 4.0, 2.0, HOVER_COLOR, 0.40);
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
            c.fill_round_rect(x, y, cell, cell, 1.2, if center_hover { HOVER_COLOR } else { BORDER_COLOR }, 0.95);
        }
    }
    let cx_i = l.cx as i32;
    c.draw_text_centered(
        cx_i,
        (l.cy - 36.0) as i32,
        1,
        if view.app_menu_open { "CLOSE APPS" } else { "APPS" },
        TEXT_DIM,
        0.95,
        (l.center_r * 1.7) as i32,
    );
    c.draw_text_centered(
        cx_i,
        (l.cy - 19.0) as i32,
        2,
        &view.clock,
        TEXT_MAIN,
        1.0,
        (l.center_r * 1.7) as i32,
    );
    c.draw_text_centered(
        cx_i,
        (l.cy + 3.0) as i32,
        1,
        &view.date,
        TEXT_DIM,
        0.95,
        (l.center_r * 1.7) as i32,
    );
    if !view.hover_text.is_empty() && view.hovered != Some(RingHit::Center) {
        c.draw_text_centered(
            cx_i,
            (l.cy + 17.0) as i32,
            1,
            &view.hover_text,
            [210, 225, 240],
            0.9,
            (l.center_r * 1.7) as i32,
        );
    }

    // --- First ring: tray + system indicators ------------------------------
    for (i, entry) in view.ring1.iter().enumerate() {
        let Some(&(x, y)) = l.ring1_pos.get(i) else { continue };
        let hovered = view.hovered == Some(RingHit::Ring1(i));
        let r = l.ring1_item_r;
        c.fill_circle(x, y, r, BG_ITEM, 0.94);
        c.stroke_circle(
            x,
            y,
            r,
            if hovered { 3.0 } else { 2.0 },
            if hovered {
                HOVER_COLOR
            } else if entry.attention {
                [250, 200, 120]
            } else {
                BORDER_COLOR
            },
            if hovered { 1.0 } else { 0.62 },
        );
        if hovered {
            c.stroke_circle(x, y, r + 3.0, 1.8, HOVER_COLOR, 0.4);
        }
        c.draw_system_icon(entry, x, y, r, hovered);
        if !entry.label.is_empty() {
            let label_y = (y + r + 5.0) as i32;
            c.draw_text_centered(
                x as i32,
                label_y,
                1,
                &entry.label,
                if hovered { TEXT_MAIN } else { TEXT_DIM },
                0.95,
                (r * 3.2) as i32,
            );
        }
    }

    // --- Second ring: running application icons ----------------------------
    for (i, entry) in view.ring2.iter().enumerate() {
        let Some(&(x, y)) = l.ring2_pos.get(i) else { continue };
        let hovered = view.hovered == Some(RingHit::Ring2(i));
        let r = l.ring2_item_r;
        let ring_col = if hovered {
            HOVER_COLOR
        } else if entry.focused {
            [170, 240, 220]
        } else {
            BORDER_COLOR
        };
        c.fill_circle(x, y, r, BG_ITEM, 0.95);
        c.stroke_circle(
            x,
            y,
            r,
            if hovered || entry.focused { 3.0 } else { 1.8 },
            ring_col,
            if hovered || entry.focused { 1.0 } else { 0.55 },
        );
        if hovered {
            c.stroke_circle(x, y, r + 3.0, 1.8, HOVER_COLOR, 0.4);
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
            c.draw_glyph_icon(&entry.title, x, y, r * 0.78, col);
        }
    }

    c.buf
}

fn draw_app_menu(c: &mut Canvas, view: &RingView) {
    let l = &view.layout;
    let p = l.panel;
    c.fill_round_rect(p.x, p.y, p.w, p.h, 18.0, [17, 20, 31], 0.97);
    c.stroke_round_rect(p.x, p.y, p.w, p.h, 18.0, 2.2, BORDER_COLOR, 0.82);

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
            view.hovered == Some(RingHit::AppPrev)
        } else {
            view.hovered == Some(RingHit::AppNext)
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
        let hovered = view.hovered == Some(RingHit::AppEntry(i));
        if hovered {
            c.fill_round_rect(cell.x, cell.y, cell.w, cell.h, 10.0, [36, 43, 62], 0.95);
            c.stroke_round_rect(cell.x, cell.y, cell.w, cell.h, 10.0, 1.8, HOVER_COLOR, 0.85);
        }
        let icon_cx = cell.x + 30.0;
        let icon_cy = cell.y + cell.h * 0.5;
        if let Some(ref icon) = entry.icon {
            c.draw_icon(icon, icon_cx, icon_cy, 20.0);
        } else {
            let col = hash_color(&entry.name);
            c.draw_glyph_icon(&entry.name, icon_cx, icon_cy, 18.0, col);
        }
        c.draw_text(
            (cell.x + 58.0) as i32,
            (icon_cy - 8.0) as i32,
            2,
            &entry.name,
            if hovered { TEXT_MAIN } else { [225, 233, 247] },
            0.98,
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

pub(crate) fn trigger_set_audio(percent: i32, socket_name: &str) {
    let pct = percent.clamp(0, 100);
    let frac = pct as f32 / 100.0;
    spawn_shell(
        &format!(
            "if command -v pactl >/dev/null 2>&1; then pactl set-sink-volume @DEFAULT_SINK@ {pct}%; elif command -v wpctl >/dev/null 2>&1; then wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ {frac:.2}; fi"
        ),
        socket_name,
    );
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

pub(crate) fn step_audio(socket_name: &str, delta: i32) {
    let step = delta.abs().max(1);
    let sign = if delta >= 0 { "+" } else { "-" };
    let wp_step = if delta >= 0 {
        format!("{step}%+")
    } else {
        format!("{step}%-")
    };
    spawn_shell(
        &format!(
            "if command -v pactl >/dev/null 2>&1; then pactl set-sink-volume @DEFAULT_SINK@ {sign}{step}%; elif command -v wpctl >/dev/null 2>&1; then wpctl set-volume -l 1.5 @DEFAULT_AUDIO_SINK@ {wp_step}; fi"
        ),
        socket_name,
    );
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

pub(crate) fn trigger_audio_toggle(socket_name: &str) {
    spawn_shell(
        "if command -v pactl >/dev/null 2>&1; then pactl set-sink-mute @DEFAULT_SINK@ toggle; elif command -v wpctl >/dev/null 2>&1; then wpctl set-mute @DEFAULT_AUDIO_SINK@ toggle; fi",
        socket_name,
    );
}

pub(crate) fn trigger_network_editor(socket_name: &str) {
    spawn_shell(
        "if command -v nm-connection-editor >/dev/null 2>&1; then nm-connection-editor; elif command -v nmtui >/dev/null 2>&1 && command -v alacritty >/dev/null 2>&1; then alacritty -e nmtui; fi",
        socket_name,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_entry(label: &str) -> Ring1Entry {
        Ring1Entry {
            kind: Ring1Kind::Tray {
                service: None,
                path: None,
                interface: None,
            },
            title: label.to_string(),
            label: label.to_string(),
            icon: None,
            attention: false,
            slider: None,
        }
    }

    #[test]
    fn ring_expands_when_apps_do_not_fit() {
        let small = compute_layout(4, 4, false, 0);
        let large = compute_layout(4, 40, false, 0);
        assert!(large.ring2_r > small.ring2_r);
        assert!(large.used <= CANVAS);
        let needed = (26.0_f32 + 16.0 * 0.5) / (std::f32::consts::PI / 40.0).sin();
        assert!(large.ring2_r >= needed.min(CANVAS as f32 * 0.5 - 26.0 - 10.0) - 0.1);
    }

    #[test]
    fn rasterizes_ring_and_app_menu_without_panicking() {
        let ring1 = vec![
            dummy_entry("TRAY"),
            Ring1Entry {
                kind: Ring1Kind::Network,
                title: "Network: Wi-Fi".to_string(),
                label: "WIFI".to_string(),
                icon: None,
                attention: false,
                slider: None,
            },
            Ring1Entry {
                kind: Ring1Kind::Audio,
                title: "Audio: 50%".to_string(),
                label: "50%".to_string(),
                icon: None,
                attention: false,
                slider: None,
            },
            Ring1Entry {
                kind: Ring1Kind::Brightness,
                title: "Brightness: 60%".to_string(),
                label: "60%".to_string(),
                icon: None,
                attention: false,
                slider: Some(0.6),
            },
            Ring1Entry {
                kind: Ring1Kind::Battery,
                title: "Battery: 80% Charging".to_string(),
                label: "80%".to_string(),
                icon: None,
                attention: false,
                slider: None,
            },
        ];
        let ring2 = vec![Ring2Entry {
            window_idx: 0,
            title: "Firefox".to_string(),
            app_id: "firefox".to_string(),
            icon: None,
            focused: true,
        }];
        let layout = compute_layout(ring1.len(), ring2.len(), false, 0);
        let used = layout.used;
        let view = RingView {
            layout,
            clock: "12:34".into(),
            date: "25.12.2026".into(),
            ring1,
            ring2,
            app_menu_open: false,
            app_page: 0,
            app_pages: 1,
            app_entries: Vec::new(),
            hovered: Some(RingHit::Center),
            hover_text: "APPS".into(),
        };
        let buf = rasterize(&view);
        assert_eq!(buf.len(), (used * used * 4) as usize);
        assert!(buf.chunks_exact(4).any(|p| p[3] > 0));

        let apps = vec![
            AppEntryView {
                app_index: 0,
                name: "Firefox".into(),
                icon: None,
            },
            AppEntryView {
                app_index: 1,
                name: "Terminal".into(),
                icon: None,
            },
        ];
        let layout = compute_layout(4, 1, true, apps.len());
        let used = layout.used;
        let view = RingView {
            layout,
            clock: "12:34".into(),
            date: "25.12.2026".into(),
            ring1: Vec::new(),
            ring2: Vec::new(),
            app_menu_open: true,
            app_page: 0,
            app_pages: 3,
            app_entries: apps,
            hovered: Some(RingHit::AppEntry(1)),
            hover_text: "Terminal".into(),
        };
        let buf = rasterize(&view);
        assert_eq!(buf.len(), (used * used * 4) as usize);
        assert!(buf.chunks_exact(4).any(|p| p[3] > 0));
    }
}
