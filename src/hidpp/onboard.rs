use serde::{Deserialize, Serialize};

use super::HidppError;

pub const MIN_PROFILE_SECTOR_SIZE: usize = 255;
pub const NUM_G304_BUTTONS: usize = 6;
pub const NUM_DPI_SLOTS: usize = 5;

/// Dedicated USB HID keyboard usage code (`F24` = 0x73) flashed to G304 onboard memory
/// when a button (G3–G6) is bound to the G304 Hub toggle autoclicker.
pub const AUTOCLICKER_HID_KEY: u8 = 0x73;

pub const USER_DIR_SECTOR: u16 = 0x0000;
pub const ROM_DIR_SECTOR: u16 = 0x0100;

/// Standard CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF, no final XOR)
/// used by Logitech HID++ 2.0 0x8100 onboard memory sectors.
pub fn crc_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in data {
        crc ^= (byte as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OnboardMode {
    Onboard = 1,
    Host = 2,
}

impl OnboardMode {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Onboard),
            2 => Some(Self::Host),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardProfilesInfo {
    pub memory_model_id: u8,
    pub profile_format_id: u8,
    pub macro_format_id: u8,
    pub profile_count: u8,
    pub profile_count_oob: u8,
    pub button_count: u8,
    pub sector_count: u8,
    pub sector_size: u16,
    pub mechanical_layout: u8,
    pub various_info: u8,
}

impl OnboardProfilesInfo {
    pub fn parse(payload: &[u8; 16]) -> Self {
        Self {
            memory_model_id: payload[0],
            profile_format_id: payload[1],
            macro_format_id: payload[2],
            profile_count: payload[3],
            profile_count_oob: payload[4],
            button_count: payload[5],
            sector_count: payload[6],
            sector_size: u16::from_be_bytes([payload[7], payload[8]]),
            mechanical_layout: payload[9],
            various_info: payload[10],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecialAction {
    NextDpi = 0x03,
    PrevDpi = 0x04,
    CycleDpi = 0x05,
    DefaultDpi = 0x06,
    DpiShift = 0x07,
    NextProfile = 0x08,
    PrevProfile = 0x09,
    CycleProfile = 0x0A,
    GShift = 0x0B,
    BatteryIndicator = 0x0C,
    PerformanceSwitch = 0x0E,
}

impl SpecialAction {
    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0x03 => Some(Self::NextDpi),
            0x04 => Some(Self::PrevDpi),
            0x05 => Some(Self::CycleDpi),
            0x06 => Some(Self::DefaultDpi),
            0x07 => Some(Self::DpiShift),
            0x08 => Some(Self::NextProfile),
            0x09 => Some(Self::PrevProfile),
            0x0A => Some(Self::CycleProfile),
            0x0B => Some(Self::GShift),
            0x0C => Some(Self::BatteryIndicator),
            0x0E => Some(Self::PerformanceSwitch),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NextDpi => "DPI Up",
            Self::PrevDpi => "DPI Down",
            Self::CycleDpi => "DPI Cycle",
            Self::DefaultDpi => "Default DPI",
            Self::DpiShift => "DPI Shift",
            Self::NextProfile => "Next Profile",
            Self::PrevProfile => "Prev Profile",
            Self::CycleProfile => "Cycle Profile",
            Self::GShift => "G-Shift",
            Self::BatteryIndicator => "Battery Indicator",
            Self::PerformanceSwitch => "HI/LO Mode Toggle",
        }
    }

    pub const ALL: &'static [SpecialAction] = &[
        Self::CycleDpi,
        Self::NextDpi,
        Self::PrevDpi,
        Self::DefaultDpi,
        Self::DpiShift,
        Self::CycleProfile,
        Self::NextProfile,
        Self::PrevProfile,
        Self::BatteryIndicator,
        Self::PerformanceSwitch,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ButtonAction {
    MouseButton(u8), // 1=Left, 2=Right, 3=Middle, 4=Back, 5=Forward
    Keyboard { modifiers: u8, hid_key: u8 },
    ConsumerControl(u16),
    Special(SpecialAction),
    /// Toggle autoclicker trigger (flashed as HID F24 `0x73`; allowed only on G3–G6).
    Autoclicker,
    Disabled,
    Raw([u8; 4]),
}

impl ButtonAction {
    pub fn from_wire(bytes: [u8; 4]) -> Self {
        match bytes[0] {
            0x80 => match bytes[1] {
                0x00 => ButtonAction::Disabled,
                0x01 => {
                    let mask = u16::from_be_bytes([bytes[2], bytes[3]]);
                    match mask {
                        0x0001 => ButtonAction::MouseButton(1),
                        0x0002 => ButtonAction::MouseButton(2),
                        0x0004 => ButtonAction::MouseButton(3),
                        0x0008 => ButtonAction::MouseButton(4),
                        0x0010 => ButtonAction::MouseButton(5),
                        0x0000 => ButtonAction::Disabled,
                        _ => ButtonAction::Raw(bytes),
                    }
                }
                0x02 => {
                    if bytes[2] == 0x00 && bytes[3] == AUTOCLICKER_HID_KEY {
                        ButtonAction::Autoclicker
                    } else {
                        ButtonAction::Keyboard {
                            modifiers: bytes[2],
                            hid_key: bytes[3],
                        }
                    }
                }
                0x03 => ButtonAction::ConsumerControl(u16::from_be_bytes([bytes[2], bytes[3]])),
                _ => ButtonAction::Raw(bytes),
            },
            0x90 => {
                if bytes[1] == 0x00 {
                    ButtonAction::Disabled
                } else if let Some(sp) = SpecialAction::from_code(bytes[1]) {
                    ButtonAction::Special(sp)
                } else {
                    ButtonAction::Raw(bytes)
                }
            }
            0xFF if bytes == [0xFF, 0xFF, 0xFF, 0xFF] => ButtonAction::Disabled,
            _ => ButtonAction::Raw(bytes),
        }
    }

    pub fn to_wire(&self) -> [u8; 4] {
        match *self {
            ButtonAction::MouseButton(n) => {
                let mask: u16 = match n {
                    1 => 0x0001,
                    2 => 0x0002,
                    3 => 0x0004,
                    4 => 0x0008,
                    5 => 0x0010,
                    _ => 0x0000,
                };
                let [hi, lo] = mask.to_be_bytes();
                [0x80, 0x01, hi, lo]
            }
            ButtonAction::Keyboard { modifiers, hid_key } => [0x80, 0x02, modifiers, hid_key],
            ButtonAction::ConsumerControl(usage) => {
                let [hi, lo] = usage.to_be_bytes();
                [0x80, 0x03, hi, lo]
            }
            ButtonAction::Special(sp) => [0x90, sp as u8, 0x00, 0x00],
            ButtonAction::Autoclicker => [0x80, 0x02, 0x00, AUTOCLICKER_HID_KEY],
            // HID_TYPE_NOOP (0x80, 0x00, 0x00, 0x00) disables the button cleanly in G304 firmware.
            ButtonAction::Disabled => [0x80, 0x00, 0x00, 0x00],
            ButtonAction::Raw(b) => b,
        }
    }

    pub fn label(&self) -> String {
        match *self {
            ButtonAction::MouseButton(1) => "Left Click".into(),
            ButtonAction::MouseButton(2) => "Right Click".into(),
            ButtonAction::MouseButton(3) => "Middle Click".into(),
            ButtonAction::MouseButton(4) => "Back (Mouse 4)".into(),
            ButtonAction::MouseButton(5) => "Forward (Mouse 5)".into(),
            ButtonAction::MouseButton(n) => format!("Mouse Button {n}"),
            ButtonAction::Keyboard { modifiers, hid_key } => format_keystroke(modifiers, hid_key),
            ButtonAction::ConsumerControl(0x00E9) => "Volume Up".into(),
            ButtonAction::ConsumerControl(0x00EA) => "Volume Down".into(),
            ButtonAction::ConsumerControl(0x00E2) => "Mute".into(),
            ButtonAction::ConsumerControl(0x00CD) => "Play / Pause".into(),
            ButtonAction::ConsumerControl(0x00B5) => "Next Track".into(),
            ButtonAction::ConsumerControl(0x00B6) => "Prev Track".into(),
            ButtonAction::ConsumerControl(u) => format!("Media 0x{u:04X}"),
            ButtonAction::Special(sp) => sp.label().into(),
            ButtonAction::Autoclicker => "Autoclicker (Toggle)".into(),
            ButtonAction::Disabled => "Disabled".into(),
            ButtonAction::Raw(b) => {
                format!("Raw {:02X} {:02X} {:02X} {:02X}", b[0], b[1], b[2], b[3])
            }
        }
    }
}

pub const G304_BUTTON_NAMES: [&str; NUM_G304_BUTTONS] = [
    "G1 — Left Click",
    "G2 — Right Click",
    "G3 — Middle Click",
    "G4 — Back (Thumb Rear)",
    "G5 — Forward (Thumb Front)",
    "G6 — Top DPI Button",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardProfileData {
    pub slot: u8, // 1..=5
    pub enabled: bool,
    pub name: String,
    pub report_rate_hz: u16,     // 125, 250, 500, 1000
    pub dpi_levels: Vec<u16>,    // 1..=5 stages, each 200..=12000 step 50
    pub default_dpi_index: u8,   // 0..dpi_levels.len()
    pub shift_dpi_index: u8,     // 0..dpi_levels.len()
    pub buttons: [ButtonAction; NUM_G304_BUTTONS],
    #[serde(default)]
    pub raw_template: Option<Vec<u8>>, // preserves untouched firmware fields (timeouts, etc.)
}

impl OnboardProfileData {
    /// Pre-seeded with the user's exact extracted G HUB Desktop settings.
    pub fn default_g304_user_seed() -> Self {
        Self {
            slot: 1,
            enabled: true,
            name: "Desktop".into(),
            report_rate_hz: 1000,
            dpi_levels: vec![400, 1200, 1600, 3200],
            default_dpi_index: 2, // 1600 DPI
            shift_dpi_index: 0,   // 400 DPI
            buttons: [
                ButtonAction::MouseButton(1),
                ButtonAction::MouseButton(2),
                ButtonAction::MouseButton(3),
                ButtonAction::MouseButton(4),
                ButtonAction::MouseButton(5),
                ButtonAction::Disabled, // G6 disabled per user's G HUB Desktop profile
            ],
            raw_template: None,
        }
    }

    pub fn factory_default(slot: u8) -> Self {
        Self {
            slot,
            enabled: slot == 1,
            name: format!("Profile {slot}"),
            report_rate_hz: 1000,
            dpi_levels: vec![400, 800, 1600, 3200],
            default_dpi_index: 1,
            shift_dpi_index: 0,
            buttons: [
                ButtonAction::MouseButton(1),
                ButtonAction::MouseButton(2),
                ButtonAction::MouseButton(3),
                ButtonAction::MouseButton(4),
                ButtonAction::MouseButton(5),
                ButtonAction::Special(SpecialAction::CycleDpi),
            ],
            raw_template: None,
        }
    }

    pub fn normalize(&mut self) {
        self.slot = self.slot.clamp(1, 5);
        self.report_rate_hz = match self.report_rate_hz {
            0..=187 => 125,
            188..=374 => 250,
            375..=749 => 500,
            _ => 1000,
        };
        if self.dpi_levels.is_empty() {
            self.dpi_levels.push(1600);
        }
        self.dpi_levels.truncate(NUM_DPI_SLOTS);
        for d in &mut self.dpi_levels {
            *d = snap_dpi(*d);
        }
        let max_idx = (self.dpi_levels.len() - 1) as u8;
        self.default_dpi_index = self.default_dpi_index.min(max_idx);
        self.shift_dpi_index = self.shift_dpi_index.min(max_idx);
        if self.name.chars().count() > 24 {
            self.name = self.name.chars().take(24).collect();
        }
        // Safety invariant: G1 (Left) and G2 (Right) can never be bound to Autoclicker.
        if self.buttons[0] == ButtonAction::Autoclicker {
            self.buttons[0] = ButtonAction::MouseButton(1);
        }
        if self.buttons[1] == ButtonAction::Autoclicker {
            self.buttons[1] = ButtonAction::MouseButton(2);
        }
    }

    pub fn active_dpi_value(&self) -> u16 {
        self.dpi_levels
            .get(self.default_dpi_index as usize)
            .copied()
            .unwrap_or(1600)
    }

    /// Parse a G304/G305 onboard memory profile sector (255 or 256 bytes).
    pub fn from_sector_bytes(
        slot: u8,
        enabled: bool,
        sector: &[u8],
        verify_crc: bool,
    ) -> Result<Self, HidppError> {
        let len = sector.len();
        if len < MIN_PROFILE_SECTOR_SIZE {
            return Err(HidppError::InvalidOnboardData(format!(
                "Sector too short: {len} bytes"
            )));
        }

        if verify_crc {
            let expected = u16::from_be_bytes([sector[len - 2], sector[len - 1]]);
            let actual = crc_ccitt(&sector[..len - 2]);
            if expected != actual {
                return Err(HidppError::InvalidOnboardData(format!(
                    "CRC mismatch on slot {slot}: stored 0x{expected:04X}, computed 0x{actual:04X}"
                )));
            }
        }

        let rate_ms = sector[0x00];
        let report_rate_hz = match rate_ms {
            1 => 1000,
            2 => 500,
            4 => 250,
            8 => 125,
            _ => 1000,
        };

        let default_dpi_index = sector[0x01];
        let shift_dpi_index = sector[0x02];

        let mut dpi_levels = Vec::new();
        for i in 0..NUM_DPI_SLOTS {
            let off = 0x03 + i * 2;
            let val = u16::from_le_bytes([sector[off], sector[off + 1]]);
            if val >= 100 && val <= 25600 {
                dpi_levels.push(val);
            }
        }
        if dpi_levels.is_empty() {
            dpi_levels = vec![400, 800, 1600, 3200];
        }

        let mut buttons = [
            ButtonAction::MouseButton(1),
            ButtonAction::MouseButton(2),
            ButtonAction::MouseButton(3),
            ButtonAction::MouseButton(4),
            ButtonAction::MouseButton(5),
            ButtonAction::Special(SpecialAction::CycleDpi),
        ];
        for i in 0..NUM_G304_BUTTONS {
            let off = 0x20 + i * 4;
            let raw = [sector[off], sector[off + 1], sector[off + 2], sector[off + 3]];
            buttons[i] = ButtonAction::from_wire(raw);
        }

        let name = decode_utf16le_name(&sector[0xA0..0xD0], slot);

        let mut profile = Self {
            slot,
            enabled,
            name,
            report_rate_hz,
            dpi_levels,
            default_dpi_index,
            shift_dpi_index,
            buttons,
            raw_template: Some(sector.to_vec()),
        };
        profile.normalize();
        Ok(profile)
    }

    /// Serialize into a G304/G305 onboard memory sector of `sector_size` bytes (e.g. 255 on G304)
    /// with big-endian CRC-16/CCITT-FALSE stored in the final 2 bytes.
    pub fn to_sector_bytes(&self, sector_size: usize) -> Vec<u8> {
        let size = sector_size.max(MIN_PROFILE_SECTOR_SIZE);
        let mut p = self.clone();
        p.normalize();

        let mut buf = vec![0xFFu8; size];
        if let Some(ref tpl) = p.raw_template {
            let copy_len = tpl.len().min(size);
            buf[..copy_len].copy_from_slice(&tpl[..copy_len]);
        } else {
            // Sensible G305/G304 defaults matching factory ROM layout:
            // profile color (cyan), power_mode, angle_snapping, timeouts
            buf[0x0D] = 0x00;
            buf[0x0E] = 0xFF;
            buf[0x0F] = 0xFF;
            buf[0x10] = 0xFF;
            buf[0x11] = 0x00;
            // powersave_timeout (60s) & poweroff_timeout (300s) defaults (big-endian)
            buf[0x1C] = 0x00;
            buf[0x1D] = 0x3C;
            buf[0x1E] = 0x01;
            buf[0x1F] = 0x2C;
        }

        // Report rate (ms interval)
        buf[0x00] = (1000 / p.report_rate_hz.max(125)) as u8;
        buf[0x01] = p.default_dpi_index;
        buf[0x02] = p.shift_dpi_index;

        // 5 DPI stages (little-endian u16; unused stages = 0x0000)
        for i in 0..NUM_DPI_SLOTS {
            let off = 0x03 + i * 2;
            let val = p.dpi_levels.get(i).copied().unwrap_or(0);
            let le = val.to_le_bytes();
            buf[off] = le[0];
            buf[off + 1] = le[1];
        }

        // Buttons G1..G6 at 0x20..0x38
        for i in 0..NUM_G304_BUTTONS {
            let off = 0x20 + i * 4;
            let wire = p.buttons[i].to_wire();
            buf[off..off + 4].copy_from_slice(&wire);
        }

        // UTF-16LE name at 0xA0..0xD0 (48 bytes = 24 chars, 0xFF padded)
        encode_utf16le_name(&p.name, &mut buf[0xA0..0xD0]);

        // CRC-16/CCITT-FALSE at [size - 2 .. size] (big-endian)
        let crc = crc_ccitt(&buf[..size - 2]);
        let [hi, lo] = crc.to_be_bytes();
        buf[size - 2] = hi;
        buf[size - 1] = lo;

        buf
    }
}

/// Build the profile directory sector (sector 0x0000) for `hw_profile_count` slots.
pub fn build_directory_sector(
    profiles: &[OnboardProfileData],
    hw_profile_count: usize,
    sector_size: usize,
) -> Vec<u8> {
    let size = sector_size.max(MIN_PROFILE_SECTOR_SIZE);
    let mut buf = vec![0xFFu8; size];
    for (i, p) in profiles.iter().take(hw_profile_count).enumerate() {
        let off = i * 4;
        buf[off] = 0x00;
        buf[off + 1] = (i + 1) as u8; // sector 0x0001..
        buf[off + 2] = if p.enabled { 0x01 } else { 0x00 };
        buf[off + 3] = 0x00;
    }
    let crc = crc_ccitt(&buf[..size - 2]);
    let [hi, lo] = crc.to_be_bytes();
    buf[size - 2] = hi;
    buf[size - 1] = lo;
    buf
}

#[derive(Debug, Clone, Copy)]
pub struct DirectoryEntry {
    #[allow(dead_code)]
    pub slot: u8,
    pub sector: u16,
    pub enabled: bool,
}

pub fn parse_directory_sector(data: &[u8], count: usize) -> Result<Vec<DirectoryEntry>, HidppError> {
    if data.len() < 4 {
        return Err(HidppError::InvalidOnboardData("Directory sector too small".into()));
    }
    let expected = u16::from_be_bytes([data[data.len() - 2], data[data.len() - 1]]);
    let actual = crc_ccitt(&data[..data.len() - 2]);
    if expected != actual {
        return Err(HidppError::InvalidOnboardData(format!(
            "Directory CRC mismatch: stored 0x{expected:04X}, computed 0x{actual:04X}"
        )));
    }
    let mut entries = Vec::new();
    for i in 0..count {
        let off = i * 4;
        if off + 4 > data.len() - 2 {
            break;
        }
        let addr = u16::from_be_bytes([data[off], data[off + 1]]);
        if addr == 0xFFFF {
            break;
        }
        entries.push(DirectoryEntry {
            slot: (i + 1) as u8,
            sector: addr,
            enabled: data[off + 2] != 0,
        });
    }
    Ok(entries)
}

pub fn snap_dpi(dpi: u16) -> u16 {
    let clamped = dpi.clamp(200, 12000);
    ((clamped + 25) / 50) * 50
}

fn decode_utf16le_name(bytes: &[u8], slot: u8) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let u = u16::from_le_bytes([chunk[0], chunk[1]]);
        if u == 0x0000 || u == 0xFFFF {
            break;
        }
        units.push(u);
    }
    let s = String::from_utf16_lossy(&units).trim().to_string();
    if s.is_empty() || s == "PROFILE_NAME_DEFAULT" {
        format!("Profile {slot}")
    } else {
        s
    }
}

fn encode_utf16le_name(name: &str, out: &mut [u8]) {
    out.fill(0xFF);
    let mut pos = 0;
    for unit in name.encode_utf16() {
        if pos + 2 > out.len() {
            break;
        }
        let le = unit.to_le_bytes();
        out[pos] = le[0];
        out[pos + 1] = le[1];
        pos += 2;
    }
}

/// Common USB HID keyboard usage codes for the button remapper UI.
pub const HID_KEY_CHOICES: &[(u8, &str)] = &[
    (0x04, "A"), (0x05, "B"), (0x06, "C"), (0x07, "D"), (0x08, "E"), (0x09, "F"),
    (0x0A, "G"), (0x0B, "H"), (0x0C, "I"), (0x0D, "J"), (0x0E, "K"), (0x0F, "L"),
    (0x10, "M"), (0x11, "N"), (0x12, "O"), (0x13, "P"), (0x14, "Q"), (0x15, "R"),
    (0x16, "S"), (0x17, "T"), (0x18, "U"), (0x19, "V"), (0x1A, "W"), (0x1B, "X"),
    (0x1C, "Y"), (0x1D, "Z"),
    (0x1E, "1"), (0x1F, "2"), (0x20, "3"), (0x21, "4"), (0x22, "5"),
    (0x23, "6"), (0x24, "7"), (0x25, "8"), (0x26, "9"), (0x27, "0"),
    (0x28, "Enter"), (0x29, "Esc"), (0x2A, "Backspace"), (0x2B, "Tab"), (0x2C, "Space"),
    (0x3A, "F1"), (0x3B, "F2"), (0x3C, "F3"), (0x3D, "F4"), (0x3E, "F5"), (0x3F, "F6"),
    (0x40, "F7"), (0x41, "F8"), (0x42, "F9"), (0x43, "F10"), (0x44, "F11"), (0x45, "F12"),
    (0x49, "Insert"), (0x4A, "Home"), (0x4B, "Page Up"), (0x4C, "Delete"),
    (0x4D, "End"), (0x4E, "Page Down"),
    (0x4F, "Right"), (0x50, "Left"), (0x51, "Down"), (0x52, "Up"),
];

pub fn format_keystroke(modifiers: u8, hid_key: u8) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if (modifiers & 0x01) != 0 || (modifiers & 0x10) != 0 {
        parts.push("Ctrl");
    }
    if (modifiers & 0x02) != 0 || (modifiers & 0x20) != 0 {
        parts.push("Shift");
    }
    if (modifiers & 0x04) != 0 || (modifiers & 0x40) != 0 {
        parts.push("Alt");
    }
    if (modifiers & 0x08) != 0 || (modifiers & 0x80) != 0 {
        parts.push("Win");
    }
    if hid_key != 0 {
        if let Some((_, name)) = HID_KEY_CHOICES.iter().find(|&&(k, _)| k == hid_key) {
            parts.push(name);
        } else {
            let prefix = if parts.is_empty() {
                String::new()
            } else {
                format!("{}+", parts.join("+"))
            };
            return format!("{prefix}Key(0x{hid_key:02X})");
        }
    }
    if parts.is_empty() {
        "Key(None)".into()
    } else {
        parts.join("+")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc_ccitt_standard_vector() {
        // Standard CRC-16/CCITT-FALSE check value for "123456789" is 0x29B1
        assert_eq!(crc_ccitt(b"123456789"), 0x29B1);
    }

    #[test]
    fn roundtrip_user_seed_profile_sector() {
        let original = OnboardProfileData::default_g304_user_seed();
        for size in [255usize, 256usize] {
            let bytes = original.to_sector_bytes(size);
            assert_eq!(bytes.len(), size);
            let parsed = OnboardProfileData::from_sector_bytes(1, true, &bytes, true).unwrap();
            assert_eq!(parsed.report_rate_hz, 1000);
            assert_eq!(parsed.dpi_levels, vec![400, 1200, 1600, 3200]);
            assert_eq!(parsed.default_dpi_index, 2);
            assert_eq!(parsed.shift_dpi_index, 0);
            assert_eq!(parsed.buttons[0], ButtonAction::MouseButton(1));
            assert_eq!(parsed.buttons[5], ButtonAction::Disabled);
            assert_eq!(parsed.name, "Desktop");
        }
    }

    #[test]
    fn roundtrip_directory_sector() {
        let profiles = vec![OnboardProfileData::default_g304_user_seed()];
        let dir = build_directory_sector(&profiles, 1, 255);
        assert_eq!(dir.len(), 255);
        let parsed = parse_directory_sector(&dir, 1).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].sector, 0x0001);
        assert!(parsed[0].enabled);
    }

    #[test]
    fn autoclicker_wire_roundtrip_and_g1_g2_guard() {
        let mut p = OnboardProfileData::default_g304_user_seed();
        p.buttons[0] = ButtonAction::Autoclicker; // disallowed on G1
        p.buttons[1] = ButtonAction::Autoclicker; // disallowed on G2
        p.buttons[5] = ButtonAction::Autoclicker; // allowed on G6
        p.normalize();
        assert_eq!(p.buttons[0], ButtonAction::MouseButton(1));
        assert_eq!(p.buttons[1], ButtonAction::MouseButton(2));
        assert_eq!(p.buttons[5], ButtonAction::Autoclicker);

        let bytes = p.to_sector_bytes(255);
        let parsed = OnboardProfileData::from_sector_bytes(1, true, &bytes, true).unwrap();
        assert_eq!(parsed.buttons[5], ButtonAction::Autoclicker);
    }

    #[test]
    fn dpi_snapping() {
        assert_eq!(snap_dpi(100), 200);
        assert_eq!(snap_dpi(1600), 1600);
        assert_eq!(snap_dpi(1624), 1600);
        assert_eq!(snap_dpi(1625), 1650);
        assert_eq!(snap_dpi(20000), 12000);
    }
}
