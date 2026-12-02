use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_CANCELLED, ERROR_SUCCESS, GetLastError, HANDLE,
};
use windows_sys::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows_sys::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_SZ,
    RegCloseKey, RegDeleteValueW, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_SYNCHRONIZE, ProcessPowerThrottling,
    SetProcessInformation, WaitForSingleObject,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

struct EcoController {
    actual_enabled: bool,
    idle_requested: bool,
    gui_active: bool,
    autoclicker_active: bool,
}

impl EcoController {
    const fn new() -> Self {
        Self {
            actual_enabled: false,
            idle_requested: false,
            gui_active: false,
            autoclicker_active: false,
        }
    }

    fn effective(&self) -> bool {
        self.idle_requested && !self.gui_active && !self.autoclicker_active
    }

    fn reconcile(&mut self) -> bool {
        let want = self.effective();
        if want != self.actual_enabled {
            apply_efficiency_mode_win32(want);
            self.actual_enabled = want;
        }
        self.actual_enabled
    }
}

static ECO_CTRL: Mutex<EcoController> = Mutex::new(EcoController::new());

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY_PATH: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const APP_RUN_VALUE: &str = "G304Hub";
const GHUB_RUN_VALUE: &str = "LGHUB";

const USB_SUBGROUP_GUID: &str = "2a737441-1930-4402-8d77-b2bebba308a3";
const USB_SUSPEND_GUID: &str = "48e6b7a6-50f5-4782-a5d4-53bb8f07e226";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SystemDiagnostics {
    pub lghub_processes: Vec<String>,
    pub lghub_updater_service_running: bool,
    pub logi_lamparray_service_running: bool,
    pub lghub_autostart_enabled: bool,
    pub app_autostart_enabled: bool,
    pub app_autostart_path: Option<String>,
    pub app_autostart_valid: bool,
    pub usb_suspend_ac: Option<bool>,
    pub usb_suspend_dc: Option<bool>,
    /// True if Windows still has EnhancedPowerManagementEnabled / AllowIdleIrpInD3 /
    /// DeviceSelectiveSuspended enabled on any `VID_046D&PID_C53F` USB interface.
    pub usb_receiver_power_mgmt_enabled: Option<bool>,
}

impl SystemDiagnostics {
    pub fn collect() -> Self {
        let (ac, dc) = check_usb_selective_suspend();
        let lghub_processes = detect_lghub_processes();
        let app_autostart_path = reg_read_sz(RUN_KEY_PATH, APP_RUN_VALUE);
        let app_autostart_valid = app_autostart_path
            .as_deref()
            .and_then(extract_exe_from_cmd)
            .map(|p| p.exists())
            .unwrap_or(false);
        let lghub_updater_service_running = lghub_processes
            .iter()
            .any(|p| p.eq_ignore_ascii_case("lghub_updater.exe"));
        let logi_lamparray_service_running = lghub_processes
            .iter()
            .any(|p| p.to_ascii_lowercase().starts_with("logi_lamparray"));
        let usb_receiver_power_mgmt_enabled = check_receiver_usb_power_mgmt();

        Self {
            lghub_processes,
            lghub_updater_service_running,
            logi_lamparray_service_running,
            lghub_autostart_enabled: reg_read_sz(RUN_KEY_PATH, GHUB_RUN_VALUE).is_some(),
            app_autostart_enabled: app_autostart_path.is_some() && app_autostart_valid,
            app_autostart_path,
            app_autostart_valid,
            usb_suspend_ac: ac,
            usb_suspend_dc: dc,
            usb_receiver_power_mgmt_enabled,
        }
    }

    pub fn has_lghub_conflict(&self) -> bool {
        self.lghub_processes.iter().any(|p| {
            let l = p.to_ascii_lowercase();
            l == "lghub_agent.exe" || l == "lghub.exe" || l == "lghub_system_tray.exe"
        })
    }

