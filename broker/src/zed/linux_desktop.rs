use crate::core::model::{BrokerError, Result};
use crate::drivers::resolve_cli_binary;
use crate::zed::desktop::{DesktopProbe, DesktopSnapshot, FocusedApp, InjectorCapability, KeyInjector};
use crate::zed::is_zed_running;
use futures_util::future::{join_all, BoxFuture};
use nix::unistd::{access, AccessFlags};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex as AsyncMutex;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};

const DBUS_TIMEOUT: Duration = Duration::from_millis(350);
const ATSPI_CALL_TIMEOUT: Duration = Duration::from_millis(250);

const UI_SET_EVBIT: nix::libc::Ioctl = 0x4004_5564 as nix::libc::Ioctl;
const UI_SET_KEYBIT: nix::libc::Ioctl = 0x4004_5565 as nix::libc::Ioctl;
const UI_DEV_SETUP: nix::libc::Ioctl = 0x405c_5503 as nix::libc::Ioctl;
const UI_DEV_CREATE: nix::libc::Ioctl = 0x5501 as nix::libc::Ioctl;
const UI_DEV_DESTROY: nix::libc::Ioctl = 0x5502 as nix::libc::Ioctl;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const SYN_REPORT: u16 = 0;

const KEY_1: u16 = 2;
const KEY_0: u16 = 11;
const KEY_T: u16 = 20;
const KEY_LEFTCTRL: u16 = 29;
const KEY_LEFTSHIFT: u16 = 42;
const KEY_LEFTALT: u16 = 56;
const KEY_LEFTMETA: u16 = 125;

// AT-SPI2 StateType::ACTIVE is bit 1 in the first 32-bit state bitmask word.
const ATSPI_STATE_ACTIVE_BIT: u32 = 1 << 1;

fn desktop_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let rt = env
        .get("XDG_RUNTIME_DIR")
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("/run/user/{}", unsafe { nix::libc::geteuid() }));
    if Path::new(&rt).is_dir() {
        env.entry("XDG_RUNTIME_DIR".to_string())
            .or_insert_with(|| rt.clone());
        let bus = format!("{rt}/bus");
        if Path::new(&bus).exists() {
            env.entry("DBUS_SESSION_BUS_ADDRESS".to_string())
                .or_insert_with(|| format!("unix:path={bus}"));
        }
        if !env.contains_key("WAYLAND_DISPLAY") {
            if let Ok(entries) = std::fs::read_dir(&rt) {
                let mut sockets: Vec<String> = entries
                    .flatten()
                    .filter_map(|e| e.file_name().into_string().ok())
                    .filter(|name| name.starts_with("wayland-") && !name.ends_with(".lock"))
                    .collect();
                sockets.sort();
                if let Some(first) = sockets.into_iter().next() {
                    env.insert("WAYLAND_DISPLAY".to_string(), first);
                }
            }
        }
    }
    if !env.contains_key("DISPLAY") && Path::new("/tmp/.X11-unix/X0").exists() {
        env.insert("DISPLAY".to_string(), ":0".to_string());
    }
    env
}

async fn connect_session_bus() -> Option<zbus::Connection> {
    if std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .is_some_and(|s| !s.trim().is_empty())
    {
        if let Ok(Ok(conn)) = tokio::time::timeout(DBUS_TIMEOUT, zbus::Connection::session()).await
        {
            return Some(conn);
        }
    }
    let env = desktop_env();
    let addr = env.get("DBUS_SESSION_BUS_ADDRESS")?;
    let builder = zbus::connection::Builder::address(addr.as_str()).ok()?;
    tokio::time::timeout(DBUS_TIMEOUT, builder.build())
        .await
        .ok()?
        .ok()
}

pub struct LinuxDesktopProbe {
    session_bus: AsyncMutex<Option<zbus::Connection>>,
    atspi_bus: AsyncMutex<Option<zbus::Connection>>,
}

impl Default for LinuxDesktopProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxDesktopProbe {
    pub fn new() -> Self {
        Self {
            session_bus: AsyncMutex::new(None),
            atspi_bus: AsyncMutex::new(None),
        }
    }

