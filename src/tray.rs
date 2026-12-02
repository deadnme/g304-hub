use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_F24;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RAWKEYBOARD, RID_INPUT,
    RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW,
    PostQuitMessage, PostThreadMessageW, RI_KEY_BREAK, RegisterClassW, SetWindowLongPtrW,
    TranslateMessage, WM_APP, WM_INPUT, WM_NCCREATE, WNDCLASSW,
};

use crate::autoclicker::AutoclickerHandle;
use crate::config::PowerMode;
use crate::ipc::GuiLauncher;
use crate::system::{self, RelaunchOutcome};
use crate::worker::WorkerCommand;

const WM_TRAY_REFRESH: u32 = WM_APP + 1;
const WM_TRAY_QUIT: u32 = WM_APP + 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Connected,
    Autoclicking,
    LowBattery,
    Disconnected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraySnapshot {
    pub visual: TrayVisualState,
    pub tooltip: String,
    pub status_line: String,
}

impl Default for TraySnapshot {
    fn default() -> Self {
        Self {
            visual: TrayVisualState::Disconnected,
            tooltip: "G304 Hub | Connecting...".into(),
            status_line: "G304: Connecting...".into(),
        }
    }
}

#[derive(Clone)]
struct RelaunchContext {
    gui_launcher: GuiLauncher,
    quitting: Arc<AtomicBool>,
    worker_tx: Sender<WorkerCommand>,
    autoclicker: AutoclickerHandle,
    in_flight: Arc<AtomicBool>,
    tray_tid: u32,
    msg_hwnd_raw: isize,
    on_shutdown: Arc<dyn Fn() + Send + Sync>,
}

impl RelaunchContext {
    fn trigger_relaunch_self(&self, start_minimized: bool) {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let ctx = self.clone();
        if thread::Builder::new()
            .name("g304-relaunch-self".into())
            .spawn(move || match system::relaunch_self(start_minimized) {
                Ok(()) => {
                    shutdown_app(&ctx);
                }
                Err(e) => {
                    ctx.in_flight.store(false, Ordering::SeqCst);
                    eprintln!("G304 Hub relaunch failed: {e}");
                    system::show_windows_alert(
                        "G304 Hub",
                        &format!("Could not relaunch G304 Hub: {e}"),
                    );
                }
            })
            .is_err()
        {
            self.in_flight.store(false, Ordering::SeqCst);
        }
    }

    fn trigger_relaunch_admin(&self, start_minimized: bool) {
        if system::is_elevated()
            || self
                .in_flight
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return;
        }
        let ctx = self.clone();
        if thread::Builder::new()
            .name("g304-relaunch-admin".into())
            .spawn(move || match system::relaunch_as_administrator(start_minimized) {
                Ok(RelaunchOutcome::Launched) => {
                    shutdown_app(&ctx);
                }
                Ok(RelaunchOutcome::Cancelled) => {
                    ctx.in_flight.store(false, Ordering::SeqCst);
                }
                Err(e) => {
                    ctx.in_flight.store(false, Ordering::SeqCst);
                    eprintln!("G304 Hub admin relaunch failed: {e}");
                    system::show_windows_alert(
                        "G304 Hub",
                        &format!("Could not relaunch as Administrator: {e}"),
                    );
                }
            })
            .is_err()
        {
            self.in_flight.store(false, Ordering::SeqCst);
        }
    }
}

/// Thread-safe handle to the dedicated Windows tray-icon + Raw Input (`VK_F24`) listener thread.
/// Runs on its own Win32 `GetMessageW` message loop (0% idle CPU) so tray clicks, live battery
/// updates, and G6/F24 autoclicker toggling all work reliably in headless daemon mode.
#[derive(Clone)]
pub struct TrayController {
    thread_id: u32,
    msg_hwnd_raw: isize,
    latest: Arc<Mutex<TraySnapshot>>,
    relaunch_ctx: RelaunchContext,
    exited: Arc<(Mutex<bool>, Condvar)>,
}

