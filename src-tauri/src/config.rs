//! Where the bridge is pointed and what it authenticates with.

use crate::server;
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Manager};

const FILE_NAME: &str = "settings.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Base URL of the BamDude server, e.g. `http://192.168.1.10:8000`.
    /// Stored without a trailing slash; [`Settings::endpoint`] adds the path.
    pub server_url: String,

    /// Whether this machine does label printing at all.
    ///
    /// ⚠️ Off by default and separate from everything else. A bridge installed
    /// only to catch plates from the slicer should not open serial ports, and
    /// somebody with no label printer should not be asked about one.
    pub label_enabled: bool,

    /// Serial port the label printer is on, e.g. `COM6`. Chosen from an
    /// enumeration in the window rather than typed, because the name means
    /// nothing without the description beside it.
    pub label_port: String,

    /// API key (`bd_…`; a key issued before BamDude 0.7.4, `bb_…` ones included,
    /// was retired by that upgrade and has to be issued again) carrying the two
    /// permissions the bridge uses: "Manage Library" for the plates it receives,
    /// and "Print labels on a desk printer" for the label queue it polls.
    ///
    /// ⚠️ **Stored in plaintext in the config file today.** The right home on
    /// Windows is the Credential Manager, and moving it there is a change of
    /// storage only — the field stays. Recorded here rather than in a tracker
    /// because whoever reads this struct is exactly who needs to know.
    pub api_key: String,

    /// This installation's name to the server, generated once on first use.
    ///
    /// ⚠️ **Never regenerate it.** The server pairs a device row to this string,
    /// and a person adopts that row by hand. A new id arrives as a brand-new,
    /// unadopted device — the printer simply stops getting work, with nothing
    /// anywhere saying why. Empty here means "not generated yet", which
    /// [`ensure_installation_id`] fixes exactly once.
    pub installation_id: String,

    #[cfg(windows)]
    pub parcel_queues: Vec<crate::label::windows::Selection>,
    #[cfg(windows)]
    pub parcel_enabled: bool,
}

impl Settings {
    /// True when there is enough here to attempt an upload at all.
    pub fn is_complete(&self) -> bool {
        !self.server_url.trim().is_empty() && !self.api_key.trim().is_empty()
    }

    /// Absolute URL of one API path, joined without doubling the slash.
    pub fn endpoint(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.server_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot locate a config directory for this user: {0}")]
    NoConfigDir(String),

    #[error("cannot read settings: {0}")]
    Read(String),

    #[error("cannot write settings: {0}")]
    Write(String),

    #[error("settings file is not valid JSON: {0}")]
    Malformed(String),
}

fn settings_path(app: &AppHandle) -> Result<PathBuf, ConfigError> {
    let dir = app
        .path()
        .app_config_dir()
        .map_err(|error| ConfigError::NoConfigDir(error.to_string()))?;
    Ok(dir.join(FILE_NAME))
}

/// Reads settings, treating "never configured" as empty rather than as an
/// error — a first run is not a failure.
pub fn load(app: &AppHandle) -> Result<Settings, ConfigError> {
    let path = settings_path(app)?;
    if !path.exists() {
        return Ok(Settings::default());
    }

    let raw =
        std::fs::read_to_string(&path).map_err(|error| ConfigError::Read(error.to_string()))?;
    serde_json::from_str(&raw).map_err(|error| ConfigError::Malformed(error.to_string()))
}

/// Read the settings, minting an installation id if there is not one yet.
///
/// ⚠️ Writes back when it mints one, so the id survives the next start. A
/// caller that only read would hand the server a different name every poll and
/// fill the device list with one row per minute.
pub fn load_with_identity(app: &AppHandle) -> Result<Settings, ConfigError> {
    let mut settings = load(app)?;
    if settings.installation_id.trim().is_empty() {
        settings.installation_id = uuid::Uuid::new_v4().to_string();
        save(app, &settings)?;
        log::info!("minted installation id {}", settings.installation_id);
    }
    Ok(settings)
}

pub fn save(app: &AppHandle, settings: &Settings) -> Result<(), ConfigError> {
    let path = settings_path(app)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| ConfigError::Write(error.to_string()))?;
    }

    let encoded = serde_json::to_string_pretty(settings)
        .map_err(|error| ConfigError::Write(error.to_string()))?;
    std::fs::write(&path, encoded).map_err(|error| ConfigError::Write(error.to_string()))
}

// --- Commands reachable from the settings window -------------------------

#[tauri::command]
pub fn load_settings(app: AppHandle) -> Result<Settings, String> {
    load(&app).map_err(|error| error.to_string())
}

