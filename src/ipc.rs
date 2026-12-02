use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
};

use crate::autoclicker::{AutoclickerConfig, AutoclickerHandle};
use crate::config::{PowerMode, config_dir};
use crate::hidpp::onboard::OnboardProfileData;
use crate::system;
use crate::worker::{SharedDeviceState, WorkerCommand, WorkerHandle};

const MAX_IPC_LINE_BYTES: u64 = 2 * 1024 * 1024;
const IPC_CONNECT_TIMEOUT: Duration = Duration::from_millis(800);
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEndpoint {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientRole {
    Gui,
    OneShot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClientHello {
    token: String,
    role: ClientRole,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GuiSyncState {
    pub device: SharedDeviceState,
    pub autoclicker_running: bool,
    pub autoclicker_config: AutoclickerConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcCommand {
    OpenGui,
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
    AutoclickerToggle,
    AutoclickerStop,
    AutoclickerUpdateConfig(AutoclickerConfig),
    RelaunchAdmin,
    QuitDaemon,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcEvent {
    Ack,
    StateUpdate(GuiSyncState),
    FocusWindow,
    CloseGui,
}

pub fn endpoint_path() -> PathBuf {
    config_dir().join("daemon.ipc")
}

fn write_endpoint_atomic(ep: &IpcEndpoint) -> Result<(), String> {
    let dir = config_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("Failed creating IPC dir: {e}"))?;
    let json = serde_json::to_string(ep).map_err(|e| format!("Failed serializing IPC info: {e}"))?;
    let target = endpoint_path();
    let tmp = dir.join(format!("daemon.ipc.{}.tmp", std::process::id()));
    fs::write(&tmp, json).map_err(|e| format!("Failed writing temp IPC file: {e}"))?;
    fs::rename(&tmp, &target).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("Failed replacing IPC file: {e}")
    })?;
    Ok(())
}

fn read_endpoint() -> Option<IpcEndpoint> {
    let raw = fs::read_to_string(endpoint_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn remove_endpoint_if_owned(port: u16) {
    let my_pid = std::process::id();
    if let Some(ep) = read_endpoint() {
        if ep.pid == my_pid && ep.port == port {
            let _ = fs::remove_file(endpoint_path());
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut String) -> std::io::Result<usize> {
    buf.clear();
    let n = reader.take(MAX_IPC_LINE_BYTES).read_line(buf)?;
    if n as u64 >= MAX_IPC_LINE_BYTES && !buf.ends_with('\n') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "IPC line exceeded maximum allowed size",
        ));
    }
    Ok(n)
}

/// Manages spawning, focusing, and cleanly closing the on-demand `--gui-client` child process.
#[derive(Clone)]
pub struct GuiLauncher {
    window_title: Arc<String>,
    child: Arc<Mutex<Option<Child>>>,
    gui_connected: Arc<AtomicBool>,
    focus_cb: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    close_cb: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl GuiLauncher {
    pub fn new(window_title: &str, gui_connected: Arc<AtomicBool>) -> Self {
        Self {
            window_title: Arc::new(window_title.to_string()),
            child: Arc::new(Mutex::new(None)),
            gui_connected,
            focus_cb: Arc::new(Mutex::new(None)),
            close_cb: Arc::new(Mutex::new(None)),
        }
    }

    pub fn bind_ipc_callbacks(
        &self,
        focus_cb: Arc<dyn Fn() + Send + Sync>,
        close_cb: Arc<dyn Fn() + Send + Sync>,
    ) {
        if let Ok(mut g) = self.focus_cb.lock() {
            *g = Some(focus_cb);
        }
        if let Ok(mut g) = self.close_cb.lock() {
            *g = Some(close_cb);
        }
    }

    pub fn is_open(&self) -> bool {
        if self.gui_connected.load(Ordering::Relaxed) {
            return true;
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                match child.try_wait() {
                    Ok(None) => return true,
                    _ => *guard = None,
                }
            }
        }
        false
    }

    pub fn open_or_focus(&self) {
        if self.gui_connected.load(Ordering::Relaxed) {
            if let Some(cb) = self.focus_cb.lock().ok().and_then(|g| g.clone()) {
                cb();
            }
            focus_window_by_title(&self.window_title);
            return;
        }

        let mut guard = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = guard.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    // Already starting or running; focus if window is created.
                    focus_window_by_title(&self.window_title);
                    return;
                }
                _ => {
                    *guard = None;
                }
            }
        }

        if let Ok(exe) = std::env::current_exe() {
            match Command::new(exe).arg("--gui-client").spawn() {
                Ok(child) => {
                    *guard = Some(child);
                }
                Err(e) => {
                    eprintln!("G304 Hub failed spawning GUI client: {e}");
                }
            }
        }
    }

    pub fn close_gui(&self) {
        if let Some(cb) = self.close_cb.lock().ok().and_then(|g| g.clone()) {
            cb();
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let still_alive = if let Ok(mut guard) = self.child.lock() {
                if let Some(child) = guard.as_mut() {
                    match child.try_wait() {
                        Ok(None) => true,
                        _ => {
                            *guard = None;
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            };
            if !still_alive {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

pub fn focus_window_by_title(title: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let hwnd = FindWindowW(std::ptr::null(), wide.as_ptr());
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_RESTORE);
            SetForegroundWindow(hwnd);
        }
    }
}

struct ClientSlot {
    id: u64,
    tx: SyncSender<String>,
    stream: TcpStream,
}

pub struct IpcServerCallbacks {
    pub worker_state: Arc<Mutex<SharedDeviceState>>,
    pub worker_tx: mpsc::Sender<WorkerCommand>,
    pub autoclicker: AutoclickerHandle,
    pub gui_launcher: GuiLauncher,
    pub gui_connected: Arc<AtomicBool>,
    pub on_relaunch_admin: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
    pub on_quit: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Clone)]
pub struct IpcServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<ClientSlot>>>,
    worker_state: Arc<Mutex<SharedDeviceState>>,
    autoclicker: AutoclickerHandle,
}

impl IpcServer {
    pub fn start(callbacks: IpcServerCallbacks) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("Failed binding local IPC listener: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("Failed reading IPC listener port: {e}"))?
            .port();
        let token = system::random_hex_token(32)?;

        let ep = IpcEndpoint {
            port,
            token: token.clone(),
            pid: std::process::id(),
        };
        write_endpoint_atomic(&ep)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let clients: Arc<Mutex<Vec<ClientSlot>>> = Arc::new(Mutex::new(Vec::new()));
        let next_client_id = Arc::new(AtomicU64::new(1));

        let server = Self {
            port,
            shutdown: Arc::clone(&shutdown),
            clients: Arc::clone(&clients),
            worker_state: Arc::clone(&callbacks.worker_state),
            autoclicker: callbacks.autoclicker.clone(),
        };

        // Bind focus/close broadcast callbacks into GuiLauncher
        {
            let srv_focus = server.clone();
            let srv_close = server.clone();
            callbacks.gui_launcher.bind_ipc_callbacks(
                Arc::new(move || srv_focus.broadcast_event(&IpcEvent::FocusWindow)),
                Arc::new(move || srv_close.broadcast_event(&IpcEvent::CloseGui)),
            );
        }

        let srv_accept = server.clone();
        let cb_arc = Arc::new(callbacks);
        thread::Builder::new()
            .name("g304-ipc-accept".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                    let Ok(stream) = incoming else { continue };
                    let _ = stream.set_nodelay(true);
                    let token_c = token.clone();
                    let srv_c = srv_accept.clone();
                    let cb_c = Arc::clone(&cb_arc);
                    let clients_c = Arc::clone(&clients);
                    let shutdown_c = Arc::clone(&shutdown);
                    let cid = next_client_id.fetch_add(1, Ordering::Relaxed);
                    thread::Builder::new()
                        .name(format!("g304-ipc-conn-{cid}"))
                        .spawn(move || {
                            handle_connection(
                                cid,
                                stream,
                                &token_c,
                                srv_c,
                                cb_c,
                                clients_c,
                                shutdown_c,
                            );
                        })
                        .ok();
                }
            })
            .map_err(|e| format!("Failed spawning IPC accept thread: {e}"))?;

        Ok(server)
    }

    pub fn build_sync_state(&self) -> GuiSyncState {
        let device = self
            .worker_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        GuiSyncState {
            device,
            autoclicker_running: self.autoclicker.is_running(),
            autoclicker_config: self.autoclicker.current_config(),
        }
    }

    pub fn broadcast_state(&self) {
        let has_clients = self
            .clients
            .lock()
            .map(|g| !g.is_empty())
            .unwrap_or(false);
        if !has_clients {
            return;
        }
        let state = self.build_sync_state();
        self.broadcast_event(&IpcEvent::StateUpdate(state));
    }

    pub fn broadcast_event(&self, ev: &IpcEvent) {
        let Ok(mut line) = serde_json::to_string(ev) else {
            return;
        };
        line.push('\n');
        let is_close = matches!(ev, IpcEvent::CloseGui);
        let mut guard = self.clients.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|slot| match slot.tx.try_send(line.clone()) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                if is_close {
                    let _ = slot.stream.shutdown(std::net::Shutdown::Both);
                    false
                } else {
                    true
                }
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        });
    }

    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        self.broadcast_event(&IpcEvent::CloseGui);
        thread::sleep(Duration::from_millis(40));
        if let Ok(mut guard) = self.clients.lock() {
            for slot in guard.drain(..) {
                let _ = slot.stream.shutdown(std::net::Shutdown::Both);
            }
        }
        system::set_eco_gui_active(false);
        remove_endpoint_if_owned(self.port);
        // Unblock listener.incoming()
        let addr = SocketAddr::from(([127, 0, 0, 1], self.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(150));
    }
}

