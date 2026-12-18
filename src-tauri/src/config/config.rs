//! Persistent application settings.
//!
//! Everything here is non-sensitive and stored as readable JSON, which keeps the file easy to
//! inspect and to attach to a bug report. Secrets live in the OS keyring instead — see
//! [`crate::credentials`].

use crate::credentials::{self, CredentialError, Secret};
use crate::language::{self, Language};
use common::rgb_update::RGBConfig;

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{self, AtomicBool};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{Duration, sleep};
use tracing::{debug, info, warn};

const CONFIG_SAVE_INTERVAL: Duration = Duration::from_secs(60);
const CONFIG_DIR: &str = "Mechardo";
const CONFIG_FILE: &str = "config.json";
const LOG_DIR: &str = "logs";

#[derive(Error, Debug)]
pub enum ConfigError {
    #[error("could not locate the user's configuration directory")]
    NoConfigDir,

    #[error("configuration I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("configuration is not valid JSON: {0}")]
    Serde(#[from] serde_json::Error),

    #[error(transparent)]
    Credential(#[from] CredentialError),
}

/// Settings persisted to disk. Nothing in here is sensitive.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    /// Client id of the Discord application registered by the user.
    ///
    /// Not a secret: Discord displays it in the authorisation modal. The matching client secret
    /// is in the keyring.
    pub discord_client_id: Option<String>,

    /// Serial port used last, tried first on the next launch to skip rescanning.
    pub last_used_port: Option<String>,

    pub rgb_config: RGBConfig,

    /// UI language tag, e.g. `"es"` or `"en"`. `None` means follow the system.
    pub language: Option<String>,

    pub start_with_windows: bool,
    pub start_minimized: bool,

    /// Version whose release notes the user last saw, so the first start after an update can show
    /// what changed. `None` in a config written before the app recorded it.
    pub release_notes_seen: Option<String>,

    /// Desktop notifications when the device or Discord drops while the window is not shown.
    pub desktop_notifications: bool,

    /// Discord audio devices that Shift + mute and Shift + deafen switch between.
    pub voice_device_cycle: VoiceDeviceCycle,
}

/// A Discord audio device the user chose to switch to.
///
/// The name is stored beside the id so the settings can still show a choice whose device is
/// unplugged, when Discord no longer lists it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ChosenDevice {
    pub id: String,
    pub name: String,
}

/// The devices each shortcut switches between, in the order it goes through them. Empty, the
/// default, means every device Discord offers; Settings never stores an explicit empty choice.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
#[serde(default)]
pub struct VoiceDeviceCycle {
    pub input: Vec<ChosenDevice>,
    pub output: Vec<ChosenDevice>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            discord_client_id: None,
            last_used_port: None,
            rgb_config: RGBConfig::default(),
            language: None,
            start_with_windows: false,
            start_minimized: false,
            release_notes_seen: None,
            // On unless turned off: they only speak up when something stopped working.
            desktop_notifications: true,
            voice_device_cycle: VoiceDeviceCycle::default(),
        }
    }
}

/// Release notes the user has not seen: every version after `since`, up to the running one.
/// `since` is `None` when the previous version did not record which notes were seen.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct UnseenReleaseNotes {
    pub since: Option<String>,
}