impl TrayController {
    pub fn spawn(
        gui_launcher: GuiLauncher,
        quitting: Arc<AtomicBool>,
        worker_tx: Sender<WorkerCommand>,
        autoclicker: AutoclickerHandle,
        on_shutdown: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let latest = Arc::new(Mutex::new(TraySnapshot::default()));
        let latest_bg = Arc::clone(&latest);
        let exited = Arc::new((Mutex::new(false), Condvar::new()));
        let exited_bg = Arc::clone(&exited);
        let relaunch_in_flight = Arc::new(AtomicBool::new(false));
        let relaunch_in_flight_bg = Arc::clone(&relaunch_in_flight);
        let gl_ctrl = gui_launcher.clone();
        let qt_ctrl = Arc::clone(&quitting);
        let wtx_ctrl = worker_tx.clone();
        let ac_ctrl = autoclicker.clone();
        let sd_ctrl = Arc::clone(&on_shutdown);
        let (init_tx, init_rx) = mpsc::channel::<Result<(u32, isize), String>>();

        thread::Builder::new()
            .name("g304-tray-win32".into())
            .spawn(move || {
                // Shell_NotifyIconW requires COM initialized (STA) on the thread owning the tray HWND.
                unsafe {
                    let _ = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
                }
                struct ComGuard;
                impl Drop for ComGuard {
                    fn drop(&mut self) {
                        unsafe { CoUninitialize() };
                    }
                }
                let _com_guard = ComGuard;

                let tid = unsafe { GetCurrentThreadId() };

                let menu = Menu::new();
                let open_item = MenuItem::new("Open G304 Hub", true, None);
                let status_item = MenuItem::new("G304: Connecting...", false, None);
                let auto_item = MenuItem::new("Toggle Autoclicker (F24)", true, None);
                let hi_item = MenuItem::new("HI — Performance Mode (1000 Hz)", true, None);
                let lo_item = MenuItem::new("LO — Endurance Mode (125 Hz)", true, None);
                let refresh_item = MenuItem::new("Refresh Mouse Status", true, None);
                let relaunch_item = MenuItem::new("Relaunch G304 Hub", true, None);
                let relaunch_admin_item = if system::is_elevated() {
                    MenuItem::new("Running as Administrator", false, None)
                } else {
                    MenuItem::new("Relaunch as Administrator", true, None)
                };
                let quit_item = MenuItem::new("Quit G304 Hub", true, None);

                let open_id = open_item.id().clone();
                let auto_id = auto_item.id().clone();
                let hi_id = hi_item.id().clone();
                let lo_id = lo_item.id().clone();
                let refresh_id = refresh_item.id().clone();
                let relaunch_id = relaunch_item.id().clone();
                let relaunch_admin_id = relaunch_admin_item.id().clone();
                let quit_id = quit_item.id().clone();

                let _ = menu.append(&open_item);
                let _ = menu.append(&status_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&auto_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&hi_item);
                let _ = menu.append(&lo_item);
                let _ = menu.append(&refresh_item);
                let _ = menu.append(&PredefinedMenuItem::separator());
                let _ = menu.append(&relaunch_item);
                let _ = menu.append(&relaunch_admin_item);
                let _ = menu.append(&quit_item);

                let icon = match build_mouse_icon(TrayVisualState::Disconnected) {
                    Ok(ic) => ic,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                let tray_icon = match TrayIconBuilder::new()
                    .with_menu(Box::new(menu))
                    .with_tooltip("G304 Hub | Connecting...")
                    .with_icon(icon)
                    .build()
                {
                    Ok(t) => t,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("Failed creating tray icon: {e}")));
                        return;
                    }
                };

                // Register passive Raw Input keyboard sink (`RIDEV_INPUTSINK`) and a dedicated
                // HWND_MESSAGE window on this thread so WM_TRAY_QUIT / WM_TRAY_REFRESH are
                // window messages (never discarded by Win32 TrackPopupMenu modal loops).
                let refresh_pending = Arc::new(AtomicBool::new(false));
                let raw_sink =
                    RawInputSink::create(autoclicker.clone(), tid, Arc::clone(&refresh_pending));
                let msg_hwnd_raw = raw_sink.as_ref().map(|s| s.hwnd as isize).unwrap_or(0);

                // Ensure Win32 message queue exists before signalling ready
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    let _ = windows_sys::Win32::UI::WindowsAndMessaging::PeekMessageW(
                        &mut msg,
                        std::ptr::null_mut(),
                        0,
                        0,
                        0,
                    );
                }