fn handle_connection(
    cid: u64,
    stream: TcpStream,
    expected_token: &str,
    server: IpcServer,
    cb: Arc<IpcServerCallbacks>,
    clients: Arc<Mutex<Vec<ClientSlot>>>,
    shutdown: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

    let Ok(write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();

    // 1. Authenticate first line
    if read_bounded_line(&mut reader, &mut line).unwrap_or(0) == 0 {
        return;
    }
    let Ok(hello) = serde_json::from_str::<ClientHello>(line.trim()) else {
        return;
    };
    if !constant_time_eq(hello.token.as_bytes(), expected_token.as_bytes()) {
        return;
    }

    match hello.role {
        ClientRole::OneShot => {
            if read_bounded_line(&mut reader, &mut line).unwrap_or(0) == 0 {
                return;
            }
            if let Ok(cmd) = serde_json::from_str::<IpcCommand>(line.trim()) {
                let is_quit = matches!(cmd, IpcCommand::QuitDaemon);
                if is_quit {
                    // Acknowledge BEFORE running shutdown_app -> close_gui() so the closing GUI
                    // client receives Ack immediately without a 1.5 s circular wait.
                    let mut writer = BufWriter::new(write_stream);
                    if let Ok(ack) = serde_json::to_string(&IpcEvent::Ack) {
                        let _ = writer.write_all(ack.as_bytes());
                        let _ = writer.write_all(b"\n");
                        let _ = writer.flush();
                    }
                    dispatch_command(cmd, &server, &cb);
                } else {
                    dispatch_command(cmd, &server, &cb);
                    let mut writer = BufWriter::new(write_stream);
                    if let Ok(ack) = serde_json::to_string(&IpcEvent::Ack) {
                        let _ = writer.write_all(ack.as_bytes());
                        let _ = writer.write_all(b"\n");
                        let _ = writer.flush();
                    }
                }
            }
        }
        ClientRole::Gui => {
            // GUI connections stay open indefinitely; clear read timeout so we block with 0 CPU.
            let _ = reader.get_ref().set_read_timeout(None);
            let Ok(ctrl_stream) = write_stream.try_clone() else {
                return;
            };

            let (tx, rx) = mpsc::sync_channel::<String>(64);
            // Queue initial state snapshot right away
            if let Ok(mut init_line) =
                serde_json::to_string(&IpcEvent::StateUpdate(server.build_sync_state()))
            {
                init_line.push('\n');
                let _ = tx.try_send(init_line);
            }

            {
                let mut guard = clients.lock().unwrap_or_else(|e| e.into_inner());
                guard.push(ClientSlot {
                    id: cid,
                    tx,
                    stream: ctrl_stream,
                });
                cb.gui_connected.store(true, Ordering::SeqCst);
                // Serialized under `clients` lock so overlapping connect/disconnect cannot invert EcoQoS.
                system::set_eco_gui_active(true);
            }
            // Refresh diagnostics once for the opened GUI
            let _ = cb.worker_tx.send(WorkerCommand::RefreshDiagnostics);

            let writer_handle = thread::Builder::new()
                .name(format!("g304-ipc-writer-{cid}"))
                .spawn(move || {
                    let mut writer = BufWriter::new(write_stream);
                    while let Ok(msg) = rx.recv() {
                        if writer.write_all(msg.as_bytes()).is_err() || writer.flush().is_err() {
                            break;
                        }
                    }
                })
                .ok();

            loop {
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                match read_bounded_line(&mut reader, &mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(cmd) = serde_json::from_str::<IpcCommand>(trimmed) {
                            dispatch_command(cmd, &server, &cb);
                        }
                    }
                    Err(_) => break,
                }
            }

            {
                let mut guard = clients.lock().unwrap_or_else(|e| e.into_inner());
                guard.retain(|slot| slot.id != cid);
                let any = !guard.is_empty();
                cb.gui_connected.store(any, Ordering::SeqCst);
                if !any {
                    system::set_eco_gui_active(false);
                }
            }
            if let Some(h) = writer_handle {
                let _ = h.join();
            }
        }
    }
}

