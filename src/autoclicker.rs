use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEINPUT, SendInput,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AutoclickButton {
    Left,
    Right,
    Middle,
}

impl AutoclickButton {
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "Left Click",
            Self::Right => "Right Click",
            Self::Middle => "Middle Click",
        }
    }

    fn down_up_flags(self) -> (u32, u32) {
        match self {
            Self::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            Self::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
            Self::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoclickerConfig {
    pub cps: u32,
    pub target_button: AutoclickButton,
}

impl Default for AutoclickerConfig {
    fn default() -> Self {
        Self {
            cps: 30,
            target_button: AutoclickButton::Left,
        }
    }
}

impl AutoclickerConfig {
    pub fn normalize(&mut self) {
        self.cps = self.cps.clamp(1, 100);
    }
}

struct SharedControl {
    running: bool,
    shutdown: bool,
    config: AutoclickerConfig,
}

/// RAII guard enabling 1 ms Windows timer resolution ONLY while the autoclicker is actively firing.
struct HighResTimerGuard;

impl HighResTimerGuard {
    fn acquire() -> Self {
        unsafe {
            let _ = timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = timeEndPeriod(1);
        }
    }
}

/// Zero-idle-CPU background autoclicker engine controlled via toggle/stop.
/// Uses Win32 `SendInput` with 1 ms timer resolution (scoped strictly to active clicking)
/// and accurate deadline pacing so 30 CPS hits ~33.3 ms per click cleanly.
#[derive(Clone)]
pub struct AutoclickerHandle {
    ctrl: Arc<(Mutex<SharedControl>, Condvar)>,
    active_flag: Arc<AtomicBool>,
    on_change: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl AutoclickerHandle {
    pub fn spawn(initial: AutoclickerConfig) -> Self {
        let mut cfg = initial;
        cfg.normalize();

        let ctrl = Arc::new((
            Mutex::new(SharedControl {
                running: false,
                shutdown: false,
                config: cfg,
            }),
            Condvar::new(),
        ));
        let active_flag = Arc::new(AtomicBool::new(false));
        let on_change: Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>> = Arc::new(Mutex::new(None));

        let ctrl_bg = Arc::clone(&ctrl);
        let active_bg = Arc::clone(&active_flag);
        thread::Builder::new()
            .name("g304-autoclicker".into())
            .spawn(move || run_click_loop(ctrl_bg, active_bg))
            .expect("failed to spawn autoclicker thread");

        Self {
            ctrl,
            active_flag,
            on_change,
        }
    }

    pub fn set_on_change(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        if let Ok(mut guard) = self.on_change.lock() {
            *guard = Some(cb);
        }
    }

    pub fn is_running(&self) -> bool {
        self.active_flag.load(Ordering::Relaxed)
    }

    pub fn toggle(&self) -> bool {
        let new_state = {
            let (lock, cvar) = &*self.ctrl;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.running = !st.running;
            let now = st.running;
            crate::system::set_eco_autoclicker_active(now);
            self.active_flag.store(now, Ordering::SeqCst);
            cvar.notify_all();
            now
        };
        self.notify_change();
        new_state
    }

    pub fn stop(&self) {
        {
            let (lock, cvar) = &*self.ctrl;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            if !st.running {
                return;
            }
            st.running = false;
            crate::system::set_eco_autoclicker_active(false);
            self.active_flag.store(false, Ordering::SeqCst);
            cvar.notify_all();
        }
        self.notify_change();
    }

    pub fn update_config(&self, mut cfg: AutoclickerConfig) {
        cfg.normalize();
        {
            let (lock, _) = &*self.ctrl;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.config = cfg;
            // Intentionally do NOT notify_all so dragging the CPS slider never triggers an extra click.
        }
        self.notify_change();
    }

    pub fn current_config(&self) -> AutoclickerConfig {
        let (lock, _) = &*self.ctrl;
        lock.lock().unwrap_or_else(|e| e.into_inner()).config
    }

    pub fn shutdown(&self) {
        let (lock, cvar) = &*self.ctrl;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.running = false;
        st.shutdown = true;
        crate::system::set_eco_autoclicker_active(false);
        self.active_flag.store(false, Ordering::SeqCst);
        cvar.notify_all();
    }

    fn notify_change(&self) {
        let cb = self.on_change.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb();
        }
    }
}

fn run_click_loop(
    ctrl: Arc<(Mutex<SharedControl>, Condvar)>,
    active_flag: Arc<AtomicBool>,
) {
    let (lock, cvar) = &*ctrl;

    loop {
        let mut cur_cfg = {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !st.running && !st.shutdown {
                st = cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.shutdown {
                active_flag.store(false, Ordering::SeqCst);
                return;
            }
            st.config
        };

        // EcoQoS is already inhibited atomically under `ctrl` lock by `toggle()`.
        // Enable 1 ms Windows timer resolution strictly while actively clicking.
        let _timer_guard = HighResTimerGuard::acquire();
        let mut next_tick = Instant::now();

        'active: loop {
            let period_us = 1_000_000u64 / cur_cfg.cps.clamp(1, 100) as u64;
            let period = Duration::from_micros(period_us);
            let hold = Duration::from_millis(2).min(period / 4);

            send_mouse_click(cur_cfg.target_button, hold);

            next_tick += period;
            let now = Instant::now();
            if next_tick < now {
                // Clamp drift without adding an extra penalty period on overrun.
                next_tick = now;
            }

            // Wait cleanly until next_tick, waking immediately only on stop/shutdown.
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if !st.running || st.shutdown {
                    break 'active;
                }
                cur_cfg = st.config;
                let remaining = next_tick.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (guard, wait_res) = cvar
                    .wait_timeout(st, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                st = guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
    }
}

fn send_mouse_click(button: AutoclickButton, hold: Duration) {
    let (down_flag, up_flag) = button.down_up_flags();
    send_mouse_event(down_flag);
    if !hold.is_zero() {
        thread::sleep(hold);
    }
    send_mouse_event(up_flag);
}

fn send_mouse_event(flags: u32) {
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    unsafe {
        let _ = SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
    }
}
