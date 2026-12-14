use crate::controller::Controller;
use crate::coordinator::{RgbChangedHandle, UiRefreshHandle};
use crate::tray::{TRAY_ID, tray_menu};
use common::rgb_update::{LedRgb, RGBConfig, RGBMode};
use config::config::{ChosenDevice, UnseenReleaseNotes, log_dir};
use config::language::Language;
use discord::voice_devices::{AudioDevice, DeviceKind};
use openrgb::setup::{SetupError, SetupOutcome};

use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauri::{AppHandle, State};
use tokio::sync::Mutex;
use tracing::{debug, warn};

/// What the Discord tab needs to render itself.
///
/// The client secret is deliberately absent: once stored it is never handed back to the
/// frontend, only replaced.
#[derive(Serialize)]
pub struct DiscordCredentialsStatus {
    pub client_id: Option<String>,
    pub has_client_secret: bool,
    pub connected: bool,
    pub redirect_uri: &'static str,
}

#[tauri::command]
pub async fn ds_set_voice_settings_command(
    mute: bool,
    deaf: bool,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    debug!("ds_set_voice_settings_command");
    // Deafening implies muting: Discord will not accept a deafened-but-unmuted state.
    controller
        .lock()
        .await
        .ds_set_voice_settings(mute || deaf, deaf)
        .await
        .map_err(|err| err.to_string())
}

/// Reports whether a Discord application is configured, so the UI can decide whether to open on
/// the Discord tab and what to show there.
#[tauri::command]
pub async fn discord_credentials_status(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<DiscordCredentialsStatus, String> {
    let controller = controller.lock().await;

    let client_id = controller.config.discord_client_id().await;
    let has_client_secret = controller.has_discord_credentials().await;
    let connected = controller.discord_worker.is_connected();

    Ok(DiscordCredentialsStatus {
        client_id,
        has_client_secret,
        connected,
        redirect_uri: config::credentials::DISCORD_REDIRECT_URI,
    })
}

/// Stores the Discord application credentials entered by the user and reconnects.
#[tauri::command]
pub async fn discord_set_credentials(
    client_id: String,
    client_secret: String,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    let client_id = client_id.trim();
    let client_secret = client_secret.trim();

    if client_id.is_empty() || client_secret.is_empty() {
        return Err("Both the Client ID and the Client Secret are required".to_owned());
    }
    if !client_id.chars().all(|c| c.is_ascii_digit()) {
        return Err("The Client ID should be numeric — copy it from OAuth2 → Client ID".to_owned());
    }

    controller
        .lock()
        .await
        .set_discord_credentials(client_id, client_secret)
        .await
        .map_err(|err| err.to_string())
}

/// Forgets the configured Discord application.
#[tauri::command]
pub async fn discord_clear_credentials(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    controller
        .lock()
        .await
        .clear_discord_credentials()
        .await
        .map_err(|err| err.to_string())
}

/// Why a development build leaves start with Windows alone. The plugin registers the running
/// executable, so the entry would point at `target\debug` and open a console window at every login;
/// and the entry has the same name as the installed copy's, so turning it off would unregister
/// that one.
pub const AUTOSTART_IN_DEBUG: &str =
    "Start with Windows cannot be changed from a development build";

/// How the application behaves when the machine starts.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StartupPreferences {
    pub start_with_windows: bool,
    /// When started by Windows at login, start into the tray without building a window. The
    /// webview, and the memory and CPU that come with it, are only paid for once the user opens
    /// it. Opening the app by hand always shows the window.
    pub start_minimized: bool,
}

