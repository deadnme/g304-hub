use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::hidpp::onboard::{
    ButtonAction, NUM_G304_BUTTONS, OnboardProfileData, SpecialAction, snap_dpi,
};

#[derive(Debug, Clone)]
pub struct GHubImportReport {
    pub profile: OnboardProfileData,
    pub source_profile_name: String,
    pub low_battery_notifications: bool,
    pub notes: Vec<String>,
}

pub fn default_ghub_db_path() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    let p = PathBuf::from(local_app_data).join("LGHUB").join("settings.db");
    if p.exists() { Some(p) } else { None }
}

/// Safely import the active G304/G305 profile from Logitech G HUB's SQLite `settings.db`
/// by copying the DB + WAL/SHM into a temporary folder so G HUB is never locked or modified.
pub fn import_from_ghub(db_path: Option<&Path>) -> Result<GHubImportReport, String> {
    let src_db = match db_path {
        Some(p) => p.to_path_buf(),
        None => default_ghub_db_path().ok_or_else(|| {
            "Logitech G HUB settings.db not found in %LOCALAPPDATA%\\LGHUB".to_string()
        })?,
    };
    let src_dir = src_db
        .parent()
        .ok_or_else(|| "Invalid settings.db path".to_string())?;
    let base_name = src_db
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| "Invalid settings.db filename".to_string())?;

    let tmp_dir = std::env::temp_dir().join(format!(
        "g304_hub_ghub_import_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).map_err(|e| format!("Failed creating temp dir: {e}"))?;

    let cleanup = TempDirGuard(tmp_dir.clone());

    let tmp_db = tmp_dir.join(base_name);
    fs::copy(&src_db, &tmp_db).map_err(|e| {
        format!(
            "Failed copying G HUB database {}: {e}",
            src_db.display()
        )
    })?;

    for suffix in ["-wal", "-shm"] {
        let sidecar = src_dir.join(format!("{base_name}{suffix}"));
        if sidecar.exists() {
            let _ = fs::copy(&sidecar, tmp_dir.join(format!("{base_name}{suffix}")));
        }
    }

    // Open the temporary copy READ_WRITE so SQLite can cleanly replay WAL if -shm is missing/stale
    // without ever touching the original G HUB files.
    let conn = Connection::open_with_flags(&tmp_db, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("Failed opening copied G HUB database: {e}"))?;

    let raw_text: String = conn
        .query_row(
            "SELECT FILE FROM DATA ORDER BY _id DESC LIMIT 1",
            [],
            |row| {
                let val = row.get_ref(0)?;
                match val {
                    rusqlite::types::ValueRef::Text(bytes) => {
                        Ok(String::from_utf8_lossy(bytes).into_owned())
                    }
                    rusqlite::types::ValueRef::Blob(bytes) => {
                        Ok(String::from_utf8_lossy(bytes).into_owned())
                    }
                    _ => Err(rusqlite::Error::InvalidQuery),
                }
            },
        )
        .map_err(|e| format!("Failed reading DATA table from G HUB settings.db: {e}"))?;

    drop(conn);
    drop(cleanup);

    parse_ghub_json(&raw_text)
}

pub fn parse_ghub_json(raw_text: &str) -> Result<GHubImportReport, String> {
    let root: Value = serde_json::from_str(raw_text)
        .map_err(|e| format!("Failed parsing G HUB settings JSON: {e}"))?;

    let low_battery_notifications = root
        .get("low_battery_notifications_enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let last_profile_id = root
        .get("profiles/auto_switching/s_last_used_profile")
        .and_then(|v| v.as_str());

    let mut apps_by_id: HashMap<&str, &str> = HashMap::new();
    if let Some(apps) = root
        .get("applications")
        .and_then(|v| v.get("applications"))
        .and_then(|v| v.as_array())
    {
        for a in apps {
            if let (Some(id), Some(name)) = (
                a.get("applicationId").and_then(|v| v.as_str()),
                a.get("name").and_then(|v| v.as_str()),
            ) {
                apps_by_id.insert(id, name);
            }
        }
    }

    let mut cards_by_id: HashMap<&str, &Value> = HashMap::new();
    if let Some(cards) = root
        .get("cards")
        .and_then(|v| v.get("cards"))
        .and_then(|v| v.as_array())
    {
        for c in cards {
            if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                cards_by_id.insert(id, c);
            }
        }
    }

    let profiles = root
        .get("profiles")
        .and_then(|v| v.get("profiles"))
        .and_then(|v| v.as_array())
        .ok_or_else(|| "No profiles array found in G HUB settings.db".to_string())?;

    let has_g305 = |p: &&Value| {
        p.get("assignments")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter().any(|a| {
                    a.get("slotId")
                        .and_then(|s| s.as_str())
                        .map(|s| s.starts_with("g305_"))
                        .unwrap_or(false)
                })
            })
            .unwrap_or(false)
    };

    // Prefer s_last_used_profile if it contains g305 assignments, then Desktop g305 profile,
    // then any profile containing g305 assignments.
    let chosen = last_profile_id
        .and_then(|pid| {
            profiles
                .iter()
                .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(pid) && has_g305(p))
        })
        .or_else(|| {
            profiles.iter().find(|p| {
                has_g305(p)
                    && p.get("applicationId")
                        .and_then(|v| v.as_str())
                        .and_then(|aid| apps_by_id.get(aid).copied())
                        == Some("APPLICATION_NAME_DESKTOP")
            })
        })
        .or_else(|| profiles.iter().find(has_g305))
        .ok_or_else(|| "No Logitech G304/G305 profile found in G HUB settings.db".to_string())?;

    let app_name = chosen
        .get("applicationId")
        .and_then(|v| v.as_str())
        .and_then(|aid| apps_by_id.get(aid).copied())
        .unwrap_or("Desktop");
    let display_app = if app_name == "APPLICATION_NAME_DESKTOP" {
        "Desktop"
    } else {
        app_name
    };

    let mut notes = Vec::new();
    // Start from factory G304 defaults so missing slots never silently inject hardcoded user overrides
    let mut profile = OnboardProfileData::factory_default(1);
    profile.slot = 1;
    profile.enabled = true;
    profile.name = format!("{display_app} (G HUB)");

    if let Some(assignments) = chosen.get("assignments").and_then(|v| v.as_array()) {
        for a in assignments {
            let slot_id = match a.get("slotId").and_then(|v| v.as_str()) {
                Some(s) => s,
                None => continue,
            };
            let card_id = match a.get("cardId").and_then(|v| v.as_str()) {
                Some(c) => c,
                None => continue,
            };

            if slot_id == "g305_mouse_settings" {
                if let Some(card) = cards_by_id.get(card_id) {
                    if let Some(ms) = card.get("mouseSettings") {
                        if let Some(rate) = ms
                            .get("reportRate")
                            .and_then(|v| v.get("value"))
                            .and_then(|v| v.as_u64())
                        {
                            profile.report_rate_hz = rate as u16;
                        }
                        if let Some(dpi) = ms.get("dpiTable") {
                            if let Some(levels) = dpi.get("levels").and_then(|v| v.as_array()) {
                                let parsed: Vec<u16> = levels
                                    .iter()
                                    .filter_map(|v| v.as_u64().map(|n| snap_dpi(n as u16)))
                                    .take(5)
                                    .collect();
                                if !parsed.is_empty() {
                                    profile.dpi_levels = parsed;
                                }
                            }
                            let active_dpi = dpi
                                .get("activeDpi")
                                .or_else(|| dpi.get("defaultDpi"))
                                .and_then(|v| v.as_u64())
                                .map(|n| snap_dpi(n as u16));
                            if let Some(ad) = active_dpi {
                                if let Some(idx) =
                                    profile.dpi_levels.iter().position(|&x| x == ad)
                                {
                                    profile.default_dpi_index = idx as u8;
                                }
                            }
                            if let Some(sd) = dpi
                                .get("shiftDpi")
                                .and_then(|v| v.as_u64())
                                .map(|n| snap_dpi(n as u16))
                            {
                                if let Some(idx) =
                                    profile.dpi_levels.iter().position(|&x| x == sd)
                                {
                                    profile.shift_dpi_index = idx as u8;
                                }
                            }
                        }
                    }
                }
                continue;
            }

            let btn_idx: Option<usize> = match slot_id {
                "g305_g1_m1" => Some(0),
                "g305_g2_m1" => Some(1),
                "g305_g3_m1" => Some(2),
                "g305_g4_m1" => Some(3),
                "g305_g5_m1" => Some(4),
                "g305_g6_m1" => Some(5),
                _ => None,
            };

            if let Some(idx) = btn_idx {
                if idx < NUM_G304_BUTTONS {
                    if let Some(action) =
                        map_ghub_card_to_action(card_id, cards_by_id.get(card_id).copied())
                    {
                        profile.buttons[idx] = action;
                    } else {
                        notes.push(format!(
                            "Unrecognized G HUB card {card_id} on {slot_id}; kept default"
                        ));
                    }
                }
            }
        }
    }

    profile.normalize();
    notes.push(format!(
        "Imported {display_app}: {} DPI (stages {:?}), {} Hz, G6 = {}",
        profile.active_dpi_value(),
        profile.dpi_levels,
        profile.report_rate_hz,
        profile.buttons[5].label()
    ));

    Ok(GHubImportReport {
        profile,
        source_profile_name: display_app.to_string(),
        low_battery_notifications,
        notes,
    })
}

