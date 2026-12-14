//! Adds the DS2000 to OpenRGB's configuration as an E1.31 device.
//!
//! OpenRGB keeps its settings in `%APPDATA%\OpenRGB\OpenRGB.json` and reads the E1.31 devices from
//! its `E131Devices` section when it starts (`E131ControllerDetect.cpp`). That file is not a public
//! interface, so this only ever adds or corrects the DS2000's own entry, keeps everything else as
//! it was, backs the file up first, and refuses while OpenRGB runs: OpenRGB writes the file back on
//! exit and would undo the change.

use crate::{LED_COUNT, UNIVERSE};

use directories::BaseDirs;
use serde::Serialize;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use std::{fs, io};
use thiserror::Error;
use tracing::{info, warn};

const SETTINGS_FILE: &str = "OpenRGB.json";
const BACKUP_FILE: &str = "OpenRGB.json.ds2000-backup";
/// How OpenRGB names the device. Also how the entry is found again.
const DEVICE_NAME: &str = "DS2000";
/// OpenRGB resends the last colours this often when nothing changes, so the device catches up
/// within a second after the app starts while OpenRGB shows a static colour.
const KEEPALIVE_MS: u64 = 1000;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum SetupOutcome {
    /// The DS2000 was added.
    Added,
    /// It was there with other values, which were put back.
    Updated,
    /// It was already there as it should be.
    AlreadySet,
}

#[derive(Debug, Error)]
pub enum SetupError {
    #[error("OpenRGB's settings folder was not found; is OpenRGB installed?")]
    NotInstalled,
    #[error("OpenRGB is running and would overwrite its settings when it exits")]
    OpenRgbRunning,
    #[error("Could not read or write OpenRGB's settings: {0}")]
    Io(#[from] io::Error),
    #[error("OpenRGB's settings are not the JSON expected: {0}")]
    UnexpectedFormat(String),
}

/// Adds the DS2000 to the OpenRGB installation of the current user.
///
/// Blocking: reads and writes files and asks Windows for the process list.
pub fn configure() -> Result<SetupOutcome, SetupError> {
    if openrgb_running() {
        return Err(SetupError::OpenRgbRunning);
    }
    let dir = settings_dir().ok_or(SetupError::NotInstalled)?;
    configure_in(&dir)
}

/// `%APPDATA%\OpenRGB`, where an installed OpenRGB keeps its settings.
fn settings_dir() -> Option<PathBuf> {
    let dir = BaseDirs::new()?.config_dir().join("OpenRGB");
    dir.is_dir().then_some(dir)
}

/// Does the work of [`configure`] in `dir`, without looking for a running OpenRGB.
pub fn configure_in(dir: &Path) -> Result<SetupOutcome, SetupError> {
    let path = dir.join(SETTINGS_FILE);
    // An OpenRGB that never ran has the folder but no file yet; it reads one it finds.
    let mut settings = match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map_err(|err| SetupError::UnexpectedFormat(err.to_string()))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Value::Object(Map::new()),
        Err(err) => return Err(err.into()),
    };

    let outcome = add_device(&mut settings)?;
    if outcome == SetupOutcome::AlreadySet {
        info!("OpenRGB already has the DS2000");
        return Ok(outcome);
    }

    if path.exists() {
        fs::copy(&path, dir.join(BACKUP_FILE))?;
    }
    // Written beside it and renamed over it, so OpenRGB never finds half a file.
    let temporary = dir.join(format!("{SETTINGS_FILE}.ds2000-tmp"));
    fs::write(&temporary, to_openrgb_json(&settings))?;
    fs::rename(&temporary, &path)?;
    info!("OpenRGB settings: DS2000 {outcome:?} in {}", path.display());
    Ok(outcome)
}

/// The DS2000's entry: two LEDs on loopback, from channel 1 of [`UNIVERSE`].
fn device_entry() -> Value {
    json!({
        "name": DEVICE_NAME,
        "ip": "127.0.0.1",
        "start_universe": UNIVERSE,
        "start_channel": 1,
        "num_leds": LED_COUNT,
        "universe_size": 512,
        "keepalive_time": KEEPALIVE_MS,
    })
}

/// Adds or corrects the DS2000's entry and makes sure E1.31 detection is on.
fn add_device(settings: &mut Value) -> Result<SetupOutcome, SetupError> {
    let not_object = |what: &str| SetupError::UnexpectedFormat(format!("{what} is not an object"));
    let root = settings
        .as_object_mut()
        .ok_or_else(|| not_object("the file"))?;

    // OpenRGB skips a detector the user turned off in its settings, and the DS2000 would never
    // appear. Asking for the device is asking for that detector.
    let mut detector_enabled = false;
    if let Some(detectors) = root
        .get_mut("Detectors")
        .and_then(|section| section.get_mut("detectors"))
        .and_then(Value::as_object_mut)
        && detectors.get("E1.31") == Some(&Value::Bool(false))
    {
        detectors.insert("E1.31".to_owned(), Value::Bool(true));
        detector_enabled = true;
    }

    let section = root
        .entry("E131Devices")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| not_object("E131Devices"))?;
    let devices = section
        .entry("devices")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or_else(|| SetupError::UnexpectedFormat("E131Devices.devices is not a list".into()))?;

    let entry = device_entry();
    let existing = devices
        .iter_mut()
        .find(|device| device.get("name").and_then(Value::as_str) == Some(DEVICE_NAME));
    let outcome = match existing {
        None => {
            devices.push(entry);
            SetupOutcome::Added
        }
        Some(device) if !matches_entry(device, &entry) => {
            warn!("OpenRGB's DS2000 entry had other values, putting them back: {device}");
            *device = entry;
            SetupOutcome::Updated
        }
        Some(_) if detector_enabled => SetupOutcome::Updated,
        Some(_) => SetupOutcome::AlreadySet,
    };
    Ok(outcome)
}