    pub fn usb_suspend_any_enabled(&self) -> bool {
        self.usb_suspend_ac == Some(true) || self.usb_suspend_dc == Some(true)
    }

    pub fn has_receiver_hardening_needed(&self) -> bool {
        self.logi_lamparray_service_running
            || self.lghub_updater_service_running
            || self.usb_receiver_power_mgmt_enabled == Some(true)
    }
}

pub fn detect_lghub_processes() -> Vec<String> {
    let output = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(out) = output else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut found = Vec::new();
    for line in stdout.lines() {
        if let Some(first) = line.split(',').next() {
            let name = first.trim().trim_matches('"');
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("lghub") || lower.starts_with("logi_lamparray") {
                if !found.iter().any(|x: &String| x.eq_ignore_ascii_case(name)) {
                    found.push(name.to_string());
                }
            }
        }
    }
    found.sort();
    found
}

/// Cleanly stop Logitech G HUB desktop/agent processes so they release the 046D:C53F HID++ interface.
/// Accurately reports if LocalSystem services (`LGHUBUpdaterService` / `logi_lamparray_service`)
/// remain running and need an elevated shell to disable permanently.
pub fn stop_lghub_processes() -> Result<String, String> {
    let user_targets = [
        "lghub.exe",
        "lghub_system_tray.exe",
        "lghub_agent.exe",
    ];
    let mut killed = Vec::new();
    for img in user_targets {
        let out = Command::new("taskkill")
            .args(["/F", "/IM", img])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("Failed invoking taskkill: {e}"))?;
        if out.status.success() {
            killed.push(img);
        }
    }
    // Give Windows HID stack a brief moment to release handles
    std::thread::sleep(std::time::Duration::from_millis(350));

    let remaining = detect_lghub_processes();
    let mut parts = Vec::new();
    if killed.is_empty() {
        parts.push("No user-mode G HUB apps were running.".to_string());
    } else {
        parts.push(format!("Stopped: {}.", killed.join(", ")));
    }
    if !remaining.is_empty() {
        parts.push(format!(
            "Still running as Windows services (use 'Relaunch as Administrator' -> 'Disable Receiver USB Sleep & Stop Logi Services', or run as Admin: sc stop logi_lamparray_service && sc config logi_lamparray_service start= disabled && sc stop LGHUBUpdaterService && sc config LGHUBUpdaterService start= disabled): {}.",
            remaining.join(", ")
        ));
    }
    Ok(parts.join(" "))
}

/// Resolve the preferred executable path for Windows login autostart:
/// if currently running from `target\debug\g304-hub.exe` and `target\release\g304-hub.exe` exists,
/// register the release binary (which uses `windows_subsystem = "windows"` so no console flashes on login).
pub fn preferred_autostart_exe() -> Result<PathBuf, String> {
    let cur = std::env::current_exe()
        .map_err(|e| format!("Could not resolve current exe path: {e}"))?;
    if let Some(parent) = cur.parent() {
        if parent
            .file_name()
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("debug"))
            .unwrap_or(false)
        {
            if let Some(target_dir) = parent.parent() {
                let release_exe = target_dir.join("release").join(
                    cur.file_name().unwrap_or_else(|| OsStr::new("g304-hub.exe")),
                );
                if release_exe.exists() {
                    return Ok(release_exe);
                }
            }
        }
    }
    Ok(cur)
}

pub fn set_app_autostart(enabled: bool) -> Result<String, String> {
    if enabled {
        let exe = preferred_autostart_exe()?;
        let is_debug = exe
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            .map(|s| s.eq_ignore_ascii_case("debug"))
            .unwrap_or(false);
        let cmd = format!("\"{}\" --minimized", exe.display());
        reg_set_sz(RUN_KEY_PATH, APP_RUN_VALUE, &cmd)?;
        if is_debug {
            Ok(format!(
                "Enabled autostart using debug build ({}). Build release (`build.ps1 -Release`) and re-toggle to avoid a console window on login.",
                exe.display()
            ))
        } else {
            Ok(format!("Enabled autostart: {cmd}"))
        }
    } else {
        reg_delete_value(RUN_KEY_PATH, APP_RUN_VALUE)?;
        Ok("Disabled G304 Hub Windows login autostart.".into())
    }
}

