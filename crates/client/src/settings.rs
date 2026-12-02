//! The client's own settings (not yi-agentd's), stored in `client-settings.json` in the data directory.

use anyhow::Result;
use yi_link::proxy::{self, Mode};
use yi_proto::{error_codes, AppError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProxySettings {
    /// auto (default: environment variables → system proxy) / off / manual
    #[serde(default = "auto")]
    pub mode: String,
    /// Proxy address for manual, e.g. http://127.0.0.1:7897
    #[serde(default)]
    pub url: String,
}

fn auto() -> String {
    "auto".into()
}

/// System notifications (this device's preference; unrelated to yi-agentd's ntfy push)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct NotifyPrefs {
    /// Master switch
    #[serde(default = "yes")]
    pub enabled: bool,
    /// AI reply finished
    #[serde(default = "yes")]
    pub on_turn_end: bool,
    /// Awaiting approval
    #[serde(default = "yes")]
    pub on_permission: bool,
    /// away: notify only when the window isn't in front or another session is being viewed; always: always notify
    #[serde(default = "away")]
    pub when: String,
    /// Show message / approval details in system notifications (hide on lock screen when false)
    #[serde(default = "yes")]
    pub show_preview: bool,
}

fn yes() -> bool {
    true
}

fn away() -> String {
    "away".into()
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        NotifyPrefs {
            enabled: true,
            on_turn_end: true,
            on_permission: true,
            when: away(),
            show_preview: true,
        }
    }
}

/// Mobile background operation preferences
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundPrefs {
    /// Keep a lightweight background service alive on Android
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Pressing back on root view moves app to background instead of exiting
    #[serde(default = "yes")]
    pub back_to_background: bool,
    /// Hide the app card from Android recent tasks list
    #[serde(default)]
    pub exclude_from_recents: bool,
}

impl Default for BackgroundPrefs {
    fn default() -> Self {
        BackgroundPrefs {
            enabled: true,
            back_to_background: true,
            exclude_from_recents: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientSettings {
    #[serde(default)]
    pub proxy: ProxySettings,
    #[serde(default)]
    pub notify: NotifyPrefs,
    #[serde(default)]
    pub background: BackgroundPrefs,
}

fn file(dir: &Path) -> PathBuf {
    dir.join("client-settings.json")
}

impl ClientSettings {
    pub fn load(dir: &Path) -> Self {
        std::fs::read(file(dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        std::fs::write(file(dir), serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }

    /// Validate and apply the settings in this process
    pub fn apply(&self) -> Result<()> {
        let m = match self.proxy.mode.as_str() {
            "" | "auto" => Mode::Auto,
            "off" => Mode::Off,
            "manual" => {
                if proxy::parse_proxy(&self.proxy.url).is_none() {
                    return Err(AppError::coded(
                        error_codes::INVALID_PARAMS,
                        "proxy.invalidFormat",
                        "Invalid proxy address format; expected http://host:port (SOCKS is not supported)",
                    )
                    .into());
                }
                Mode::Manual(self.proxy.url.trim().to_string())
            }
            m => {
                return Err(AppError::coded(
                    error_codes::INVALID_PARAMS,
                    "proxy.unknownMode",
                    format!("Unknown proxy mode: {m}"),
                )
                .param("mode", m)
                .into());
            }
        };
        proxy::set_mode(m);
        Ok(())
    }
}