pub struct Config {
    inner: Arc<Mutex<Settings>>,
    dirty: Arc<AtomicBool>,
    join_handle: Option<JoinHandle<()>>,
    /// Whether a config file was there at start. Without one this is a new install, which has
    /// nothing to catch up on.
    found_on_disk: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

impl Config {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(Settings::default())),
            dirty: Arc::new(AtomicBool::new(false)),
            join_handle: None,
            found_on_disk: false,
        }
    }

    /// Loads settings from disk.
    ///
    /// A missing, unreadable or malformed file is not fatal: the app starts anyway and the reason
    /// is logged. A file this version cannot read whole, typically one written by a newer version
    /// with a value this one does not know (an RGB mode added later), is backed up to
    /// `config.json.bak` and read value by value: only what does not fit falls back to its
    /// default. Before, one such value reset every setting, the Discord client id included, and
    /// the next save wrote the defaults over the file.
    pub async fn load(&mut self) {
        let path = match config_file_path() {
            Ok(path) => path,
            Err(err) => {
                warn!("Could not determine the config path, using defaults: {err}");
                return;
            }
        };

        if !path.exists() {
            info!("No configuration file yet, starting with defaults");
            return;
        }
        self.found_on_disk = true;

        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) => {
                warn!(
                    "Could not read {}, continuing with defaults: {err}",
                    path.display()
                );
                return;
            }
        };

        let err = match serde_json::from_str::<Settings>(&raw) {
            Ok(settings) => {
                *self.inner.lock().await = settings;
                debug!("Configuration loaded from {}", path.display());
                return;
            }
            Err(err) => err,
        };

        // The next save replaces the file, so keep what the user had before anything is lost.
        let backup = path.with_extension("json.bak");
        match std::fs::copy(&path, &backup) {
            Ok(_) => info!("Backed up the configuration to {}", backup.display()),
            Err(backup_err) => warn!(
                "Could not back up the configuration to {}: {backup_err}",
                backup.display()
            ),
        }

        match salvage_settings(&raw) {
            Some((settings, dropped)) => {
                warn!(
                    "Could not read every setting in {} ({err}); kept the rest, using defaults for: {}",
                    path.display(),
                    dropped.join(", ")
                );
                *self.inner.lock().await = settings;
            }
            None => warn!(
                "Could not read {}, continuing with defaults: {err}",
                path.display()
            ),
        }
    }

    /// Starts the background task that flushes pending changes periodically.
    pub async fn start(&mut self) {
        debug!("Starting config save task");
        let inner = self.inner.clone();
        let dirty = self.dirty.clone();

        self.join_handle = Some(tokio::spawn(async move {
            loop {
                sleep(CONFIG_SAVE_INTERVAL).await;
                if dirty.swap(false, atomic::Ordering::Relaxed) {
                    let settings = inner.lock().await.clone();
                    if let Err(err) = save_settings(&settings) {
                        warn!("Could not save configuration: {err}");
                        dirty.store(true, atomic::Ordering::Relaxed);
                    }
                }
            }
        }));
    }

    /// Writes the current settings to disk immediately.
    pub async fn save(&self) -> Result<(), ConfigError> {
        let settings = self.inner.lock().await.clone();
        save_settings(&settings)?;
        self.dirty.store(false, atomic::Ordering::Relaxed);
        Ok(())
    }

    pub async fn discord_client_id(&self) -> Option<String> {
        self.inner.lock().await.discord_client_id.clone()
    }

    pub async fn last_used_port(&self) -> Option<String> {
        self.inner.lock().await.last_used_port.clone()
    }

    /// Language the UI should use, resolved against the system when none is stored.
    pub async fn language(&self) -> Language {
        language::resolve(self.inner.lock().await.language.as_deref())
    }

    pub async fn rgb_config(&self) -> RGBConfig {
        self.inner.lock().await.rgb_config.clone()
    }

    pub async fn settings(&self) -> Settings {
        self.inner.lock().await.clone()
    }

    /// Stores the Discord application credentials the user pasted into the UI.
    ///
    /// The id goes to the config file and the secret to the keyring. Any previously stored OAuth
    /// tokens are dropped, because they were issued by whatever application was configured before
    /// and are meaningless for the new one.
    pub async fn set_discord_credentials(
        &mut self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<(), ConfigError> {
        credentials::write(Secret::ClientSecret, client_secret)?;
        credentials::clear_tokens()?;

        self.inner.lock().await.discord_client_id = Some(client_id.to_owned());
        self.save().await
    }

    /// Forgets the Discord application entirely: id, secret and tokens.
    pub async fn clear_discord_credentials(&mut self) -> Result<(), ConfigError> {
        credentials::clear_all()?;
        self.inner.lock().await.discord_client_id = None;
        self.save().await
    }

    /// True when both halves of the Discord application registration are present.
    ///
    /// Either half alone is useless, so the workers stay idle until both exist.
    pub async fn has_discord_credentials(&self) -> bool {
        if self.inner.lock().await.discord_client_id.is_none() {
            return false;
        }
        matches!(credentials::read(Secret::ClientSecret), Ok(Some(_)))
    }

    pub async fn update_tokens(
        &mut self,
        access_token: Option<String>,
        refresh_token: Option<String>,
    ) -> Result<(), ConfigError> {
        store_optional_secret(Secret::AccessToken, access_token)?;
        store_optional_secret(Secret::RefreshToken, refresh_token)?;
        Ok(())
    }

    pub async fn update_last_used_port(&mut self, last_used_port: Option<String>) {
        let mut settings = self.inner.lock().await;
        if settings.last_used_port != last_used_port {
            settings.last_used_port = last_used_port;
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }

    pub async fn update_rgb(&mut self, rgb_update: &RGBConfig) {
        let mut settings = self.inner.lock().await;
        if settings.rgb_config != *rgb_update {
            settings.rgb_config = rgb_update.clone();
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }

    pub async fn update_startup_preferences(
        &mut self,
        start_with_windows: bool,
        start_minimized: bool,
    ) {
        let mut settings = self.inner.lock().await;
        if settings.start_with_windows != start_with_windows
            || settings.start_minimized != start_minimized
        {
            settings.start_with_windows = start_with_windows;
            settings.start_minimized = start_minimized;
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }

    pub async fn desktop_notifications(&self) -> bool {
        self.inner.lock().await.desktop_notifications
    }

    pub async fn update_desktop_notifications(&mut self, enabled: bool) {
        let mut settings = self.inner.lock().await;
        if settings.desktop_notifications != enabled {
            settings.desktop_notifications = enabled;
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }

    pub async fn voice_device_cycle(&self) -> VoiceDeviceCycle {
        self.inner.lock().await.voice_device_cycle.clone()
    }

    pub async fn update_voice_device_cycle(&mut self, cycle: VoiceDeviceCycle) {
        let mut settings = self.inner.lock().await;
        if settings.voice_device_cycle != cycle {
            settings.voice_device_cycle = cycle;
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }

    pub async fn update_language(&mut self, language: Option<String>) {
        let mut settings = self.inner.lock().await;
        if settings.language != language {
            settings.language = language;
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }
}

impl Config {
    /// The release notes to show at start, if the user has not seen the running version's.
    ///
    /// A new install records the running version as seen: its notes describe changes from a
    /// version the user never had.
    pub async fn unseen_release_notes(&mut self, running: &str) -> Option<UnseenReleaseNotes> {
        let mut settings = self.inner.lock().await;
        let unseen = unseen_release_notes(
            settings.release_notes_seen.as_deref(),
            running,
            self.found_on_disk,
        );
        if unseen.is_none() && settings.release_notes_seen.as_deref() != Some(running) {
            settings.release_notes_seen = Some(running.to_owned());
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
        unseen
    }

    /// Records that the user has seen the release notes up to `running`.
    pub async fn mark_release_notes_seen(&mut self, running: &str) {
        let mut settings = self.inner.lock().await;
        if settings.release_notes_seen.as_deref() != Some(running) {
            settings.release_notes_seen = Some(running.to_owned());
            self.dirty.store(true, atomic::Ordering::Relaxed);
        }
    }
}

fn unseen_release_notes(
    seen: Option<&str>,
    running: &str,
    found_on_disk: bool,
) -> Option<UnseenReleaseNotes> {
    match seen {
        Some(seen) if seen == running => None,
        Some(seen) => Some(UnseenReleaseNotes {
            since: Some(seen.to_owned()),
        }),
        // A config from before the app recorded this: an update, from an unknown version.
        None if found_on_disk => Some(UnseenReleaseNotes { since: None }),
        None => None,
    }
}

impl Drop for Config {
    fn drop(&mut self) {
        if let Some(handle) = self.join_handle.take() {
            handle.abort();
        }
    }
}

fn store_optional_secret(secret: Secret, value: Option<String>) -> Result<(), CredentialError> {
    match value {
        Some(value) => credentials::write(secret, &value),
        None => credentials::clear(secret),
    }
}

/// `%APPDATA%\Mechardo\logs`, beside the configuration file.
pub fn log_dir() -> Result<PathBuf, ConfigError> {
    let base_dirs = BaseDirs::new().ok_or(ConfigError::NoConfigDir)?;
    Ok(base_dirs.config_dir().join(CONFIG_DIR).join(LOG_DIR))
}

fn config_file_path() -> Result<PathBuf, ConfigError> {
    let base_dirs = BaseDirs::new().ok_or(ConfigError::NoConfigDir)?;
    Ok(base_dirs.config_dir().join(CONFIG_DIR).join(CONFIG_FILE))
}

/// Reads as much of a configuration as fits [`Settings`], for a file that does not parse whole.
///
/// Starts from the defaults and copies the stored values in one at a time, keeping each only if
/// the settings still parse with it. An object whose value as a whole does not fit, such as
/// `rgb_config` holding a mode this version does not know, is gone through field by field, so its
/// brightness and speed survive. Returns the settings and the JSON pointers of the values left at
/// their default, or `None` when the file is not a JSON object at all.
fn salvage_settings(raw: &str) -> Option<(Settings, Vec<String>)> {
    let stored: Value = serde_json::from_str(raw).ok()?;
    if !stored.is_object() {
        return None;
    }
    let mut merged = serde_json::to_value(Settings::default()).ok()?;
    let mut dropped = Vec::new();
    merge_fitting(&mut merged, "", &stored, &mut dropped);
    let settings = serde_json::from_value(merged).ok()?;
    Some((settings, dropped))
}

/// Copies the fields of `stored` into the object at `pointer` in `merged`, each one only if
/// `merged` still parses as [`Settings`] with it. See [`salvage_settings`].
fn merge_fitting(merged: &mut Value, pointer: &str, stored: &Value, dropped: &mut Vec<String>) {
    let Value::Object(fields) = stored else {
        return;
    };
    for (key, value) in fields {
        let field_pointer = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
        let Some(parent) = merged.pointer_mut(pointer).and_then(Value::as_object_mut) else {
            return;
        };
        let previous = parent.insert(key.clone(), value.clone());

        if serde_json::from_value::<Settings>(merged.clone()).is_ok() {
            continue;
        }

        // Put the default back before trying anything else.
        if let Some(parent) = merged.pointer_mut(pointer).and_then(Value::as_object_mut) {
            match previous.clone() {
                Some(previous) => parent.insert(key.clone(), previous),
                None => parent.remove(key),
            };
        }
        match previous {
            Some(Value::Object(_)) if value.is_object() => {
                merge_fitting(merged, &field_pointer, value, dropped);
            }
            _ => dropped.push(field_pointer),
        }
    }
}

fn save_settings(settings: &Settings) -> Result<(), ConfigError> {
    let path = config_file_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(settings)?)?;
    debug!("Configuration saved to {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::rgb_update::{LedRgb, RGBMode};

    #[test]
    fn defaults_have_no_discord_application_configured() {
        let settings = Settings::default();
        assert!(settings.discord_client_id.is_none());
        assert!(!settings.start_with_windows);
        assert!(!settings.start_minimized);
        assert!(settings.desktop_notifications);
    }

    #[test]
    fn settings_survive_a_serialisation_round_trip() {
        let settings = Settings {
            discord_client_id: Some("123456789".to_owned()),
            last_used_port: Some("COM3".to_owned()),
            language: Some("es".to_owned()),
            start_with_windows: true,
            voice_device_cycle: VoiceDeviceCycle {
                input: vec![ChosenDevice {
                    id: "{0.0.1.00000000}.{mic}".to_owned(),
                    name: "Desk mic".to_owned(),
                }],
                output: Vec::new(),
            },
            ..Settings::default()
        };

        let json = serde_json::to_string(&settings).expect("serialises");
        let parsed: Settings = serde_json::from_str(&json).expect("deserialises");

        assert_eq!(settings, parsed);
    }

    #[test]
    fn unknown_and_missing_fields_fall_back_to_defaults() {
        // Guards forward and backward compatibility: a config written by another version must not
        // stop the app from starting.
        let parsed: Settings = serde_json::from_str(r#"{"language":"en","from_the_future":42}"#)
            .expect("tolerates unknown and missing fields");

        assert_eq!(parsed.language.as_deref(), Some("en"));
        assert_eq!(parsed.rgb_config, RGBConfig::default());
        assert!(parsed.discord_client_id.is_none());
        // A config from before notifications existed gets them on.
        assert!(parsed.desktop_notifications);
        assert_eq!(parsed.voice_device_cycle, VoiceDeviceCycle::default());
    }

    #[test]
    fn a_value_from_a_newer_version_only_resets_itself() {
        // What 0.6.1 found after the OpenRGB build had run: a mode it does not know. Before, the
        // whole file fell back to defaults and the Discord client id was lost.
        let raw = r#"{
            "discord_client_id": "713524519830028368",
            "last_used_port": "COM4",
            "rgb_config": { "brightness": 40, "speed": 200, "rgb_mode": "FromTheFuture" },
            "language": "es",
            "start_with_windows": true
        }"#;
        assert!(serde_json::from_str::<Settings>(raw).is_err());

        let (settings, dropped) = salvage_settings(raw).expect("salvages the rest");

        assert_eq!(
            settings.discord_client_id.as_deref(),
            Some("713524519830028368")
        );
        assert_eq!(settings.last_used_port.as_deref(), Some("COM4"));
        assert_eq!(settings.language.as_deref(), Some("es"));
        assert!(settings.start_with_windows);
        assert_eq!(settings.rgb_config.brightness, 40);
        assert_eq!(settings.rgb_config.speed, 200);
        assert_eq!(settings.rgb_config.rgb_mode, RGBMode::Rainbow);
        assert_eq!(dropped, ["/rgb_config/rgb_mode"]);
    }

    #[test]
    fn a_mode_with_colours_is_kept_whole_and_wrong_types_are_dropped() {
        let raw = r#"{
            "discord_client_id": "1",
            "start_minimized": "yes",
            "rgb_config": {
                "brightness": 255, "speed": 128,
                "rgb_mode": { "Fixed": {
                    "led1": { "red": 1, "green": 2, "blue": 3 },
                    "led2": { "red": 4, "green": 5, "blue": 6 }
                } }
            },
            "voice_device_cycle": { "input": 7, "output": [] }
        }"#;

        let (settings, dropped) = salvage_settings(raw).expect("salvages the rest");

        assert_eq!(settings.discord_client_id.as_deref(), Some("1"));
        assert!(!settings.start_minimized);
        assert_eq!(
            settings.rgb_config.rgb_mode,
            RGBMode::Fixed {
                led1: LedRgb {
                    red: 1,
                    green: 2,
                    blue: 3
                },
                led2: LedRgb {
                    red: 4,
                    green: 5,
                    blue: 6
                },
            }
        );
        assert_eq!(dropped, ["/start_minimized", "/voice_device_cycle/input"]);
    }

    #[test]
    fn a_file_that_is_not_a_json_object_is_not_salvaged() {
        assert!(salvage_settings("{ not json").is_none());
        assert!(salvage_settings("[1, 2]").is_none());
        assert!(salvage_settings("null").is_none());
    }

    #[test]
    fn release_notes_are_unseen_after_an_update_only() {
        let since = |version: &str| {
            Some(UnseenReleaseNotes {
                since: Some(version.to_owned()),
            })
        };
        assert_eq!(unseen_release_notes(Some("0.5.0"), "0.5.0", true), None);
        assert_eq!(
            unseen_release_notes(Some("0.4.1"), "0.5.0", true),
            since("0.4.1")
        );
        // Updated from a version that did not record the notes it showed.
        assert_eq!(
            unseen_release_notes(None, "0.5.0", true),
            Some(UnseenReleaseNotes { since: None })
        );
        // A new install.
        assert_eq!(unseen_release_notes(None, "0.5.0", false), None);
    }

    #[test]
    fn no_secret_is_serialised_into_the_config_file() {
        // The client secret and OAuth tokens belong in the keyring. If a field for them ever
        // appears here, this test should fail and force the decision to be revisited.
        let json = serde_json::to_string(&Settings::default()).expect("serialises");
        assert!(!json.contains("secret"));
        assert!(!json.contains("token"));
    }
}