    async fn get_session_bus(&self) -> Option<zbus::Connection> {
        let mut guard = self.session_bus.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Some(conn.clone());
        }
        let conn = connect_session_bus().await?;
        *guard = Some(conn.clone());
        Some(conn)
    }

    async fn reset_session_bus(&self) {
        *self.session_bus.lock().await = None;
    }

    async fn get_atspi_bus(&self) -> Option<zbus::Connection> {
        let mut guard = self.atspi_bus.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Some(conn.clone());
        }
        let addr = self.resolve_atspi_address().await?;
        let builder = zbus::connection::Builder::address(addr.as_str()).ok()?;
        let conn = tokio::time::timeout(DBUS_TIMEOUT, builder.build())
            .await
            .ok()?
            .ok()?;
        *guard = Some(conn.clone());
        Some(conn)
    }

    async fn reset_atspi_bus(&self) {
        *self.atspi_bus.lock().await = None;
    }

    async fn resolve_atspi_address(&self) -> Option<String> {
        for var in ["AT_SPI_BUS_ADDRESS", "AT_SPI_BUS"] {
            if let Ok(v) = std::env::var(var) {
                let trimmed = v.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        let bus = self.get_session_bus().await?;
        let msg = tokio::time::timeout(
            DBUS_TIMEOUT,
            bus.call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            ),
        )
        .await
        .ok()?
        .ok()?;
        let addr: String = msg.body().deserialize().ok()?;
        let trimmed = addr.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }

    async fn query_screen_locked(&self) -> bool {
        let Some(bus) = self.get_session_bus().await else {
            return false;
        };
        match tokio::time::timeout(
            DBUS_TIMEOUT,
            bus.call_method(
                Some("org.gnome.ScreenSaver"),
                "/org/gnome/ScreenSaver",
                Some("org.gnome.ScreenSaver"),
                "GetActive",
                &(),
            ),
        )
        .await
        {
            Ok(Ok(msg)) => msg.body().deserialize::<bool>().unwrap_or(false),
            Ok(Err(_)) | Err(_) => false,
        }
    }

    async fn query_idle_ms(&self) -> Option<u64> {
        let bus = self.get_session_bus().await?;
        let msg = tokio::time::timeout(
            DBUS_TIMEOUT,
            bus.call_method(
                Some("org.gnome.Mutter.IdleMonitor"),
                "/org/gnome/Mutter/IdleMonitor/Core",
                Some("org.gnome.Mutter.IdleMonitor"),
                "GetIdletime",
                &(),
            ),
        )
        .await
        .ok()?
        .ok()?;
        msg.body().deserialize::<u64>().ok()
    }

    async fn query_focused_app(&self, zed_running: bool) -> FocusedApp {
        let Some(bus) = self.get_atspi_bus().await else {
            return FocusedApp::Unknown;
        };
        let apps: Vec<(String, OwnedObjectPath)> = match tokio::time::timeout(
            DBUS_TIMEOUT,
            bus.call_method(
                Some("org.a11y.atspi.Registry"),
                "/org/a11y/atspi/accessible/root",
                Some("org.a11y.atspi.Accessible"),
                "GetChildren",
                &(),
            ),
        )
        .await
        {
            Ok(Ok(msg)) => match msg.body().deserialize() {
                Ok(list) => list,
                Err(_) => return FocusedApp::Unknown,
            },
            Ok(Err(_)) | Err(_) => {
                self.reset_atspi_bus().await;
                self.reset_session_bus().await;
                return FocusedApp::Unknown;
            }
        };

        if apps.is_empty() {
            return FocusedApp::Unknown;
        }

        let probes = apps.into_iter().map(|(app_bus, app_path)| {
            let bus = bus.clone();
            async move { check_app_active(&bus, &app_bus, &app_path).await }
        });
        let results = join_all(probes).await;

        if let Some(found) = results.into_iter().flatten().next() {
            return found;
        }

        // Zed publishes no AT-SPI tree, so a reachable registry with no ACTIVE window
        // while Zed is running indicates focus is on Zed.
        if zed_running {
            FocusedApp::Zed
        } else {
            FocusedApp::Unknown
        }
    }
}

