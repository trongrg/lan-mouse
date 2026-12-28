use super::error::{EmulationError, WindowsEmulationCreationError};
use input_event::{
    BTN_BACK, BTN_FORWARD, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, Event, KeyboardEvent, PointerEvent,
    scancode,
};

use async_trait::async_trait;
use std::ops::BitOrAssign;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;
use tokio::task::AbortHandle;
use windows::Win32::Foundation::{CloseHandle, HANDLE, POINT};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetThreadDesktop, OpenInputDesktop,
    SetThreadDesktop,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_WHEEL, MOUSEINPUT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_0, KEYEVENTF_EXTENDEDKEY, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, XBUTTON1, XBUTTON2,
};

use super::mac_keys::{MacKeys, Out};
use super::motion_queue::{Item, MotionQueue};
use super::{Emulation, EmulationHandle};

// Desktop access rights for input injection
// GENERIC_WRITE (0x40000000) + DESKTOP_CREATEWINDOW (0x0002) + DESKTOP_HOOKCONTROL (0x0008)
// DF_ALLOWOTHERACCOUNTHOOK (0x0001) allows accessing desktops owned by other accounts
const GENERIC_WRITE: u32 = 0x40000000;
const DESKTOP_CREATEWINDOW: u32 = 0x0002;
const DESKTOP_HOOKCONTROL: u32 = 0x0008;
const DF_ALLOWOTHERACCOUNTHOOK: u32 = 0x0001;
const DESKTOP_ACCESS_FOR_INPUT: u32 = DESKTOP_CREATEWINDOW | DESKTOP_HOOKCONTROL | GENERIC_WRITE;

const DEFAULT_REPEAT_DELAY: Duration = Duration::from_millis(500);
const DEFAULT_REPEAT_INTERVAL: Duration = Duration::from_millis(32);

/// how long to wait for queued input (key releases) on shutdown
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// what the input thread does besides moving the pointer
enum Action {
    Input(INPUT),
    Lock,
    /// answer once everything queued before this is done
    Flush(Sender<()>),
}

type InputSender = Sender<Item<Action>>;

/// `SendInput` can take several milliseconds while a window is dragged,
/// longer than the time between two events of a fast mouse. On its own
/// thread it does not hold up the network, and waiting motion gets merged.
/// `refused` is set while Windows drops the motion.
fn spawn_input_thread(refused: Arc<AtomicBool>) -> InputSender {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for item in MotionQueue::new(rx) {
            match item {
                Item::Motion { dx, dy } => {
                    let before = cursor_pos();
                    rel_mouse(dx, dy);
                    // a pointer pushed against a screen edge does not move either
                    let stuck = (dx, dy) != (0, 0) && cursor_pos() == before;
                    refused.store(stuck && input_is_blocked(), Ordering::Relaxed);
                }
                Item::Other(Action::Input(input)) => send_input_safe(input),
                Item::Other(Action::Lock) => lock_workstation(),
                Item::Other(Action::Flush(done)) => {
                    let _ = done.send(());
                }
            }
        }
    });
    tx
}

fn queue(tx: &InputSender, item: Item<Action>) {
    if tx.send(item).is_err() {
        log::error!("input thread is gone");
    }
}

pub(crate) struct WindowsEmulation {
    input_tx: InputSender,
    refused: Arc<AtomicBool>,
    repeat_task: Option<AbortHandle>,
    mac_keys: MacKeys,
}

impl WindowsEmulation {
    pub(crate) fn new() -> Result<Self, WindowsEmulationCreationError> {
        let refused = Arc::new(AtomicBool::new(false));
        Ok(Self {
            input_tx: spawn_input_thread(refused.clone()),
            refused,
            repeat_task: None,
            mac_keys: MacKeys::default(),
        })
    }
}

