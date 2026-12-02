use std::collections::VecDeque;
use std::time::{Duration, Instant};

use hidapi::{HidApi, HidDevice};

use super::{G304_RECEIVER_PID, HidppError, LOGITECH_VID};

pub const REPORT_ID_SHORT: u8 = 0x10;
pub const REPORT_ID_LONG: u8 = 0x11;
pub const SHORT_LEN: usize = 7;
pub const LONG_LEN: usize = 20;

/// Software ID nibble (1..=15) used to tag our requests so we can distinguish
/// responses from unsolicited notifications (which have SW ID = 0).
const SW_ID: u8 = 0x0A;

/// An incoming HID++ notification (unsolicited event from receiver or mouse).
#[derive(Debug, Clone)]
pub struct HidppEvent {
    #[allow(dead_code)]
    pub report_id: u8,
    pub device_idx: u8,
    pub sub_id: u8,
    pub address: u8,
    pub params: [u8; 16],
}

impl HidppEvent {
    pub fn function_id(&self) -> u8 {
        (self.address >> 4) & 0x0F
    }
    pub fn sw_id(&self) -> u8 {
        self.address & 0x0F
    }
}

/// Low-level HID++ transport bound strictly to the Logitech G304 LIGHTSPEED receiver (046D:C53F).
/// Opens BOTH the long HID++ collection (0xFF00/0x0002, report 0x11) for HID++ 2.0 commands AND
/// the short HID++ collection (0xFF00/0x0001, report 0x10) so Windows delivers 7-byte HID++ 1.0
/// receiver wireless connect/disconnect (0x41) events!
pub struct HidppTransport {
    long_device: HidDevice,
    short_device: Option<HidDevice>,
    pub device_idx: u8,
    pub receiver_path: String,
    pub pending_events: VecDeque<HidppEvent>,
}

impl HidppTransport {
    /// Open the G304 LIGHTSPEED receiver (VID 0x046D, PID 0xC53F) HID++ vendor interfaces.
    pub fn open_g304() -> Result<Self, HidppError> {
        let api = HidApi::new()?;
        let mut long_info: Option<hidapi::DeviceInfo> = None;
        let mut short_info: Option<hidapi::DeviceInfo> = None;

        for info in api.device_list() {
            if info.vendor_id() == LOGITECH_VID && info.product_id() == G304_RECEIVER_PID {
                if info.usage_page() == 0xFF00 {
                    match info.usage() {
                        0x0002 if long_info.is_none() => long_info = Some(info.clone()),
                        0x0001 if short_info.is_none() => short_info = Some(info.clone()),
                        _ => {}
                    }
                }
            }
        }

        let primary_info = long_info
            .clone()
            .or_else(|| short_info.clone())
            .ok_or(HidppError::ReceiverNotFound)?;

        let path = primary_info.path().to_string_lossy().to_string();
        let long_device = primary_info.open_device(&api)?;
        let short_device = match (&long_info, &short_info) {
            (Some(_), Some(si)) => si.open_device(&api).ok(),
            _ => None,
        };

        let mut transport = Self {
            long_device,
            short_device,
            device_idx: 1, // G304 LIGHTSPEED receiver is 1:1 on slot 1
            receiver_path: path,
            pending_events: VecDeque::new(),
        };
        transport.drain_nonblocking();
        Ok(transport)
    }

    /// Ping a device index using HID++ 2.0 Root feature (0x00) fn 1 (ping) with a crisp timeout
    /// so sleeping mice don't stall the worker command queue.
    pub fn ping(&mut self, device_idx: u8) -> Result<(u8, u8), HidppError> {
        let prev = self.device_idx;
        self.device_idx = device_idx;
        let res = self.request_short_timeout(0x00, 0x01, [0x00, 0x00, 0xAA], Duration::from_millis(450));
        self.device_idx = prev;
        match res {
            Ok(resp) => Ok((resp[0], resp[1])),
            Err(e) => Err(e),
        }
    }

    /// Send a HID++ 2.0 short request (over 20-byte report 0x11) and wait for the matching response.
    pub fn request_short(
        &mut self,
        feature_idx: u8,
        fn_id: u8,
        params: [u8; 3],
    ) -> Result<[u8; 16], HidppError> {
        self.request_short_timeout(feature_idx, fn_id, params, Duration::from_millis(1200))
    }

    fn request_short_timeout(
        &mut self,
        feature_idx: u8,
        fn_id: u8,
        params: [u8; 3],
        timeout: Duration,
    ) -> Result<[u8; 16], HidppError> {
        let mut buf = [0u8; LONG_LEN];
        buf[0] = REPORT_ID_LONG;
        buf[1] = self.device_idx;
        buf[2] = feature_idx;
        buf[3] = ((fn_id & 0x0F) << 4) | SW_ID;
        buf[4] = params[0];
        buf[5] = params[1];
        buf[6] = params[2];

        self.send_and_wait(&buf, feature_idx, fn_id, timeout)
    }

