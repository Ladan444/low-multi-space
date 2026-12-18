//! Persistent application configuration (`config.toml`).
//!
//! This module is pure serde data: it performs no I/O and knows nothing about
//! where the file lives. Loading, migrating and saving are `lms-app` concerns.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Schema version written by this build.
pub const CONFIG_VERSION: u32 = 1;

/// Root of the on-disk configuration file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub onboarding_completed: bool,
    pub profile: Profile,
    pub ui: UiConfig,
    pub vault: VaultConfig,
    pub ai: AiConfig,
    pub sync: SyncConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            onboarding_completed: false,
            profile: Profile::default(),
            ui: UiConfig::default(),
            vault: VaultConfig::default(),
            ai: AiConfig::default(),
            sync: SyncConfig::default(),
        }
    }
}

/// Identity advertised to peers on the local network (stage 6.7+).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_bio: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VaultConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
}

/// AI provider settings. The key itself lives in the OS/keyring store and is
/// referenced by name only (stage 6.3); it is never written to `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AiConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_ref: Option<String>,
}

/// LAN/VPN discovery and pairing defaults (stage 6.4+).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SyncConfig {
    pub discoverable: bool,
    pub udp_port: u16,
    pub tcp_port: u16,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            discoverable: false,
            udp_port: 44555,
            tcp_port: 44556,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_the_spec() {
        let config = AppConfig::default();
        assert_eq!(config.version, CONFIG_VERSION);
        assert!(!config.onboarding_completed);
        assert_eq!(config.sync.udp_port, 44555);
        assert_eq!(config.sync.tcp_port, 44556);
        assert!(!config.sync.discoverable);
        assert!(config.profile.node_id.is_none());
        assert!(config.ui.theme.is_none());
        assert!(config.vault.root.is_none());
        assert!(config.ai.api_key_ref.is_none());
    }

    #[test]
    fn missing_fields_fall_back_to_the_spec_defaults() {
        let config: AppConfig = toml::from_str("onboarding_completed = true").expect("parse");
        assert!(config.onboarding_completed);
        assert_eq!(config.version, CONFIG_VERSION);
        assert_eq!(config.sync.udp_port, 44555);
        assert_eq!(config.sync.tcp_port, 44556);

        let config: AppConfig = toml::from_str("[sync]\nudp_port = 50000").expect("partial sync");
        assert_eq!(config.sync.udp_port, 50000);
        assert_eq!(config.sync.tcp_port, 44556);
    }

    #[test]
    fn unknown_keys_are_ignored_and_api_key_is_not_part_of_the_schema() {
        let config: AppConfig =
            toml::from_str("unknown = 1\n[ai]\napi_key = \"secret\"").expect("parse");
        assert!(config.ai.api_key_ref.is_none());
        let text = toml::to_string_pretty(&config).expect("serialize");
        assert!(!text.contains("api_key"));
    }

    #[test]
    fn profile_round_trips_a_uuid() {
        let mut config = AppConfig::default();
        config.profile.node_id = Some(Uuid::nil());
        config.profile.node_name = Some("night-desk".to_owned());
        let text = toml::to_string_pretty(&config).expect("serialize");
        let parsed: AppConfig = toml::from_str(&text).expect("parse");
        assert_eq!(parsed, config);
    }
}