pub fn disable_ghub_autostart() -> Result<(), String> {
    reg_delete_value(RUN_KEY_PATH, GHUB_RUN_VALUE)
}

pub fn check_usb_selective_suspend() -> (Option<bool>, Option<bool>) {
    let out = Command::new("powercfg")
        .args(["/q", "SCHEME_CURRENT", USB_SUBGROUP_GUID, USB_SUSPEND_GUID])
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let Ok(out) = out else {
        return (None, None);
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let mut ac = None;
    let mut dc = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.contains("Current AC Power Setting Index:") {
            if let Some(val) = trimmed.rsplit(':').next() {
                ac = Some(val.trim().ends_with("1"));
            }
        } else if trimmed.contains("Current DC Power Setting Index:") {
            if let Some(val) = trimmed.rsplit(':').next() {
                dc = Some(val.trim().ends_with("1"));
            }
        }
    }
    (ac, dc)
}

pub fn disable_usb_selective_suspend() -> Result<String, String> {
    for flag in ["/setacvalueindex", "/setdcvalueindex"] {
        let out = Command::new("powercfg")
            .args([flag, "SCHEME_CURRENT", USB_SUBGROUP_GUID, USB_SUSPEND_GUID, "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("Failed running powercfg: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("powercfg {flag} failed: {err}"));
        }
    }
    let _ = Command::new("powercfg")
        .args(["/setactive", "SCHEME_CURRENT"])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    Ok("Disabled USB Selective Suspend on both AC and DC for active power scheme.".into())
}

const USB_ENUM_ROOT: &str = "SYSTEM\\CurrentControlSet\\Enum\\USB";
const RECEIVER_USB_PREFIX: &str = "VID_046D&PID_C53F";
const USB_PM_VALUE_NAMES: [&str; 3] = [
    "EnhancedPowerManagementEnabled",
    "AllowIdleIrpInD3",
    "DeviceSelectiveSuspended",
];

fn receiver_device_param_keys() -> Vec<String> {
    let mut keys = Vec::new();
    for dev_key in reg_enum_subkeys(HKEY_LOCAL_MACHINE, USB_ENUM_ROOT) {
        let upper = dev_key.to_ascii_uppercase();
        if !upper.starts_with(RECEIVER_USB_PREFIX) || upper.contains("LAMPARRAY") {
            continue;
        }
        let dev_path = format!("{USB_ENUM_ROOT}\\{dev_key}");
        for inst_key in reg_enum_subkeys(HKEY_LOCAL_MACHINE, &dev_path) {
            keys.push(format!("{dev_path}\\{inst_key}\\Device Parameters"));
        }
    }
    keys
}

/// Inspect HKLM USB Device Parameters for `VID_046D&PID_C53F` (zero subprocesses).
/// Returns `Some(true)` if Windows still has EnhancedPowerManagementEnabled, AllowIdleIrpInD3,
/// or DeviceSelectiveSuspended enabled on any G304 receiver USB interface.
pub fn check_receiver_usb_power_mgmt() -> Option<bool> {
    let keys = receiver_device_param_keys();
    if keys.is_empty() {
        return None;
    }
    let mut saw_any_value = false;
    for key in keys {
        for val_name in USB_PM_VALUE_NAMES {
            if let Some(v) = reg_read_dword(HKEY_LOCAL_MACHINE, &key, val_name) {
                saw_any_value = true;
                if v != 0 {
                    return Some(true);
                }
            }
        }
    }
    if saw_any_value {
        Some(false)
    } else {
        None
    }
}

