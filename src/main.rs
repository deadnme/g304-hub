#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autoclicker;
mod config;
mod ghub_import;
mod gui;
mod hidpp;
mod ipc;
mod system;
mod tray;
mod worker;

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand, ValueEnum};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
};
use windows_sys::Win32::System::Threading::CreateMutexW;

use crate::autoclicker::AutoclickerHandle;
use crate::config::{AppConfig, PowerMode};
use crate::hidpp::onboard::{MIN_PROFILE_SECTOR_SIZE, ROM_DIR_SECTOR, USER_DIR_SECTOR};
use crate::hidpp::protocol::G304Device;
use crate::ipc::{GuiLauncher, IpcClient, IpcServer, IpcServerCallbacks};
use crate::tray::TrayController;
use crate::worker::{WorkerCommand, WorkerHandle};

const WINDOW_TITLE: &str = "G304 Hub - Logitech G304 LIGHTSPEED";
const SINGLE_INSTANCE_MUTEX: &str = "Local\\G304HubSingleInstanceMutex";
const GUI_CLIENT_MUTEX: &str = "Local\\G304HubGuiClientMutex";

#[derive(Parser, Debug)]
#[command(
    name = "g304-hub",
    about = "Dedicated local-first Rust hub for Logitech G304 LIGHTSPEED mouse"
)]
struct Cli {
    /// Start minimized to the Windows system tray (headless daemon, 0 GPU)
    #[arg(long)]
    minimized: bool,

    /// Wait for a previous G304 Hub PID to exit before acquiring the single-instance lock
    #[arg(long, hide = true)]
    wait_pid: Option<u32>,