/// Whether `device` has every field of `entry` with the same value. Fields OpenRGB's own dialog
/// adds are left alone.
fn matches_entry(device: &Value, entry: &Value) -> bool {
    let (Some(device), Some(entry)) = (device.as_object(), entry.as_object()) else {
        return false;
    };
    entry
        .iter()
        .all(|(key, value)| device.get(key) == Some(value))
}

/// Four-space indentation, the way OpenRGB writes the file, so a diff against the backup shows
/// only the DS2000.
fn to_openrgb_json(settings: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    settings
        .serialize(&mut serializer)
        .expect("a Value always serialises");
    out
}

/// Whether OpenRGB is running, from the Windows process list.
#[cfg(windows)]
fn openrgb_running() -> bool {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let output = std::process::Command::new("tasklist")
        .args(["/FI", "IMAGENAME eq OpenRGB.exe", "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    match output {
        Ok(output) => String::from_utf8_lossy(&output.stdout)
            .to_ascii_lowercase()
            .contains("\"openrgb.exe\""),
        Err(err) => {
            // Not knowing is no reason to refuse: the worst case is OpenRGB undoing the change.
            warn!("Could not list processes to look for OpenRGB: {err}");
            false
        }
    }
}

#[cfg(not(windows))]
fn openrgb_running() -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ds2000-openrgb-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("creates");
        dir
    }

    fn read(dir: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(dir.join(SETTINGS_FILE)).expect("reads"))
            .expect("parses")
    }

    #[test]
    fn the_device_is_added_and_everything_else_kept() {
        let dir = scratch_dir("added");
        let original = json!({
            "Detectors": {"detectors": {"E1.31": true, "Other": false}},
            "Server": {"default_port": 6742},
            "E131Devices": {"devices": [{"name": "Strip", "ip": "10.0.0.5", "num_leds": 60}]},
        });
        fs::write(dir.join(SETTINGS_FILE), original.to_string()).expect("writes");

        assert_eq!(configure_in(&dir).expect("configures"), SetupOutcome::Added);

        let settings = read(&dir);
        assert_eq!(settings["Server"], original["Server"]);
        assert_eq!(settings["Detectors"], original["Detectors"]);
        let devices = settings["E131Devices"]["devices"].as_array().expect("list");
        assert_eq!(devices[0], original["E131Devices"]["devices"][0]);
        assert_eq!(devices[1], device_entry());

        let backup: Value =
            serde_json::from_str(&fs::read_to_string(dir.join(BACKUP_FILE)).expect("backed up"))
                .expect("parses");
        assert_eq!(backup, original);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_second_run_changes_nothing() {
        let dir = scratch_dir("idempotent");
        assert_eq!(configure_in(&dir).expect("configures"), SetupOutcome::Added);
        let first = fs::read(dir.join(SETTINGS_FILE)).expect("reads");

        assert_eq!(
            configure_in(&dir).expect("configures"),
            SetupOutcome::AlreadySet
        );
        assert_eq!(fs::read(dir.join(SETTINGS_FILE)).expect("reads"), first);
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn an_edited_entry_is_put_back_and_extra_fields_tolerated() {
        let mut settings = json!({"E131Devices": {"devices": [
            {"name": "DS2000", "ip": "127.0.0.1", "start_universe": 9, "num_leds": 2}
        ]}});
        assert_eq!(
            add_device(&mut settings).expect("adds"),
            SetupOutcome::Updated
        );
        assert_eq!(settings["E131Devices"]["devices"][0], device_entry());

        let mut with_extra = device_entry();
        with_extra["type"] = json!(1);
        let mut settings = json!({"E131Devices": {"devices": [with_extra]}});
        assert_eq!(
            add_device(&mut settings).expect("adds"),
            SetupOutcome::AlreadySet
        );
    }

    #[test]
    fn a_disabled_e131_detector_is_turned_on() {
        let mut settings = json!({
            "Detectors": {"detectors": {"E1.31": false}},
            "E131Devices": {"devices": [device_entry()]},
        });
        assert_eq!(
            add_device(&mut settings).expect("adds"),
            SetupOutcome::Updated
        );
        assert_eq!(settings["Detectors"]["detectors"]["E1.31"], json!(true));
    }

    #[test]
    fn a_file_that_is_not_what_openrgb_writes_is_left_alone() {
        let dir = scratch_dir("unexpected");
        fs::write(dir.join(SETTINGS_FILE), r#"{"E131Devices": []}"#).expect("writes");

        assert!(matches!(
            configure_in(&dir),
            Err(SetupError::UnexpectedFormat(_))
        ));
        assert_eq!(
            fs::read_to_string(dir.join(SETTINGS_FILE)).expect("reads"),
            r#"{"E131Devices": []}"#
        );
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_file_is_indented_like_openrgb_s() {
        let text = String::from_utf8(to_openrgb_json(&json!({"a": {"b": 1}}))).expect("utf-8");
        assert_eq!(text, "{\n    \"a\": {\n        \"b\": 1\n    }\n}");
    }
}