/// Apply elevated Windows-level disconnect prevention for the G304 LIGHTSPEED receiver:
/// 1. Disable per-device USB power management (`EnhancedPowerManagementEnabled`,
///    `AllowIdleIrpInD3`, `DeviceSelectiveSuspended`) in HKLM for `VID_046D&PID_C53F`.
/// 2. Disable `MSPower_DeviceEnable` ("Allow the computer to turn off this device") for
///    the G304 receiver interfaces and USB 3.0 Root Hubs.
/// 3. Stop and disable `logi_lamparray_service` and `LGHUBUpdaterService`.
pub fn harden_receiver_usb_and_services() -> Result<String, String> {
    if !is_elevated() {
        return Err(
            "Administrator privileges required. Use 'Relaunch as Administrator' first.".into(),
        );
    }

    let mut summary = Vec::new();
    let mut warnings = Vec::new();
    let mut reg_updated = 0usize;
    let mut reg_errors = 0usize;

    for key in receiver_device_param_keys() {
        let mut touched = false;
        for val_name in USB_PM_VALUE_NAMES {
            if let Some(cur) = reg_read_dword(HKEY_LOCAL_MACHINE, &key, val_name) {
                if cur != 0 {
                    match reg_set_dword(HKEY_LOCAL_MACHINE, &key, val_name, 0) {
                        Ok(()) => touched = true,
                        Err(_) => reg_errors += 1,
                    }
                }
            }
        }
        if touched {
            reg_updated += 1;
        }
    }
    if reg_updated > 0 {
        summary.push(format!(
            "Disabled USB power management on {reg_updated} G304 receiver interface(s)"
        ));
    }
    if reg_errors > 0 {
        warnings.push(format!(
            "{reg_errors} registry value(s) could not be written"
        ));
    }

    // Disable "Allow the computer to turn off this device to save power" on receiver + root hubs.
    let ps_wmi = "$ErrorActionPreference = 'Stop'; \
                  $updated = 0; $failed = 0; \
                  $items = @(Get-CimInstance -Namespace root\\wmi -ClassName MSPower_DeviceEnable | \
                    Where-Object { $_.InstanceName -match 'VID_046D&PID_C53F|ROOT_HUB30' -and $_.Enable -eq $true }); \
                  foreach ($item in $items) { \
                    try { $item | Set-CimInstance -Property @{Enable=$false} | Out-Null; $updated++ } \
                    catch { $failed++ } \
                  }; \
                  Write-Output \"$updated,$failed\"";
    match Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", ps_wmi])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(out) if out.status.success() => {
            let line = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let mut parts = line.split(',');
            let updated = parts
                .next()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let failed = parts
                .next()
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if updated > 0 {
                summary.push(format!(
                    "Disabled Windows USB sleep (MSPower_DeviceEnable) on {updated} device(s)"
                ));
            }
            if failed > 0 {
                warnings.push(format!(
                    "MSPower_DeviceEnable update failed on {failed} device(s)"
                ));
            }
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !err.is_empty() {
                warnings.push(format!("MSPower_DeviceEnable query failed: {err}"));
            }
        }
        Err(e) => warnings.push(format!("Failed invoking PowerShell for WMI USB sleep: {e}")),
    }

    let mut stopped_and_disabled = Vec::new();
    let mut disabled_only = Vec::new();
    for svc in ["logi_lamparray_service", "LGHUBUpdaterService"] {
        let stop_out = Command::new("sc")
            .args(["stop", svc])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let stop_ok = match stop_out {
            Ok(out) => {
                if out.status.success() {
                    wait_for_service_stopped(svc, Duration::from_secs(3))
                } else {
                    // 1062 = ERROR_SERVICE_NOT_ACTIVE (already stopped); 1060 = not installed
                    matches!(out.status.code(), Some(1062 | 1060))
                }
            }
            Err(_) => false,
        };

        let cfg_out = Command::new("sc")
            .args(["config", svc, "start=", "disabled"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let cfg_ok = cfg_out
            .as_ref()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let not_installed = cfg_out
            .as_ref()
            .map(|o| o.status.code() == Some(1060))
            .unwrap_or(false);

        if not_installed {
            continue;
        }
        if stop_ok && cfg_ok {
            stopped_and_disabled.push(svc);
        } else if cfg_ok {
            disabled_only.push(svc);
            warnings.push(format!("{svc} disabled but did not stop cleanly yet"));
        } else {
            warnings.push(format!("Failed disabling service {svc}"));
        }
    }
    if !stopped_and_disabled.is_empty() {
        summary.push(format!(
            "Stopped & disabled: {}",
            stopped_and_disabled.join(", ")
        ));
    }
    if !disabled_only.is_empty() {
        summary.push(format!(
            "Disabled startup (reboot to stop): {}",
            disabled_only.join(", ")
        ));
    }

    let (ac, dc) = check_usb_selective_suspend();
    if ac == Some(true) || dc == Some(true) {
        match disable_usb_selective_suspend() {
            Ok(msg) => summary.push(msg),
            Err(e) => warnings.push(e),
        }
    }

    if summary.is_empty() && warnings.is_empty() {
        Ok("USB power management and Logitech background services already hardened.".into())
    } else if summary.is_empty() {
        Err(warnings.join("; "))
    } else if warnings.is_empty() {
        Ok(format!(
            "{}. Unplug/replug receiver or reboot if needed for driver registry reload.",
            summary.join("; ")
        ))
    } else {
        Ok(format!(
            "{} (Warnings: {}).",
            summary.join("; "),
            warnings.join("; ")
        ))
    }
}

fn wait_for_service_stopped(service_name: &str, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(out) = Command::new("sc")
            .args(["query", service_name])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            if text.contains("STOPPED") {
                return true;
            }
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// Seconds elapsed since the last Windows mouse or keyboard input event.
/// Single zero-overhead Win32 syscall used to distinguish normal G304 idle sleep
/// from a genuine mid-use RF link dropout.
pub fn system_idle_seconds() -> Option<u64> {
    unsafe {
        let mut lii = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut lii) == 0 {
            return None;
        }
        let now = GetTickCount();
        let elapsed_ms = now.wrapping_sub(lii.dwTime) as u64;
        Some(elapsed_ms / 1000)
    }
}

/// Fire a non-blocking Windows desktop notification (works even when the app window is hidden in tray).
pub fn show_windows_alert(title: &str, body: &str) {
    let title_esc = title.replace('\'', "''");
    let body_esc = body.replace('\'', "''");
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; \
         $n = New-Object System.Windows.Forms.NotifyIcon; \
         $n.Icon = [System.Drawing.SystemIcons]::Warning; \
         $n.Visible = $true; \
         $n.ShowBalloonTip(7000, '{title_esc}', '{body_esc}', [System.Windows.Forms.ToolTipIcon]::Warning); \
         Start-Sleep -Seconds 8; \
         $n.Dispose()"
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

/// Outcome of requesting UAC elevation via `ShellExecuteExW("runas")`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelaunchOutcome {
    /// Elevated process was spawned; caller should now shut down cleanly.
    Launched,
    /// User declined/cancelled the UAC prompt; caller should stay running.
    Cancelled,
}

/// Returns `true` if the current process token is elevated (running as Administrator).
pub fn is_elevated() -> bool {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            &mut elevation as *mut _ as *mut _,
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        );
        CloseHandle(token);
        ok != 0 && elevation.TokenIsElevated != 0
    }
}