    /// Send a HID++ 2.0 long request (20-byte report 0x11) and wait for the matching response.
    pub fn request_long(
        &mut self,
        feature_idx: u8,
        fn_id: u8,
        params: [u8; 16],
    ) -> Result<[u8; 16], HidppError> {
        let mut buf = [0u8; LONG_LEN];
        buf[0] = REPORT_ID_LONG;
        buf[1] = self.device_idx;
        buf[2] = feature_idx;
        buf[3] = ((fn_id & 0x0F) << 4) | SW_ID;
        buf[4..20].copy_from_slice(&params);

        self.send_and_wait(&buf, feature_idx, fn_id, Duration::from_millis(1500))
    }

    /// Enable receiver HID++ 1.0 wireless notifications on Register 0x00 (`parameters[1]` bit 0 = 0x01)
    /// using the short HID++ collection (`COL01`, report ID `0x10`) with read-modify-write so
    /// existing receiver flags are preserved.
    pub fn enable_receiver_notifications(&mut self) -> Result<(), HidppError> {
        let Some(ref short_dev) = self.short_device else {
            return Ok(());
        };

        // Step 1: Read current register 0x00 via GET_REGISTER (0x81) on receiver (0xFF)
        let get_req: [u8; SHORT_LEN] = [REPORT_ID_SHORT, 0xFF, 0x81, 0x00, 0x00, 0x00, 0x00];
        let mut reg_bytes = [0u8; 3];
        if short_dev.write(&get_req).is_ok() {
            let mut rbuf = [0u8; 32];
            let deadline = Instant::now() + Duration::from_millis(200);
            while Instant::now() < deadline {
                match short_dev.read_timeout(&mut rbuf, 40) {
                    Ok(n) if n >= SHORT_LEN && rbuf[0] == REPORT_ID_SHORT && rbuf[1] == 0xFF && rbuf[2] == 0x81 && rbuf[3] == 0x00 => {
                        reg_bytes.copy_from_slice(&rbuf[4..7]);
                        break;
                    }
                    Ok(0) => break,
                    _ => {}
                }
            }
        }

        // Step 2: Set Wireless Notifications bit (parameters[1] bit 0 = 0x01) while keeping
        // Software Present (parameters[1] bit 3) clear so receiver doesn't expect G HUB host mode.
        reg_bytes[1] |= 0x01;
        let set_req: [u8; SHORT_LEN] = [
            REPORT_ID_SHORT,
            0xFF,
            0x80, // SET_REGISTER
            0x00, // Register 0x00: Enable HID++ Reporting
            reg_bytes[0],
            reg_bytes[1],
            reg_bytes[2],
        ];
        let _ = short_dev.write(&set_req);

        // Drain the SET_REGISTER reply without failing
        let mut rbuf = [0u8; 32];
        let _ = short_dev.read_timeout(&mut rbuf, 50);
        Ok(())
    }

    /// Passively poll BOTH the short (`COL01` -> 0x41 RF connect/disconnect) and long (`COL02` ->
    /// HID++ 2.0 broadcasts) collections with zero outgoing USB traffic.
    pub fn poll_event(&mut self, timeout_ms: i32) -> Result<Option<HidppEvent>, HidppError> {
        self.poll_event_mode(timeout_ms, false)
    }

    /// Low-wakeup passive poll used while the daemon is in deep-idle sleep:
    /// - When `mouse_asleep` is true and `short_device` (`COL01`) is open, blocks up to
    ///   `timeout_ms` on `short_device` so an incoming `0x41` mouse-wake frame wakes the thread
    ///   immediately (<1 ms) while slashing idle CPU wakeups, then does a non-blocking drain of
    ///   `long_device` (`COL02`).
    /// - Otherwise splits `timeout_ms` evenly between `short_device` and `long_device`.
    pub fn poll_event_idle(
        &mut self,
        timeout_ms: i32,
        mouse_asleep: bool,
    ) -> Result<Option<HidppEvent>, HidppError> {
        self.poll_event_mode(timeout_ms, mouse_asleep)
    }

