use crate::core::model::{BrokerError, Result};
use crate::drivers::resolve_cli_binary;
use crate::zed::desktop::{
    DesktopProbe, DesktopSnapshot, FocusedApp, InjectorCapability, KeyInjector,
};
use crate::zed::is_zed_running;
use futures_util::future::BoxFuture;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const CMD_TIMEOUT: Duration = Duration::from_secs(2);

pub struct MacosDesktopProbe;

impl Default for MacosDesktopProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosDesktopProbe {
    pub fn new() -> Self {
        Self
    }

    async fn frontmost_app(&self) -> FocusedApp {
        if resolve_cli_binary("lsappinfo").is_none() {
            return FocusedApp::Unknown;
        }
        let Ok(Ok(front)) = tokio::time::timeout(
            CMD_TIMEOUT,
            Command::new("lsappinfo")
                .arg("front")
                .stdin(Stdio::null())
                .output(),
        )
        .await
        else {
            return FocusedApp::Unknown;
        };
        let asn = String::from_utf8_lossy(&front.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if !asn.starts_with("ASN:") {
            return FocusedApp::Unknown;
        }
        let Ok(Ok(info)) = tokio::time::timeout(
            CMD_TIMEOUT,
            Command::new("lsappinfo")
                .args(["info", "-only", "name", &asn])
                .stdin(Stdio::null())
                .output(),
        )
        .await
        else {
            return FocusedApp::Unknown;
        };
        let text = String::from_utf8_lossy(&info.stdout);
        let Some(name) = extract_quoted_value(&text) else {
            return FocusedApp::Unknown;
        };
        if name.to_ascii_lowercase().contains("zed") {
            FocusedApp::Zed
        } else {
            FocusedApp::Other(name)
        }
    }

    async fn screen_locked(&self) -> bool {
        let Ok(Ok(out)) = tokio::time::timeout(
            CMD_TIMEOUT,
            Command::new("ioreg")
                .args(["-n", "Root", "-d", "1"])
                .stdin(Stdio::null())
                .output(),
        )
        .await
        else {
            return false;
        };
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(pos) = line.find("CGSSessionScreenIsLocked") {
                let tail = &line[pos..];
                if let Some((_, rhs)) = tail.split_once('=') {
                    if rhs.trim().starts_with("Yes") {
                        return true;
                    }
                }
            }
        }
        false
    }

    async fn idle_ms(&self) -> Option<u64> {
        for args in [&["-c", "IOHIDSystem", "-r", "-d", "1"][..], &["-l"][..]] {
            let Ok(Ok(out)) = tokio::time::timeout(
                Duration::from_secs(4),
                Command::new("ioreg")
                    .args(args)
                    .stdin(Stdio::null())
                    .output(),
            )
            .await
            else {
                continue;
            };
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(pos) = line.find("\"HIDIdleTime\"") {
                    let tail = &line[pos..];
                    if let Some((_, rhs)) = tail.split_once('=') {
                        let digits: String = rhs
                            .trim()
                            .chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect();
                        if let Ok(ns) = digits.parse::<u64>() {
                            return Some(ns / 1_000_000);
                        }
                    }
                }
            }
        }
        None
    }
}

fn extract_quoted_value(text: &str) -> Option<String> {
    let start = text.find('"')? + 1;
    let rest = &text[start..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    (!val.is_empty()).then(|| val.to_string())
}

impl DesktopProbe for MacosDesktopProbe {
    fn snapshot(&self) -> BoxFuture<'_, DesktopSnapshot> {
        Box::pin(async move {
            let zed_running = tokio::task::spawn_blocking(is_zed_running)
                .await
                .unwrap_or(false);
            let (focused_app, screen_locked, idle_ms) = tokio::join!(
                self.frontmost_app(),
                self.screen_locked(),
                self.idle_ms(),
            );
            DesktopSnapshot {
                platform: "macos".to_string(),
                zed_running,
                focused_app,
                screen_locked,
                idle_ms,
            }
        })
    }
}

pub struct MacosKeyInjector;

impl Default for MacosKeyInjector {
    fn default() -> Self {
        Self::new()
    }
}

impl MacosKeyInjector {
    pub fn new() -> Self {
        Self
    }
}

impl KeyInjector for MacosKeyInjector {
    fn capability(&self) -> BoxFuture<'_, InjectorCapability> {
        Box::pin(async {
            if resolve_cli_binary("osascript").is_none() {
                return InjectorCapability {
                    can_inject: false,
                    mechanism: "none".to_string(),
                    detail: Some("osascript not found".to_string()),
                };
            }
            let res = tokio::time::timeout(
                Duration::from_secs(4),
                Command::new("osascript")
                    .args([
                        "-e",
                        "tell application \"System Events\" to get UI elements enabled",
                    ])
                    .stdin(Stdio::null())
                    .output(),
            )
            .await;
            match res {
                Ok(Ok(out)) if out.status.success() => {
                    let text = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
                    if text == "true" {
                        InjectorCapability {
                            can_inject: true,
                            mechanism: "osascript".to_string(),
                            detail: None,
                        }
                    } else {
                        InjectorCapability {
                            can_inject: false,
                            mechanism: "osascript".to_string(),
                            detail: Some(
                                "macOS Accessibility UI scripting is disabled; enable Accessibility permission in System Settings > Privacy & Security > Accessibility"
                                    .to_string(),
                            ),
                        }
                    }
                }
                _ => InjectorCapability {
                    can_inject: false,
                    mechanism: "osascript".to_string(),
                    detail: Some(
                        "failed to query System Events Accessibility permission via osascript"
                            .to_string(),
                    ),
                },
            }
        })
    }

    fn send_new_terminal_chord(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async {
            let out = tokio::time::timeout(
                Duration::from_secs(3),
                Command::new("osascript")
                    .args([
                        "-e",
                        "tell application \"System Events\" to keystroke \"t\" using {control down, option down, shift down}",
                    ])
                    .stdin(Stdio::null())
                    .output(),
            )
            .await
            .map_err(|_| BrokerError::Process("osascript keystroke timed out".to_string()))?
            .map_err(BrokerError::Io)?;
            if out.status.success() {
                Ok(())
            } else {
                Err(BrokerError::Process(format!(
                    "osascript keystroke failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )))
            }
        })
    }
}

pub async fn activate_zed_window_macos() -> bool {
    if resolve_cli_binary("osascript").is_none() {
        return false;
    }
    tokio::time::timeout(
        Duration::from_secs(3),
        Command::new("osascript")
            .args(["-e", "tell application \"Zed\" to activate"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await
    .ok()
    .and_then(|r| r.ok())
    .is_some_and(|s| s.success())
}