#[tauri::command]
pub async fn startup_preferences(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<StartupPreferences, String> {
    let settings = controller.lock().await.config.settings().await;

    Ok(StartupPreferences {
        start_with_windows: settings.start_with_windows,
        start_minimized: settings.start_minimized,
    })
}

/// Stores the startup preferences and applies the launch-at-login one immediately.
///
/// Registering with the OS can fail on its own — a locked registry, a policy — so it is applied
/// first and the preference is only stored once it took, keeping the checkbox honest about what
/// will actually happen.
///
/// A development build refuses to change it: see [`AUTOSTART_IN_DEBUG`].
#[tauri::command]
pub async fn set_startup_preferences(
    preferences: StartupPreferences,
    app: AppHandle,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;

    if cfg!(debug_assertions) {
        let stored = controller
            .lock()
            .await
            .config
            .settings()
            .await
            .start_with_windows;
        if preferences.start_with_windows != stored {
            warn!("{AUTOSTART_IN_DEBUG}");
            return Err(AUTOSTART_IN_DEBUG.to_owned());
        }
    } else {
        let manager = app.autolaunch();
        let applied = if preferences.start_with_windows {
            manager.enable()
        } else {
            manager.disable()
        };
        applied.map_err(|err| {
            warn!("Could not change the start with Windows setting: {err}");
            "Could not register the application to start with Windows".to_owned()
        })?;
    }

    controller
        .lock()
        .await
        .config
        .update_startup_preferences(preferences.start_with_windows, preferences.start_minimized)
        .await;

    debug!("Startup preferences updated: {preferences:?}");
    Ok(())
}

/// Whether desktop notifications are on.
#[tauri::command]
pub async fn desktop_notifications(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<bool, String> {
    Ok(controller.lock().await.config.desktop_notifications().await)
}

/// Turns desktop notifications on or off.
#[tauri::command]
pub async fn set_desktop_notifications(
    enabled: bool,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    controller
        .lock()
        .await
        .config
        .update_desktop_notifications(enabled)
        .await;
    debug!("Desktop notifications: {enabled}");
    Ok(())
}

/// One side of the audio devices section in Settings.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceChoices {
    /// What Discord offers now. Empty while it is not connected.
    pub available: Vec<AudioDevice>,
    /// What Shift + the key switches between, in order, unplugged or not. Empty means all of
    /// `available`.
    pub chosen: Vec<ChosenDevice>,
    /// Id of the system's default device, marked in the list.
    pub system_default: Option<String>,
}

/// What the audio devices section in Settings shows.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceDeviceChoices {
    /// False where the keyboard's Shift cannot be read (Wayland), so the shortcut cannot work.
    pub shift_detectable: bool,
    /// Whether Discord's device lists could be read.
    pub connected: bool,
    pub input: DeviceChoices,
    pub output: DeviceChoices,
}

#[tauri::command]
pub async fn voice_device_choices(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<VoiceDeviceChoices, String> {
    let controller = controller.lock().await;
    let cycle = controller.config.voice_device_cycle().await;

    let devices = if controller.discord_worker.is_connected() {
        controller
            .discord_worker
            .voice_devices()
            .await
            .inspect_err(|err| warn!("Could not read Discord's audio devices: {err}"))
            .ok()
    } else {
        None
    };
    let connected = devices.is_some();
    let devices = devices.unwrap_or_default();

    Ok(VoiceDeviceChoices {
        shift_detectable: common::keyboard::shift_detectable(),
        connected,
        input: DeviceChoices {
            available: devices.input.available,
            chosen: cycle.input,
            system_default: devices.input.system_default,
        },
        output: DeviceChoices {
            available: devices.output.available,
            chosen: cycle.output,
            system_default: devices.output.system_default,
        },
    })
}

/// Stores the devices Shift + mute (input) or Shift + deafen (output) switches between.
#[tauri::command]
pub async fn set_voice_device_choices(
    kind: DeviceKind,
    chosen: Vec<ChosenDevice>,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    let mut controller = controller.lock().await;
    let mut cycle = controller.config.voice_device_cycle().await;
    match kind {
        DeviceKind::Input => cycle.input = chosen,
        DeviceKind::Output => cycle.output = chosen,
    }
    controller.config.update_voice_device_cycle(cycle).await;
    debug!("Voice devices to switch between updated ({})", kind.key());
    Ok(())
}

/// Language the UI should render in, resolved by the backend.
///
/// The backend resolves it rather than the webview because it renders the tray menu, which exists
/// before any window does when the app starts minimised.
#[tauri::command]
pub async fn ui_language(controller: State<'_, Arc<Mutex<Controller>>>) -> Result<String, String> {
    Ok(controller
        .lock()
        .await
        .config
        .language()
        .await
        .tag()
        .to_owned())
}

/// Stores the chosen language and relabels the tray to match.
#[tauri::command]
pub async fn set_ui_language(
    language: String,
    app: AppHandle,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    let language =
        Language::from_tag(&language).ok_or_else(|| format!("Unsupported language: {language}"))?;

    controller
        .lock()
        .await
        .config
        .update_language(Some(language.tag().to_owned()))
        .await;

    // The tray was built at startup in the previous language; without this it would keep it until
    // the next launch.
    relabel_tray(&app, language)?;

    debug!("UI language set to {}", language.tag());
    Ok(())
}

/// Rebuilds the tray menu in the given language.
///
/// Tauri menus are immutable once built, so changing a label means building a new menu and
/// handing it to the existing tray icon.
fn relabel_tray(app: &AppHandle, language: Language) -> Result<(), String> {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        // Nothing to relabel, which is not worth failing the language change over.
        warn!("No tray icon with id {TRAY_ID}, leaving its labels alone");
        return Ok(());
    };

    let menu = tray_menu(app, language).map_err(|err| {
        warn!("Could not build the tray menu: {err}");
        "Could not update the tray menu".to_owned()
    })?;

    tray.set_menu(Some(menu)).map_err(|err| {
        warn!("Could not apply the tray menu: {err}");
        "Could not update the tray menu".to_owned()
    })
}