async fn check_app_active(
    bus: &zbus::Connection,
    app_bus: &str,
    app_path: &OwnedObjectPath,
) -> Option<FocusedApp> {
    let msg = tokio::time::timeout(
        ATSPI_CALL_TIMEOUT,
        bus.call_method(
            Some(app_bus),
            app_path.as_str(),
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let windows: Vec<(String, OwnedObjectPath)> = msg.body().deserialize().ok()?;

    for (win_bus, win_path) in windows {
        let state_msg = match tokio::time::timeout(
            ATSPI_CALL_TIMEOUT,
            bus.call_method(
                Some(win_bus.as_str()),
                win_path.as_str(),
                Some("org.a11y.atspi.Accessible"),
                "GetState",
                &(),
            ),
        )
        .await
        {
            Ok(Ok(m)) => m,
            _ => continue,
        };
        let states: Vec<u32> = match state_msg.body().deserialize() {
            Ok(s) => s,
            Err(_) => continue,
        };
        if states
            .first()
            .is_some_and(|word| (word & ATSPI_STATE_ACTIVE_BIT) != 0)
        {
            let app_name = read_accessible_name(bus, app_bus, app_path)
                .await
                .unwrap_or_default();
            let win_name = read_accessible_name(bus, &win_bus, &win_path)
                .await
                .unwrap_or_default();
            if app_name.to_ascii_lowercase().contains("zed")
                || win_name.to_ascii_lowercase().contains("zed")
            {
                return Some(FocusedApp::Zed);
            }
            let display = if !app_name.trim().is_empty() {
                app_name
            } else if !win_name.trim().is_empty() {
                win_name
            } else {
                app_bus.to_string()
            };
            return Some(FocusedApp::Other(display));
        }
    }
    None
}

async fn read_accessible_name(
    bus: &zbus::Connection,
    dest: &str,
    path: &OwnedObjectPath,
) -> Option<String> {
    let msg = tokio::time::timeout(
        ATSPI_CALL_TIMEOUT,
        bus.call_method(
            Some(dest),
            path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Name"),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let val: OwnedValue = msg.body().deserialize().ok()?;
    String::try_from(val).ok()
}

impl DesktopProbe for LinuxDesktopProbe {
    fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot> {
        Box::pin(async move {
            let zed_running = tokio::task::spawn_blocking(is_zed_running)
                .await
                .unwrap_or(false);
            let (screen_locked, idle_ms, focused_app) = tokio::join!(
                self.query_screen_locked(),
                self.query_idle_ms(),
                self.query_focused_app(zed_running),
            );
            DesktopSnapshot {
                platform: "linux".to_string(),
                zed_running,
                focused_app,
                screen_locked,
                idle_ms,
            }
        })
    }
}

#[repr(C)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
struct InputEvent {
    time: nix::libc::timeval,
    ev_type: u16,
    code: u16,
    value: i32,
}

struct UinputDevice {
    file: File,
}

impl UinputDevice {
    fn open() -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open("/dev/uinput")?;
        let fd = file.as_raw_fd();

        unsafe {
            if nix::libc::ioctl(fd, UI_SET_EVBIT, EV_SYN as nix::libc::c_int) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if nix::libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as nix::libc::c_int) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Register full keyboard key range so udev marks the device ID_INPUT_KEYBOARD=1 for XKB chords.
            for code in 1..128 {
                if nix::libc::ioctl(fd, UI_SET_KEYBIT, code as nix::libc::c_int) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            let mut name = [0u8; 80];
            let label = b"zed-threads-hotkey";
            name[..label.len()].copy_from_slice(label);
            let setup = UinputSetup {
                id: InputId {
                    bustype: 0x03,
                    vendor: 0x1234,
                    product: 0x5678,
                    version: 1,
                },
                name,
                ff_effects_max: 0,
            };
            if nix::libc::ioctl(fd, UI_DEV_SETUP, &setup) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if nix::libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        // Allow udev and the compositor to attach the new virtual keyboard before emitting chords.
        std::thread::sleep(Duration::from_millis(450));
        Ok(Self { file })
    }

    fn emit(&mut self, ev_type: u16, code: u16, value: i32) -> std::io::Result<()> {
        let ev = InputEvent {
            time: nix::libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            ev_type,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&ev as *const InputEvent) as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        self.file.write_all(bytes)
    }

    fn send_chord(&mut self, modifiers: &[u16], key: u16) -> std::io::Result<()> {
        for &m in modifiers {
            self.emit(EV_KEY, m, 1)?;
        }
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        std::thread::sleep(Duration::from_millis(30));

        self.emit(EV_KEY, key, 1)?;
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        std::thread::sleep(Duration::from_millis(40));

        self.emit(EV_KEY, key, 0)?;
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        std::thread::sleep(Duration::from_millis(20));

        for &m in modifiers.iter().rev() {
            self.emit(EV_KEY, m, 0)?;
        }
        self.emit(EV_SYN, SYN_REPORT, 0)?;
        Ok(())
    }
}

impl Drop for UinputDevice {
    fn drop(&mut self) {
        let fd = self.file.as_raw_fd();
        unsafe {
            let _ = nix::libc::ioctl(fd, UI_DEV_DESTROY);
        }
    }
}

pub struct LinuxKeyInjector {
    device: Arc<StdMutex<Option<UinputDevice>>>,
}

impl Default for LinuxKeyInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl LinuxKeyInjector {
    pub fn new() -> Self {
        Self {
            device: Arc::new(StdMutex::new(None)),
        }
    }

    fn send_uinput_chord(
        device: &Arc<StdMutex<Option<UinputDevice>>>,
        modifiers: &[u16],
        key: u16,
    ) -> std::io::Result<()> {
        let mut guard = device.lock().unwrap();
        if guard.is_none() {
            *guard = Some(UinputDevice::open()?);
        }
        if let Some(dev) = guard.as_mut() {
            if let Err(err) = dev.send_chord(modifiers, key) {
                *guard = None;
                return Err(err);
            }
        }
        Ok(())
    }

    fn send_fallback_chord() -> bool {
        let env = desktop_env();
        let fallbacks: &[&[&str]] = &[
            &[
                "wtype", "-M", "ctrl", "-M", "alt", "-M", "shift", "-k", "t", "-m", "shift", "-m",
                "alt", "-m", "ctrl",
            ],
            &[
                "ydotool", "key", "29:1", "56:1", "42:1", "20:1", "20:0", "42:0", "56:0", "29:0",
            ],
            &["xdotool", "key", "--clearmodifiers", "ctrl+alt+shift+t"],
        ];
        for argv in fallbacks {
            let Some(bin) = resolve_cli_binary(argv[0]) else {
                continue;
            };
            let ok = Command::new(bin)
                .args(&argv[1..])
                .envs(&env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return true;
            }
        }
        false
    }
}

impl KeyInjector for LinuxKeyInjector {
    fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
        Box::pin(async {
            if access(Path::new("/dev/uinput"), AccessFlags::R_OK | AccessFlags::W_OK).is_ok() {
                return InjectorCapability {
                    can_inject: true,
                    mechanism: "uinput".to_string(),
                    detail: None,
                };
            }
            for bin in ["wtype", "ydotool", "xdotool"] {
                if resolve_cli_binary(bin).is_some() {
                    return InjectorCapability {
                        can_inject: true,
                        mechanism: bin.to_string(),
                        detail: None,
                    };
                }
            }
            InjectorCapability {
                can_inject: false,
                mechanism: "none".to_string(),
                detail: Some(
                    "cannot access /dev/uinput (grant uaccess/input group permissions or install wtype/ydotool/xdotool)"
                        .to_string(),
                ),
            }
        })
    }

    fn send_new_terminal_chord(&self) -> BoxFuture<'_, Result<()>> {
        let device = self.device.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                if Self::send_uinput_chord(
                    &device,
                    &[KEY_LEFTCTRL, KEY_LEFTALT, KEY_LEFTSHIFT],
                    KEY_T,
                )
                .is_ok()
                {
                    return Ok(());
                }
                if Self::send_fallback_chord() {
                    return Ok(());
                }
                Err(BrokerError::Process(
                    "failed to emit Ctrl+Alt+Shift+T via /dev/uinput or fallback tools".to_string(),
                ))
            })
            .await
            .map_err(|e| BrokerError::Process(e.to_string()))?
        })
    }

    fn send_super_number(&self, slot: u8) -> BoxFuture<'_, Result<bool>> {
        let device = self.device.clone();
        Box::pin(async move {
            if !(1..=10).contains(&slot) {
                return Ok(false);
            }
            let num_key = if slot == 10 {
                KEY_0
            } else {
                KEY_1 + u16::from(slot - 1)
            };
            tokio::task::spawn_blocking(move || {
                Ok(Self::send_uinput_chord(&device, &[KEY_LEFTMETA], num_key).is_ok())
            })
            .await
            .map_err(|e| BrokerError::Process(e.to_string()))?
        })
    }
}

