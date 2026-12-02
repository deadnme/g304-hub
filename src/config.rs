use chrono::{DateTime, Local};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

use crate::autoclicker::AutoclickerConfig;
use crate::hidpp::onboard::OnboardProfileData;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerMode {
    Performance,
    Endurance,
}

impl PowerMode {
    pub fn label(self) -> &'static str {
        match self {
            PowerMode::Performance => "HI (Performance)",
            PowerMode::Endurance => "LO (Endurance)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub start_minimized_on_login: bool,
    pub minimize_to_tray_on_close: bool,
    pub low_battery_alert_enabled: bool,
    pub low_battery_threshold_pct: u8,
    pub enforce_performance_mode_on_reconnect: bool,
    pub desired_power_mode: PowerMode,
    #[serde(default)]
    pub autoclicker: AutoclickerConfig,
    pub active_slot: u8, // 1..=5
    pub profiles: Vec<OnboardProfileData>,
}

impl Default for AppConfig {
    fn default() -> Self {
        // Pre-seeded with user's exact extracted G HUB Desktop settings:
        // Active/default DPI: 1600, stages: [400, 1200, 1600, 3200], shift: 400
        // Polling rate: 1000 Hz, G1-G5 standard, G6 disabled.
        let mut p1 = OnboardProfileData::default_g304_user_seed();
        p1.name = "Desktop (G HUB)".to_string();
        p1.enabled = true;

        let mut profiles = vec![p1];
        for slot in 2..=5 {
            let mut p = OnboardProfileData::factory_default(slot);
            p.enabled = false;
            profiles.push(p);
        }

        Self {
            start_minimized_on_login: false,
            minimize_to_tray_on_close: true,
            low_battery_alert_enabled: false,
            low_battery_threshold_pct: 15,
            enforce_performance_mode_on_reconnect: true,
            desired_power_mode: PowerMode::Performance,
            autoclicker: AutoclickerConfig::default(),
            active_slot: 1,
            profiles,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionEvent {
    pub timestamp: DateTime<Local>,
    pub kind: EventKind,
    pub detail: String,
    pub battery_pct: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Connected,
    Disconnected,
    Sleep,
    Reconnected,
    DpiChanged,
    ModeChanged,
    ProfileFlashed,
    Warning,
}

impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            EventKind::Connected => "CONNECTED",
            EventKind::Disconnected => "DISCONNECTED",
            EventKind::Sleep => "SLEEP",
            EventKind::Reconnected => "RECONNECTED",
            EventKind::DpiChanged => "DPI",
            EventKind::ModeChanged => "MODE",
            EventKind::ProfileFlashed => "FLASHED",
            EventKind::Warning => "WARNING",
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(proj) = ProjectDirs::from("local", "g304-hub", "g304-hub") {
        proj.config_dir().to_path_buf()
    } else {
        PathBuf::from(".")
    }
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

pub fn event_log_path() -> PathBuf {
    config_dir().join("events.json")
}

impl AppConfig {
    pub fn load_or_default() -> Self {
        let path = config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = toml::from_str::<AppConfig>(&raw) {
                cfg.normalize();
                return cfg;
            }
        }
        let cfg = Self::default();
        let _ = cfg.save();
        cfg
    }

    pub fn normalize(&mut self) {
        self.active_slot = self.active_slot.clamp(1, 5);
        self.low_battery_threshold_pct = self.low_battery_threshold_pct.clamp(5, 50);
        self.autoclicker.normalize();
        while self.profiles.len() < 5 {
            let slot = (self.profiles.len() + 1) as u8;
            let mut p = OnboardProfileData::factory_default(slot);
            p.enabled = false;
            self.profiles.push(p);
        }
        self.profiles.truncate(5);
        for p in &mut self.profiles {
            p.normalize();
        }
        // Ensure active slot is enabled
        if let Some(p) = self.profiles.get_mut((self.active_slot - 1) as usize) {
            p.enabled = true;
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let dir = config_dir();
        fs::create_dir_all(&dir).map_err(|e| format!("Failed creating config dir: {e}"))?;
        let text =
            toml::to_string_pretty(self).map_err(|e| format!("Failed serializing config: {e}"))?;
        let target = config_path();
        let tmp = dir.join(format!("config.toml.{}.tmp", std::process::id()));
        fs::write(&tmp, text).map_err(|e| format!("Failed writing temp config: {e}"))?;
        fs::rename(&tmp, &target).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            format!("Failed replacing config: {e}")
        })?;
        Ok(())
    }
}

pub fn load_events() -> Vec<ConnectionEvent> {
    if let Ok(raw) = fs::read_to_string(event_log_path()) {
        if let Ok(events) = serde_json::from_str::<Vec<ConnectionEvent>>(&raw) {
            return events;
        }
    }
    Vec::new()
}

pub fn save_events(events: &[ConnectionEvent]) {
    let dir = config_dir();
    if fs::create_dir_all(&dir).is_ok() {
        let slice = if events.len() > 200 {
            &events[events.len() - 200..]
        } else {
            events
        };
        if let Ok(json) = serde_json::to_string_pretty(slice) {
            let _ = fs::write(event_log_path(), json);
        }
    }
}
