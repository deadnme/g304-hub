use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::Local;
use serde::{Deserialize, Serialize};

use crate::autoclicker::AutoclickerHandle;
use crate::config::{AppConfig, ConnectionEvent, EventKind, PowerMode, load_events, save_events};
use crate::hidpp::onboard::{OnboardMode, OnboardProfileData};
use crate::hidpp::protocol::{
    DeviceSnapshot, FEAT_MODE_STATUS, FEAT_ONBOARD_PROFILES, FEAT_WIRELESS_DEVICE_STATUS,
    G304Device,
};
use crate::system::{self, SystemDiagnostics};
use crate::tray::{TrayController, TraySnapshot, TrayVisualState};

#[derive(Debug, Clone)]
pub enum WorkerCommand {
    Refresh,
    RefreshDiagnostics,
    HardenReceiver,
    FlashProfiles {
        profiles: Vec<OnboardProfileData>,
        active_slot: u8,
        power_mode: PowerMode,
    },
    SetPowerMode {
        mode: PowerMode,
        persist: bool,
    },
    SetActiveDpiIndex(u8),
    UpdateConfigFlags {
        enforce_performance_on_reconnect: bool,
        desired_power_mode: PowerMode,
        low_battery_alert_enabled: bool,
        low_battery_threshold_pct: u8,
    },
    ClearEventLog,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedDeviceState {
    pub connected: bool,
    pub status_message: String,
    pub last_error: Option<String>,
    pub snapshot: Option<DeviceSnapshot>,
    pub diagnostics: SystemDiagnostics,
    pub events: Vec<ConnectionEvent>,
    pub disconnect_count_session: u32,
    pub last_battery_check: Option<chrono::DateTime<Local>>,
    pub desired_power_mode: PowerMode,
    pub busy: bool,
    #[serde(default)]
    pub deep_idle: bool,
}

impl Default for SharedDeviceState {
    fn default() -> Self {
        Self {
            connected: false,
            status_message: "Connecting to G304 receiver...".into(),
            last_error: None,
            snapshot: None,
            diagnostics: SystemDiagnostics::default(),
            events: load_events(),
            disconnect_count_session: 0,
            last_battery_check: None,
            desired_power_mode: PowerMode::Performance,
            busy: false,
            deep_idle: false,
        }
    }
}

pub type StateNotifier = Arc<dyn Fn() + Send + Sync>;

pub struct WorkerHandle {
    pub tx: Sender<WorkerCommand>,
    pub state: Arc<Mutex<SharedDeviceState>>,
    notifier_slot: Arc<Mutex<Option<StateNotifier>>>,
    tray_slot: Arc<Mutex<Option<TrayController>>>,
}

impl WorkerHandle {
    pub fn spawn(
        initial_cfg: &AppConfig,
        gui_connected: Arc<AtomicBool>,
        autoclicker: AutoclickerHandle,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut init_state = SharedDeviceState::default();
        init_state.desired_power_mode = initial_cfg.desired_power_mode;
        let state = Arc::new(Mutex::new(init_state));
        let notifier_slot: Arc<Mutex<Option<StateNotifier>>> = Arc::new(Mutex::new(None));
        let tray_slot: Arc<Mutex<Option<TrayController>>> = Arc::new(Mutex::new(None));

        let state_bg = Arc::clone(&state);
        let notifier_bg = Arc::clone(&notifier_slot);
        let tray_bg = Arc::clone(&tray_slot);
        let flags = WorkerFlags {
            enforce_perf_on_reconnect: initial_cfg.enforce_performance_mode_on_reconnect,
            desired_mode: initial_cfg.desired_power_mode,
            low_bat_enabled: initial_cfg.low_battery_alert_enabled,
            low_bat_threshold: initial_cfg.low_battery_threshold_pct,
        };

        thread::Builder::new()
            .name("g304-hidpp-worker".into())
            .spawn(move || {
                run_worker_loop(
                    rx,
                    state_bg,
                    notifier_bg,
                    tray_bg,
                    gui_connected,
                    autoclicker,
                    flags,
                );
            })
            .expect("failed to spawn HID++ worker thread");

        Self {
            tx,
            state,
            notifier_slot,
            tray_slot,
        }
    }

    pub fn set_state_notifier(&self, notifier: StateNotifier) {
        if let Ok(mut guard) = self.notifier_slot.lock() {
            *guard = Some(notifier);
        }
    }

    pub fn set_tray(&self, tray: TrayController) {
        if let Ok(mut guard) = self.tray_slot.lock() {
            *guard = Some(tray);
        }
    }

