use crate::core::model::{BrokerError, Result};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum FocusedApp {
    Zed,
    Other(String),
    Unknown,
}

impl FocusedApp {
    pub fn is_zed(&self) -> bool {
        matches!(self, Self::Zed)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Zed => "zed".to_string(),
            Self::Other(name) => format!("other ({name})"),
            Self::Unknown => "unknown".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopSnapshot {
    pub platform: String,
    pub zed_running: bool,
    pub focused_app: FocusedApp,
    pub screen_locked: bool,
    pub idle_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InjectorCapability {
    pub can_inject: bool,
    pub mechanism: String,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Disabled,
    NoCandidate,
    AllInBackoff,
    ZedNotRunning,
    FocusNotZed,
    ScreenLocked,
    UserActive,
    CannotInjectKeys,
}

impl SkipReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoCandidate => "no_candidate",
            Self::AllInBackoff => "all_in_backoff",
            Self::ZedNotRunning => "zed_not_running",
            Self::FocusNotZed => "focus_not_zed",
            Self::ScreenLocked => "screen_locked",
            Self::UserActive => "user_active",
            Self::CannotInjectKeys => "cannot_inject_keys",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "reason", rename_all = "snake_case")]
pub enum BindGate {
    Ready,
    Skip(SkipReason),
}

pub fn evaluate_bind_gate(
    snapshot: &DesktopSnapshot,
    cap: &InjectorCapability,
    idle_floor_ms: u64,
    ignore_idle: bool,
) -> BindGate {
    if !snapshot.zed_running {
        return BindGate::Skip(SkipReason::ZedNotRunning);
    }
    if snapshot.screen_locked {
        return BindGate::Skip(SkipReason::ScreenLocked);
    }
    if !snapshot.focused_app.is_zed() {
        return BindGate::Skip(SkipReason::FocusNotZed);
    }
    if !ignore_idle && snapshot.idle_ms.is_some_and(|ms| ms < idle_floor_ms) {
        return BindGate::Skip(SkipReason::UserActive);
    }
    if !cap.can_inject {
        return BindGate::Skip(SkipReason::CannotInjectKeys);
    }
    BindGate::Ready
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusDiagnostic {
    pub snapshot: DesktopSnapshot,
    pub capability: InjectorCapability,
    pub gate: BindGate,
    pub idle_floor_ms: u64,
    pub bind_watch_enabled: bool,
}

pub async fn focus_diagnostic(
    probe: &dyn DesktopProbe,
    injector: &dyn KeyInjector,
    idle_floor_ms: u64,
    bind_watch_enabled: bool,
) -> FocusDiagnostic {
    let (snapshot, capability) = tokio::join!(probe.snapshot(), injector.capability());
    let gate = if !bind_watch_enabled {
        BindGate::Skip(SkipReason::Disabled)
    } else {
        evaluate_bind_gate(&snapshot, &capability, idle_floor_ms, false)
    };
    FocusDiagnostic {
        snapshot,
        capability,
        gate,
        idle_floor_ms,
        bind_watch_enabled,
    }
}

pub trait DesktopProbe: Send + Sync {
    fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot>;
}

pub trait KeyInjector: Send + Sync {
    fn capability(&self) -> BoxFuture<'_, InjectorCapability>;
    fn send_new_terminal_chord(&self) -> BoxFuture<'_, Result<()>>;

    fn send_super_number(&self, _slot: u8) -> BoxFuture<'_, Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

pub struct TriggerCmdInjector {
    inner: Arc<dyn KeyInjector>,
}

impl TriggerCmdInjector {
    pub fn new(inner: Arc<dyn KeyInjector>) -> Self {
        Self { inner }
    }

    fn override_cmd() -> Option<String> {
        std::env::var("ZED_THREADS_TRIGGER_CMD")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }
}

impl KeyInjector for TriggerCmdInjector {
    fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
        Box::pin(async move {
            if Self::override_cmd().is_some() {
                return InjectorCapability {
                    can_inject: true,
                    mechanism: "trigger_cmd".to_string(),
                    detail: None,
                };
            }
            self.inner.capability().await
        })
    }

    fn send_new_terminal_chord(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Some(cmd_str) = Self::override_cmd() {
                let mut cmd = Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg(&cmd_str)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                #[cfg(unix)]
                unsafe {
                    use std::os::unix::process::CommandExt;
                    cmd.pre_exec(|| {
                        let _ = nix::unistd::setsid();
                        Ok(())
                    });
                }
                cmd.spawn().map_err(|e| {
                    BrokerError::Process(format!("failed to spawn ZED_THREADS_TRIGGER_CMD: {e}"))
                })?;
                return Ok(());
            }
            self.inner.send_new_terminal_chord().await
        })
    }

    fn send_super_number(&self, slot: u8) -> BoxFuture<'_, Result<bool>> {
        self.inner.send_super_number(slot)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct UnsupportedDesktopProbe;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl DesktopProbe for UnsupportedDesktopProbe {
    fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot> {
        Box::pin(async {
            DesktopSnapshot {
                platform: std::env::consts::OS.to_string(),
                zed_running: crate::zed::is_zed_running(),
                focused_app: FocusedApp::Unknown,
                screen_locked: false,
                idle_ms: None,
            }
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct UnsupportedKeyInjector;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl KeyInjector for UnsupportedKeyInjector {
    fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
        Box::pin(async {
            InjectorCapability {
                can_inject: false,
                mechanism: "unsupported".to_string(),
                detail: Some("synthetic shortcut injection is unsupported on this OS".to_string()),
            }
        })
    }

    fn send_new_terminal_chord(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async {
            Err(BrokerError::Process(
                "synthetic shortcut injection is unsupported on this OS".to_string(),
            ))
        })
    }
}

pub fn default_desktop_probe() -> Arc<dyn DesktopProbe> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(crate::zed::linux_desktop::LinuxDesktopProbe::new())
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(crate::zed::macos_desktop::MacosDesktopProbe::new())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Arc::new(UnsupportedDesktopProbe)
    }
}

pub fn default_key_injector() -> Arc<dyn KeyInjector> {
    #[cfg(target_os = "linux")]
    let inner: Arc<dyn KeyInjector> =
        Arc::new(crate::zed::linux_desktop::LinuxKeyInjector::new());
    #[cfg(target_os = "macos")]
    let inner: Arc<dyn KeyInjector> =
        Arc::new(crate::zed::macos_desktop::MacosKeyInjector::new());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let inner: Arc<dyn KeyInjector> = Arc::new(UnsupportedKeyInjector);

    Arc::new(TriggerCmdInjector::new(inner))
}

/// Explicitly bring Zed to the foreground. Callable ONLY from local CLI `zed thread open --now`.
pub async fn activate_zed_window(
    workspace_hint: Option<&Path>,
    injector: &dyn KeyInjector,
) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if crate::zed::linux_desktop::activate_zed_window_linux(injector).await {
            return Ok(());
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = injector;
        if crate::zed::macos_desktop::activate_zed_window_macos().await {
            return Ok(());
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = injector;
    }

    let zed_cmd = crate::cli::shim::find_real_zed_command().map_err(BrokerError::Process)?;
    let (prog, prefix) = zed_cmd
        .split_first()
        .ok_or_else(|| BrokerError::Process("empty zed command".to_string()))?;
    let target = workspace_hint
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "zed://open".to_string());

    let mut cmd = tokio::process::Command::new(prog);
    cmd.args(prefix)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = tokio::time::timeout(std::time::Duration::from_secs(3), cmd.status()).await;
    Ok(())
}
