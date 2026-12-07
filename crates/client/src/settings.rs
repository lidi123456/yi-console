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

pub const DEFAULT_SESSION_CACHE_MAX_MB: u32 = 100;
pub const MAX_SESSION_CACHE_MB: u32 = 4096;

/// Local disk cache preferences for remote structured chat sessions
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SessionCachePrefs {
    /// Maximum total disk usage in MiB (`0` disables local caching; default 100 MiB)
    #[serde(default = "default_session_cache_max_mb")]
    pub max_mb: u32,
}

fn default_session_cache_max_mb() -> u32 {
    DEFAULT_SESSION_CACHE_MAX_MB
}

impl Default for SessionCachePrefs {
    fn default() -> Self {
        SessionCachePrefs {
            max_mb: DEFAULT_SESSION_CACHE_MAX_MB,
        }
    }
}

impl SessionCachePrefs {
    pub fn max_bytes(&self) -> u64 {
        (self.max_mb as u64) * 1024 * 1024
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
    #[serde(default)]
    pub session_cache: SessionCachePrefs,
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
        if self.session_cache.max_mb > MAX_SESSION_CACHE_MB {
            return Err(AppError::coded(
                error_codes::INVALID_PARAMS,
                "sessionCache.invalidLimit",
                format!("Session cache limit must be between 0 and {MAX_SESSION_CACHE_MB} MiB"),
            )
            .param("maxMb", MAX_SESSION_CACHE_MB)
            .into());
        }
        proxy::set_mode(m);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_validates_session_cache_limit_before_mutating_proxy_mode() {
        let baseline = ClientSettings {
            proxy: ProxySettings {
                mode: "off".into(),
                url: String::new(),
            },
            ..Default::default()
        };
        baseline.apply().unwrap();
        let before = proxy::describe();

        let invalid = ClientSettings {
            proxy: ProxySettings {
                mode: "manual".into(),
                url: "http://127.0.0.1:7897".into(),
            },
            session_cache: SessionCachePrefs {
                max_mb: MAX_SESSION_CACHE_MB + 1,
            },
            ..Default::default()
        };
        assert!(invalid.apply().is_err());
        assert_eq!(proxy::describe(), before);
    }
}
