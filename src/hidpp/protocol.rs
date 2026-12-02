use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::onboard::{
    MIN_PROFILE_SECTOR_SIZE, OnboardMode, OnboardProfileData, OnboardProfilesInfo, ROM_DIR_SECTOR,
    USER_DIR_SECTOR, build_directory_sector, parse_directory_sector,
};
use super::transport::{HidppEvent, HidppTransport};
use super::HidppError;
use crate::config::PowerMode;

// Standard HID++ 2.0 Feature IDs
pub const FEAT_ROOT: u16 = 0x0000;
pub const FEAT_FEATURE_SET: u16 = 0x0001;
pub const FEAT_DEVICE_FW_INFO: u16 = 0x0003;
pub const FEAT_DEVICE_NAME: u16 = 0x0005;
pub const FEAT_BATTERY_STATUS: u16 = 0x1000;
pub const FEAT_BATTERY_VOLTAGE: u16 = 0x1001;
pub const FEAT_UNIFIED_BATTERY: u16 = 0x1004;
pub const FEAT_WIRELESS_DEVICE_STATUS: u16 = 0x1D4B;
pub const FEAT_ADJUSTABLE_DPI: u16 = 0x2201;
pub const FEAT_ADJUSTABLE_REPORT_RATE: u16 = 0x8060;
pub const FEAT_MODE_STATUS: u16 = 0x8090;
pub const FEAT_ONBOARD_PROFILES: u16 = 0x8100;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatteryInfo {
    pub percent: Option<u8>,
    pub voltage_mv: Option<u16>,
    pub level_label: String,
    pub charging: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DpiSensorInfo {
    pub current_dpi: u16,
    pub default_dpi: u16,
    pub min_dpi: u16,
    pub max_dpi: u16,
    pub step_dpi: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceSnapshot {
    pub name: String,
    pub firmware: String,
    pub protocol_version: String,
    pub device_idx: u8,
    pub features: Vec<(u16, u8)>,
    pub battery: Option<BatteryInfo>,
    pub power_mode: Option<PowerMode>,
    pub onboard_mode: Option<OnboardMode>,
    pub active_profile_slot: Option<u8>, // 1..=5
    pub active_dpi_index: Option<u8>,    // 0..=4
    pub live_dpi: Option<DpiSensorInfo>,
    pub report_rate_hz: Option<u16>,
    pub supported_rates_hz: Vec<u16>,
    pub onboard_info: Option<OnboardProfilesInfo>,
    pub onboard_profiles: Vec<OnboardProfileData>,
}

/// High-level HID++ 2.0 session for a connected Logitech G304 mouse.
pub struct G304Device {
    pub transport: HidppTransport,
    pub feature_map: HashMap<u16, u8>,
    pub reverse_feature_map: HashMap<u8, u16>,
    pub protocol_major: u8,
    pub protocol_minor: u8,
}

impl G304Device {
    pub fn connect() -> Result<Self, HidppError> {
        let mut transport = HidppTransport::open_g304()?;
        let _ = transport.enable_receiver_notifications();

        let (major, minor) = transport.ping(transport.device_idx)?;

        let mut dev = Self {
            transport,
            feature_map: HashMap::new(),
            reverse_feature_map: HashMap::new(),
            protocol_major: major,
            protocol_minor: minor,
        };
        dev.feature_map.insert(FEAT_ROOT, 0x00);
        dev.reverse_feature_map.insert(0x00, FEAT_ROOT);
        dev.enumerate_features()?;
        Ok(dev)
    }

    pub fn feature_idx(&self, feature_id: u16) -> Result<u8, HidppError> {
        self.feature_map
            .get(&feature_id)
            .copied()
            .ok_or(HidppError::UnsupportedFeature(feature_id))
    }

    pub fn feature_id_for_index(&self, idx: u8) -> Option<u16> {
        self.reverse_feature_map.get(&idx).copied()
    }

    fn enumerate_features(&mut self) -> Result<(), HidppError> {
        // Resolve 0x0001 FeatureSet via Root (0x00) fn 0 (getFeature)
        let [hi, lo] = FEAT_FEATURE_SET.to_be_bytes();
        let resp = self.transport.request_short(0x00, 0x00, [hi, lo, 0x00])?;
        let fset_idx = resp[0];
        if fset_idx == 0 {
            return Ok(());
        }
        self.feature_map.insert(FEAT_FEATURE_SET, fset_idx);
        self.reverse_feature_map.insert(fset_idx, FEAT_FEATURE_SET);

        // fn 0: getCount
        let count_resp = self.transport.request_short(fset_idx, 0x00, [0, 0, 0])?;
        let count = count_resp[0];

        // fn 1: getFeatureID(index)
        for i in 1..=count {
            if let Ok(r) = self.transport.request_short(fset_idx, 0x01, [i, 0, 0]) {
                let fid = u16::from_be_bytes([r[0], r[1]]);
                if fid != 0 {
                    self.feature_map.insert(fid, i);
                    self.reverse_feature_map.insert(i, fid);
                }
            }
        }
        Ok(())
    }

    pub fn get_device_name(&mut self) -> Result<String, HidppError> {
        let idx = self.feature_idx(FEAT_DEVICE_NAME)?;
        let r0 = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
        let total_len = r0[0] as usize;
        let mut bytes = Vec::with_capacity(total_len);
        let mut offset = 0usize;
        while offset < total_len {
            let chunk = self
                .transport
                .request_short(idx, 0x01, [offset as u8, 0, 0])?;
            let take = (total_len - offset).min(16);
            bytes.extend_from_slice(&chunk[..take]);
            offset += take;
        }
        Ok(String::from_utf8_lossy(&bytes)
            .trim_end_matches('\0')
            .to_string())
    }

    pub fn get_firmware_version(&mut self) -> Result<String, HidppError> {
        let idx = self.feature_idx(FEAT_DEVICE_FW_INFO)?;
        let count_resp = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
        let entity_count = count_resp[0].min(8);
        for e in 0..entity_count {
            if let Ok(r) = self.transport.request_short(idx, 0x01, [e, 0, 0]) {
                // Entity type 0 = main application firmware
                if (r[0] & 0x0F) == 0 {
                    let prefix = String::from_utf8_lossy(&r[1..4]).trim().to_string();
                    let major = bcd(r[4]);
                    let minor = bcd(r[5]);
                    let build = u16::from_be_bytes([r[6], r[7]]);
                    return Ok(format!("{prefix}{major:02}.{minor:02}.B{build:04X}"));
                }
            }
        }
        Ok("Unknown".into())
    }

    pub fn get_battery(&mut self) -> Result<BatteryInfo, HidppError> {
        // Prefer 0x1004 UnifiedBattery, then 0x1000 BatteryStatus, then 0x1001 BatteryVoltage
        if let Ok(idx) = self.feature_idx(FEAT_UNIFIED_BATTERY) {
            let r = self.transport.request_short(idx, 0x01, [0, 0, 0])?;
            let pct = r[0];
            let level_flags = r[1];
            let status = r[2];
            let charging = matches!(status, 1 | 2 | 3);
            let label = if pct > 0 && pct <= 100 {
                format!("{pct}%")
            } else if (level_flags & 0x08) != 0 {
                "Full".into()
            } else if (level_flags & 0x04) != 0 {
                "Good".into()
            } else if (level_flags & 0x02) != 0 {
                "Low".into()
            } else {
                "Critical".into()
            };
            return Ok(BatteryInfo {
                percent: if pct > 0 && pct <= 100 {
                    Some(pct)
                } else {
                    None
                },
                voltage_mv: None,
                level_label: label,
                charging,
            });
        }

        if let Ok(idx) = self.feature_idx(FEAT_BATTERY_STATUS) {
            let r = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
            let pct = r[0].min(100);
            let charging = matches!(r[2], 1 | 2 | 3);
            return Ok(BatteryInfo {
                percent: Some(pct),
                voltage_mv: None,
                level_label: format!("{pct}%"),
                charging,
            });
        }

        if let Ok(idx) = self.feature_idx(FEAT_BATTERY_VOLTAGE) {
            let r = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
            let mv = u16::from_be_bytes([r[0], r[1]]);
            let flags = r[2];
            let charging = (flags & 0x80) != 0;
            // Approximate AA battery percentage from voltage (1.05V..1.55V alkaline/lithium curve)
            let approx_pct = voltage_to_aa_percent(mv);
            return Ok(BatteryInfo {
                percent: Some(approx_pct),
                voltage_mv: Some(mv),
                level_label: format!("{approx_pct}% ({:.2}V)", mv as f32 / 1000.0),
                charging,
            });
        }

        Err(HidppError::UnsupportedFeature(FEAT_BATTERY_STATUS))
    }

    pub fn get_power_mode(&mut self) -> Result<PowerMode, HidppError> {
        let idx = self.feature_idx(FEAT_MODE_STATUS)?;
        let r = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
        if (r[0] & 0x01) != 0 {
            Ok(PowerMode::Performance)
        } else {
            Ok(PowerMode::Endurance)
        }
    }

    pub fn set_power_mode(&mut self, mode: PowerMode) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_MODE_STATUS)?;
        let mut params = [0u8; 16];
        params[0] = match mode {
            PowerMode::Performance => 0x01,
            PowerMode::Endurance => 0x00,
        };
        params[1] = 0x00;
        params[2] = 0x01; // changed_mask0 = bit 0 ONLY (G304 rejects changed_mask1!)
        params[3] = 0x00;
        self.transport.request_long(idx, 0x01, params)?;
        Ok(())
    }

    pub fn get_report_rate(&mut self) -> Result<(u16, Vec<u16>), HidppError> {
        let idx = self.feature_idx(FEAT_ADJUSTABLE_REPORT_RATE)?;
        let list_r = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
        let flags = list_r[0];
        let mut supported = Vec::new();
        // Bit 0 = 1ms (1000Hz), bit 1 = 2ms (500Hz), bit 2 = 3ms, bit 3 = 4ms (250Hz), bit 7 = 8ms (125Hz)
        for (bit, hz) in [(7, 125u16), (3, 250), (1, 500), (0, 1000)] {
            if (flags & (1 << bit)) != 0 {
                supported.push(hz);
            }
        }
        let cur_r = self.transport.request_short(idx, 0x01, [0, 0, 0])?;
        let ms = cur_r[0];
        let hz = match ms {
            1 => 1000,
            2 => 500,
            4 => 250,
            8 => 125,
            other if other > 0 => 1000 / (other as u16),
            _ => 1000,
        };
        Ok((hz, supported))
    }

    pub fn set_report_rate(&mut self, hz: u16) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ADJUSTABLE_REPORT_RATE)?;
        let ms: u8 = match hz {
            1000 => 1,
            500 => 2,
            250 => 4,
            125 => 8,
            _ => return Err(HidppError::InvalidArgument(format!("Unsupported rate: {hz} Hz"))),
        };
        self.transport.request_short(idx, 0x02, [ms, 0, 0])?;
        Ok(())
    }

    pub fn get_dpi(&mut self) -> Result<DpiSensorInfo, HidppError> {
        let idx = self.feature_idx(FEAT_ADJUSTABLE_DPI)?;
        let list_r = self.transport.request_short(idx, 0x01, [0, 0, 0])?;
        let mut min_dpi = u16::MAX;
        let mut max_dpi = 0u16;
        let mut step_dpi = 50u16;
        let mut i = 1usize;
        while i + 1 < 16 {
            let val = u16::from_be_bytes([list_r[i], list_r[i + 1]]);
            if val == 0 {
                break;
            }
            if val > 0xE000 {
                step_dpi = val - 0xE000;
            } else {
                min_dpi = min_dpi.min(val);
                max_dpi = max_dpi.max(val);
            }
            i += 2;
        }
        if min_dpi == u16::MAX {
            min_dpi = 200;
            max_dpi = 12000;
        }

        let cur_r = self.transport.request_short(idx, 0x02, [0, 0, 0])?;
        let current_dpi = u16::from_be_bytes([cur_r[1], cur_r[2]]);
        let default_dpi = u16::from_be_bytes([cur_r[3], cur_r[4]]);

        Ok(DpiSensorInfo {
            current_dpi,
            default_dpi,
            min_dpi,
            max_dpi,
            step_dpi,
        })
    }

    pub fn set_live_dpi(&mut self, dpi: u16) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ADJUSTABLE_DPI)?;
        let [hi, lo] = dpi.to_be_bytes();
        self.transport.request_short(idx, 0x03, [0, hi, lo])?;
        Ok(())
    }

    // --- 0x8100 Onboard Profiles ---

    pub fn get_onboard_info(&mut self) -> Result<OnboardProfilesInfo, HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let r = self.transport.request_short(idx, 0x00, [0, 0, 0])?;
        Ok(OnboardProfilesInfo::parse(&r))
    }

    pub fn get_onboard_mode(&mut self) -> Result<OnboardMode, HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let r = self.transport.request_short(idx, 0x02, [0, 0, 0])?;
        OnboardMode::from_u8(r[0]).ok_or_else(|| {
            HidppError::InvalidOnboardData(format!("Unknown onboard mode byte 0x{:02X}", r[0]))
        })
    }

    pub fn set_onboard_mode(&mut self, mode: OnboardMode) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        self.transport.request_short(idx, 0x01, [mode as u8, 0, 0])?;
        Ok(())
    }

    pub fn get_current_profile(&mut self) -> Result<Option<u8>, HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let r = self.transport.request_short(idx, 0x04, [0, 0, 0])?;
        let slot = r[1];
        if slot == 0 {
            Ok(None)
        } else {
            Ok(Some(slot))
        }
    }

    pub fn set_current_profile(&mut self, slot: u8) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        self.transport.request_short(idx, 0x03, [0x00, slot, 0x00])?;
        Ok(())
    }

    pub fn get_current_dpi_index(&mut self) -> Result<u8, HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let r = self.transport.request_short(idx, 0x0B, [0, 0, 0])?;
        Ok(r[0])
    }

    pub fn set_current_dpi_index(&mut self, dpi_index: u8) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        self.transport
            .request_short(idx, 0x0C, [dpi_index.min(4), 0, 0])?;
        Ok(())
    }

    pub fn read_onboard_sector(
        &mut self,
        sector: u16,
        sector_size: usize,
    ) -> Result<Vec<u8>, HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let [s_hi, s_lo] = sector.to_be_bytes();
        let mut out = Vec::with_capacity(sector_size);
        let mut offset = 0usize;
        while offset < sector_size {
            // G304/G305 firmware (sector_size = 255) returns ERR_INVALID_ARGUMENT if
            // offset + 16 > sector_size. Clamp read_offset to sector_size - 16 and slice the tail.
            let remaining = sector_size - offset;
            let (read_offset, slice_start) = if remaining < 16 && sector_size >= 16 {
                (sector_size - 16, 16 - remaining)
            } else {
                (offset, 0)
            };
            let [o_hi, o_lo] = (read_offset as u16).to_be_bytes();
            let mut params = [0u8; 16];
            params[0] = s_hi;
            params[1] = s_lo;
            params[2] = o_hi;
            params[3] = o_lo;
            let chunk = self.transport.request_long(idx, 0x05, params)?;
            let take = remaining.min(16);
            out.extend_from_slice(&chunk[slice_start..slice_start + take]);
            offset += take;
        }
        Ok(out)
    }

    pub fn write_onboard_sector(&mut self, sector: u16, data: &[u8]) -> Result<(), HidppError> {
        let idx = self.feature_idx(FEAT_ONBOARD_PROFILES)?;
        let [s_hi, s_lo] = sector.to_be_bytes();
        let [len_hi, len_lo] = (data.len() as u16).to_be_bytes();

        // fn 6: memoryAddrWrite(sector_be16, offset_be16=0, length_be16)
        let mut start_params = [0u8; 16];
        start_params[0] = s_hi;
        start_params[1] = s_lo;
        start_params[2] = 0x00;
        start_params[3] = 0x00;
        start_params[4] = len_hi;
        start_params[5] = len_lo;
        self.transport.request_long(idx, 0x06, start_params)?;

        // fn 7: memoryWrite (16 bytes per chunk; final chunk padded with 0xFF if <16)
        for chunk in data.chunks(16) {
            let mut params = [0xFFu8; 16];
            params[..chunk.len()].copy_from_slice(chunk);
            if let Err(e) = self.transport.request_long(idx, 0x07, params) {
                // On non-disconnect errors, attempt fn 8 (memoryWriteEnd) so the device
                // doesn't stay stuck inside an open flash write transaction.
                if !e.is_disconnected() {
                    let _ = self.transport.request_short(idx, 0x08, [0, 0, 0]);
                }
                return Err(e);
            }
        }

        // fn 8: memoryWriteEnd
        self.transport.request_short(idx, 0x08, [0, 0, 0])?;
        Ok(())
    }

    /// Read all hardware onboard profiles from user flash, cleanly handling the G305/G304 ROM
    /// fallback quirk when user sectors have never been written before (ERR_INVALID_ARGUMENT or bad CRC).
    pub fn read_all_onboard_profiles(
        &mut self,
        info: &OnboardProfilesInfo,
    ) -> Result<Vec<OnboardProfileData>, HidppError> {
        let count = (info.profile_count as usize).clamp(1, 5);
        let sector_size = (info.sector_size as usize).max(MIN_PROFILE_SECTOR_SIZE);

        let user_entries = match self.read_onboard_sector(USER_DIR_SECTOR, sector_size) {
            Ok(dir_bytes) => parse_directory_sector(&dir_bytes, count).ok(),
            Err(_) => None, // G305/G304 quirk: throws InvalidArgument if user sector is unwritten
        };

        let mut profiles = Vec::with_capacity(count);
        for i in 0..count {
            let slot = (i + 1) as u8;
            let rom_sector = ROM_DIR_SECTOR | (slot as u16);

            let parsed_user = user_entries.as_ref().and_then(|entries| {
                let entry = entries.get(i)?;
                let sec_bytes = self.read_onboard_sector(entry.sector, sector_size).ok()?;
                OnboardProfileData::from_sector_bytes(slot, entry.enabled, &sec_bytes, true).ok()
            });

            if let Some(p) = parsed_user {
                profiles.push(p);
                continue;
            }

            // Fallback to factory ROM profile (ROM sectors don't necessarily carry a valid user CRC)
            if let Ok(rom_bytes) = self.read_onboard_sector(rom_sector, sector_size) {
                if let Ok(p) =
                    OnboardProfileData::from_sector_bytes(slot, slot == 1, &rom_bytes, false)
                {
                    profiles.push(p);
                    continue;
                }
            }

            profiles.push(OnboardProfileData::factory_default(slot));
        }

        Ok(profiles)
    }

    /// Flash profiles + directory to G304 flash memory respecting exact hardware `profile_count`
    /// and `sector_size` (1 slot, 255 bytes on G304), activate Onboard Mode, set `power_mode`,
    /// and verify readback CRC of the flashed sector.
    pub fn flash_and_activate(
        &mut self,
        profiles: &[OnboardProfileData],
        selected_preset_slot: u8,
        power_mode: PowerMode,
    ) -> Result<OnboardProfileData, HidppError> {
        let info = self.get_onboard_info()?;
        let hw_count = (info.profile_count as usize).clamp(1, 5);
        let sector_size = (info.sector_size as usize).max(MIN_PROFILE_SECTOR_SIZE);
        let preset_idx = (selected_preset_slot.clamp(1, 5) - 1) as usize;

        // 1. Set Performance/Endurance mode first (unlocks 1000/500/250 Hz in Performance mode)
        if self.feature_idx(FEAT_MODE_STATUS).is_ok() {
            self.set_power_mode(power_mode)?;
        }

        // 2. Build the exact hardware profile list (if hw_count == 1 like G304, flash the chosen preset to HW Slot 1)
        let (hw_profiles, hw_active_slot): (Vec<OnboardProfileData>, u8) = if hw_count == 1 {
            let mut chosen = profiles
                .get(preset_idx)
                .or_else(|| profiles.first())
                .cloned()
                .unwrap_or_else(OnboardProfileData::default_g304_user_seed);
            chosen.slot = 1;
            chosen.enabled = true;
            (vec![chosen], 1)
        } else {
            let mut list: Vec<OnboardProfileData> = profiles.iter().take(hw_count).cloned().collect();
            while list.len() < hw_count {
                let s = (list.len() + 1) as u8;
                let mut p = OnboardProfileData::factory_default(s);
                p.enabled = false;
                list.push(p);
            }
            let active = selected_preset_slot.clamp(1, hw_count as u8);
            if let Some(p) = list.get_mut((active - 1) as usize) {
                p.enabled = true;
            }
            (list, active)
        };

        // 3. Write each hardware profile sector (0x0001..=hw_count)
        for (i, prof) in hw_profiles.iter().enumerate() {
            let sector_id = (i + 1) as u16;
            let sector_buf = prof.to_sector_bytes(sector_size);
            self.write_onboard_sector(sector_id, &sector_buf)?;
        }

        // 4. Write directory sector 0x0000
        let dir = build_directory_sector(&hw_profiles, hw_count, sector_size);
        self.write_onboard_sector(USER_DIR_SECTOR, &dir)?;

        // 5. Switch to Onboard Mode & select active slot + default DPI index
        self.set_onboard_mode(OnboardMode::Onboard)?;
        self.set_current_profile(hw_active_slot)?;
        if let Some(active) = hw_profiles.get((hw_active_slot - 1) as usize) {
            let _ = self.set_current_dpi_index(active.default_dpi_index);
        }

        // 6. Readback verification of BOTH directory sector (0x0000) AND active profile sector
        let dir_readback = self.read_onboard_sector(USER_DIR_SECTOR, sector_size)?;
        let dir_entries = parse_directory_sector(&dir_readback, hw_count)?;
        if !dir_entries
            .iter()
            .any(|e| e.sector == (hw_active_slot as u16) && e.enabled)
        {
            return Err(HidppError::InvalidOnboardData(format!(
                "Directory sector 0x0000 readback missing enabled entry for slot {hw_active_slot}"
            )));
        }
        let readback = self.read_onboard_sector(hw_active_slot as u16, sector_size)?;
        let verified = OnboardProfileData::from_sector_bytes(hw_active_slot, true, &readback, true)?;
        Ok(verified)
    }

    pub fn read_snapshot(&mut self) -> Result<DeviceSnapshot, HidppError> {
        let name = self
            .get_device_name()
            .unwrap_or_else(|_| "Logitech G304 / G305".into());
        let firmware = self
            .get_firmware_version()
            .unwrap_or_else(|_| "Unknown".into());
        let battery = self.get_battery().ok();
        let power_mode = self.get_power_mode().ok();
        let onboard_mode = self.get_onboard_mode().ok();
        let active_profile_slot = self.get_current_profile().ok().flatten();
        let active_dpi_index = self.get_current_dpi_index().ok();
        let live_dpi = self.get_dpi().ok();
        let (report_rate_hz, supported_rates_hz) = match self.get_report_rate() {
            Ok((hz, list)) => (Some(hz), list),
            Err(_) => (None, Vec::new()),
        };
        let onboard_info = self.get_onboard_info().ok();
        let onboard_profiles = match &onboard_info {
            Some(info) => self.read_all_onboard_profiles(info).unwrap_or_default(),
            None => Vec::new(),
        };

        let mut features: Vec<(u16, u8)> = self.feature_map.iter().map(|(&k, &v)| (k, v)).collect();
        features.sort_by_key(|&(_, idx)| idx);

        Ok(DeviceSnapshot {
            name,
            firmware,
            protocol_version: format!("{}.{}", self.protocol_major, self.protocol_minor),
            device_idx: self.transport.device_idx,
            features,
            battery,
            power_mode,
            onboard_mode,
            active_profile_slot,
            active_dpi_index,
            live_dpi,
            report_rate_hz,
            supported_rates_hz,
            onboard_info,
            onboard_profiles,
        })
    }

    pub fn poll_event(&mut self, timeout_ms: i32) -> Result<Option<HidppEvent>, HidppError> {
        self.transport.poll_event(timeout_ms)
    }

    pub fn poll_event_idle(
        &mut self,
        timeout_ms: i32,
        mouse_asleep: bool,
    ) -> Result<Option<HidppEvent>, HidppError> {
        self.transport.poll_event_idle(timeout_ms, mouse_asleep)
    }
}

fn bcd(b: u8) -> u8 {
    ((b >> 4) * 10) + (b & 0x0F)
}

fn voltage_to_aa_percent(mv: u16) -> u8 {
    // Typical single AA alkaline/NiMH discharge curve on G304/G305
    const CURVE: &[(u16, u8)] = &[
        (1500, 100),
        (1400, 90),
        (1320, 75),
        (1250, 55),
        (1200, 35),
        (1150, 20),
        (1100, 10),
        (1050, 5),
        (950, 0),
    ];
    if mv >= CURVE[0].0 {
        return 100;
    }
    for w in CURVE.windows(2) {
        let (v_hi, p_hi) = w[0];
        let (v_lo, p_lo) = w[1];
        if mv >= v_lo {
            let num = (mv - v_lo) as u32 * (p_hi - p_lo) as u32;
            let den = (v_hi - v_lo) as u32;
            return p_lo + (num / den) as u8;
        }
    }
    0
}