                // Forward tray menu clicks directly to GuiLauncher / worker / autoclicker
                {
                    let gl = gui_launcher.clone();
                    let qt = Arc::clone(&quitting);
                    let wtx = worker_tx.clone();
                    let ac = autoclicker.clone();
                    let sd = Arc::clone(&on_shutdown);
                    let relaunch_ctx = RelaunchContext {
                        gui_launcher: gl,
                        quitting: Arc::clone(&qt),
                        worker_tx: wtx.clone(),
                        autoclicker: ac.clone(),
                        in_flight: relaunch_in_flight_bg,
                        tray_tid: tid,
                        msg_hwnd_raw,
                        on_shutdown: sd,
                    };
                    thread::Builder::new()
                        .name("g304-tray-menu-dispatch".into())
                        .spawn(move || {
                            let rx = MenuEvent::receiver();
                            while let Ok(ev) = rx.recv() {
                                if qt.load(Ordering::Relaxed) {
                                    break;
                                }
                                if handle_menu_id(
                                    &ev.id,
                                    &open_id,
                                    &auto_id,
                                    &hi_id,
                                    &lo_id,
                                    &refresh_id,
                                    &relaunch_id,
                                    &relaunch_admin_id,
                                    &quit_id,
                                    &relaunch_ctx,
                                ) {
                                    break;
                                }
                            }
                        })
                        .ok();
                }

                // Forward left-click / double-click on tray icon directly to GuiLauncher
                {
                    let gl = gui_launcher.clone();
                    let qt = Arc::clone(&quitting);
                    thread::Builder::new()
                        .name("g304-tray-click-dispatch".into())
                        .spawn(move || {
                            let rx = TrayIconEvent::receiver();
                            while let Ok(ev) = rx.recv() {
                                if qt.load(Ordering::Relaxed) {
                                    break;
                                }
                                let should_open = match ev {
                                    TrayIconEvent::DoubleClick {
                                        button: MouseButton::Left,
                                        ..
                                    } => true,
                                    TrayIconEvent::Click {
                                        button: MouseButton::Left,
                                        button_state: MouseButtonState::Up,
                                        ..
                                    } => true,
                                    _ => false,
                                };
                                if should_open {
                                    gl.open_or_focus();
                                }
                            }
                        })
                        .ok();
                }

                let _ = init_tx.send(Ok((tid, msg_hwnd_raw)));

                let mut last_visual = TrayVisualState::Disconnected;
                let mut last_tooltip = String::new();

