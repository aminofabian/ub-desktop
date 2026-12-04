//! Keep the computer from idle-sleeping while the till is shared on the LAN.
//!
//! Browser tills on other devices load the till from this machine
//! (`http://<lan-ip>:5050`). When the computer idle-sleeps, its network goes
//! down and those browsers show `ERR_ADDRESS_UNREACHABLE` until someone wakes
//! it. So while the backend binds to the LAN we hold an OS "no idle sleep"
//! assertion; the display may still turn off. Closing a laptop lid, the power
//! button or a battery-critical sleep still win — this only stops *idle* sleep.
//!
//! - macOS: a `caffeinate -i -m -s -w <our pid>` child. `-w` ends it when this
//!   process exits, so a crash never leaves the Mac pinned awake. `-s` only
//!   applies on mains power (macOS ignores it on battery).
//! - Windows: `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`.
//!   The request belongs to the calling thread, so a dedicated thread holds it
//!   and clears it on release; the OS drops it if the process dies.
//! - Other platforms: no-op (logged).
//!
//! [`set`] is idempotent and is called on every backend (re)start, so toggling
//! LAN sharing in Settings takes effect on the restart it already requires.

use std::sync::Mutex;

static HOLD: Mutex<Option<Hold>> = Mutex::new(None);

/// Hold (`true`) or release (`false`) the no-idle-sleep assertion.
pub fn set(enabled: bool) {
    let mut hold = HOLD.lock().unwrap_or_else(|e| e.into_inner());
    match (enabled, hold.is_some()) {
        (true, false) => match Hold::acquire() {
            Ok(h) => {
                log::info!("LAN sharing on: keeping this computer from idle-sleeping.");
                *hold = Some(h);
            }
            Err(e) => log::warn!(
                "LAN sharing on, but could not stop idle sleep ({e}); \
                 browser tills will drop if this computer sleeps."
            ),
        },
        (false, true) => {
            if let Some(h) = hold.take() {
                h.release();
            }
            log::info!("LAN sharing off: idle sleep allowed again.");
        }
        _ => {}
    }
}

#[cfg(target_os = "macos")]
struct Hold(std::process::Child);

#[cfg(target_os = "macos")]
impl Hold {
    fn acquire() -> std::io::Result<Self> {
        use std::process::{Command, Stdio};
        Command::new("/usr/bin/caffeinate")
            .args(["-i", "-m", "-s", "-w", &std::process::id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(Hold)
    }

    fn release(mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(windows)]
struct Hold {
    stop: std::sync::mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

#[cfg(windows)]
impl Hold {
    fn acquire() -> std::io::Result<Self> {
        use std::sync::mpsc;
        use windows_sys::Win32::System::Power::{
            SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED,
        };

        let (stop, stopped) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<bool>();
        let thread = std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || {
                // SAFETY: plain Win32 call with flag constants; no pointers.
                let ok = unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) } != 0;
                let _ = ready_tx.send(ok);
                if !ok {
                    return;
                }
                // Block until released (or the sender is dropped).
                let _ = stopped.recv();
                // SAFETY: as above; clears this thread's request.
                unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
            })?;
        match ready_rx.recv() {
            Ok(true) => Ok(Hold { stop, thread }),
            _ => {
                let _ = thread.join();
                Err(std::io::Error::other("SetThreadExecutionState failed"))
            }
        }
    }

    fn release(self) {
        let _ = self.stop.send(());
        let _ = self.thread.join();
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
struct Hold;

#[cfg(not(any(target_os = "macos", windows)))]
impl Hold {
    fn acquire() -> std::io::Result<Self> {
        Err(std::io::Error::other("not supported on this platform"))
    }

    fn release(self) {}
}