fn dispatch_command(cmd: IpcCommand, server: &IpcServer, cb: &IpcServerCallbacks) {
    match cmd {
        IpcCommand::OpenGui => {
            cb.gui_launcher.open_or_focus();
        }
        IpcCommand::Refresh => {
            let _ = cb.worker_tx.send(WorkerCommand::Refresh);
        }
        IpcCommand::RefreshDiagnostics => {
            let _ = cb.worker_tx.send(WorkerCommand::RefreshDiagnostics);
        }
        IpcCommand::HardenReceiver => {
            let _ = cb.worker_tx.send(WorkerCommand::HardenReceiver);
        }
        IpcCommand::FlashProfiles {
            profiles,
            active_slot,
            power_mode,
        } => {
            let _ = cb.worker_tx.send(WorkerCommand::FlashProfiles {
                profiles,
                active_slot,
                power_mode,
            });
        }
        IpcCommand::SetPowerMode { mode, persist } => {
            if let Ok(mut st) = cb.worker_state.lock() {
                st.desired_power_mode = mode;
            }
            server.broadcast_state();
            let _ = cb
                .worker_tx
                .send(WorkerCommand::SetPowerMode { mode, persist });
        }
        IpcCommand::SetActiveDpiIndex(idx) => {
            let _ = cb.worker_tx.send(WorkerCommand::SetActiveDpiIndex(idx));
        }
        IpcCommand::UpdateConfigFlags {
            enforce_performance_on_reconnect,
            desired_power_mode,
            low_battery_alert_enabled,
            low_battery_threshold_pct,
        } => {
            let _ = cb.worker_tx.send(WorkerCommand::UpdateConfigFlags {
                enforce_performance_on_reconnect,
                desired_power_mode,
                low_battery_alert_enabled,
                low_battery_threshold_pct,
            });
        }
        IpcCommand::ClearEventLog => {
            let _ = cb.worker_tx.send(WorkerCommand::ClearEventLog);
        }
        IpcCommand::AutoclickerToggle => {
            cb.autoclicker.toggle();
        }
        IpcCommand::AutoclickerStop => {
            cb.autoclicker.stop();
        }
        IpcCommand::AutoclickerUpdateConfig(cfg) => {
            cb.autoclicker.update_config(cfg);
        }
        IpcCommand::RelaunchAdmin => {
            if let Some(f) = cb.on_relaunch_admin.lock().ok().and_then(|g| g.clone()) {
                f();
            }
        }
        IpcCommand::QuitDaemon => {
            (cb.on_quit)();
        }
    }
}