fn build_relaunch_args(pid: u32, minimized: bool) -> String {
    if minimized {
        format!("--minimized --wait-pid {pid}")
    } else {
        format!("--wait-pid {pid}")
    }
}

fn build_relaunch_args_vec(pid: u32, minimized: bool) -> Vec<String> {
    let mut args = Vec::with_capacity(3);
    if minimized {
        args.push("--minimized".to_string());
    }
    args.push("--wait-pid".to_string());
    args.push(pid.to_string());
    args
}

/// Spawn a fresh copy of the current executable at the current privilege level (no UAC prompt).
/// Passes `--wait-pid <current_pid>` so the new instance waits for this process to release
/// the single-instance mutex, tray icon, and HID++ handle before initializing.
pub fn relaunch_self(minimized: bool) -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Could not resolve current exe path: {e}"))?;
    let args = build_relaunch_args_vec(std::process::id(), minimized);
    let mut cmd = Command::new(&exe);
    cmd.args(&args);
    if let Some(dir) = exe.parent() {
        cmd.current_dir(dir);
    }
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed spawning {}: {e}", exe.display()))
}

/// Spawn a new elevated copy of the current executable via UAC (`ShellExecuteExW` with verb `"runas"`).
/// Passes `--wait-pid <current_pid>` so the elevated instance waits for this process to release
/// the single-instance mutex, tray icon, and HID++ handle before initializing.
pub fn relaunch_as_administrator(minimized: bool) -> Result<RelaunchOutcome, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Could not resolve current exe path: {e}"))?;
    let dir_w = exe.parent().map(|p| os_to_wide(p.as_os_str()));

    let verb_w = to_wide("runas");
    let exe_w = os_to_wide(exe.as_os_str());
    let params = build_relaunch_args(std::process::id(), minimized);
    let params_w = to_wide(&params);

    unsafe {
        let hr = CoInitializeEx(
            std::ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        );
        struct ComUninit(bool);
        impl Drop for ComUninit {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }
        // Only call CoUninitialize if CoInitializeEx succeeded (S_OK = 0 or S_FALSE = 1).
        let _com_guard = ComUninit(hr >= 0);

        let mut sei: SHELLEXECUTEINFOW = std::mem::zeroed();
        sei.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        sei.fMask = SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI;
        sei.hwnd = std::ptr::null_mut();
        sei.lpVerb = verb_w.as_ptr();
        sei.lpFile = exe_w.as_ptr();
        sei.lpParameters = params_w.as_ptr();
        sei.lpDirectory = dir_w
            .as_ref()
            .map_or(std::ptr::null(), |w| w.as_ptr());
        sei.nShow = SW_SHOWNORMAL;

        if ShellExecuteExW(&mut sei) != 0 {
            Ok(RelaunchOutcome::Launched)
        } else {
            let err = GetLastError();
            if err == ERROR_CANCELLED {
                Ok(RelaunchOutcome::Cancelled)
            } else {
                Err(format!("ShellExecuteExW(runas) failed (Win32 error {err})"))
            }
        }
    }
}

