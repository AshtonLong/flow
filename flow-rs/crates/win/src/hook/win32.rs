//! The Windows hook. The hook thread installs `WH_KEYBOARD_LL` and `WH_MOUSE_LL`
//! and runs their message loop; the hook procedures map the event, hand it on and
//! call `CallNextHookEx`.

use std::cell::RefCell;
use std::thread::{self, JoinHandle};

use crossbeam_channel::Sender;
use parking_lot::Mutex;
use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_QUIT,
};
use windows::core::PCWSTR;

use super::{HookBackend, InputEvent, InputSink};
use crate::keymap::{map_keyboard_event, map_mouse_event};

thread_local! {
    /// The hook thread's sink. Hook procedures run on the thread that installed them.
    static SINK: RefCell<Option<InputSink>> = const { RefCell::new(None) };
}

fn deliver(input: InputEvent) {
    SINK.with(|sink| {
        if let Ok(sink) = sink.try_borrow()
            && let Some(sink) = sink.as_ref()
        {
            sink(input);
        }
    });
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        // SAFETY: for HC_ACTION, lParam points to a KBDLLHOOKSTRUCT owned by the system for this call.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        if let Some(input) =
            map_keyboard_event(wparam.0 as u32, info.vkCode, info.scanCode, info.flags.0, info.dwExtraInfo)
        {
            deliver(input);
        }
    }
    // Never swallow input: every event goes on to the next hook and the app.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && lparam.0 != 0 {
        // SAFETY: for HC_ACTION, lParam points to an MSLLHOOKSTRUCT owned by the system for this call.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
        if let Some(input) = map_mouse_event(wparam.0 as u32, info.mouseData, info.dwExtraInfo) {
            deliver(input);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

struct HookThread {
    thread_id: u32,
    handle: JoinHandle<()>,
}

/// `WH_KEYBOARD_LL` and `WH_MOUSE_LL` on a dedicated thread with its own message loop.
#[derive(Default)]
pub struct Win32HookBackend {
    thread: Mutex<Option<HookThread>>,
}

fn hook_thread(sink: InputSink, ready: Sender<Result<u32, String>>) {
    SINK.with(|slot| *slot.borrow_mut() = Some(sink));
    unsafe {
        // Make sure this thread has a message queue before anyone posts WM_QUIT to it.
        let mut msg = MSG::default();
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let module = GetModuleHandleW(PCWSTR::null()).ok().map(|m| HINSTANCE(m.0));
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0);
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), module, 0);
        let (keyboard, mouse): (HHOOK, HHOOK) = match (keyboard, mouse) {
            (Ok(keyboard), Ok(mouse)) => (keyboard, mouse),
            (keyboard, mouse) => {
                let message =
                    [&keyboard, &mouse].iter().find_map(|r| r.as_ref().err().map(|e| e.message())).unwrap_or_default();
                for hook in [keyboard, mouse].into_iter().flatten() {
                    let _ = UnhookWindowsHookEx(hook);
                }
                let _ = ready.send(Err(format!("SetWindowsHookEx failed: {message}")));
                return;
            }
        };
        let _ = ready.send(Ok(GetCurrentThreadId()));
        // Low-level hooks are called through this thread's message loop.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(keyboard);
        let _ = UnhookWindowsHookEx(mouse);
    }
    SINK.with(|slot| *slot.borrow_mut() = None);
}

impl HookBackend for Win32HookBackend {
    fn start(&self, sink: InputSink) -> Result<(), String> {
        let mut slot = self.thread.lock();
        if slot.is_some() {
            return Ok(());
        }
        let (ready, started) = crossbeam_channel::bounded(1);
        let handle = thread::Builder::new()
            .name("flow-input-hook".into())
            .spawn(move || hook_thread(sink, ready))
            .map_err(|e| e.to_string())?;
        match started.recv() {
            Ok(Ok(thread_id)) => {
                *slot = Some(HookThread { thread_id, handle });
                Ok(())
            }
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                let _ = handle.join();
                Err("the hook thread exited".into())
            }
        }
    }

    fn stop(&self) {
        let Some(hook) = self.thread.lock().take() else { return };
        // The queue exists (see hook_thread), so the post only fails if the thread is gone.
        if unsafe { PostThreadMessageW(hook.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok() {
            let _ = hook.handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The real hook backend's lifecycle, without installing anything: stopping
    /// a backend that never started is a no-op.
    #[test]
    fn win32_backend_stop_without_start_is_harmless() {
        let backend = Win32HookBackend::default();
        backend.stop();
        backend.stop();
    }
}