/// Ask an already-running daemon to open or focus the GUI window (with brief startup retry).
pub fn request_open_gui_from_running_daemon() -> bool {
    let deadline = Instant::now() + Duration::from_millis(1200);
    loop {
        if let Some(ep) = read_endpoint() {
            if send_one_shot(&ep, &IpcCommand::OpenGui).is_ok() {
                return true;
            }
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn send_one_shot(ep: &IpcEndpoint, cmd: &IpcCommand) -> Result<(), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], ep.port));
    let stream = TcpStream::connect_timeout(&addr, IPC_CONNECT_TIMEOUT)
        .map_err(|e| format!("IPC connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IPC_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));

    let read_stream = stream
        .try_clone()
        .map_err(|e| format!("IPC clone failed: {e}"))?;
    let mut writer = BufWriter::new(stream);
    let hello = ClientHello {
        token: ep.token.clone(),
        role: ClientRole::OneShot,
    };
    let hello_json = serde_json::to_string(&hello).map_err(|e| e.to_string())?;
    let cmd_json = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
    writer
        .write_all(format!("{hello_json}\n{cmd_json}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    let n = read_bounded_line(&mut reader, &mut line).map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("Daemon closed connection before ack".into());
    }
    match serde_json::from_str::<IpcEvent>(line.trim()) {
        Ok(IpcEvent::Ack) => Ok(()),
        _ => Err("Unexpected response from daemon".into()),
    }
}

/// Persistent IPC client used by the short-lived `--gui-client` process.
pub struct IpcClient {
    endpoint: IpcEndpoint,
    writer: Mutex<BufWriter<TcpStream>>,
    pub state: Arc<Mutex<GuiSyncState>>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    hwnd_raw: Arc<Mutex<isize>>,
    focus_requested: Arc<AtomicBool>,
    close_requested: Arc<AtomicBool>,
    daemon_disconnected: Arc<AtomicBool>,
}

impl IpcClient {
    pub fn connect_default() -> Result<Self, String> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last_err = "daemon.ipc not found".to_string();
        loop {
            if let Some(ep) = read_endpoint() {
                match Self::connect_endpoint(&ep) {
                    Ok(client) => return Ok(client),
                    Err(e) => last_err = e,
                }
            }
            if Instant::now() >= deadline {
                return Err(format!("Could not connect to G304 Hub daemon: {last_err}"));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn connect_endpoint(ep: &IpcEndpoint) -> Result<Self, String> {
        let addr = SocketAddr::from(([127, 0, 0, 1], ep.port));
        let stream = TcpStream::connect_timeout(&addr, IPC_CONNECT_TIMEOUT)
            .map_err(|e| format!("TCP connect failed: {e}"))?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_write_timeout(Some(IPC_IO_TIMEOUT));
        let read_stream = stream
            .try_clone()
            .map_err(|e| format!("TCP clone failed: {e}"))?;
        let _ = read_stream.set_read_timeout(Some(IPC_IO_TIMEOUT));

        let mut writer = BufWriter::new(stream);
        let hello = ClientHello {
            token: ep.token.clone(),
            role: ClientRole::Gui,
        };
        let hello_json = serde_json::to_string(&hello).map_err(|e| e.to_string())?;
        writer
            .write_all(format!("{hello_json}\n").as_bytes())
            .map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;

        // Synchronously verify auth by reading the daemon's initial StateUpdate before opening GUI.
        // If token failed or daemon.ipc was stale, server closes (EOF) and connect_default retries.
        let mut reader = BufReader::new(read_stream);
        let mut first_line = String::new();
        let n = read_bounded_line(&mut reader, &mut first_line)
            .map_err(|e| format!("Failed reading initial daemon state: {e}"))?;
        if n == 0 {
            return Err("Daemon closed connection during auth handshake".into());
        }
        let initial_state = match serde_json::from_str::<IpcEvent>(first_line.trim()) {
            Ok(IpcEvent::StateUpdate(sync)) => sync,
            _ => return Err("Unexpected initial IPC event from daemon".into()),
        };
        // Clear read timeout now that handshake succeeded so background reader blocks with 0 CPU.
        let _ = reader.get_ref().set_read_timeout(None);

        let state = Arc::new(Mutex::new(initial_state));
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
        let hwnd_raw: Arc<Mutex<isize>> = Arc::new(Mutex::new(0));
        let focus_requested = Arc::new(AtomicBool::new(false));
        let close_requested = Arc::new(AtomicBool::new(false));
        let daemon_disconnected = Arc::new(AtomicBool::new(false));

        let state_bg = Arc::clone(&state);
        let ctx_bg = Arc::clone(&repaint_ctx);
        let hwnd_bg = Arc::clone(&hwnd_raw);
        let focus_bg = Arc::clone(&focus_requested);
        let close_bg = Arc::clone(&close_requested);
        let disc_bg = Arc::clone(&daemon_disconnected);

        thread::Builder::new()
            .name("g304-gui-ipc-reader".into())
            .spawn(move || {
                let mut line = String::new();
                loop {
                    match read_bounded_line(&mut reader, &mut line) {
                        Ok(0) | Err(_) => {
                            disc_bg.store(true, Ordering::SeqCst);
                            close_bg.store(true, Ordering::SeqCst);
                            request_egui_repaint(&ctx_bg);
                            break;
                        }
                        Ok(_) => {
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            if let Ok(ev) = serde_json::from_str::<IpcEvent>(trimmed) {
                                match ev {
                                    IpcEvent::StateUpdate(sync) => {
                                        if let Ok(mut g) = state_bg.lock() {
                                            *g = sync;
                                        }
                                        request_egui_repaint(&ctx_bg);
                                    }
                                    IpcEvent::FocusWindow => {
                                        focus_bg.store(true, Ordering::SeqCst);
                                        if let Ok(h) = hwnd_bg.lock() {
                                            if *h != 0 {
                                                unsafe {
                                                    let hwnd = *h as HWND;
                                                    ShowWindow(hwnd, SW_RESTORE);
                                                    SetForegroundWindow(hwnd);
                                                }
                                            }
                                        }
                                        request_egui_repaint(&ctx_bg);
                                    }
                                    IpcEvent::CloseGui => {
                                        close_bg.store(true, Ordering::SeqCst);
                                        request_egui_repaint(&ctx_bg);
                                        break;
                                    }
                                    IpcEvent::Ack => {}
                                }
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("Failed spawning GUI IPC reader thread: {e}"))?;

        Ok(Self {
            endpoint: ep.clone(),
            writer: Mutex::new(writer),
            state,
            repaint_ctx,
            hwnd_raw,
            focus_requested,
            close_requested,
            daemon_disconnected,
        })
    }

    pub fn bind_ui(&self, ctx: egui::Context, hwnd_raw: isize) {
        if let Ok(mut g) = self.repaint_ctx.lock() {
            *g = Some(ctx);
        }
        if let Ok(mut g) = self.hwnd_raw.lock() {
            *g = hwnd_raw;
        }
    }

    pub fn send(&self, cmd: IpcCommand) {
        let Ok(json) = serde_json::to_string(&cmd) else {
            return;
        };
        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(json.as_bytes());
            let _ = w.write_all(b"\n");
            let _ = w.flush();
        }
    }

    /// Synchronously deliver `QuitDaemon` via acknowledged one-shot IPC so closing the GUI
    /// immediately afterwards cannot drop the quit request via TCP RST.
    pub fn send_quit_daemon_ack(&self) {
        if send_one_shot(&self.endpoint, &IpcCommand::QuitDaemon).is_err() {
            self.send(IpcCommand::QuitDaemon);
        }
    }

    pub fn take_focus_requested(&self) -> bool {
        self.focus_requested.swap(false, Ordering::SeqCst)
    }

    pub fn should_close(&self) -> bool {
        self.close_requested.load(Ordering::Relaxed)
            || self.daemon_disconnected.load(Ordering::Relaxed)
    }

    pub fn snapshot(&self) -> GuiSyncState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for IpcClient {
    fn drop(&mut self) {
        if let Ok(w) = self.writer.lock() {
            // Graceful half-close (FIN) so unread RX bytes never emit a TCP RST.
            let _ = w.get_ref().shutdown(std::net::Shutdown::Write);
        }
    }
}

fn request_egui_repaint(ctx_slot: &Arc<Mutex<Option<egui::Context>>>) {
    if let Ok(guard) = ctx_slot.lock() {
        if let Some(ctx) = guard.as_ref() {
            ctx.request_repaint();
        }
    }
}

/// Wire `WorkerHandle` + `AutoclickerHandle` into `IpcServer` (unconditionally, even if tray failed).
pub fn wire_server_notifications(
    server: &IpcServer,
    worker: &WorkerHandle,
    autoclicker: &AutoclickerHandle,
    tray: Option<&crate::tray::TrayController>,
) {
    let srv_w = server.clone();
    worker.set_state_notifier(Arc::new(move || {
        srv_w.broadcast_state();
    }));

    let srv_a = server.clone();
    let tray_a = tray.cloned();
    autoclicker.set_on_change(Arc::new(move || {
        if let Some(ref t) = tray_a {
            t.trigger_refresh();
        }
        srv_a.broadcast_state();
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_checks_exact_bytes() {
        assert!(constant_time_eq(b"abcdef0123", b"abcdef0123"));
        assert!(!constant_time_eq(b"abcdef0123", b"abcdef0124"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn loopback_ipc_auth_and_state_roundtrip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let token = system::random_hex_token(16).unwrap();

        let (cmd_tx, cmd_rx) = mpsc::channel::<IpcCommand>();
        let token_srv = token.clone();
        let srv_handle = thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let stream = stream.unwrap();
                let write_stream = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if read_bounded_line(&mut reader, &mut line).unwrap() == 0 {
                    continue;
                }
                let hello: ClientHello = serde_json::from_str(line.trim()).unwrap();
                if !constant_time_eq(hello.token.as_bytes(), token_srv.as_bytes()) {
                    continue;
                }
                if read_bounded_line(&mut reader, &mut line).unwrap() > 0 {
                    let cmd: IpcCommand = serde_json::from_str(line.trim()).unwrap();
                    let _ = cmd_tx.send(cmd);
                    let mut w = BufWriter::new(write_stream);
                    w.write_all(
                        format!("{}\n", serde_json::to_string(&IpcEvent::Ack).unwrap()).as_bytes(),
                    )
                    .unwrap();
                    w.flush().unwrap();
                }
            }
        });

        // Wrong token must fail
        let bad_ep = IpcEndpoint {
            port,
            token: "00000000000000000000000000000000".into(),
            pid: std::process::id(),
        };
        assert!(send_one_shot(&bad_ep, &IpcCommand::OpenGui).is_err());

        // Right token succeeds and delivers command
        let good_ep = IpcEndpoint {
            port,
            token,
            pid: std::process::id(),
        };
        send_one_shot(&good_ep, &IpcCommand::OpenGui).unwrap();
        assert!(matches!(cmd_rx.recv().unwrap(), IpcCommand::OpenGui));
        srv_handle.join().unwrap();
    }
}