/// Wait up to `timeout` for another process PID to exit (used during admin relaunch handoff).
pub fn wait_for_process_exit(pid: u32, timeout: Duration) {
    if pid == 0 || pid == std::process::id() {
        return;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        if !handle.is_null() {
            let ms = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
            let _ = WaitForSingleObject(handle, ms);
            CloseHandle(handle);
        }
    }
}

fn apply_efficiency_mode_win32(enabled: bool) {
    let mask = PROCESS_POWER_THROTTLING_EXECUTION_SPEED
        | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION;
    let state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: mask,
        StateMask: if enabled { mask } else { 0 },
    };
    unsafe {
        let ok = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
        if ok == 0 {
            // Fallback for older Windows 10 builds that only recognize EXECUTION_SPEED.
            let fallback = PROCESS_POWER_THROTTLING_STATE {
                Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
                ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
                StateMask: if enabled {
                    PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                } else {
                    0
                },
            };
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                &fallback as *const _ as *const _,
                std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    }
}

/// Request or clear deep-idle Windows Efficiency Mode (EcoQoS + IgnoreTimerResolution).
/// Serialized with GUI/autoclicker inhibitors under a single mutex so EcoQoS can never race
/// or stay enabled while the autoclicker or GUI is active. Returns the effective EcoQoS state.
pub fn set_eco_idle_requested(requested: bool) -> bool {
    let mut ctrl = ECO_CTRL.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.idle_requested = requested;
    ctrl.reconcile()
}

