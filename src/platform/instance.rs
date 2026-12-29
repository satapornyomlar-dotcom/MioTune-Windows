//! Single-instance guard for Windows using a Named Mutex + Named Auto-Reset Event.
//!
//! Prevents launching duplicate MioTune processes (which would duplicate tray icons,
//! conflict on global hotkeys, and race on shared JSON store writes). When a second
//! instance starts, it signals the existing instance's activation event so the running
//! window restores from minimized/tray state and comes to the foreground, then exits.

use crate::platform::PlatformEvent;
use std::sync::{Arc, mpsc};

#[cfg(target_os = "windows")]
mod win_impl {
    #![allow(unsafe_code)]

    use super::{Arc, PlatformEvent, mpsc};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
        WaitForSingleObject,
    };
    use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
    use windows::core::PCWSTR;

    const DEFAULT_MUTEX_NAME: &str = "Local\\MioTuneWindows_SingleInstance_v1";
    const DEFAULT_EVENT_NAME: &str = "Local\\MioTuneWindows_Activate_v1";

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// RAII single-instance lock + zero-CPU activation listener for the primary process.
    pub struct SingleInstanceGuard {
        mutex: isize,
        event: isize,
        stopping: Arc<AtomicBool>,
        listener: Option<JoinHandle<()>>,
    }

    impl SingleInstanceGuard {
        /// Attempts to become the sole running MioTune instance.
        /// Returns `None` if another instance is already active (after signaling it to wake).
        pub fn acquire() -> Option<Self> {
            Self::acquire_named(DEFAULT_MUTEX_NAME, DEFAULT_EVENT_NAME)
        }

        /// Named variant used by [`Self::acquire`] and isolated unit tests.
        pub fn acquire_named(mutex_name: &str, event_name: &str) -> Option<Self> {
            let mutex_w = to_wide_null(mutex_name);
            let event_w = to_wide_null(event_name);

            unsafe {
                let Ok(mutex) = CreateMutexW(None, false, PCWSTR(mutex_w.as_ptr())) else {
                    // If the OS cannot create the mutex, fail open so the user isn't locked out.
                    return Some(Self {
                        mutex: 0,
                        event: 0,
                        stopping: Arc::new(AtomicBool::new(false)),
                        listener: None,
                    });
                };

                if GetLastError() == ERROR_ALREADY_EXISTS {
                    // Grant foreground focus permission to the primary process before signaling it.
                    let _ = AllowSetForegroundWindow(ASFW_ANY);
                    if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_w.as_ptr()))
                    {
                        let _ = SetEvent(ev);
                        let _ = CloseHandle(ev);
                    }
                    let _ = CloseHandle(mutex);
                    return None;
                }

                let event = CreateEventW(None, false, false, PCWSTR(event_w.as_ptr()))
                    .map(|h| h.0 as isize)
                    .unwrap_or(0);

                Some(Self {
                    mutex: mutex.0 as isize,
                    event,
                    stopping: Arc::new(AtomicBool::new(false)),
                    listener: None,
                })
            }
        }

        /// Starts a zero-CPU blocking listener thread that wakes the main UI when a second
        /// launch signals the activation event.
        pub fn start_activation_listener(
            &mut self,
            event_tx: mpsc::Sender<PlatformEvent>,
            wake_cb: Arc<dyn Fn() + Send + Sync>,
        ) {
            if self.event == 0 || self.listener.is_some() {
                return;
            }
            let event_raw = self.event;
            let stopping = Arc::clone(&self.stopping);

            self.listener = std::thread::Builder::new()
                .name("miotune-instance-wake".to_string())
                .spawn(move || {
                    let handle = HANDLE(event_raw as *mut c_void);
                    loop {
                        let wait_res = unsafe { WaitForSingleObject(handle, INFINITE) };
                        if stopping.load(Ordering::Acquire) {
                            break;
                        }
                        if wait_res == WAIT_OBJECT_0 {
                            if event_tx.send(PlatformEvent::ActivateMainWindow).is_err() {
                                break;
                            }
                            wake_cb();
                        } else {
                            break;
                        }
                    }
                })
                .ok();
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stopping.store(true, Ordering::Release);
            if self.event != 0 {
                unsafe {
                    let _ = SetEvent(HANDLE(self.event as *mut c_void));
                }
            }
            if let Some(handle) = self.listener.take() {
                let _ = handle.join();
            }
            if self.event != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(self.event as *mut c_void));
                }
                self.event = 0;
            }
            if self.mutex != 0 {
                unsafe {
                    let _ = CloseHandle(HANDLE(self.mutex as *mut c_void));
                }
                self.mutex = 0;
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod fallback_impl {
    use super::{Arc, PlatformEvent, mpsc};

    pub struct SingleInstanceGuard;

    impl SingleInstanceGuard {
        pub fn acquire() -> Option<Self> {
            Some(Self)
        }

        pub fn acquire_named(_mutex_name: &str, _event_name: &str) -> Option<Self> {
            Some(Self)
        }

        pub fn start_activation_listener(
            &mut self,
            _event_tx: mpsc::Sender<PlatformEvent>,
            _wake_cb: Arc<dyn Fn() + Send + Sync>,
        ) {
        }
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::SingleInstanceGuard;

#[cfg(not(target_os = "windows"))]
pub use fallback_impl::SingleInstanceGuard;

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::SingleInstanceGuard;
    use crate::platform::PlatformEvent;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, mpsc};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn second_instance_is_blocked_and_wakes_primary() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let mutex_name = format!("Local\\MioTuneTest_Mutex_{pid}_{nonce}");
        let event_name = format!("Local\\MioTuneTest_Event_{pid}_{nonce}");

        let mut primary = SingleInstanceGuard::acquire_named(&mutex_name, &event_name)
            .expect("first instance must acquire mutex");

        let (tx, rx) = mpsc::channel();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        primary.start_activation_listener(
            tx,
            Arc::new(move || {
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            }),
        );

        let second = SingleInstanceGuard::acquire_named(&mutex_name, &event_name);
        assert!(second.is_none(), "second instance must be rejected");

        let ev = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("primary must receive ActivateMainWindow event");
        assert!(matches!(ev, PlatformEvent::ActivateMainWindow));
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        drop(primary);

        let after_drop = SingleInstanceGuard::acquire_named(&mutex_name, &event_name);
        assert!(
            after_drop.is_some(),
            "mutex must be re-acquirable after primary drops"
        );
    }
}