#[async_trait]
impl Emulation for WindowsEmulation {
    async fn consume(&mut self, event: Event, _: EmulationHandle) -> Result<(), EmulationError> {
        match event {
            Event::Pointer(pointer_event) => match pointer_event {
                PointerEvent::Motion { time: _, dx, dy } => {
                    let (dx, dy) = (dx as i32, dy as i32);
                    queue(&self.input_tx, Item::Motion { dx, dy });
                }
                PointerEvent::Button {
                    time: _,
                    button,
                    state,
                } => mouse_button(&self.input_tx, button, state),
                PointerEvent::Axis {
                    time: _,
                    axis,
                    value,
                } => scroll(&self.input_tx, axis, value as i32),
                PointerEvent::AxisDiscrete120 { axis, value } => {
                    scroll(&self.input_tx, axis, value)
                }
            },
            Event::Keyboard(keyboard_event) => match keyboard_event {
                KeyboardEvent::Key {
                    time: _,
                    key,
                    state,
                } => {
                    for out in self.mac_keys.map(key, state) {
                        let (key, state) = match out {
                            // LockWorkStation() cannot be triggered via SendInput
                            // (Win+L is a Secure Attention Sequence), so lock directly.
                            Out::Lock => {
                                log::info!("Ctrl+Cmd+Q detected, locking workstation");
                                queue(&self.input_tx, Item::Other(Action::Lock));
                                continue;
                            }
                            Out::Key(key, state) => (key, state),
                        };
                        match state {
                            // pressed
                            0 => self.kill_repeat_task(),
                            1 => self.spawn_repeat_task(key).await,
                            _ => {}
                        }
                        key_event(&self.input_tx, key, state)
                    }
                }
                KeyboardEvent::Modifiers { .. } => {}
            },
        }
        // FIXME
        Ok(())
    }

    fn take_refused(&mut self) -> bool {
        self.refused.swap(false, Ordering::Relaxed)
    }

    async fn create(&mut self, _handle: EmulationHandle) {
        // left over from before the pointer went back
        self.refused.store(false, Ordering::Relaxed);
    }

    async fn destroy(&mut self, _handle: EmulationHandle) {}

    async fn terminate(&mut self) {
        let (done_tx, done_rx) = mpsc::channel();
        queue(&self.input_tx, Item::Other(Action::Flush(done_tx)));
        if done_rx.recv_timeout(FLUSH_TIMEOUT).is_err() {
            log::warn!("queued input was not sent in time");
        }
    }
}

impl WindowsEmulation {
    async fn spawn_repeat_task(&mut self, key: u32) {
        // there can only be one repeating key and it's
        // always the last to be pressed
        self.kill_repeat_task();
        let input_tx = self.input_tx.clone();
        let repeat_task = tokio::task::spawn_local(async move {
            tokio::time::sleep(DEFAULT_REPEAT_DELAY).await;
            loop {
                key_event(&input_tx, key, 1);
                tokio::time::sleep(DEFAULT_REPEAT_INTERVAL).await;
            }
        });
        self.repeat_task = Some(repeat_task.abort_handle());
    }
    fn kill_repeat_task(&mut self) {
        if let Some(task) = self.repeat_task.take() {
            task.abort();
        }
    }
}

/// Send input with desktop switching to handle UAC prompts and other secure desktops.
/// When running in a user session (spawned by the Windows service), this allows
/// input injection on the Secure Desktop (UAC prompts) by temporarily switching
/// to the current input desktop.
fn send_input_safe(input: INPUT) {
    unsafe {
        // Try to open the current input desktop (may be Secure Desktop during UAC)
        // This only works when running in the user's session, not from Session 0
        let input_desktop = match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(DF_ALLOWOTHERACCOUNTHOOK),
            true, // fInherit
            DESKTOP_ACCESS_FLAGS(DESKTOP_ACCESS_FOR_INPUT),
        ) {
            Ok(desktop) => desktop,
            Err(e) => {
                // Desktop switching not available - fall back to direct SendInput
                // This works for normal desktop but won't reach UAC/login screen
                log::debug!("OpenInputDesktop failed: {} - using direct SendInput", e);
                SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
                return;
            }
        };

        // Save current desktop, switch to input desktop, send input, restore
        let old_desktop = GetThreadDesktop(GetCurrentThreadId());

        if SetThreadDesktop(input_desktop).is_err() {
            log::warn!("SetThreadDesktop failed, using direct SendInput");
            let _ = CloseDesktop(input_desktop);
            SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
            return;
        }

        let count = SendInput(&[input], std::mem::size_of::<INPUT>() as i32);
        if count == 0 {
            log::warn!("SendInput failed after desktop switch");
        }

        // Restore original desktop
        if let Ok(desktop) = old_desktop {
            if !desktop.is_invalid() {
                let _ = SetThreadDesktop(desktop);
            }
        }
        let _ = CloseDesktop(input_desktop);
    }
}