pub fn set_eco_gui_active(active: bool) -> bool {
    let mut ctrl = ECO_CTRL.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.gui_active = active;
    ctrl.reconcile()
}

pub fn set_eco_autoclicker_active(active: bool) -> bool {
    let mut ctrl = ECO_CTRL.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.autoclicker_active = active;
    ctrl.reconcile()
}

pub fn reset_efficiency_mode() {
    let mut ctrl = ECO_CTRL.lock().unwrap_or_else(|e| e.into_inner());
    ctrl.idle_requested = false;
    ctrl.gui_active = false;
    ctrl.autoclicker_active = false;
    ctrl.reconcile();
}

#[cfg(test)]
pub fn is_efficiency_mode_enabled() -> bool {
    ECO_CTRL
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .actual_enabled
}

/// Generate a cryptographically secure lowercase hex token using Windows CNG (`BCryptGenRandom`).
pub fn random_hex_token(num_bytes: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; num_bytes];
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed (NTSTATUS 0x{status:08X})"));
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(num_bytes * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    Ok(out)
}

fn extract_exe_from_cmd(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(PathBuf::from(&rest[..end]))
    } else {
        trimmed.split_whitespace().next().map(PathBuf::from)
    }
}

fn os_to_wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn to_wide(s: &str) -> Vec<u16> {
    os_to_wide(OsStr::new(s))
}

fn reg_read_sz(subkey: &str, value_name: &str) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let val_w = to_wide(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey)
            != ERROR_SUCCESS
        {
            return None;
        }
        let mut size = 0u32;
        let mut typ = 0u32;
        let status = RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut typ,
            std::ptr::null_mut(),
            &mut size,
        );
        if status != ERROR_SUCCESS || size == 0 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        let status2 = RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut typ,
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        );
        RegCloseKey(hkey);
        if status2 != ERROR_SUCCESS {
            return None;
        }
        while buf.last() == Some(&0) {
            buf.pop();
        }
        Some(String::from_utf16_lossy(&buf))
    }
}

fn reg_set_sz(subkey: &str, value_name: &str, data: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let val_w = to_wide(value_name);
    let data_w = to_wide(data);
    let mut hkey: HKEY = std::ptr::null_mut();
    unsafe {
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != ERROR_SUCCESS {
            return Err(format!("Failed opening HKCU\\{subkey} (error {rc})"));
        }
        let bytes_len = (data_w.len() * 2) as u32;
        let rc2 = RegSetValueExW(
            hkey,
            val_w.as_ptr(),
            0,
            REG_SZ,
            data_w.as_ptr() as *const u8,
            bytes_len,
        );
        RegCloseKey(hkey);
        if rc2 != ERROR_SUCCESS {
            return Err(format!("Failed writing registry value {value_name} (error {rc2})"));
        }
    }
    Ok(())
}

fn reg_delete_value(subkey: &str, value_name: &str) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let val_w = to_wide(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();
    unsafe {
        let rc = RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != ERROR_SUCCESS {
            return Err(format!("Failed opening HKCU\\{subkey} (error {rc})"));
        }
        let _ = RegDeleteValueW(hkey, val_w.as_ptr());
        RegCloseKey(hkey);
    }
    Ok(())
}

fn reg_enum_subkeys(root: HKEY, subkey: &str) -> Vec<String> {
    let subkey_w = to_wide(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();
    let mut out = Vec::new();
    unsafe {
        if RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != ERROR_SUCCESS {
            return out;
        }
        let mut idx = 0u32;
        let mut name_buf = [0u16; 256];
        loop {
            let mut len = name_buf.len() as u32;
            let rc = RegEnumKeyExW(
                hkey,
                idx,
                name_buf.as_mut_ptr(),
                &mut len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&name_buf[..len as usize]));
            idx += 1;
        }
        RegCloseKey(hkey);
    }
    out
}