/// Version the application was built with.
///
/// Read from the Tauri package info so there is one source of truth. The About tab used to
/// carry a hardcoded "1.0" while Cargo.toml said 0.1.0 and tauri.conf.json said 0.1.1.
#[tauri::command]
pub fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Release notes to show at start, when this version's have not been seen yet (after an update).
///
/// Only the version range comes from here: the notes themselves are `CHANGELOG.md`, bundled
/// into the frontend at build time.
#[tauri::command]
pub async fn release_notes_unseen(
    app: AppHandle,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<Option<UnseenReleaseNotes>, String> {
    let running = app.package_info().version.to_string();
    Ok(controller
        .lock()
        .await
        .config
        .unseen_release_notes(&running)
        .await)
}

/// Records that the release notes were shown, once the user closes them. Not on showing them: a
/// window that starts minimised would mark them seen before anyone looked.
#[tauri::command]
pub async fn release_notes_seen(
    app: AppHandle,
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<(), String> {
    let running = app.package_info().version.to_string();
    controller
        .lock()
        .await
        .config
        .mark_release_notes_seen(&running)
        .await;
    Ok(())
}

/// Opens the folder with the log files in Explorer, for attaching them to a bug report.
#[tauri::command]
pub fn open_logs_folder() -> Result<(), String> {
    let dir = log_dir().map_err(|err| err.to_string())?;
    // Normally there already, unless the log file could not be opened at startup.
    std::fs::create_dir_all(&dir).map_err(|err| {
        warn!("Could not create {}: {err}", dir.display());
        "Could not open the logs folder".to_owned()
    })?;
    std::process::Command::new("explorer")
        .arg(&dir)
        .spawn()
        .map(drop)
        .map_err(|err| {
            warn!("Could not open {} in Explorer: {err}", dir.display());
            "Could not open the logs folder".to_owned()
        })
}

#[tauri::command]
pub async fn controller_start(ui_refresh: State<'_, UiRefreshHandle>) -> Result<(), String> {
    // The coordinator is already running by the time the frontend loads; the workers were started
    // before the window existed. All this does now is ask for the current state, which the
    // frontend needs because nothing was emitted while there was no window to receive it.
    debug!("Frontend ready, resending the current state");
    let _ = ui_refresh.send(());
    Ok(())
}

/// Lighting configuration as the frontend sends it.
///
/// The mode travels as a name rather than the index of a `<select>`. Coupling it to the option
/// order meant reordering the dropdown silently changed what the device did — and they had in
/// fact drifted apart: the UI's second option read "Respiración" while the backend mapped it to
/// `Fixed`, and the third read "Fijo" while mapping to `Breathing`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RgbRequest {
    pub mode: RgbModeName,
    pub brightness: u8,
    /// Only the animated modes read it, but the frontend sends it unconditionally so the field
    /// does not have to be optional on either side.
    pub speed: u8,
    pub led1: LedRgb,
    pub led2: LedRgb,
}

/// The stored lighting configuration, shaped like [`RgbRequest`] so the RGB tab can start from
/// what the device was last given instead of its own defaults.
///
/// The colours are `None` for Rainbow, which does not store any: the tab keeps its own then.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RgbSettings {
    pub mode: RgbModeName,
    pub brightness: u8,
    pub speed: u8,
    pub led1: Option<LedRgb>,
    pub led2: Option<LedRgb>,
}