    /// Internal: run short-lived on-demand OpenGL GUI client attached to the running daemon
    #[arg(long, hide = true)]
    gui_client: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Read live G304 hardware status (battery, DPI, polling rate, power mode, onboard mode)
    Status,
    /// Read-only dump of G304 HID++ 2.0 feature table and raw onboard memory sectors
    Dump,
    /// Import active G304 profile from Logitech G HUB (%LOCALAPPDATA%\LGHUB\settings.db)
    ImportGhub,
    /// Flash local config.toml preset into G304 onboard memory and activate Onboard Mode
    Flash {
        /// Optional local preset (1..=5) to flash into G304 Slot 1 (defaults to config active_slot)
        #[arg(long)]
        slot: Option<u8>,
    },
    /// Switch hardware power mode between HI (Performance) and LO (Endurance)
    SetMode {
        #[arg(value_enum)]
        mode: CliPowerMode,
    },
    /// Switch active onboard DPI stage index (0..=4) and read back live sensor DPI
    SetDpiStage {
        /// 0-based stage index (0..=4)
        index: u8,
    },
    /// Set live sensor DPI directly (snapped to step 50)
    SetDpi { dpi: u16 },
    /// Set live polling rate (125, 250, 500, or 1000 Hz)
    SetRate { hz: u16 },
    /// Configure toggle autoclicker (G3-G6 only, default Left Click @ 30 CPS) and optionally flash
    SetAutoclicker {
        /// Mouse button to bind (g3, g4, g5, g6; G1 and G2 are disallowed)
        #[arg(long, value_enum, default_value = "g6")]
        button: CliAutoclickTrigger,
        /// Clicks per second (1..=100)
        #[arg(long, default_value_t = 30)]
        cps: u32,
        /// Optional target mouse button to click (preserves current config if omitted)
        #[arg(long, value_enum)]
        click: Option<CliAutoclickTarget>,
        /// Immediately flash the updated profile to G304 onboard memory
        #[arg(long)]
        flash: bool,
    },
    /// Inspect or execute G HUB handover (stop G HUB, disable G HUB autostart, disable USB suspend)
    Handover {
        /// Actually stop G HUB, disable G HUB autostart, disable USB Selective Suspend, and enable G304 Hub autostart
        #[arg(long)]
        apply: bool,
    },
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CliPowerMode {
    Hi,
    Lo,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CliAutoclickTrigger {
    G3,
    G4,
    G5,
    G6,
}

#[derive(ValueEnum, Clone, Copy, Debug)]
enum CliAutoclickTarget {
    Left,
    Right,
    Middle,
}

fn main() {
    // Attach parent console BEFORE Cli::parse() whenever CLI arguments (other than GUI launch
    // flags `--minimized` / `--wait-pid`) are passed, so `--help`, `-h`, and parse errors print
    // normally in release builds.
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if !is_gui_launch_args(&raw_args) {
        attach_console_if_needed();
    }

    let cli = Cli::parse();

    if let Some(cmd) = cli.command {
        if let Err(e) = run_cli(cmd) {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if cli.gui_client {
        run_gui_client();
        return;
    }

    run_daemon(cli.minimized, cli.wait_pid);
}

fn run_gui_client() {
    // Retry briefly in case a previous GUI client is still finishing OpenGL teardown during relaunch.
    let _gui_guard =
        match SingleInstanceGuard::acquire_named_with_retry(GUI_CLIENT_MUTEX, Duration::from_secs(2))
        {
            Some(guard) => guard,
            None => {
                ipc::focus_window_by_title(WINDOW_TITLE);
                return;
            }
        };

    let ipc_client = match IpcClient::connect_default() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("G304 Hub GUI client error: {e}");
            return;
        }
    };

    let config = AppConfig::load_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            .with_inner_size([920.0, 620.0])
            .with_min_inner_size([820.0, 560.0])
            .with_visible(true),
        renderer: eframe::Renderer::Glow,
        centered: true,
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "G304 Hub",
        options,
        Box::new(move |cc| Ok(Box::new(gui::G304HubApp::new(cc, config, ipc_client)))),
    ) {
        eprintln!("G304 Hub GUI error: {e}");
    }
}

fn run_daemon(start_minimized: bool, wait_pid: Option<u32>) {
    // During "Relaunch as Administrator", wait for the non-elevated instance to exit cleanly
    // before acquiring the single-instance mutex and opening the tray/HID handles.
    if let Some(pid) = wait_pid {
        system::wait_for_process_exit(pid, Duration::from_secs(10));
    }

    // Single-instance guard for daemon mode: prevent duplicate tray icons & concurrent HID++ handles
    let _instance_guard = match if wait_pid.is_some() {
        SingleInstanceGuard::acquire_named_with_retry(
            SINGLE_INSTANCE_MUTEX,
            Duration::from_secs(3),
        )
    } else {
        SingleInstanceGuard::acquire_named(SINGLE_INSTANCE_MUTEX)
    } {
        Some(guard) => guard,
        None => {
            if !start_minimized && !ipc::request_open_gui_from_running_daemon() {
                ipc::focus_window_by_title(WINDOW_TITLE);
            }
            return;
        }
    };

    let config = AppConfig::load_or_default();
    let gui_connected = Arc::new(AtomicBool::new(false));
    let quitting = Arc::new(AtomicBool::new(false));
    let shutdown_signal = Arc::new((Mutex::new(false), Condvar::new()));

    let gui_launcher = GuiLauncher::new(WINDOW_TITLE, Arc::clone(&gui_connected));
    let autoclicker = AutoclickerHandle::spawn(config.autoclicker);
    let worker = WorkerHandle::spawn(&config, Arc::clone(&gui_connected), autoclicker.clone());

    let on_relaunch_admin_slot: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> =
        Arc::new(Mutex::new(None));
    let tray_slot: Arc<Mutex<Option<TrayController>>> = Arc::new(Mutex::new(None));

    let notify_shutdown: Arc<dyn Fn() + Send + Sync> = {
        let sig = Arc::clone(&shutdown_signal);
        Arc::new(move || {
            let (lock, cvar) = &*sig;
            if let Ok(mut done) = lock.lock() {
                *done = true;
                cvar.notify_all();
            }
        })
    };

    let on_quit_ipc: Arc<dyn Fn() + Send + Sync> = {
        let tray_q = Arc::clone(&tray_slot);
        let notify_q = Arc::clone(&notify_shutdown);
        let quitting_q = Arc::clone(&quitting);
        let wtx_q = worker.tx.clone();
        let ac_q = autoclicker.clone();
        let gl_q = gui_launcher.clone();
        Arc::new(move || {
            let tray = tray_q.lock().ok().and_then(|g| g.clone());
            if let Some(t) = tray {
                t.request_quit();
            } else if !quitting_q.swap(true, Ordering::SeqCst) {
                gl_q.close_gui();
                ac_q.shutdown();
                let _ = wtx_q.send(WorkerCommand::Shutdown);
                notify_q();
            }
        })
    };

    let ipc_server = match IpcServer::start(IpcServerCallbacks {
        worker_state: Arc::clone(&worker.state),
        worker_tx: worker.tx.clone(),
        autoclicker: autoclicker.clone(),
        gui_launcher: gui_launcher.clone(),
        gui_connected: Arc::clone(&gui_connected),
        on_relaunch_admin: Arc::clone(&on_relaunch_admin_slot),
        on_quit: Arc::clone(&on_quit_ipc),
    }) {
        Ok(srv) => Some(srv),
        Err(e) => {
            eprintln!("G304 Hub IPC init error: {e}");
            None
        }
    };

    let tray = match TrayController::spawn(
        gui_launcher.clone(),
        Arc::clone(&quitting),
        worker.tx.clone(),
        autoclicker.clone(),
        Arc::clone(&notify_shutdown),
    ) {
        Ok(t) => {
            worker.set_tray(t.clone());
            if let Ok(mut g) = tray_slot.lock() {
                *g = Some(t.clone());
            }
            Some(t)
        }
        Err(e) => {
            eprintln!("G304 Hub tray init error: {e}");
            None
        }
    };

    // Always wire IPC state broadcasts and admin relaunch even if tray creation failed.
    if let Some(ref srv) = ipc_server {
        ipc::wire_server_notifications(srv, &worker, &autoclicker, tray.as_ref());
    }
    if let Ok(mut g) = on_relaunch_admin_slot.lock() {
        let tray_admin = tray.clone();
        let quit_fallback = Arc::clone(&on_quit_ipc);
        *g = Some(Arc::new(move || {
            if let Some(ref t) = tray_admin {
                t.request_relaunch_admin(false);
            } else if !system::is_elevated() {
                let q = Arc::clone(&quit_fallback);
                let _ = std::thread::Builder::new()
                    .name("g304-relaunch-admin-fallback".into())
                    .spawn(move || {
                        if let Ok(system::RelaunchOutcome::Launched) =
                            system::relaunch_as_administrator(false)
                        {
                            q();
                        }
                    });
            }
        }));
    }

    if !start_minimized {
        gui_launcher.open_or_focus();
    }

    // Block daemon main thread cleanly with 0% CPU until quit/relaunch is triggered.
    {
        let (lock, cvar) = &*shutdown_signal;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = cvar.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    gui_launcher.close_gui();
    if let Some(ref srv) = ipc_server {
        srv.shutdown();
    }
    autoclicker.shutdown();
    worker.send(WorkerCommand::Shutdown);
    if let Some(ref t) = tray {
        t.shutdown();
        t.wait_for_exit();
    }
    system::reset_efficiency_mode();
}

fn run_cli(cmd: Commands) -> Result<(), String> {
    match cmd {
        Commands::Status => {
            let diag = system::SystemDiagnostics::collect();
            if diag.has_lghub_conflict() {
                println!(
                    "WARNING: G HUB is currently running ({}) — close it for clean HID++ access.",
                    diag.lghub_processes.join(", ")
                );
            }
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            let receiver_path = dev.transport.receiver_path.clone();
            let snap = dev.read_snapshot().map_err(|e| e.to_string())?;
            println!("Device:        {} (idx {})", snap.name, snap.device_idx);
            println!("HID Path:      {receiver_path}");
            println!("Firmware:      {}", snap.firmware);
            println!("HID++ Version: {}", snap.protocol_version);
            println!(
                "Battery:       {}",
                snap.battery
                    .as_ref()
                    .map(|b| b.level_label.as_str())
                    .unwrap_or("Unavailable")
            );
            println!(
                "Power Mode:    {}",
                snap.power_mode
                    .map(|m| m.label())
                    .unwrap_or("Unavailable")
            );
            println!("Onboard Mode:  {:?}", snap.onboard_mode);
            println!("Active Slot:   {:?}", snap.active_profile_slot);
            println!("Active DPI Idx:{:?}", snap.active_dpi_index);
            if let Some(ref d) = snap.live_dpi {
                println!(
                    "Live DPI:      {} (default {}, range {}..={} step {})",
                    d.current_dpi, d.default_dpi, d.min_dpi, d.max_dpi, d.step_dpi
                );
            }
            println!(
                "Report Rate:   {:?} Hz (supported: {:?})",
                snap.report_rate_hz, snap.supported_rates_hz
            );
            println!("\nOnboard Profiles ({}):", snap.onboard_profiles.len());
            for p in &snap.onboard_profiles {
                println!(
                    "  Slot {} [{}]: name='{}' rate={}Hz dpi={:?} def_idx={} shift_idx={} G6={}",
                    p.slot,
                    if p.enabled { "ENABLED" } else { "disabled" },
                    p.name,
                    p.report_rate_hz,
                    p.dpi_levels,
                    p.default_dpi_index,
                    p.shift_dpi_index,
                    p.buttons[5].label()
                );
            }
            Ok(())
        }
        Commands::Dump => {
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            let snap = dev.read_snapshot().map_err(|e| e.to_string())?;
            println!("=== FEATURE TABLE ({}) ===", snap.features.len());
            for (fid, idx) in &snap.features {
                println!("  idx 0x{idx:02X} => 0x{fid:04X}");
            }
            if let Some(info) = snap.onboard_info {
                println!("\n=== ONBOARD INFO ===");
                println!("{info:#?}");
                let sec_size = (info.sector_size as usize).max(MIN_PROFILE_SECTOR_SIZE);
                println!("\n=== USER DIR SECTOR 0x0000 ===");
                match dev.read_onboard_sector(USER_DIR_SECTOR, sec_size) {
                    Ok(bytes) => print_hex(&bytes[..32]),
                    Err(e) => println!("  (unwritten / err: {e})"),
                }
                println!("\n=== ROM DIR SECTOR 0x0100 ===");
                match dev.read_onboard_sector(ROM_DIR_SECTOR, sec_size) {
                    Ok(bytes) => print_hex(&bytes[..32]),
                    Err(e) => println!("  (err: {e})"),
                }
                println!("\n=== ROM PROFILE 1 (0x0101) FULL 255 BYTES ===");
                match dev.read_onboard_sector(ROM_DIR_SECTOR | 1, sec_size) {
                    Ok(bytes) => print_hex(&bytes),
                    Err(e) => println!("  (err: {e})"),
                }
            }
            Ok(())
        }
        Commands::ImportGhub => {
            let mut cfg = AppConfig::load_or_default();
            let rep = ghub_import::import_from_ghub(None)?;
            let existing_tpl = cfg.profiles[0].raw_template.clone();
            let mut imported = rep.profile;
            imported.raw_template = existing_tpl;
            cfg.profiles[0] = imported;
            cfg.low_battery_alert_enabled = rep.low_battery_notifications;
            cfg.active_slot = 1;
            cfg.save()?;
            println!("Source G HUB profile: {}", rep.source_profile_name);
            for note in rep.notes {
                println!("{note}");
            }
            println!("Saved to {}", config::config_path().display());
            Ok(())
        }
        Commands::Flash { slot } => {
            let mut cfg = AppConfig::load_or_default();
            let active_slot = slot.unwrap_or(cfg.active_slot).clamp(1, 5);
            cfg.active_slot = active_slot;

            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            populate_hw_templates(&mut dev, &mut cfg);
            let verified = dev
                .flash_and_activate(&cfg.profiles, active_slot, cfg.desired_power_mode)
                .map_err(|e| e.to_string())?;
            cfg.save()?;
            println!(
                "Verified flash (profile + directory CRC OK) on HW Slot {}: name='{}' {} DPI (stages {:?}) {} Hz G6={} Mode={}",
                verified.slot,
                verified.name,
                verified.active_dpi_value(),
                verified.dpi_levels,
                verified.report_rate_hz,
                verified.buttons[5].label(),
                cfg.desired_power_mode.label()
            );
            Ok(())
        }
        Commands::SetMode { mode } => {
            let pm = match mode {
                CliPowerMode::Hi => PowerMode::Performance,
                CliPowerMode::Lo => PowerMode::Endurance,
            };
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            dev.set_power_mode(pm).map_err(|e| e.to_string())?;
            let readback = dev.get_power_mode().map_err(|e| e.to_string())?;
            let (rate, supported) = dev.get_report_rate().map_err(|e| e.to_string())?;
            println!(
                "Power mode set to {} | Report rate now {} Hz (supported: {:?})",
                readback.label(),
                rate,
                supported
            );
            Ok(())
        }
        Commands::SetDpiStage { index } => {
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            dev.set_current_dpi_index(index)
                .map_err(|e| e.to_string())?;
            let cur_idx = dev.get_current_dpi_index().map_err(|e| e.to_string())?;
            let dpi = dev.get_dpi().map_err(|e| e.to_string())?;
            println!(
                "Active DPI stage index: {} | Live sensor DPI: {}",
                cur_idx, dpi.current_dpi
            );
            Ok(())
        }
        Commands::SetDpi { dpi } => {
            let snapped = hidpp::onboard::snap_dpi(dpi);
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            dev.set_live_dpi(snapped).map_err(|e| e.to_string())?;
            let info = dev.get_dpi().map_err(|e| e.to_string())?;
            println!("Live sensor DPI set to: {}", info.current_dpi);
            Ok(())
        }
        Commands::SetRate { hz } => {
            let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
            dev.set_report_rate(hz).map_err(|e| e.to_string())?;
            let (cur, supported) = dev.get_report_rate().map_err(|e| e.to_string())?;
            println!("Live report rate set to: {cur} Hz (supported: {supported:?})");
            Ok(())
        }
        Commands::SetAutoclicker {
            button,
            cps,
            click,
            flash,
        } => {
            let mut cfg = AppConfig::load_or_default();
            let slot_idx = (cfg.active_slot.clamp(1, 5) - 1) as usize;
            let (btn_idx, btn_name) = match button {
                CliAutoclickTrigger::G3 => (2usize, "G3"),
                CliAutoclickTrigger::G4 => (3, "G4"),
                CliAutoclickTrigger::G5 => (4, "G5"),
                CliAutoclickTrigger::G6 => (5, "G6"),
            };
            cfg.autoclicker.cps = cps.clamp(1, 100);
            if let Some(target) = click {
                cfg.autoclicker.target_button = match target {
                    CliAutoclickTarget::Left => autoclicker::AutoclickButton::Left,
                    CliAutoclickTarget::Right => autoclicker::AutoclickButton::Right,
                    CliAutoclickTarget::Middle => autoclicker::AutoclickButton::Middle,
                };
            }

            if let Some(prof) = cfg.profiles.get_mut(slot_idx) {
                for i in 2..6 {
                    if prof.buttons[i] == hidpp::onboard::ButtonAction::Autoclicker && i != btn_idx {
                        prof.buttons[i] = match i {
                            2 => hidpp::onboard::ButtonAction::MouseButton(3),
                            3 => hidpp::onboard::ButtonAction::MouseButton(4),
                            4 => hidpp::onboard::ButtonAction::MouseButton(5),
                            _ => hidpp::onboard::ButtonAction::Disabled,
                        };
                    }
                }
                prof.buttons[btn_idx] = hidpp::onboard::ButtonAction::Autoclicker;
            }
            cfg.save()?;
            println!(
                "Configured Autoclicker: {btn_name} (toggle) -> {} @ {} CPS",
                cfg.autoclicker.target_button.label(),
                cfg.autoclicker.cps
            );

            if flash {
                let active_slot = cfg.active_slot.clamp(1, 5);
                let mut dev = G304Device::connect().map_err(|e| e.to_string())?;
                populate_hw_templates(&mut dev, &mut cfg);
                let verified = dev
                    .flash_and_activate(&cfg.profiles, active_slot, cfg.desired_power_mode)
                    .map_err(|e| e.to_string())?;
                cfg.save()?;
                println!(
                    "Verified flash on HW Slot {}: {btn_name}={} (CRC OK)",
                    verified.slot,
                    verified.buttons[btn_idx].label()
                );
            }
            Ok(())
        }
        Commands::Handover { apply } => {
            let diag = system::SystemDiagnostics::collect();
            println!("Running G HUB processes: {:?}", diag.lghub_processes);
            println!("LGHUBUpdaterService up:  {}", diag.lghub_updater_service_running);
            println!("Logi LampArray service:  {}", diag.logi_lamparray_service_running);
            println!("G HUB autostart enabled: {}", diag.lghub_autostart_enabled);
            println!(
                "G304 Hub autostart:      {} ({:?})",
                diag.app_autostart_enabled, diag.app_autostart_path
            );
            println!(
                "USB Selective Suspend:   AC={:?} DC={:?}",
                diag.usb_suspend_ac, diag.usb_suspend_dc
            );
            println!(
                "Receiver USB Power Mgmt: {:?}",
                diag.usb_receiver_power_mgmt_enabled
            );
            if apply {
                println!("-> {}", system::stop_lghub_processes()?);
                system::disable_ghub_autostart()?;
                println!("-> Disabled G HUB Windows login autostart.");
                println!("-> {}", system::disable_usb_selective_suspend()?);
                println!("-> {}", system::set_app_autostart(true)?);
                if diag.has_receiver_hardening_needed() {
                    if system::is_elevated() {
                        println!("-> {}", system::harden_receiver_usb_and_services()?);
                    } else {
                        println!(
                            "-> Note: Run `g304-hub handover --apply` in an Administrator terminal (or click 'Relaunch as Administrator' in tray) to disable 046D:C53F per-device USB power management and stop/disable logi_lamparray_service."
                        );
                    }
                }
            } else {
                println!("\nRun with --apply to execute handover.");
            }
            Ok(())
        }
    }
}

fn populate_hw_templates(dev: &mut G304Device, cfg: &mut AppConfig) {
    if let Ok(info) = dev.get_onboard_info() {
        if let Ok(hw_profiles) = dev.read_all_onboard_profiles(&info) {
            if let Some(tpl) = hw_profiles.first().and_then(|p| p.raw_template.clone()) {
                for p in &mut cfg.profiles {
                    if p.raw_template.is_none() {
                        p.raw_template = Some(tpl.clone());
                    }
                }
            }
        }
    }
}

fn print_hex(bytes: &[u8]) {
    for (i, chunk) in bytes.chunks(16).enumerate() {
        print!("  {:04X}: ", i * 16);
        for b in chunk {
            print!("{b:02X} ");
        }
        println!();
    }
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn is_gui_launch_args(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--minimized" | "--gui-client" => i += 1,
            "--wait-pid" => {
                if i + 1 >= args.len() || args[i + 1].parse::<u32>().is_err() {
                    return false;
                }
                i += 2;
            }
            s => {
                if let Some(rest) = s.strip_prefix("--wait-pid=") {
                    if rest.parse::<u32>().is_err() {
                        return false;
                    }
                    i += 1;
                } else {
                    return false;
                }
            }
        }
    }
    true
}

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire_named(mutex_name: &str) -> Option<Self> {
        let name = to_wide(mutex_name);
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
            let last_err = GetLastError();
            if handle.is_null() {
                if last_err == ERROR_ACCESS_DENIED {
                    // Another (elevated) instance already owns the named mutex.
                    return None;
                }
                return Some(Self(std::ptr::null_mut()));
            }
            if last_err == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(Self(handle))
        }
    }

    fn acquire_named_with_retry(mutex_name: &str, timeout: Duration) -> Option<Self> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(guard) = Self::acquire_named(mutex_name) {
                return Some(guard);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// When compiled as a Windows GUI subsystem binary in release mode, re-attach to the parent
/// terminal so CLI subcommands and `--help` print normally.
fn attach_console_if_needed() {
    #[cfg(all(windows, not(debug_assertions)))]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|v| (*v).to_string()).collect()
    }

    #[test]
    fn gui_launch_args_recognizes_minimized_gui_client_and_wait_pid() {
        assert!(is_gui_launch_args(&s(&[])));
        assert!(is_gui_launch_args(&s(&["--minimized"])));
        assert!(is_gui_launch_args(&s(&["--gui-client"])));
        assert!(is_gui_launch_args(&s(&["--wait-pid", "1234"])));
        assert!(is_gui_launch_args(&s(&["--minimized", "--wait-pid", "1234"])));
        assert!(is_gui_launch_args(&s(&["--wait-pid=1234"])));
        assert!(!is_gui_launch_args(&s(&["--wait-pid"])));
        assert!(!is_gui_launch_args(&s(&["--wait-pid", "abc"])));
        assert!(!is_gui_launch_args(&s(&["--help"])));
        assert!(!is_gui_launch_args(&s(&["status"])));
    }

    #[test]
    fn cli_parses_hidden_wait_pid_and_gui_client_flags() {
        let cli = Cli::try_parse_from(["g304-hub", "--minimized", "--wait-pid", "9876"]).unwrap();
        assert!(cli.minimized);
        assert!(!cli.gui_client);
        assert_eq!(cli.wait_pid, Some(9876));
        assert!(cli.command.is_none());

        let gui = Cli::try_parse_from(["g304-hub", "--gui-client"]).unwrap();
        assert!(gui.gui_client);
        assert!(gui.command.is_none());
    }
}