fn reg_read_dword(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let subkey_w = to_wide(subkey);
    let val_w = to_wide(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != ERROR_SUCCESS {
            return None;
        }
        let mut typ = 0u32;
        let mut data = 0u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = RegQueryValueExW(
            hkey,
            val_w.as_ptr(),
            std::ptr::null_mut(),
            &mut typ,
            &mut data as *mut u32 as *mut u8,
            &mut size,
        );
        RegCloseKey(hkey);
        if rc == ERROR_SUCCESS && typ == REG_DWORD && size == 4 {
            Some(data)
        } else {
            None
        }
    }
}

fn reg_set_dword(root: HKEY, subkey: &str, value_name: &str, data: u32) -> Result<(), String> {
    let subkey_w = to_wide(subkey);
    let val_w = to_wide(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();
    unsafe {
        let rc = RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_WRITE, &mut hkey);
        if rc != ERROR_SUCCESS {
            return Err(format!("Failed opening {subkey} (error {rc})"));
        }
        let bytes = data.to_le_bytes();
        let rc2 = RegSetValueExW(
            hkey,
            val_w.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        );
        RegCloseKey(hkey);
        if rc2 != ERROR_SUCCESS {
            return Err(format!(
                "Failed writing DWORD {value_name} under {subkey} (error {rc2})"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_args_preserve_minimized_and_wait_pid() {
        assert_eq!(build_relaunch_args(4242, true), "--minimized --wait-pid 4242");
        assert_eq!(build_relaunch_args(4242, false), "--wait-pid 4242");
        assert_eq!(
            build_relaunch_args_vec(4242, true),
            vec!["--minimized", "--wait-pid", "4242"]
        );
        assert_eq!(
            build_relaunch_args_vec(4242, false),
            vec!["--wait-pid", "4242"]
        );
    }

    #[test]
    fn wait_for_process_exit_ignores_zero_and_self() {
        // Must return immediately without hanging
        wait_for_process_exit(0, Duration::from_secs(5));
        wait_for_process_exit(std::process::id(), Duration::from_secs(5));
    }

    #[test]
    fn receiver_hardening_detects_lamparray_and_usb_power_mgmt() {
        let clean = SystemDiagnostics::default();
        assert!(!clean.has_receiver_hardening_needed());

        let mut lamp = SystemDiagnostics::default();
        lamp.logi_lamparray_service_running = true;
        assert!(lamp.has_receiver_hardening_needed());

        let mut usb_pm = SystemDiagnostics::default();
        usb_pm.usb_receiver_power_mgmt_enabled = Some(true);
        assert!(usb_pm.has_receiver_hardening_needed());
    }

    #[test]
    fn random_hex_token_generates_unique_expected_length() {
        let a = random_hex_token(32).expect("BCryptGenRandom should succeed");
        let b = random_hex_token(32).expect("BCryptGenRandom should succeed");
        assert_eq!(a.len(), 64);
        assert_eq!(b.len(), 64);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn efficiency_mode_toggle_respects_inhibitors() {
        reset_efficiency_mode();
        assert!(!is_efficiency_mode_enabled());

        assert!(set_eco_idle_requested(true));
        assert!(is_efficiency_mode_enabled());

        // Autoclicker or GUI immediately inhibits EcoQoS even while idle is requested
        assert!(!set_eco_autoclicker_active(true));
        assert!(!is_efficiency_mode_enabled());
        // Stopping autoclicker reconciles back to EcoQoS if still idle
        assert!(set_eco_autoclicker_active(false));
        assert!(is_efficiency_mode_enabled());

        assert!(!set_eco_gui_active(true));
        assert!(!is_efficiency_mode_enabled());
        assert!(set_eco_gui_active(false));
        assert!(is_efficiency_mode_enabled());

        reset_efficiency_mode();
        assert!(!is_efficiency_mode_enabled());
    }
}