impl From<RGBConfig> for RgbSettings {
    fn from(config: RGBConfig) -> Self {
        let (mode, colours) = match config.rgb_mode {
            RGBMode::Rainbow => (RgbModeName::Rainbow, None),
            RGBMode::Fixed { led1, led2 } => (RgbModeName::Fixed, Some((led1, led2))),
            RGBMode::Breathing { led1, led2 } => (RgbModeName::Breathing, Some((led1, led2))),
            RGBMode::OpenRgb => (RgbModeName::OpenRgb, None),
        };
        Self {
            mode,
            brightness: config.brightness,
            speed: config.speed,
            led1: colours.map(|(led1, _)| led1),
            led2: colours.map(|(_, led2)| led2),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum RgbModeName {
    Rainbow,
    Fixed,
    Breathing,
    /// OpenRGB picks the colours; the LEDs still light only for mute and deafen.
    #[serde(rename = "openrgb")]
    OpenRgb,
}

impl From<RgbRequest> for RGBConfig {
    fn from(request: RgbRequest) -> Self {
        let RgbRequest {
            mode,
            brightness,
            speed,
            led1,
            led2,
        } = request;

        RGBConfig {
            brightness,
            speed,
            rgb_mode: match mode {
                RgbModeName::Rainbow => RGBMode::Rainbow,
                RgbModeName::Fixed => RGBMode::Fixed { led1, led2 },
                RgbModeName::Breathing => RGBMode::Breathing { led1, led2 },
                RgbModeName::OpenRgb => RGBMode::OpenRgb,
            },
        }
    }
}

/// The lighting configuration saved in the config file.
#[tauri::command]
pub async fn rgb_config(
    controller: State<'_, Arc<Mutex<Controller>>>,
) -> Result<RgbSettings, String> {
    Ok(controller.lock().await.config.rgb_config().await.into())
}

/// Stores the lighting configuration and has the coordinator send it.
///
/// The coordinator sends it rather than this command, because in the OpenRGB mode the frame also
/// carries OpenRGB's latest colours, which only the coordinator has.
#[tauri::command]
pub async fn serial_set_rgb(
    request: RgbRequest,
    controller: State<'_, Arc<Mutex<Controller>>>,
    rgb_changed: State<'_, RgbChangedHandle>,
) -> Result<(), String> {
    let update = RGBConfig::from(request);
    controller.lock().await.config.update_rgb(&update).await;
    rgb_changed.notify();

    debug!("RGB update: {update:?}");
    Ok(())
}

/// What happened when the user asked to add the DS2000 to OpenRGB, as the RGB tab names it.
#[derive(Serialize, Debug, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "camelCase")]
pub enum OpenRgbSetupResult {
    /// Added or corrected: it appears the next time OpenRGB starts.
    Added,
    /// Nothing to do, it was already there.
    AlreadySet,
    /// OpenRGB has to be closed first.
    OpenRgbRunning,
    NotInstalled,
    /// Anything else; the log says what.
    Failed,
}

impl From<Result<SetupOutcome, SetupError>> for OpenRgbSetupResult {
    fn from(result: Result<SetupOutcome, SetupError>) -> Self {
        match result {
            Ok(SetupOutcome::Added | SetupOutcome::Updated) => Self::Added,
            Ok(SetupOutcome::AlreadySet) => Self::AlreadySet,
            Err(SetupError::OpenRgbRunning) => Self::OpenRgbRunning,
            Err(SetupError::NotInstalled) => Self::NotInstalled,
            Err(err) => {
                warn!("Could not add the DS2000 to OpenRGB: {err}");
                Self::Failed
            }
        }
    }
}

/// Adds the DS2000 to OpenRGB's settings as an E1.31 device.
#[tauri::command]
pub async fn openrgb_setup() -> Result<OpenRgbSetupResult, String> {
    let result = tokio::task::spawn_blocking(openrgb::setup::configure)
        .await
        .map_err(|err| format!("OpenRGB setup did not finish: {err}"))?;
    Ok(result.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn led(red: u8, green: u8, blue: u8) -> LedRgb {
        LedRgb { red, green, blue }
    }

    fn request(mode: &str) -> RgbRequest {
        serde_json::from_str(&format!(
            r#"{{"mode":"{mode}","brightness":128,"speed":64,
                 "led1":{{"red":1,"green":2,"blue":3}},
                 "led2":{{"red":4,"green":5,"blue":6}}}}"#
        ))
        .expect("deserialises")
    }

    #[test]
    fn each_mode_name_maps_to_its_own_variant() {
        // Guards the coupling that used to exist through the dropdown's option order.
        assert_eq!(
            RGBConfig::from(request("fixed")).rgb_mode,
            RGBMode::Fixed {
                led1: led(1, 2, 3),
                led2: led(4, 5, 6)
            }
        );
        assert_eq!(
            RGBConfig::from(request("breathing")).rgb_mode,
            RGBMode::Breathing {
                led1: led(1, 2, 3),
                led2: led(4, 5, 6)
            }
        );
        assert_eq!(
            RGBConfig::from(request("rainbow")).rgb_mode,
            RGBMode::Rainbow
        );
        assert_eq!(
            RGBConfig::from(request("openrgb")).rgb_mode,
            RGBMode::OpenRgb
        );
    }

    /// Speed reaches the device even in the mode that ignores it, so the byte keeps its offset.
    #[test]
    fn speed_survives_the_conversion_in_every_mode() {
        for mode in ["rainbow", "fixed", "breathing", "openrgb"] {
            assert_eq!(RGBConfig::from(request(mode)).speed, 64, "mode {mode}");
        }
    }

    /// What the RGB tab loads has to be what it would send back, or opening the app and touching
    /// one control would change the others.
    #[test]
    fn stored_settings_round_trip_through_the_request_shape() {
        for mode in ["fixed", "breathing"] {
            let stored = RGBConfig::from(request(mode));
            let loaded =
                serde_json::to_value(RgbSettings::from(stored.clone())).expect("serialises");
            let sent: RgbRequest = serde_json::from_value(loaded).expect("deserialises");
            assert_eq!(RGBConfig::from(sent), stored, "mode {mode}");
        }
    }

    #[test]
    fn rainbow_settings_carry_no_colours() {
        let settings = RgbSettings::from(RGBConfig::from(request("rainbow")));
        assert_eq!(settings.mode, RgbModeName::Rainbow);
        assert_eq!((settings.led1, settings.led2), (None, None));
        assert_eq!((settings.brightness, settings.speed), (128, 64));
    }

    #[test]
    fn openrgb_settings_carry_no_colours_either() {
        let settings = RgbSettings::from(RGBConfig::from(request("openrgb")));
        assert_eq!(settings.mode, RgbModeName::OpenRgb);
        assert_eq!((settings.led1, settings.led2), (None, None));
    }

    #[test]
    fn startup_preferences_travel_as_the_frontend_spells_them() {
        // The frontend sends these keys verbatim. Renaming a field without the serde attribute
        // would leave the checkboxes silently doing nothing rather than failing loudly.
        let parsed: StartupPreferences =
            serde_json::from_str(r#"{"startWithWindows":true,"startMinimized":false}"#)
                .expect("deserialises");

        assert!(parsed.start_with_windows);
        assert!(!parsed.start_minimized);
        assert_eq!(
            serde_json::to_string(&parsed).expect("serialises"),
            r#"{"startWithWindows":true,"startMinimized":false}"#
        );
    }

    #[test]
    fn an_unknown_mode_is_rejected_rather_than_defaulted() {
        // The name here only has to be one the enum does not carry. It used to be "breathing",
        // which stopped being unknown the moment `Wave` was renamed to match what the UI and the
        // firmware had always called that effect.
        assert!(serde_json::from_str::<RgbRequest>(r#"{"mode":"strobe","brightness":1,"led1":{"red":0,"green":0,"blue":0},"led2":{"red":0,"green":0,"blue":0}}"#).is_err());
    }

    #[test]
    fn the_setup_result_reaches_the_frontend_in_camel_case() {
        let names: Vec<_> = [
            Ok(SetupOutcome::Updated),
            Ok(SetupOutcome::AlreadySet),
            Err(SetupError::OpenRgbRunning),
            Err(SetupError::NotInstalled),
            Err(SetupError::UnexpectedFormat("x".into())),
        ]
        .into_iter()
        .map(|result| serde_json::to_value(OpenRgbSetupResult::from(result)).expect("serialises"))
        .collect();

        assert_eq!(
            names,
            [
                "added",
                "alreadySet",
                "openRgbRunning",
                "notInstalled",
                "failed"
            ]
        );
    }
}