pub async fn activate_zed_window_linux(injector: &dyn KeyInjector) -> bool {
    if let Some(slot) = gnome_dock_slot().await {
        if injector.send_super_number(slot).await.unwrap_or(false) {
            tokio::time::sleep(Duration::from_millis(280)).await;
            return true;
        }
    }

    if let Some(bus) = connect_session_bus().await {
        let desktop_id = if dirs::home_dir().is_some_and(|h| h.join(".var/app/dev.zed.Zed").exists())
        {
            "dev.zed.Zed.desktop"
        } else {
            "zed.desktop"
        };
        if let Ok(Ok(_)) = tokio::time::timeout(
            DBUS_TIMEOUT,
            bus.call_method(
                Some("org.gnome.Shell"),
                "/org/gnome/Shell",
                Some("org.gnome.Shell"),
                "FocusApp",
                &(desktop_id,),
            ),
        )
        .await
        {
            return true;
        }
    }
    false
}

async fn gnome_dock_slot() -> Option<u8> {
    let env = desktop_env();
    let out = tokio::time::timeout(
        Duration::from_millis(800),
        tokio::process::Command::new("gsettings")
            .args(["get", "org.gnome.shell", "favorite-apps"])
            .envs(&env)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let trimmed = text.trim().trim_start_matches('[').trim_end_matches(']');
    for (idx, part) in trimmed.split(',').take(10).enumerate() {
        let entry = part.trim().trim_matches('\'').trim_matches('"');
        if matches!(entry, "dev.zed.Zed.desktop" | "zed.desktop") {
            return Some((idx + 1) as u8);
        }
    }
    None
}