#[tauri::command]
pub fn save_settings(app: AppHandle, settings: Settings) -> Result<(), String> {
    // ⚠️ The window never sends an installation id, so a naive save would blank
    // one that already exists and orphan the paired device. Carry it across
    // from what is on disk instead of trusting the form to round-trip it.
    #[cfg(windows)]
    let _lock = crate::label::windows::lock()?;
    let existing = load_with_identity(&app).map_err(|error| error.to_string())?;
    let incoming = preserve_local(settings, existing);
    save(&app, &incoming).map_err(|error| error.to_string())
}

fn preserve_local(mut incoming: Settings, existing: Settings) -> Settings {
    incoming.installation_id = existing.installation_id;
    #[cfg(windows)]
    {
        incoming.parcel_queues = existing.parcel_queues;
        incoming.parcel_enabled = existing.parcel_enabled;
    }
    incoming
}

/// Liveness probe. Unauthenticated, and at the ROOT — not under `/api/v1`.
///
/// ⚠️ **Not `/api/v1/system/health`.** That name is a trap: it scans the
/// application log against a known-issue catalogue for the triage page, and
/// rightly demands `SYSTEM_READ`. Pointing the connection test there made the
/// bridge refuse to admit the server existed until the key was granted
/// `can_read_status` — a scope it never uses for anything.
const HEALTH_PATH: &str = "/health";

/// The scan guard checks the upload permission before looking up the folder.
/// Keep this id out of the real folder range. Older servers report every
/// permission for API keys on /auth/me, so check the actual routes instead.
const WRITE_PROBE_PATH: &str = "/api/v1/library/folders/2147483647/scan";

/// Bridge works with either scope. Check both without uploading or printing.
#[tauri::command]
pub async fn test_connection(settings: Settings) -> Result<String, String> {
    if settings.server_url.trim().is_empty() {
        return Err(String::from("Fill in the server address."));
    }

    // No key yet: the address is still worth checking on its own, and the
    // unauthenticated probe is the only thing that can check it.
    if settings.api_key.trim().is_empty() {
        let response = server::client()
            .get(settings.endpoint(HEALTH_PATH))
            .send()
            .await
            .map_err(|error| format!("Cannot reach the server: {error}"))?;

        return if response.status().is_success() {
            Ok(String::from(
                "Server is reachable – but no API key is set yet.",
            ))
        } else {
            Err(format!("Server answered {}", response.status()))
        };
    }

    let client = server::client();
    let response = client
        .post(settings.endpoint(WRITE_PROBE_PATH))
        .header("X-API-Key", &settings.api_key)
        .header("X-BamDude-Language", "en")
        .send()
        .await
        .map_err(|error| format!("Cannot reach the server: {error}"))?;

    let status = response.status();
    let detail =
        server::refusal_message(&response.text().await.unwrap_or_default()).unwrap_or_default();
    let uploads =
        match status {
            StatusCode::UNAUTHORIZED => return Err(INVALID_KEY.into()),
            StatusCode::FORBIDDEN => false,
            StatusCode::NOT_FOUND
                if matches!(detail.as_str(), "Folder not found" | "Теку не знайдено") =>
            {
                true
            }
            status if status.is_success() => return Ok(String::from(
                "Connected, and the key can write – though the probe hit a real folder, which it \
             should never do. Worth reporting.",
            )),
            status if detail.is_empty() => return Err(format!("Server answered {status}")),
            status => return Err(format!("Server answered {status}: {detail}")),
        };

    // The preview uses the print scope but never enqueues a job or adopts a device.
    let preview = client
        .post(settings.endpoint("/api/v1/label-jobs/preview"))
        .header("X-API-Key", &settings.api_key)
        .header("X-BamDude-Language", "en")
        .json(&serde_json::json!({"device_id": -1, "spool": {"id": -1}}))
        .send()
        .await;
    let response = match preview {
        Ok(response) => response,
        Err(_) if uploads => {
            return Ok("Connected for library uploads. Could not check label printing.".into())
        }
        Err(error) => return Err(format!("Cannot verify label printing: {error}")),
    };
    let status = response.status();
    let detail =
        server::refusal_message(&response.text().await.unwrap_or_default()).unwrap_or_default();
    connection_message(uploads, status, &detail)
}

const INVALID_KEY: &str = "The server is there, but this API key is not valid. A key issued before BamDude 0.7.4 has to be created again.";