fn map_ghub_card_to_action(card_id: &str, card_obj: Option<&Value>) -> Option<ButtonAction> {
    if let Some(suffix) = card_id.strip_prefix("0f82f693-5b78-4cf5-867e-") {
        let code = &suffix[..4.min(suffix.len())];
        return match code {
            "0201" => Some(ButtonAction::MouseButton(1)),
            "0202" => Some(ButtonAction::MouseButton(2)),
            "0203" => Some(ButtonAction::MouseButton(3)),
            "0204" => Some(ButtonAction::MouseButton(4)),
            "0205" => Some(ButtonAction::MouseButton(5)),
            "0401" => Some(ButtonAction::Special(SpecialAction::PrevDpi)),
            "0402" => Some(ButtonAction::Special(SpecialAction::NextDpi)),
            "0403" => Some(ButtonAction::Special(SpecialAction::DpiShift)),
            "0404" => Some(ButtonAction::Special(SpecialAction::CycleDpi)),
            "0405" => Some(ButtonAction::Special(SpecialAction::DefaultDpi)),
            "0406" => Some(ButtonAction::Special(SpecialAction::CycleProfile)),
            "0906" => Some(ButtonAction::Disabled),
            _ => None,
        };
    }

    if let Some(card) = card_obj {
        if let Some(ks) = card.get("keystroke") {
            if let Some(key) = ks.get("key").and_then(|v| v.as_u64()) {
                let mut mods = 0u8;
                if let Some(m) = ks.get("modifiers").and_then(|v| v.as_array()) {
                    for item in m {
                        if let Some(s) = item.as_str() {
                            match s.to_ascii_uppercase().as_str() {
                                "LCTRL" | "CTRL" => mods |= 0x01,
                                "LSHIFT" | "SHIFT" => mods |= 0x02,
                                "LALT" | "ALT" => mods |= 0x04,
                                "LGUI" | "LWIN" | "WIN" => mods |= 0x08,
                                _ => {}
                            }
                        }
                    }
                }
                return Some(ButtonAction::Keyboard {
                    modifiers: mods,
                    hid_key: key as u8,
                });
            }
        }
    }

    None
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sample_ghub_json() {
        let sample = r#"{
            "low_battery_notifications_enabled": false,
            "profiles/auto_switching/s_last_used_profile": "p1",
            "applications": {"applications": [{"applicationId": "a1", "name": "APPLICATION_NAME_DESKTOP"}]},
            "cards": {"cards": [{
                "id": "ms1",
                "mouseSettings": {
                    "dpiTable": {"activeDpi": 1600, "defaultDpi": 1600, "levels": [400, 1200, 1600, 3200], "shiftDpi": 400},
                    "reportRate": {"value": 1000}
                }
            }]},
            "profiles": {"profiles": [{
                "id": "p1",
                "applicationId": "a1",
                "assignments": [
                    {"slotId": "g305_mouse_settings", "cardId": "ms1"},
                    {"slotId": "g305_g1_m1", "cardId": "0f82f693-5b78-4cf5-867e-020100000000"},
                    {"slotId": "g305_g2_m1", "cardId": "0f82f693-5b78-4cf5-867e-020200000000"},
                    {"slotId": "g305_g3_m1", "cardId": "0f82f693-5b78-4cf5-867e-020300000000"},
                    {"slotId": "g305_g4_m1", "cardId": "0f82f693-5b78-4cf5-867e-020400000000"},
                    {"slotId": "g305_g5_m1", "cardId": "0f82f693-5b78-4cf5-867e-020500000000"},
                    {"slotId": "g305_g6_m1", "cardId": "0f82f693-5b78-4cf5-867e-090600000000"}
                ]
            }]}
        }"#;
        let rep = parse_ghub_json(sample).unwrap();
        assert_eq!(rep.profile.active_dpi_value(), 1600);
        assert_eq!(rep.profile.dpi_levels, vec![400, 1200, 1600, 3200]);
        assert_eq!(rep.profile.report_rate_hz, 1000);
        assert_eq!(rep.profile.buttons[5], ButtonAction::Disabled);
    }
}