fn cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok().map(|_| (p.x, p.y))
}

/// `SendInput` reports success even when Windows drops the input. It does so
/// for a program without administrator rights while a UAC prompt or the lock
/// screen is shown, or while a window of an administrator program has focus.
fn input_is_blocked() -> bool {
    unsafe {
        match OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(DF_ALLOWOTHERACCOUNTHOOK),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_ACCESS_FOR_INPUT),
        ) {
            Ok(desktop) => {
                let _ = CloseDesktop(desktop);
            }
            Err(_) => return true,
        }
        let mut pid = 0;
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid));
        if pid == 0 || is_elevated(GetCurrentProcess()).unwrap_or(false) {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return true;
        };
        let elevated = is_elevated(process);
        let _ = CloseHandle(process);
        // not allowed to look: it has more rights than we do
        elevated.unwrap_or(true)
    }
}

unsafe fn is_elevated(process: HANDLE) -> windows::core::Result<bool> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(process, TOKEN_QUERY, &mut token)?;
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0;
        let result = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        let _ = CloseHandle(token);
        result.map(|_| elevation.TokenIsElevated != 0)
    }
}

fn mouse_input(mi: MOUSEINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    }
}

fn keyboard_input(ki: KEYBDINPUT) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki },
    }
}

/// only called on the input thread
fn rel_mouse(dx: i32, dy: i32) {
    let mi = MOUSEINPUT {
        dx,
        dy,
        mouseData: 0,
        dwFlags: MOUSEEVENTF_MOVE,
        time: 0,
        dwExtraInfo: 0,
    };
    send_input_safe(mouse_input(mi));
}

fn mouse_button(tx: &InputSender, button: u32, state: u32) {
    let dw_flags = match state {
        0 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTUP,
            BTN_RIGHT => MOUSEEVENTF_RIGHTUP,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEUP,
            BTN_BACK => MOUSEEVENTF_XUP,
            BTN_FORWARD => MOUSEEVENTF_XUP,
            _ => return,
        },
        1 => match button {
            BTN_LEFT => MOUSEEVENTF_LEFTDOWN,
            BTN_RIGHT => MOUSEEVENTF_RIGHTDOWN,
            BTN_MIDDLE => MOUSEEVENTF_MIDDLEDOWN,
            BTN_BACK => MOUSEEVENTF_XDOWN,
            BTN_FORWARD => MOUSEEVENTF_XDOWN,
            _ => return,
        },
        _ => return,
    };
    let mouse_data = match button {
        BTN_BACK => XBUTTON1 as u32,
        BTN_FORWARD => XBUTTON2 as u32,
        _ => 0,
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0, // no movement
        mouseData: mouse_data,
        dwFlags: dw_flags,
        time: 0,
        dwExtraInfo: 0,
    };
    queue(tx, Item::Other(Action::Input(mouse_input(mi))));
}

fn scroll(tx: &InputSender, axis: u8, value: i32) {
    // WHEEL is positive up but HWHEEL positive right, like lan-mouse's horizontal axis
    let (event_type, value) = match axis {
        0 => (MOUSEEVENTF_WHEEL, value.saturating_neg()),
        1 => (MOUSEEVENTF_HWHEEL, value),
        _ => return,
    };
    let mi = MOUSEINPUT {
        dx: 0,
        dy: 0,
        mouseData: value as u32,
        dwFlags: event_type,
        time: 0,
        dwExtraInfo: 0,
    };
    queue(tx, Item::Other(Action::Input(mouse_input(mi))));
}