// Only the specific missing device proves access. A proxy or an old server may
// answer 404 for the route itself.
fn connection_message(uploads: bool, status: StatusCode, detail: &str) -> Result<String, String> {
    let reason = match (status, detail) {
        (
            StatusCode::NOT_FOUND,
            "Label device -1 not found" | "Пристрій етикеток -1 не знайдено",
        ) => {
            return Ok(if uploads {
                "Connected for library uploads and label printing."
            } else {
                "Connected for label printing only. Library uploads are disabled."
            }
            .into());
        }
        (StatusCode::UNAUTHORIZED, _) => return Err(INVALID_KEY.into()),
        (StatusCode::FORBIDDEN, _) => "This key cannot print labels.",
        (StatusCode::CONFLICT, "device_labels_disabled") => {
            "Enable device labels in BamDude to print."
        }
        (StatusCode::NOT_FOUND, _) => "The server does not offer label preview.",
        _ => "Could not verify label printing.",
    };
    if uploads {
        Ok(format!("Connected for library uploads. {reason}"))
    } else {
        Err(format!("This key cannot upload to the library. {reason}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_reports_exactly_what_the_key_can_do() {
        let missing = "Label device -1 not found";
        let check = connection_message;
        assert_eq!(
            check(true, StatusCode::NOT_FOUND, missing).unwrap(),
            "Connected for library uploads and label printing."
        );
        assert_eq!(
            check(false, StatusCode::NOT_FOUND, missing).unwrap(),
            "Connected for label printing only. Library uploads are disabled."
        );
        assert_eq!(
            check(
                false,
                StatusCode::NOT_FOUND,
                "Пристрій етикеток -1 не знайдено"
            ),
            check(false, StatusCode::NOT_FOUND, missing)
        );
        assert_eq!(
            check(true, StatusCode::FORBIDDEN, "").unwrap(),
            "Connected for library uploads. This key cannot print labels."
        );
        assert!(check(false, StatusCode::FORBIDDEN, "").is_err());
        assert!(check(true, StatusCode::UNAUTHORIZED, "").is_err());
    }

    #[test]
    fn a_disabled_subsystem_or_missing_route_does_not_prove_print_access() {
        for (status, detail, explanation) in [
            (
                StatusCode::CONFLICT,
                "device_labels_disabled",
                "Enable device labels",
            ),
            (
                StatusCode::NOT_FOUND,
                "Not Found",
                "does not offer label preview",
            ),
            (
                StatusCode::NOT_FOUND,
                "route -1",
                "does not offer label preview",
            ),
            (
                StatusCode::BAD_GATEWAY,
                "Label device -1 not found",
                "Could not verify",
            ),
        ] {
            assert!(connection_message(false, status, detail)
                .unwrap_err()
                .contains(explanation));
            assert!(connection_message(true, status, detail)
                .unwrap()
                .contains(explanation));
        }
    }

    #[test]
    fn endpoint_joins_without_doubling_the_slash() {
        // `..Default::default()` rather than every field: this test is about
        // joining a URL, and it should not need editing every time the struct
        // grows a field that has nothing to do with that.
        let settings = Settings {
            server_url: String::from("http://host:8000/"),
            api_key: String::from("bb_x"),
            ..Default::default()
        };
        assert_eq!(
            settings.endpoint("/api/v1/library/files"),
            "http://host:8000/api/v1/library/files"
        );
    }

    #[test]
    fn a_blank_key_counts_as_unconfigured() {
        let settings = Settings {
            server_url: String::from("http://host:8000"),
            api_key: String::from("   "),
            ..Default::default()
        };
        assert!(!settings.is_complete());
    }

    #[test]
    fn label_printing_is_off_until_somebody_switches_it_on() {
        // A bridge installed only to catch plates from the slicer must not open
        // serial ports, and somebody with no label printer must not be asked
        // about one.
        let fresh = Settings::default();
        assert!(!fresh.label_enabled);
        assert!(fresh.label_port.is_empty());
    }

    #[test]
    fn an_installation_id_is_absent_until_something_mints_one() {
        assert!(Settings::default().installation_id.is_empty());
    }

    #[test]
    #[cfg(windows)]
    fn saving_the_server_form_keeps_paired_windows_queues() {
        let old = Settings {
            installation_id: "desktop".into(),
            parcel_enabled: true,
            parcel_queues: vec![crate::label::windows::Selection {
                queue: Default::default(),
                sheet: "101".into(),
                slot: "a".repeat(24),
            }],
            ..Default::default()
        };
        let form: Settings = serde_json::from_str(r#"{"server_url":"https://server"}"#).unwrap();
        let saved = preserve_local(form, old);
        assert_eq!(saved.server_url, "https://server");
        assert_eq!(saved.installation_id, "desktop");
        assert!(saved.parcel_enabled);
        assert_eq!(saved.parcel_queues[0].slot, "a".repeat(24));
    }

    #[test]
    fn the_two_roles_are_independent_of_each_other() {
        // Label printing configured, server not: still a valid state, because
        // the printer is reachable and testable without one.
        let labels_only = Settings {
            label_enabled: true,
            label_port: String::from("COM6"),
            ..Default::default()
        };
        assert!(!labels_only.is_complete(), "no server is still no server");
        assert!(labels_only.label_enabled);
    }
}