    pub fn send(&self, cmd: WorkerCommand) {
        let _ = self.tx.send(cmd);
    }
}

#[derive(Clone, Copy)]
struct WorkerFlags {
    enforce_perf_on_reconnect: bool,
    desired_mode: PowerMode,
    low_bat_enabled: bool,
    low_bat_threshold: u8,
}

fn notify_clients(
    notifier_slot: &Arc<Mutex<Option<StateNotifier>>>,
    gui_connected: &Arc<AtomicBool>,
) {
    if !gui_connected.load(Ordering::Relaxed) {
        return;
    }
    let cb = notifier_slot.lock().ok().and_then(|g| g.clone());
    if let Some(cb) = cb {
        cb();
    }
}

fn sync_tray_and_low_battery(
    state: &Arc<Mutex<SharedDeviceState>>,
    tray_slot: &Arc<Mutex<Option<TrayController>>>,
    flags: WorkerFlags,
    low_bat_warned: &mut bool,
) {
    let (connected, deep_idle, bat_pct, bat_label, dpi_str, mode_str) = {
        let Ok(st) = state.lock() else { return };
        let bat_pct = st
            .snapshot
            .as_ref()
            .and_then(|s| s.battery.as_ref())
            .and_then(|b| b.percent);
        let bat_label = st
            .snapshot
            .as_ref()
            .and_then(|s| s.battery.as_ref())
            .map(|b| b.level_label.clone())
            .unwrap_or_else(|| "—".into());
        let dpi_str = st
            .snapshot
            .as_ref()
            .and_then(|s| s.live_dpi.as_ref().map(|d| format!("{} DPI", d.current_dpi)))
            .unwrap_or_else(|| "— DPI".into());
        let mode_str = st
            .snapshot
            .as_ref()
            .and_then(|s| s.power_mode)
            .map(|m| match m {
                PowerMode::Performance => "HI",
                PowerMode::Endurance => "LO",
            })
            .unwrap_or("—");
        (st.connected, st.deep_idle, bat_pct, bat_label, dpi_str, mode_str)
    };

    let is_low = bat_pct.map(|p| p <= flags.low_bat_threshold).unwrap_or(false);
    if is_low && flags.low_bat_enabled && !*low_bat_warned {
        *low_bat_warned = true;
        let msg = format!("G304 battery low ({bat_label}) — replace AA battery soon.");
        push_event(state, EventKind::Warning, msg.clone());
        system::show_windows_alert("G304 Hub — Low Battery", &msg);
    } else if !is_low {
        *low_bat_warned = false;
    }

    let visual = if !connected {
        TrayVisualState::Disconnected
    } else if is_low {
        TrayVisualState::LowBattery
    } else {
        TrayVisualState::Connected
    };

    let tooltip = if connected {
        if deep_idle {
            format!("G304 Hub | {bat_label} | {dpi_str} | {mode_str} | Eco Sleep")
        } else {
            format!("G304 Hub | {bat_label} | {dpi_str} | {mode_str}")
        }
    } else if deep_idle {
        "G304 Hub | Asleep (Eco)".into()
    } else {
        "G304 Hub | Offline / Asleep".into()
    };
    let status_line = if connected {
        if deep_idle {
            format!("G304: {bat_label} • {dpi_str} • {mode_str} • Eco")
        } else {
            format!("G304: {bat_label} • {dpi_str} • {mode_str}")
        }
    } else if deep_idle {
        "G304: Asleep (Eco)".into()
    } else {
        "G304: Offline / Asleep".into()
    };

    if let Ok(guard) = tray_slot.lock() {
        if let Some(tray) = guard.as_ref() {
            tray.update(TraySnapshot {
                visual,
                tooltip,
                status_line,
            });
        }
    }
}

fn push_event(state: &Arc<Mutex<SharedDeviceState>>, kind: EventKind, detail: String) {
    if let Ok(mut st) = state.lock() {
        let battery_pct = st
            .snapshot
            .as_ref()
            .and_then(|s| s.battery.as_ref())
            .and_then(|b| b.percent);
        st.events.push(ConnectionEvent {
            timestamp: Local::now(),
            kind,
            detail,
            battery_pct,
        });
        if st.events.len() > 200 {
            let drain_count = st.events.len() - 200;
            st.events.drain(0..drain_count);
        }
        if kind == EventKind::Disconnected {
            st.disconnect_count_session += 1;
        }
        save_events(&st.events);
    }
}

const IDLE_SLEEP_THRESHOLD_SECS: u64 = 45;
const DEEP_IDLE_THRESHOLD_SECS: u64 = 300; // 5 minutes of inactivity -> deep-idle sleep + EcoQoS
const BATTERY_POLL_INTERVAL_SECS: u64 = 900;
const RECONNECT_DEBOUNCE_SECS: u64 = 2;
const ACTIVE_POLL_TIMEOUT_MS: i32 = 250;
const DEEP_IDLE_AWAKE_POLL_TIMEOUT_MS: i32 = 1000;
const DEEP_IDLE_ASLEEP_POLL_TIMEOUT_MS: i32 = 2000;
const ACTIVE_DISCONNECTED_RETRY_SECS: u64 = 3;
const DEEP_IDLE_DISCONNECTED_RETRY_SECS: u64 = 10;

fn should_enter_deep_idle(
    mouse_asleep: bool,
    system_idle_secs: Option<u64>,
    gui_open: bool,
    autoclicker_running: bool,
) -> bool {
    if gui_open || autoclicker_running {
        return false;
    }
    mouse_asleep || system_idle_secs.map(|s| s >= DEEP_IDLE_THRESHOLD_SECS).unwrap_or(false)
}

/// Decide whether an incoming reconnect notification (`0x41` link-up or `0x1D4B`)
/// should trigger a reconnect sync or be ignored as a duplicate broadcast.
fn should_handle_reconnect_broadcast(
    was_connected: bool,
    mouse_asleep: bool,
    from_wireless_status: bool,
    last_reconnect_at: Option<Instant>,
    now: Instant,
) -> bool {
    if !was_connected || mouse_asleep {
        return true;
    }
    // Already marked connected and awake: ignore redundant 0x41 link-active frames,
    // and debounce back-to-back 0x1D4B wireless status broadcasts after a reconnect.
    if !from_wireless_status {
        return false;
    }
    match last_reconnect_at {
        Some(prev) => {
            now.saturating_duration_since(prev) >= Duration::from_secs(RECONNECT_DEBOUNCE_SECS)
        }
        None => true,
    }
}

fn run_worker_loop(
    rx: Receiver<WorkerCommand>,
    state: Arc<Mutex<SharedDeviceState>>,
    notifier_slot: Arc<Mutex<Option<StateNotifier>>>,
    tray_slot: Arc<Mutex<Option<TrayController>>>,
    gui_connected: Arc<AtomicBool>,
    autoclicker: AutoclickerHandle,
    mut flags: WorkerFlags,
) {
    let mut device: Option<G304Device> = None;
    let mut last_reconnect_attempt = Instant::now() - Duration::from_secs(10);
    let mut last_battery_poll = Instant::now();
    let mut last_diag_check = Instant::now();
    let mut last_reconnect_handled: Option<Instant> = None;
    let mut ever_connected = false;
    let mut low_bat_warned = false;
    let mut mouse_asleep = false;
    let mut deep_idle = false;
    let mut pending_cmd: Option<WorkerCommand> = None;

    // Collect initial system diagnostics off the main daemon startup path so daemon.ipc binds immediately.
    let initial_diag = SystemDiagnostics::collect();
    if let Ok(mut st) = state.lock() {
        st.diagnostics = initial_diag;
    }
    notify_clients(&notifier_slot, &gui_connected);

    loop {
        // 1. Drain any pending commands from UI/tray first (including any received during idle wait)
        while let Some(cmd) = pending_cmd.take().or_else(|| rx.try_recv().ok()) {
            // Wake out of Efficiency Mode immediately while servicing an interactive command.
            if deep_idle {
                deep_idle = system::set_eco_idle_requested(false);
                if let Ok(mut st) = state.lock() {
                    st.deep_idle = deep_idle;
                }
            }
            match cmd {
                WorkerCommand::Shutdown => {
                    system::reset_efficiency_mode();
                    return;
                }
                WorkerCommand::ClearEventLog => {
                    if let Ok(mut st) = state.lock() {
                        st.events.clear();
                        st.disconnect_count_session = 0;
                        save_events(&st.events);
                    }
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::UpdateConfigFlags {
                    enforce_performance_on_reconnect,
                    desired_power_mode,
                    low_battery_alert_enabled,
                    low_battery_threshold_pct,
                } => {
                    flags.enforce_perf_on_reconnect = enforce_performance_on_reconnect;
                    flags.desired_mode = desired_power_mode;
                    flags.low_bat_enabled = low_battery_alert_enabled;
                    flags.low_bat_threshold = low_battery_threshold_pct;
                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::RefreshDiagnostics => {
                    let diag = SystemDiagnostics::collect();
                    if let Ok(mut st) = state.lock() {
                        st.diagnostics = diag;
                    }
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::HardenReceiver => {
                    set_busy(
                        &state,
                        true,
                        "Applying USB receiver power & service fixes...",
                    );
                    notify_clients(&notifier_slot, &gui_connected);
                    let res = system::harden_receiver_usb_and_services();
                    let diag = SystemDiagnostics::collect();
                    if let Ok(mut st) = state.lock() {
                        st.diagnostics = diag;
                        match res {
                            Ok(msg) => {
                                st.status_message = msg;
                                st.last_error = None;
                            }
                            Err(e) => {
                                st.last_error = Some(e.clone());
                                st.status_message = e;
                            }
                        }
                    }
                    set_busy(&state, false, "");
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::Refresh => {
                    handle_refresh(&mut device, &state, &mut ever_connected, flags);
                    if state.lock().map(|st| st.connected).unwrap_or(false) {
                        mouse_asleep = false;
                        last_reconnect_handled = Some(Instant::now());
                    }
                    last_battery_poll = Instant::now();
                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::FlashProfiles {
                    profiles,
                    active_slot,
                    power_mode,
                } => {
                    flags.desired_mode = power_mode;
                    set_busy(&state, true, "Flashing G304 onboard memory...");
                    notify_clients(&notifier_slot, &gui_connected);
                    if device.is_none() {
                        device = G304Device::connect().ok();
                    }
                    if let Some(ref mut dev) = device {
                        match dev.flash_and_activate(&profiles, active_slot, power_mode) {
                            Ok(verified) => {
                                let msg = format!(
                                    "Flashed Slot {} ({} DPI, {} Hz, {}) & verified CRC!",
                                    verified.slot,
                                    verified.active_dpi_value(),
                                    verified.report_rate_hz,
                                    power_mode.label()
                                );
                                push_event(&state, EventKind::ProfileFlashed, msg.clone());
                                if let Ok(snap) = dev.read_snapshot() {
                                    if let Ok(mut st) = state.lock() {
                                        st.snapshot = Some(snap);
                                        st.connected = true;
                                        st.last_error = None;
                                        st.status_message = msg;
                                        st.last_battery_check = Some(Local::now());
                                    }
                                }
                            }
                            Err(e) => {
                                let err_str = format!("Flash failed: {e}");
                                if e.is_disconnected() {
                                    device = None;
                                }
                                if let Ok(mut st) = state.lock() {
                                    if e.is_disconnected() {
                                        st.connected = false;
                                    }
                                    st.last_error = Some(err_str.clone());
                                    st.status_message = err_str;
                                }
                            }
                        }
                    } else if let Ok(mut st) = state.lock() {
                        st.connected = false;
                        st.last_error = Some("G304 not connected — move mouse to wake it.".into());
                        st.status_message = "G304 not connected".into();
                    }
                    set_busy(&state, false, "");
                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::SetPowerMode { mode, persist } => {
                    flags.desired_mode = mode;
                    let is_connected = if let Ok(mut st) = state.lock() {
                        st.desired_power_mode = mode;
                        st.connected
                    } else {
                        false
                    };
                    // Persist mode change when triggered from tray while GUI is closed
                    if persist {
                        let mut cfg = AppConfig::load_or_default();
                        if cfg.desired_power_mode != mode {
                            cfg.desired_power_mode = mode;
                            let _ = cfg.save();
                        }
                    }
                    if mouse_asleep || !is_connected {
                        if let Ok(mut st) = state.lock() {
                            st.last_error = Some(
                                "G304 is offline/asleep — move mouse before switching mode.".into(),
                            );
                        }
                    } else if let Some(ref mut dev) = device {
                        match dev.set_power_mode(mode) {
                            Ok(()) => {
                                push_event(
                                    &state,
                                    EventKind::ModeChanged,
                                    format!("Switched to {}", mode.label()),
                                );
                                let has_snapshot = state
                                    .lock()
                                    .map(|st| st.snapshot.is_some())
                                    .unwrap_or(false);
                                if has_snapshot {
                                    let rate_update = dev.get_report_rate().ok();
                                    if let Ok(mut st) = state.lock() {
                                        if let Some(ref mut snap) = st.snapshot {
                                            snap.power_mode = Some(mode);
                                            if let Some((hz, supported)) = rate_update {
                                                snap.report_rate_hz = Some(hz);
                                                snap.supported_rates_hz = supported;
                                            } else if mode == PowerMode::Endurance {
                                                snap.report_rate_hz = Some(125);
                                                snap.supported_rates_hz = vec![125];
                                            }
                                        }
                                        st.status_message = format!("Mode set to {}", mode.label());
                                        st.last_error = None;
                                    }
                                } else if let Ok(snap) = dev.read_snapshot() {
                                    if let Ok(mut st) = state.lock() {
                                        st.snapshot = Some(snap);
                                        st.status_message = format!("Mode set to {}", mode.label());
                                        st.last_error = None;
                                    }
                                }
                            }
                            Err(e) => {
                                if e.is_disconnected() {
                                    device = None;
                                    mouse_asleep = false;
                                }
                                if let Ok(mut st) = state.lock() {
                                    if e.is_disconnected() {
                                        st.connected = false;
                                    }
                                    st.last_error = Some(format!("Failed setting power mode: {e}"));
                                }
                            }
                        }
                    } else if let Ok(mut st) = state.lock() {
                        st.last_error =
                            Some("G304 is offline/asleep — move mouse before switching mode.".into());
                    }
                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
                WorkerCommand::SetActiveDpiIndex(idx) => {
                    if let Some(ref mut dev) = device {
                        match dev.set_current_dpi_index(idx) {
                            Ok(()) => {
                                push_event(
                                    &state,
                                    EventKind::DpiChanged,
                                    format!("Switched to DPI stage {}", idx + 1),
                                );
                                let has_snapshot = state
                                    .lock()
                                    .map(|st| st.snapshot.is_some())
                                    .unwrap_or(false);
                                if has_snapshot {
                                    let dpi_update = dev.get_dpi().ok();
                                    if let Ok(mut st) = state.lock() {
                                        if let Some(ref mut snap) = st.snapshot {
                                            snap.active_dpi_index = Some(idx);
                                            if let Some(live) = dpi_update {
                                                snap.live_dpi = Some(live);
                                            }
                                        }
                                        st.status_message =
                                            format!("Active DPI stage #{}", idx + 1);
                                        st.last_error = None;
                                    }
                                } else if let Ok(snap) = dev.read_snapshot() {
                                    if let Ok(mut st) = state.lock() {
                                        st.snapshot = Some(snap);
                                        st.status_message =
                                            format!("Active DPI stage #{}", idx + 1);
                                        st.last_error = None;
                                    }
                                }
                            }
                            Err(e) => {
                                if e.is_disconnected() {
                                    device = None;
                                }
                                if let Ok(mut st) = state.lock() {
                                    if e.is_disconnected() {
                                        st.connected = false;
                                    }
                                    st.last_error = Some(format!("Failed setting DPI stage: {e}"));
                                }
                            }
                        }
                    } else if let Ok(mut st) = state.lock() {
                        st.last_error =
                            Some("G304 is offline/asleep — move mouse before switching DPI.".into());
                    }
                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
            }
        }

        // 1b. Update deep-idle sleep state (mouse asleep or >=5 min inactivity, GUI closed, autoclicker off)
        let want_deep_idle = should_enter_deep_idle(
            mouse_asleep,
            system::system_idle_seconds(),
            gui_connected.load(Ordering::Relaxed),
            autoclicker.is_running(),
        );
        let effective_deep_idle = system::set_eco_idle_requested(want_deep_idle);
        if effective_deep_idle != deep_idle {
            deep_idle = effective_deep_idle;
            if let Ok(mut st) = state.lock() {
                st.deep_idle = deep_idle;
            }
            sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
            notify_clients(&notifier_slot, &gui_connected);
        }

        // 2. If disconnected, block on rx.recv_timeout (zero spin wakeups; instant command wake)
        if device.is_none() {
            let retry_interval = Duration::from_secs(if deep_idle {
                DEEP_IDLE_DISCONNECTED_RETRY_SECS
            } else {
                ACTIVE_DISCONNECTED_RETRY_SECS
            });
            let elapsed = last_reconnect_attempt.elapsed();
            if elapsed >= retry_interval {
                last_reconnect_attempt = Instant::now();
                handle_refresh(&mut device, &state, &mut ever_connected, flags);
                if state.lock().map(|st| st.connected).unwrap_or(false) {
                    mouse_asleep = false;
                    last_reconnect_handled = Some(Instant::now());
                }
                last_battery_poll = Instant::now();
                sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                notify_clients(&notifier_slot, &gui_connected);
            } else {
                let wait = retry_interval.saturating_sub(elapsed);
                match rx.recv_timeout(wait) {
                    Ok(cmd) => pending_cmd = Some(cmd),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        system::reset_efficiency_mode();
                        return;
                    }
                }
            }
            continue;
        }

        // 3. Passive HID++ event monitoring (ZERO outgoing USB traffic!)
        let mut lost_link = false;
        let mut reconnected_broadcast = false;
        let mut reconnect_from_wireless_status = false;

        if let Some(ref mut dev) = device {
            let poll_res = if deep_idle {
                let timeout = if mouse_asleep {
                    DEEP_IDLE_ASLEEP_POLL_TIMEOUT_MS
                } else {
                    DEEP_IDLE_AWAKE_POLL_TIMEOUT_MS
                };
                dev.poll_event_idle(timeout, mouse_asleep)
            } else {
                dev.poll_event(ACTIVE_POLL_TIMEOUT_MS)
            };
            match poll_res {
                Ok(Some(ev)) => {
                    // HID++ 1.0 receiver wireless connection event: sub_id == 0x41 on COL01 (0x10)
                    if ev.sub_id == 0x41 && ev.device_idx == dev.transport.device_idx {
                        let link_inactive = (ev.params[0] & 0x40) != 0;
                        if link_inactive {
                            autoclicker.stop();
                            let was_connected = state
                                .lock()
                                .map(|st| st.connected)
                                .unwrap_or(true);
                            if was_connected {
                                let idle_secs = system::system_idle_seconds();
                                if idle_secs.map(|s| s >= IDLE_SLEEP_THRESHOLD_SECS).unwrap_or(false) {
                                    mouse_asleep = true;
                                    let secs = idle_secs.unwrap_or(IDLE_SLEEP_THRESHOLD_SECS);
                                    push_event(
                                        &state,
                                        EventKind::Sleep,
                                        format!("G304 entered idle sleep (no input for {secs}s)"),
                                    );
                                    if let Ok(mut st) = state.lock() {
                                        st.connected = false;
                                        st.status_message = "G304 asleep (move mouse to wake)".into();
                                    }
                                } else {
                                    mouse_asleep = false;
                                    push_event(
                                        &state,
                                        EventKind::Disconnected,
                                        "Receiver reported G304 RF link drop".into(),
                                    );
                                    if let Ok(mut st) = state.lock() {
                                        st.connected = false;
                                        st.status_message = "G304 RF link lost".into();
                                    }
                                }
                                sync_tray_and_low_battery(
                                    &state,
                                    &tray_slot,
                                    flags,
                                    &mut low_bat_warned,
                                );
                                notify_clients(&notifier_slot, &gui_connected);
                            }
                        } else {
                            reconnected_broadcast = true;
                        }
                    } else if ev.device_idx == dev.transport.device_idx && ev.sw_id() == 0 {
                        if let Some(fid) = dev.feature_id_for_index(ev.sub_id) {
                            match fid {
                                FEAT_WIRELESS_DEVICE_STATUS if ev.function_id() == 0 => {
                                    if ev.params[0] == 1 {
                                        reconnected_broadcast = true;
                                        reconnect_from_wireless_status = true;
                                    }
                                }
                                FEAT_MODE_STATUS if ev.function_id() == 0 => {
                                    let mode = if (ev.params[0] & 0x01) != 0 {
                                        PowerMode::Performance
                                    } else {
                                        PowerMode::Endurance
                                    };
                                    let rate_update = dev.get_report_rate().ok();
                                    push_event(
                                        &state,
                                        EventKind::ModeChanged,
                                        format!("Mouse reported {}", mode.label()),
                                    );
                                    if let Ok(mut st) = state.lock() {
                                        if let Some(ref mut snap) = st.snapshot {
                                            snap.power_mode = Some(mode);
                                            if let Some((hz, supported)) = rate_update {
                                                snap.report_rate_hz = Some(hz);
                                                snap.supported_rates_hz = supported;
                                            } else if mode == PowerMode::Endurance {
                                                snap.report_rate_hz = Some(125);
                                                snap.supported_rates_hz = vec![125];
                                            }
                                        }
                                    }
                                    sync_tray_and_low_battery(
                                        &state,
                                        &tray_slot,
                                        flags,
                                        &mut low_bat_warned,
                                    );
                                    notify_clients(&notifier_slot, &gui_connected);
                                }
                                FEAT_ONBOARD_PROFILES => {
                                    if ev.function_id() == 1 {
                                        let dpi_idx = ev.params[0];
                                        let mut new_dpi_val = None;
                                        if let Ok(mut st) = state.lock() {
                                            if let Some(ref mut snap) = st.snapshot {
                                                snap.active_dpi_index = Some(dpi_idx);
                                                if let Some(val) = snap
                                                    .onboard_profiles
                                                    .first()
                                                    .and_then(|p| p.dpi_levels.get(dpi_idx as usize))
                                                    .copied()
                                                {
                                                    new_dpi_val = Some(val);
                                                    if let Some(ref mut live) = snap.live_dpi {
                                                        live.current_dpi = val;
                                                    }
                                                }
                                            }
                                        }
                                        let detail = match new_dpi_val {
                                            Some(v) => {
                                                format!("Hardware DPI stage -> #{} ({v} DPI)", dpi_idx + 1)
                                            }
                                            None => {
                                                format!("Hardware DPI stage -> #{}", dpi_idx + 1)
                                            }
                                        };
                                        push_event(&state, EventKind::DpiChanged, detail);
                                        sync_tray_and_low_battery(
                                            &state,
                                            &tray_slot,
                                            flags,
                                            &mut low_bat_warned,
                                        );
                                        notify_clients(&notifier_slot, &gui_connected);
                                    } else if ev.function_id() == 0 {
                                        let slot = ev.params[1];
                                        if slot > 0 {
                                            if let Ok(mut st) = state.lock() {
                                                if let Some(ref mut snap) = st.snapshot {
                                                    snap.active_profile_slot = Some(slot);
                                                }
                                            }
                                            notify_clients(&notifier_slot, &gui_connected);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    lost_link = true;
                    push_event(
                        &state,
                        EventKind::Disconnected,
                        format!("USB receiver disconnected ({e})"),
                    );
                }
            }
        }

        if lost_link {
            autoclicker.stop();
            mouse_asleep = false;
            device = None;
            if let Ok(mut st) = state.lock() {
                st.connected = false;
                st.status_message = "USB receiver disconnected — waiting for reconnect".into();
            }
            sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
            notify_clients(&notifier_slot, &gui_connected);
            continue;
        }

        if reconnected_broadcast {
            let now = Instant::now();
            let (was_connected, has_snapshot) = state
                .lock()
                .map(|st| (st.connected, st.snapshot.is_some()))
                .unwrap_or((false, false));

            if should_handle_reconnect_broadcast(
                was_connected,
                mouse_asleep,
                reconnect_from_wireless_status,
                last_reconnect_handled,
                now,
            ) {
                last_reconnect_handled = Some(now);
                // Exit deep-idle immediately when the mouse wakes up!
                if deep_idle {
                    deep_idle = system::set_eco_idle_requested(false);
                }
                if let Some(ref mut dev) = device {
                    let detail = if mouse_asleep {
                        mouse_asleep = false;
                        "G304 woke from idle sleep"
                    } else {
                        "G304 reconnected over LIGHTSPEED"
                    };
                    if let Ok(mut st) = state.lock() {
                        st.connected = true;
                        st.deep_idle = false;
                        st.status_message = "Connected (Onboard Memory)".into();
                        st.last_error = None;
                    }
                    push_event(&state, EventKind::Reconnected, detail.into());

                    // Lightweight reconnect sync: avoid blasting ~50 HID++ packets / 32 flash
                    // reads (0.5-1.2s) over the recovering RF link mid-game!
                    if let Some((mode, restored)) = enforce_power_mode_if_needed(dev, &state, flags)
                    {
                        let rate_update = if restored {
                            dev.get_report_rate().ok()
                        } else {
                            None
                        };
                        if let Ok(mut st) = state.lock() {
                            if let Some(ref mut snap) = st.snapshot {
                                snap.power_mode = Some(mode);
                                if let Some((hz, supported)) = rate_update {
                                    snap.report_rate_hz = Some(hz);
                                    snap.supported_rates_hz = supported;
                                } else if restored && mode == PowerMode::Endurance {
                                    snap.report_rate_hz = Some(125);
                                    snap.supported_rates_hz = vec![125];
                                }
                            }
                        }
                    }

                    if !has_snapshot {
                        if let Ok(snap) = dev.read_snapshot() {
                            if let Ok(mut st) = state.lock() {
                                st.snapshot = Some(snap);
                                st.last_battery_check = Some(Local::now());
                            }
                        }
                        last_battery_poll = Instant::now();
                    }

                    sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                    notify_clients(&notifier_slot, &gui_connected);
                }
            }
        }

        // 4. Gentle battery check every 15 minutes (only while awake/connected and not deep-idle)
        if !deep_idle && last_battery_poll.elapsed() >= Duration::from_secs(BATTERY_POLL_INTERVAL_SECS)
        {
            last_battery_poll = Instant::now();
            let is_connected = !mouse_asleep
                && state.lock().map(|st| st.connected).unwrap_or(false);
            if is_connected {
                if let Some(ref mut dev) = device {
                    if let Ok(bat) = dev.get_battery() {
                        if let Ok(mut st) = state.lock() {
                            if let Some(ref mut snap) = st.snapshot {
                                snap.battery = Some(bat);
                            }
                            st.last_battery_check = Some(Local::now());
                        }
                        sync_tray_and_low_battery(&state, &tray_slot, flags, &mut low_bat_warned);
                        notify_clients(&notifier_slot, &gui_connected);
                    }
                }
            }
        }

        // 5. Periodic diagnostics check every 30s ONLY while GUI client is open.
        // Skipped while headless in tray so we never spawn powercfg/tasklist mid-game.
        if gui_connected.load(Ordering::Relaxed)
            && last_diag_check.elapsed() >= Duration::from_secs(30)
        {
            last_diag_check = Instant::now();
            let diag = SystemDiagnostics::collect();
            if let Ok(mut st) = state.lock() {
                st.diagnostics = diag;
            }
            notify_clients(&notifier_slot, &gui_connected);
        }
    }
}

/// Returns `Some((effective_mode, was_restored))` when enforcement is active and the mouse replied.
fn enforce_power_mode_if_needed(
    dev: &mut G304Device,
    state: &Arc<Mutex<SharedDeviceState>>,
    flags: WorkerFlags,
) -> Option<(PowerMode, bool)> {
    if !flags.enforce_perf_on_reconnect {
        return None;
    }
    let cur_mode = dev.get_power_mode().ok()?;
    if cur_mode != flags.desired_mode {
        if dev.set_power_mode(flags.desired_mode).is_ok() {
            push_event(
                state,
                EventKind::ModeChanged,
                format!("Restored {} after reconnect/wake", flags.desired_mode.label()),
            );
            return Some((flags.desired_mode, true));
        }
    }
    Some((cur_mode, false))
}

fn set_busy(state: &Arc<Mutex<SharedDeviceState>>, busy: bool, msg: &str) {
    if let Ok(mut st) = state.lock() {
        st.busy = busy;
        if !msg.is_empty() {
            st.status_message = msg.to_string();
        }
    }
}

fn handle_refresh(
    device: &mut Option<G304Device>,
    state: &Arc<Mutex<SharedDeviceState>>,
    ever_connected: &mut bool,
    flags: WorkerFlags,
) {
    let mut freshly_connected = false;
    if device.is_none() {
        match G304Device::connect() {
            Ok(dev) => {
                *device = Some(dev);
                freshly_connected = true;
                let kind = if *ever_connected {
                    EventKind::Reconnected
                } else {
                    *ever_connected = true;
                    EventKind::Connected
                };
                push_event(
                    state,
                    kind,
                    "Connected to G304 over LIGHTSPEED (046D:C53F)".into(),
                );
            }
            Err(e) => {
                if let Ok(mut st) = state.lock() {
                    st.connected = false;
                    st.status_message = format!("Waiting for G304: {e}");
                }
                return;
            }
        }
    }

    if let Some(dev) = device.as_mut() {
        if freshly_connected {
            enforce_power_mode_if_needed(dev, state, flags);
        }
        match dev.read_snapshot() {
            Ok(snap) => {
                let mode_str = match snap.onboard_mode {
                    Some(OnboardMode::Onboard) => "Onboard Mode",
                    Some(OnboardMode::Host) => "Host Mode (G HUB)",
                    None => "Connected",
                };
                if let Ok(mut st) = state.lock() {
                    st.connected = true;
                    st.status_message = format!("{} — {mode_str}", snap.name);
                    st.last_error = None;
                    st.snapshot = Some(snap);
                    st.last_battery_check = Some(Local::now());
                }
            }
            Err(e) => {
                if e.is_disconnected() {
                    *device = None;
                }
                if let Ok(mut st) = state.lock() {
                    st.connected = false;
                    st.last_error = Some(format!("Read error: {e}"));
                    st.status_message = "G304 unreachable (asleep or G HUB busy)".into();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_broadcast_handles_offline_and_sleep_immediately() {
        let now = Instant::now();
        assert!(should_handle_reconnect_broadcast(false, false, false, Some(now), now));
        assert!(should_handle_reconnect_broadcast(false, true, false, Some(now), now));
        assert!(should_handle_reconnect_broadcast(true, true, false, Some(now), now));
    }

    #[test]
    fn reconnect_broadcast_deduplicates_back_to_back_notifications() {
        let t0 = Instant::now();
        let t_soon = t0 + Duration::from_millis(500);
        let t_later = t0 + Duration::from_secs(RECONNECT_DEBOUNCE_SECS + 1);

        // Redundant 0x41 link-active while already connected & awake is ignored
        assert!(!should_handle_reconnect_broadcast(true, false, false, Some(t0), t_soon));
        assert!(!should_handle_reconnect_broadcast(true, false, false, Some(t0), t_later));

        // 0x1D4B wireless status right after a handled reconnect is debounced
        assert!(!should_handle_reconnect_broadcast(true, false, true, Some(t0), t_soon));
        // 0x1D4B wireless status well after previous reconnect (unannounced mouse reboot) is allowed
        assert!(should_handle_reconnect_broadcast(true, false, true, Some(t0), t_later));
    }

    #[test]
    fn deep_idle_respects_mouse_sleep_five_minute_threshold_gui_and_autoclicker() {
        // Active user under 5 minutes -> stays active
        assert!(!should_enter_deep_idle(false, Some(0), false, false));
        assert!(!should_enter_deep_idle(false, Some(299), false, false));

        // 5 minutes (300s) idle or hardware sleep -> enters deep idle
        assert!(should_enter_deep_idle(false, Some(300), false, false));
        assert!(should_enter_deep_idle(true, Some(10), false, false));

        // Open GUI or running autoclicker always prevents deep idle
        assert!(!should_enter_deep_idle(true, Some(600), true, false));
        assert!(!should_enter_deep_idle(true, Some(600), false, true));
        assert!(!should_enter_deep_idle(false, Some(600), true, true));
    }
}