                // Blocking Win32 message loop (0% idle CPU)
                unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        let mut should_refresh = msg.message == WM_TRAY_REFRESH
                            || refresh_pending.swap(false, Ordering::AcqRel);
                        if msg.message == WM_TRAY_QUIT {
                            PostQuitMessage(0);
                            continue;
                        } else if msg.message != WM_TRAY_REFRESH {
                            TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                            if refresh_pending.swap(false, Ordering::AcqRel) {
                                should_refresh = true;
                            }
                        }
                        if should_refresh {
                            if let Ok(mut snap) = latest_bg.lock().map(|g| g.clone()) {
                                if autoclicker.is_running() {
                                    let cfg = autoclicker.current_config();
                                    snap.visual = TrayVisualState::Autoclicking;
                                    snap.tooltip = format!(
                                        "G304 Hub | AUTOCLICK {} CPS ({}) | {}",
                                        cfg.cps,
                                        cfg.target_button.label(),
                                        snap.tooltip
                                            .strip_prefix("G304 Hub | ")
                                            .unwrap_or(&snap.tooltip)
                                    );
                                    snap.status_line = format!(
                                        "AUTOCLICK ON ({} CPS {})",
                                        cfg.cps,
                                        cfg.target_button.label()
                                    );
                                }
                                if snap.visual != last_visual {
                                    if let Ok(ic) = build_mouse_icon(snap.visual) {
                                        let _ = tray_icon.set_icon(Some(ic));
                                        last_visual = snap.visual;
                                    }
                                }
                                if snap.tooltip != last_tooltip {
                                    let _ = tray_icon.set_tooltip(Some(&snap.tooltip));
                                    status_item.set_text(&snap.status_line);
                                    last_tooltip = snap.tooltip;
                                }
                            }
                        }
                    }
                }
                drop(raw_sink);
                drop(tray_icon);
                let (lock, cvar) = &*exited_bg;
                if let Ok(mut done) = lock.lock() {
                    *done = true;
                    cvar.notify_all();
                }
            })
            .map_err(|e| format!("Failed spawning tray thread: {e}"))?;

        let (thread_id, msg_hwnd_raw) = init_rx
            .recv()
            .map_err(|_| "Tray thread exited before initialization".to_string())??;

        let relaunch_ctx = RelaunchContext {
            gui_launcher: gl_ctrl,
            quitting: qt_ctrl,
            worker_tx: wtx_ctrl,
            autoclicker: ac_ctrl,
            in_flight: relaunch_in_flight,
            tray_tid: thread_id,
            msg_hwnd_raw,
            on_shutdown: sd_ctrl,
        };

        Ok(Self {
            thread_id,
            msg_hwnd_raw,
            latest,
            relaunch_ctx,
            exited,
        })
    }

    pub fn wait_for_exit(&self) {
        let (lock, cvar) = &*self.exited;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (guard, res) = cvar
                .wait_timeout(done, remaining)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if res.timed_out() {
                break;
            }
        }
    }

    pub fn request_relaunch_admin(&self, start_minimized: bool) {
        self.relaunch_ctx.trigger_relaunch_admin(start_minimized);
    }

    pub fn request_quit(&self) {
        shutdown_app(&self.relaunch_ctx);
    }

    pub fn update(&self, snap: TraySnapshot) {
        let changed = if let Ok(mut guard) = self.latest.lock() {
            if *guard != snap {
                *guard = snap;
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            self.trigger_refresh();
        }
    }

    pub fn trigger_refresh(&self) {
        post_tray_msg(self.msg_hwnd_raw, self.thread_id, WM_TRAY_REFRESH);
    }

    pub fn shutdown(&self) {
        post_tray_msg(self.msg_hwnd_raw, self.thread_id, WM_TRAY_QUIT);
    }
}

fn post_tray_msg(msg_hwnd_raw: isize, thread_id: u32, msg: u32) {
    unsafe {
        if msg_hwnd_raw != 0 {
            let _ = PostMessageW(msg_hwnd_raw as HWND, msg, 0, 0);
        } else {
            let _ = PostThreadMessageW(thread_id, msg, 0, 0);
        }
    }
}

struct RawInputState {
    autoclicker: AutoclickerHandle,
    f24_held: bool,
    tray_tid: u32,
    refresh_pending: Arc<AtomicBool>,
}

struct RawInputSink {
    hwnd: HWND,
    state_ptr: *mut RawInputState,
}