fn key_event(tx: &InputSender, key: u32, state: u8) {
    let scancode = match linux_keycode_to_windows_scancode(key) {
        Some(code) => code,
        None => return,
    };
    let extended = scancode > 0xff;
    let scancode = scancode & 0xff;
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags.bitor_assign(KEYEVENTF_EXTENDEDKEY);
    }
    if state == 0 {
        flags.bitor_assign(KEYEVENTF_KEYUP);
    }
    let ki = KEYBDINPUT {
        wVk: Default::default(),
        wScan: scancode,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    queue(tx, Item::Other(Action::Input(keyboard_input(ki))));
}

fn linux_keycode_to_windows_scancode(linux_keycode: u32) -> Option<u16> {
    let linux_scancode = match scancode::Linux::try_from(linux_keycode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("unknown keycode: {linux_keycode}");
            return None;
        }
    };
    log::trace!("linux code: {linux_scancode:?}");
    let windows_scancode = match scancode::Windows::try_from(linux_scancode) {
        Ok(s) => s,
        Err(_) => {
            log::warn!("failed to translate linux code into windows scancode: {linux_scancode:?}");
            return None;
        }
    };
    log::trace!("windows code: {windows_scancode:?}");
    Some(windows_scancode as u16)
}

/// Lock the workstation.
///
/// `Win+L` is a Secure Attention Sequence that Windows blocks from being
/// injected via `SendInput`.  When running inside a user session (Session != 0)
/// we can call `LockWorkStation()` which is the documented public API.
///
/// When running in Session 0 (the service session) there is no interactive
/// desktop to lock, so we disconnect the console session via
/// `WTSDisconnectSession` which achieves the same visible effect (returns to
/// the lock / login screen).
fn lock_workstation() {
    // Try the simple path first — works when we are in the user's session.
    unsafe {
        use windows::Win32::System::Shutdown::LockWorkStation;
        if LockWorkStation().is_ok() {
            log::info!("LockWorkStation succeeded");
            return;
        }
        log::warn!("LockWorkStation failed, trying WTSDisconnectSession");

        // Fallback for Session 0: disconnect the active console session.
        use windows::Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTSDisconnectSession, WTSGetActiveConsoleSessionId,
        };
        let session_id = WTSGetActiveConsoleSessionId();
        if WTSDisconnectSession(Some(WTS_CURRENT_SERVER_HANDLE), session_id, true).is_err() {
            log::error!("WTSDisconnectSession also failed");
        } else {
            log::info!("WTSDisconnectSession succeeded (session {})", session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// By hand, not as administrator, with an administrator window in focus:
    /// `cargo test -p input-emulation -- --ignored`
    #[test]
    #[ignore = "needs an administrator window in focus"]
    fn motion_under_an_administrator_window_is_reported() {
        let refused = Arc::new(AtomicBool::new(false));
        let tx = spawn_input_thread(refused.clone());
        queue(&tx, Item::Motion { dx: 5, dy: 5 });
        thread::sleep(Duration::from_millis(300));
        assert!(refused.load(Ordering::Relaxed));
    }

    /// The opposite, with an ordinary window in focus: a pointer held at a
    /// screen edge must stay.
    #[test]
    #[ignore = "needs an ordinary window in focus, moves the pointer"]
    fn motion_against_a_screen_edge_is_not_refused() {
        let refused = Arc::new(AtomicBool::new(false));
        let tx = spawn_input_thread(refused.clone());
        for _ in 0..3 {
            queue(&tx, Item::Motion { dx: 0, dy: -9999 });
            thread::sleep(Duration::from_millis(100));
        }
        assert!(!refused.load(Ordering::Relaxed));
    }
}