    fn poll_event_mode(
        &mut self,
        timeout_ms: i32,
        prefer_short_wake: bool,
    ) -> Result<Option<HidppEvent>, HidppError> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }

        let mut buf = [0u8; 64];
        let (short_slice, long_slice) = if self.short_device.is_some() {
            if prefer_short_wake {
                (timeout_ms.max(10), 0)
            } else {
                let half = (timeout_ms / 2).max(10);
                (half, (timeout_ms - half).max(10))
            }
        } else {
            (0, timeout_ms.max(10))
        };

        if let Some(ref short_dev) = self.short_device {
            let n = short_dev.read_timeout(&mut buf, short_slice)?;
            if n >= SHORT_LEN {
                if let Some(ev) = parse_event(&buf[..n]) {
                    return Ok(Some(ev));
                }
            }
        }

        let n = self.long_device.read_timeout(&mut buf, long_slice)?;
        if n >= SHORT_LEN {
            return Ok(parse_event(&buf[..n]));
        }
        Ok(None)
    }

    fn drain_nonblocking(&mut self) {
        let mut buf = [0u8; 64];
        for _ in 0..16 {
            match self.long_device.read_timeout(&mut buf, 1) {
                Ok(n) if n >= SHORT_LEN => {
                    if let Some(ev) = parse_event(&buf[..n]) {
                        if ev.sw_id() == 0 {
                            self.pending_events.push_back(ev);
                        }
                    }
                }
                _ => break,
            }
        }
        if let Some(ref short_dev) = self.short_device {
            for _ in 0..16 {
                match short_dev.read_timeout(&mut buf, 1) {
                    Ok(n) if n >= SHORT_LEN => {
                        if let Some(ev) = parse_event(&buf[..n]) {
                            if ev.sub_id == 0x41 || ev.sw_id() == 0 {
                                self.pending_events.push_back(ev);
                            }
                        }
                    }
                    _ => break,
                }
            }
        }
    }

    fn send_and_wait(
        &mut self,
        packet: &[u8; LONG_LEN],
        expected_feature: u8,
        expected_fn: u8,
        timeout: Duration,
    ) -> Result<[u8; 16], HidppError> {
        let write_res = self.long_device.write(packet);
        if let Err(e) = write_res {
            if packet[7..].iter().all(|&b| b == 0) {
                let mut short = [0u8; SHORT_LEN];
                short[0] = REPORT_ID_SHORT;
                short[1..7].copy_from_slice(&packet[1..7]);
                self.long_device.write(&short)?;
            } else {
                return Err(HidppError::Hid(e));
            }
        }

        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 64];

        while Instant::now() < deadline {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(150) as i32;
            let n = self.long_device.read_timeout(&mut buf, remaining.max(10))?;
            if n < SHORT_LEN {
                // Logitech receivers send HID++ 1.0 errors (sub_id == 0x8F, e.g. 0x08 asleep)
                // on the short collection (COL01 / report 0x10), not COL02. Drain non-blocking.
                if let Some(ref short_dev) = self.short_device {
                    let expected_addr = ((expected_fn & 0x0F) << 4) | SW_ID;
                    let mut sbuf = [0u8; 32];
                    for _ in 0..16 {
                        match short_dev.read_timeout(&mut sbuf, 0) {
                            Ok(sn) if sn >= SHORT_LEN && sbuf[0] == REPORT_ID_SHORT => {
                                if sbuf[2] == 0x8F
                                    && sbuf[1] == self.device_idx
                                    && sbuf[3] == expected_feature
                                    && sbuf[4] == expected_addr
                                {
                                    return Err(HidppError::ReceiverError(sbuf[5]));
                                }
                                if let Some(ev) = parse_event(&sbuf[..sn]) {
                                    if (ev.sub_id == 0x41 || ev.sw_id() == 0)
                                        && self.pending_events.len() < 128
                                    {
                                        self.pending_events.push_back(ev);
                                    }
                                }
                            }
                            _ => break,
                        }
                    }
                }
                continue;
            }
            let report_id = buf[0];
            if report_id != REPORT_ID_SHORT && report_id != REPORT_ID_LONG {
                continue;
            }

            let dev_idx = buf[1];
            let sub_id = buf[2];
            let addr = buf[3];

            // HID++ 1.0 receiver error: sub_id == 0x8F (match our exact in-flight request)
            if sub_id == 0x8F
                && dev_idx == self.device_idx
                && buf[3] == expected_feature
                && buf[4] == (((expected_fn & 0x0F) << 4) | SW_ID)
            {
                let err_code = buf[5];
                return Err(HidppError::ReceiverError(err_code));
            }

            // HID++ 2.0 device error: sub_id == 0xFF
            if sub_id == 0xFF && dev_idx == self.device_idx {
                let err_feat = buf[3];
                let err_addr = buf[4];
                let err_code = buf[5];
                if err_feat == expected_feature && ((err_addr >> 4) & 0x0F) == expected_fn {
                    return Err(HidppError::from_hidpp20_code(
                        err_feat,
                        expected_fn,
                        err_code,
                    ));
                }
            }

            // Match our response
            if dev_idx == self.device_idx
                && sub_id == expected_feature
                && ((addr >> 4) & 0x0F) == expected_fn
                && (addr & 0x0F) == SW_ID
            {
                let mut out = [0u8; 16];
                let payload_len = (n - 4).min(16);
                out[..payload_len].copy_from_slice(&buf[4..4 + payload_len]);
                return Ok(out);
            }

            // Unsolicited notification — save for passive listener
            if let Some(ev) = parse_event(&buf[..n]) {
                if ev.sw_id() == 0 && self.pending_events.len() < 128 {
                    self.pending_events.push_back(ev);
                }
            }
        }

        Err(HidppError::Timeout)
    }
}

fn parse_event(buf: &[u8]) -> Option<HidppEvent> {
    if buf.len() < SHORT_LEN {
        return None;
    }
    let report_id = buf[0];
    if report_id != REPORT_ID_SHORT && report_id != REPORT_ID_LONG {
        return None;
    }
    let mut params = [0u8; 16];
    let payload_len = (buf.len() - 4).min(16);
    params[..payload_len].copy_from_slice(&buf[4..4 + payload_len]);
    Some(HidppEvent {
        report_id,
        device_idx: buf[1],
        sub_id: buf[2],
        address: buf[3],
        params,
    })
}