impl RawInputSink {
    fn create(
        autoclicker: AutoclickerHandle,
        tray_tid: u32,
        refresh_pending: Arc<AtomicBool>,
    ) -> Option<Self> {
        let class_name: Vec<u16> = OsStr::new("G304HubRawInputSink")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let hinst = GetModuleHandleW(std::ptr::null());
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(raw_input_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: std::ptr::null_mut(),
                hCursor: std::ptr::null_mut(),
                hbrBackground: std::ptr::null_mut(),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class_name.as_ptr(),
            };
            let _ = RegisterClassW(&wc);

            let state_ptr = Box::into_raw(Box::new(RawInputState {
                autoclicker,
                f24_held: false,
                tray_tid,
                refresh_pending,
            }));

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                hinst,
                state_ptr as *const _,
            );
            if hwnd.is_null() {
                drop(Box::from_raw(state_ptr));
                return None;
            }

            let rid = RAWINPUTDEVICE {
                usUsagePage: 0x01, // Generic Desktop Controls
                usUsage: 0x06,     // Keyboard (receives G304's HID F24 keypress)
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            let ok = RegisterRawInputDevices(
                &rid,
                1,
                std::mem::size_of::<RAWINPUTDEVICE>() as u32,
            );
            if ok == 0 {
                eprintln!("G304 Hub warning: RegisterRawInputDevices failed; keeping message HWND for tray control.");
            }

            Some(Self { hwnd, state_ptr })
        }
    }
}

impl Drop for RawInputSink {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
            if !self.state_ptr.is_null() {
                drop(Box::from_raw(self.state_ptr));
                self.state_ptr = std::ptr::null_mut();
            }
        }
    }
}

unsafe extern "system" fn raw_input_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        if msg == WM_NCCREATE {
            let cs = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        if msg == WM_TRAY_QUIT {
            PostQuitMessage(0);
            return 0;
        }

        if msg == WM_TRAY_REFRESH {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RawInputState;
            if !ptr.is_null() {
                (*ptr).refresh_pending.store(true, Ordering::Release);
            }
            return 0;
        }

        if msg == WM_INPUT {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut RawInputState;
            if !ptr.is_null() {
                let st = &mut *ptr;
                // Properly 8-byte aligned buffer for RAWINPUT; on x86_64 Windows,
                // RIM_TYPEKEYBOARD payloads are 40 bytes (24-byte header + 16-byte RAWKEYBOARD)
                // whereas size_of::<RAWINPUT>() is 48 bytes due to RAWMOUSE.
                let mut raw_uninit = std::mem::MaybeUninit::<RAWINPUT>::zeroed();
                let mut size = std::mem::size_of::<RAWINPUT>() as u32;
                let copied = GetRawInputData(
                    lparam as HRAWINPUT,
                    RID_INPUT,
                    raw_uninit.as_mut_ptr() as *mut _,
                    &mut size,
                    std::mem::size_of::<RAWINPUTHEADER>() as u32,
                );
                let min_kb_len =
                    std::mem::size_of::<RAWINPUTHEADER>() + std::mem::size_of::<RAWKEYBOARD>();
                if copied != u32::MAX && (copied as usize) >= min_kb_len {
                    let raw = raw_uninit.assume_init();
                    if raw.header.dwType == RIM_TYPEKEYBOARD {
                        let kb = raw.data.keyboard;
                        if kb.VKey == VK_F24 {
                            let is_up = (kb.Flags as u32 & RI_KEY_BREAK) != 0;
                            if is_up {
                                st.f24_held = false;
                            } else if !st.f24_held {
                                st.f24_held = true;
                                st.autoclicker.toggle();
                                post_tray_msg(hwnd as isize, st.tray_tid, WM_TRAY_REFRESH);
                            }
                        }
                    }
                }
            }
            // Per Win32 Raw Input spec, always pass WM_INPUT to DefWindowProcW for cleanup.
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_menu_id(
    id: &MenuId,
    open_id: &MenuId,
    auto_id: &MenuId,
    hi_id: &MenuId,
    lo_id: &MenuId,
    refresh_id: &MenuId,
    relaunch_id: &MenuId,
    relaunch_admin_id: &MenuId,
    quit_id: &MenuId,
    ctx: &RelaunchContext,
) -> bool {
    if id == open_id {
        ctx.gui_launcher.open_or_focus();
        false
    } else if id == auto_id {
        ctx.autoclicker.toggle();
        post_tray_msg(ctx.msg_hwnd_raw, ctx.tray_tid, WM_TRAY_REFRESH);
        false
    } else if id == hi_id {
        let _ = ctx.worker_tx.send(WorkerCommand::SetPowerMode {
            mode: PowerMode::Performance,
            persist: true,
        });
        false
    } else if id == lo_id {
        let _ = ctx.worker_tx.send(WorkerCommand::SetPowerMode {
            mode: PowerMode::Endurance,
            persist: true,
        });
        false
    } else if id == refresh_id {
        let _ = ctx.worker_tx.send(WorkerCommand::Refresh);
        let _ = ctx.worker_tx.send(WorkerCommand::RefreshDiagnostics);
        false
    } else if id == relaunch_id {
        let start_minimized = !ctx.gui_launcher.is_open();
        ctx.trigger_relaunch_self(start_minimized);
        false
    } else if id == relaunch_admin_id {
        let start_minimized = !ctx.gui_launcher.is_open();
        ctx.trigger_relaunch_admin(start_minimized);
        false
    } else if id == quit_id {
        shutdown_app(ctx);
        true
    } else {
        false
    }
}

fn shutdown_app(ctx: &RelaunchContext) {
    if ctx.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    ctx.gui_launcher.close_gui();
    ctx.autoclicker.shutdown();
    let _ = ctx.worker_tx.send(WorkerCommand::Shutdown);
    post_tray_msg(ctx.msg_hwnd_raw, ctx.tray_tid, WM_TRAY_QUIT);
    (ctx.on_shutdown)();
}

/// Procedurally render a crisp 32x32 G304 mouse icon with a status-colored accent LED.
pub fn build_mouse_icon(state: TrayVisualState) -> Result<Icon, String> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];

    let accent: [u8; 4] = match state {
        TrayVisualState::Connected => [0x00, 0xC8, 0xFF, 0xFF],
        TrayVisualState::Autoclicking => [0x22, 0xC5, 0x5E, 0xFF],
        TrayVisualState::LowBattery => [0xF5, 0x9E, 0x0B, 0xFF],
        TrayVisualState::Disconnected => [0x94, 0xA3, 0xB8, 0xFF],
    };
    let body: [u8; 4] = [0x1C, 0x20, 0x2A, 0xFF];
    let border: [u8; 4] = match state {
        TrayVisualState::Connected => [0x00, 0xB8, 0xFC, 0xFF],
        TrayVisualState::Autoclicking => [0x22, 0xC5, 0x5E, 0xFF],
        TrayVisualState::LowBattery => [0xF5, 0x9E, 0x0B, 0xFF],
        TrayVisualState::Disconnected => [0x64, 0x74, 0x8B, 0xFF],
    };

    for y in 0..size {
        for x in 0..size {
            let fx = (x as f32 - 15.5) / 10.0;
            let fy = (y as f32 - 15.5) / 13.5;
            let width_scale = if fy > 0.0 {
                1.0 - 0.08 * fy
            } else {
                1.0 - 0.12 * (-fy)
            };
            let r2 = (fx / width_scale).powi(2) + fy * fy;
            let idx = (y * size + x) * 4;

            if r2 <= 1.0 {
                let mut px = if r2 > 0.78 { border } else { body };
                if (14..=17).contains(&x) && (6..=12).contains(&y) {
                    px = accent;
                }
                if (15..=16).contains(&x) && (3..=14).contains(&y) && !(6..=12).contains(&y) {
                    px = [0x38, 0x41, 0x52, 0xFF];
                }
                let dx = x as f32 - 15.5;
                let dy = y as f32 - 16.5;
                if dx * dx + dy * dy <= 4.0 {
                    px = accent;
                }
                rgba[idx..idx + 4].copy_from_slice(&px);
            }
        }
    }

    Icon::from_rgba(rgba, size as u32, size as u32)
        .map_err(|e| format!("Failed building tray icon: {e}"))
}
