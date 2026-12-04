//! In-app auto-update for the Windows download build (scope D1; operator doc:
//! `docs/desktop/AUTO_UPDATE.md`).
//!
//! Flow, all driven from the Rust side (the served UI cannot reach Tauri IPC):
//!
//! 1. **Check** two minutes after start-up, every six hours after that, and when
//!    Settings → Desktop asks (via the device bridge, `POST /update/check`).
//! 2. **Download** only when an owner asks (`POST /update/download`). The till
//!    keeps selling meanwhile; the plugin verifies the signature during the
//!    download, and the installer is parked in `APP_DATA/updates/` with a
//!    `.verified` marker holding its size.
//! 3. **Install** only when an owner asks (`POST /update/install`): stop the
//!    watchdog, shut the JVM and MariaDB down cleanly (they lock files in the
//!    install folder), then hand over to the NSIS installer in update mode,
//!    which relaunches Kiosk.
//!
//! Nothing here may block selling: an offline till, a GitHub outage or a bad
//! signature only ends up in the status JSON and `kiosk.log`.
//!
//! Disabled (status `enabled: false`) on macOS/Linux, inside the Microsoft Store
//! MSIX package (the Store updates it), when the build carries no updater
//! public key, or with `KIOSK_DISABLE_UPDATER=1`.

use serde_json::{json, Value};

/// Handle a `/update…` request from the device bridge. The caller has already
/// checked the per-launch bridge token. Returns `(http status, json body)`.
pub fn handle_bridge(method: &str, path: &str) -> (u16, String) {
    imp::handle_bridge(method, path)
}

fn disabled_status(current: &str, reason: &str) -> Value {
    json!({
        "enabled": false,
        "disabledReason": reason,
        "currentVersion": current,
        "state": "disabled",
    })
}

/// `major.minor.patch` as numbers, so 0.0.10 sorts after 0.0.9. Missing or
/// non-numeric parts count as 0.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_version(v: &str) -> Vec<u64> {
    v.split(['.', '-', '+'])
        .take(3)
        .map(|p| p.parse().unwrap_or(0))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::parse_version;

    #[test]
    fn versions_compare_numerically() {
        assert!(parse_version("0.0.10") > parse_version("0.0.9"));
        assert!(parse_version("0.1.0") > parse_version("0.0.99"));
        assert_eq!(parse_version("0.0.27"), parse_version("0.0.27"));
    }

    #[cfg(not(windows))]
    #[test]
    fn other_platforms_report_disabled() {
        let (status, body) = super::handle_bridge("GET", "/update");
        assert_eq!(status, 200);
        assert!(body.contains("\"enabled\":false"));
        assert_eq!(super::handle_bridge("POST", "/update/install").0, 409);
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn handle_bridge(method: &str, path: &str) -> (u16, String) {
        let body = super::disabled_status(
            env!("CARGO_PKG_VERSION"),
            "Automatic updates are only available in the Windows download build.",
        )
        .to_string();
        match (method, path) {
            ("GET", "/update") => (200, body),
            ("POST", _) => (409, body),
            _ => (404, r#"{"error":"not found"}"#.into()),
        }
    }
}

#[cfg(windows)]
pub use imp::{init, install_in_progress};

/// Non-Windows builds never install updates.
#[cfg(not(windows))]
pub fn install_in_progress() -> bool {
    false
}

#[cfg(windows)]
mod imp {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use serde_json::json;
    use tauri::{AppHandle, Manager, Url};
    use tauri_plugin_updater::{Update, UpdaterExt};

    use crate::supervisor::Supervisor;
    use crate::AppState;

    /// First automatic check: late enough that boot (MariaDB, Flyway, JVM) and
    /// the first sales are not competing with it for the network.
    const FIRST_CHECK_DELAY: Duration = Duration::from_secs(120);
    const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
    /// Whole-request cap for the small `latest.json` request.
    const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
    /// Per-read cap for the download: the ~400 MB installer may take a long
    /// time on a slow line, so only a stalled connection is cut off.
    const READ_TIMEOUT: Duration = Duration::from_secs(60);
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Idle,
        Checking,
        UpToDate,
        Available,
        Downloading,
        Ready,
        Installing,
        Error,
    }

    impl Phase {
        fn as_str(self) -> &'static str {
            match self {
                Phase::Idle => "idle",
                Phase::Checking => "checking",
                Phase::UpToDate => "up-to-date",
                Phase::Available => "available",
                Phase::Downloading => "downloading",
                Phase::Ready => "ready",
                Phase::Installing => "installing",
                Phase::Error => "error",
            }
        }
    }

    struct Status {
        phase: Phase,
        available_version: Option<String>,
        notes: Option<String>,
        received: u64,
        total: Option<u64>,
        last_checked_at: Option<u64>,
        error: Option<String>,
    }

    struct Ctx {
        app: AppHandle,
        state: Arc<AppState>,
        supervisor: Arc<Supervisor>,
        disabled: Option<String>,
        status: Mutex<Status>,
        update: Mutex<Option<Update>>,
        /// One check/download/install at a time.
        busy: AtomicBool,
        /// Set once the till has been stopped for an install — from then on a
        /// failure cannot fall back to "keep selling".
        till_stopped: AtomicBool,
    }

    static CTX: OnceLock<Arc<Ctx>> = OnceLock::new();

    /// Wire the updater up and start the periodic checker. Call once from
    /// `setup` (after the updater plugin is registered).
    pub fn init(app: &AppHandle, state: Arc<AppState>, supervisor: Arc<Supervisor>) {
        let disabled = disabled_reason(app);
        match &disabled {
            Some(reason) => log::info!("Updater off: {reason}"),
            None => log::info!("Updater on (checks every {} h).", CHECK_INTERVAL.as_secs() / 3600),
        }
        let ctx = Arc::new(Ctx {
            app: app.clone(),
            state,
            supervisor,
            disabled,
            status: Mutex::new(Status {
                phase: Phase::Idle,
                available_version: None,
                notes: None,
                received: 0,
                total: None,
                last_checked_at: None,
                error: None,
            }),
            update: Mutex::new(None),
            busy: AtomicBool::new(false),
            till_stopped: AtomicBool::new(false),
        });
        if CTX.set(Arc::clone(&ctx)).is_err() {
            return;
        }
        if ctx.disabled.is_some() {
            return;
        }
        remove_stale_downloads(&updates_dir(&ctx));
        remove_installer_temp_dirs(&app.package_info().name);
        std::thread::spawn(move || {
            let mut wait = FIRST_CHECK_DELAY;
            loop {
                if !sleep_unless_exiting(&ctx, wait) {
                    return;
                }
                start_check(&ctx);
                wait = CHECK_INTERVAL;
            }
        });
    }

    fn disabled_reason(app: &AppHandle) -> Option<String> {
        if std::env::var("KIOSK_DISABLE_UPDATER").map_or(false, |v| v == "1") {
            return Some("switched off with KIOSK_DISABLE_UPDATER=1.".into());
        }
        // The Store MSIX runs the same exe from Program Files\WindowsApps; the
        // Store owns its updates (and its install folder is read-only).
        let in_store_package = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_ascii_lowercase().contains("\\windowsapps\\"))
            .unwrap_or(false);
        if in_store_package {
            return Some("this copy comes from the Microsoft Store, which updates it.".into());
        }
        let pubkey_missing = app
            .config()
            .plugins
            .0
            .get("updater")
            .and_then(|v| v.get("pubkey"))
            .and_then(|v| v.as_str())
            .map_or(true, |k| k.trim().is_empty());
        if pubkey_missing {
            return Some("this build has no updater public key.".into());
        }
        None
    }

    /// Sleep in short slices; `false` when the app is exiting.
    fn sleep_unless_exiting(ctx: &Ctx, total: Duration) -> bool {
        let slice = Duration::from_secs(1);
        let mut left = total;
        while !left.is_zero() {
            if ctx.state.abort.load(Ordering::SeqCst) {
                return false;
            }
            let step = left.min(slice);
            std::thread::sleep(step);
            left -= step;
        }
        !ctx.state.abort.load(Ordering::SeqCst)
    }

    // ---- bridge -------------------------------------------------------------

    pub fn handle_bridge(method: &str, path: &str) -> (u16, String) {
        let current = env!("CARGO_PKG_VERSION");
        let Some(ctx) = CTX.get() else {
            let body = super::disabled_status(current, "The updater is still starting.");
            return (if method == "GET" { 200 } else { 409 }, body.to_string());
        };
        if let Some(reason) = &ctx.disabled {
            let body = super::disabled_status(current, reason).to_string();
            return match (method, path) {
                ("GET", "/update") => (200, body),
                ("POST", _) => (409, body),
                _ => (404, r#"{"error":"not found"}"#.into()),
            };
        }
        match (method, path) {
            ("GET", "/update") => (200, status_json(ctx)),
            ("POST", "/update/check") => {
                start_check(ctx);
                (202, status_json(ctx))
            }
            ("POST", "/update/download") => match start_download(ctx) {
                Ok(()) => (202, status_json(ctx)),
                Err(msg) => (409, error_json(ctx, msg)),
            },
            ("POST", "/update/install") => match start_install(ctx) {
                Ok(()) => (202, status_json(ctx)),
                Err(msg) => (409, error_json(ctx, msg)),
            },
            _ => (404, r#"{"error":"not found"}"#.into()),
        }
    }

    fn status_json(ctx: &Ctx) -> String {
        let s = ctx.status.lock().unwrap();
        json!({
            "enabled": true,
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "state": s.phase.as_str(),
            "availableVersion": s.available_version,
            "notes": s.notes,
            "receivedBytes": s.received,
            "totalBytes": s.total,
            "lastCheckedAt": s.last_checked_at,
            "error": s.error,
        })
        .to_string()
    }

    fn error_json(ctx: &Ctx, msg: &str) -> String {
        let mut v: serde_json::Value =
            serde_json::from_str(&status_json(ctx)).unwrap_or_else(|_| json!({}));
        v["rejected"] = json!(msg);
        v.to_string()
    }

    fn set_phase(ctx: &Ctx, phase: Phase, error: Option<String>) {
        let mut s = ctx.status.lock().unwrap();
        s.phase = phase;
        s.error = error;
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    // ---- check --------------------------------------------------------------

    fn start_check(ctx: &Arc<Ctx>) {
        if ctx.busy.swap(true, Ordering::SeqCst) {
            return; // a check, download or install is already running
        }
        let previous = ctx.status.lock().unwrap().phase;
        set_phase(ctx, Phase::Checking, None);
        let ctx = Arc::clone(ctx);
        tauri::async_runtime::spawn(async move {
            let result = check(&ctx).await;
            let mut s = ctx.status.lock().unwrap();
            s.last_checked_at = Some(now_secs());
            match result {
                Ok(Some((version, notes))) => {
                    let parked = parked_ok(&ctx, &version);
                    log::info!(
                        "Update {version} available{}.",
                        if parked { " (already downloaded)" } else { "" }
                    );
                    s.phase = if parked { Phase::Ready } else { Phase::Available };
                    s.available_version = Some(version);
                    s.notes = notes;
                    s.error = None;
                }
                Ok(None) => {
                    s.phase = Phase::UpToDate;
                    s.available_version = None;
                    s.notes = None;
                    s.error = None;
                }
                Err(e) => {
                    // Offline tills land here every time — keep it at info.
                    log::info!("Update check failed: {e}");
                    // Keep a known update on offer; only the error is new.
                    s.phase = match previous {
                        Phase::Available | Phase::Ready => previous,
                        _ => Phase::Error,
                    };
                    s.error = Some(format!("Could not check for updates: {e}"));
                }
            }
            drop(s);
            ctx.busy.store(false, Ordering::SeqCst);
        });
    }

    async fn check(ctx: &Arc<Ctx>) -> Result<Option<(String, Option<String>)>, String> {
        let hook_ctx = Arc::clone(ctx);
        let mut builder = ctx
            .app
            .updater_builder()
            .timeout(CHECK_TIMEOUT)
            .configure_client(|c| c.connect_timeout(CONNECT_TIMEOUT).read_timeout(READ_TIMEOUT))
            .on_before_exit(move || stop_till_for_install(&hook_ctx));
        if let Some(endpoint) = endpoint_override() {
            log::info!("Update endpoint overridden by KIOSK_UPDATE_ENDPOINT: {endpoint}");
            builder = builder.endpoints(vec![endpoint]).map_err(|e| e.to_string())?;
        }
        let updater = builder.build().map_err(|e| e.to_string())?;
        let found = updater.check().await.map_err(|e| e.to_string())?;
        let Some(mut update) = found else {
            *ctx.update.lock().unwrap() = None;
            return Ok(None);
        };
        // The whole-request timeout above is for latest.json only; the large
        // download relies on the connect/read timeouts instead.
        update.timeout = None;
        let info = (update.version.clone(), update.body.clone());
        *ctx.update.lock().unwrap() = Some(update);
        Ok(Some(info))
    }

    /// Test tills can point at a pre-release's `latest.json` (see the doc).
    /// HTTPS only; the signature check still applies to whatever it serves.
    fn endpoint_override() -> Option<Url> {
        let raw = std::env::var("KIOSK_UPDATE_ENDPOINT").ok()?;
        let url = Url::parse(raw.trim()).ok()?;
        (url.scheme() == "https").then_some(url)
    }

    // ---- download -----------------------------------------------------------

    fn updates_dir(ctx: &Ctx) -> PathBuf {
        ctx.supervisor.app_data().join("updates")
    }

    fn parked_installer(ctx: &Ctx, version: &str) -> PathBuf {
        updates_dir(ctx).join(format!("kiosk-{version}-update.exe"))
    }

    /// Size recorded right after the plugin verified the signature.
    fn parked_marker(ctx: &Ctx, version: &str) -> PathBuf {
        updates_dir(ctx).join(format!("kiosk-{version}-update.verified"))
    }

    fn recorded_len(ctx: &Ctx, version: &str) -> Option<u64> {
        fs::read_to_string(parked_marker(ctx, version)).ok()?.trim().parse().ok()
    }

    /// A parked installer counts only if it still has the verified size.
    /// tauri-plugin-updater 2.12 does NOT re-check the signature in
    /// `install()`, so this catches truncation/corruption (antivirus, disk)
    /// before the till is stopped. It does not stop a same-user process from
    /// swapping the file for one of equal size (no privilege is gained by that).
    fn parked_ok(ctx: &Ctx, version: &str) -> bool {
        let len = fs::metadata(parked_installer(ctx, version)).map(|m| m.len()).ok();
        len.is_some() && len == recorded_len(ctx, version)
    }

    fn discard_parked(ctx: &Ctx, version: &str) {
        let _ = fs::remove_file(parked_installer(ctx, version));
        let _ = fs::remove_file(parked_marker(ctx, version));
    }

    fn start_download(ctx: &Arc<Ctx>) -> Result<(), &'static str> {
        let update = ctx.update.lock().unwrap().clone().ok_or("No update to download — check first.")?;
        if ctx.busy.swap(true, Ordering::SeqCst) {
            return Err("The updater is busy — try again in a moment.");
        }
        if parked_ok(ctx, &update.version) {
            set_phase(ctx, Phase::Ready, None);
            ctx.busy.store(false, Ordering::SeqCst);
            return Ok(());
        }
        {
            let mut s = ctx.status.lock().unwrap();
            s.phase = Phase::Downloading;
            s.received = 0;
            s.total = None;
            s.error = None;
        }
        log::info!("Downloading update {}…", update.version);
        let ctx = Arc::clone(ctx);
        tauri::async_runtime::spawn(async move {
            let progress = Arc::clone(&ctx);
            let result = update
                .download(
                    move |chunk, total| {
                        let mut s = progress.status.lock().unwrap();
                        s.received += chunk as u64;
                        s.total = total;
                    },
                    || {},
                )
                .await;
            // `download` has verified the signature by the time it returns Ok.
            let outcome = match result {
                Ok(bytes) => park(
                    &parked_installer(&ctx, &update.version),
                    &parked_marker(&ctx, &update.version),
                    &bytes,
                )
                .map_err(|e| format!("Could not save the update: {e}")),
                Err(e) => Err(format!("Download failed: {e}")),
            };
            match outcome {
                Ok(()) => {
                    log::info!("Update {} downloaded and verified.", update.version);
                    set_phase(&ctx, Phase::Ready, None);
                }
                Err(msg) => {
                    log::warn!("{msg}");
                    set_phase(&ctx, Phase::Available, Some(msg));
                }
            }
            ctx.busy.store(false, Ordering::SeqCst);
        });
        Ok(())
    }

    /// Write via a `.part` file, then the size marker, so a crash never leaves
    /// a half file that looks ready.
    fn park(path: &Path, marker: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let _ = fs::remove_file(marker);
        let part = path.with_extension("exe.part");
        fs::write(&part, bytes)?;
        fs::rename(&part, path)?;
        fs::write(marker, bytes.len().to_string())
    }

    /// Delete partial downloads and installers for this version or older.
    fn remove_stale_downloads(dir: &Path) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        let current = super::parse_version(env!("CARGO_PKG_VERSION"));
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let stale = name.ends_with(".part")
                || name
                    .strip_prefix("kiosk-")
                    .and_then(|r| {
                        r.strip_suffix("-update.exe")
                            .or_else(|| r.strip_suffix("-update.verified"))
                    })
                    .map_or(true, |v| super::parse_version(v) <= current);
            if stale {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// The plugin writes each installer into `%TEMP%\<app>-<version>-updater-*`
    /// and keeps the folder (~400 MB). Remove leftovers from earlier updates;
    /// nothing is installing while the app starts.
    fn remove_installer_temp_dirs(app_name: &str) {
        let prefix = format!("{app_name}-");
        let Ok(entries) = fs::read_dir(std::env::temp_dir()) else { return };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && name.contains("-updater-") && entry.path().is_dir() {
                if fs::remove_dir_all(entry.path()).is_ok() {
                    log::info!("Removed old update files: {name}");
                }
            }
        }
    }

    /// True from "Restart and install" until the process exits. The exit
    /// handler keeps the process alive meanwhile: closing the window while
    /// the hook is stopping the JVM/MariaDB must not kill the shell halfway.
    pub fn install_in_progress() -> bool {
        CTX.get()
            .map_or(false, |c| c.status.lock().unwrap().phase == Phase::Installing)
    }

    // ---- install ------------------------------------------------------------

    fn start_install(ctx: &Arc<Ctx>) -> Result<(), &'static str> {
        let update = ctx.update.lock().unwrap().clone().ok_or("No update to install — check first.")?;
        let path = parked_installer(ctx, &update.version);
        if !path.is_file() {
            return Err("Download the update first.");
        }
        if ctx.busy.swap(true, Ordering::SeqCst) {
            return Err("The updater is busy — try again in a moment.");
        }
        if !parked_ok(ctx, &update.version) {
            discard_parked(ctx, &update.version);
            set_phase(
                ctx,
                Phase::Available,
                Some("The downloaded update was damaged and has been removed — download it again.".into()),
            );
            ctx.busy.store(false, Ordering::SeqCst);
            return Err("The downloaded update was damaged — download it again.");
        }
        set_phase(ctx, Phase::Installing, None);
        log::info!("Installing update {} — the till will close and reopen.", update.version);
        let ctx = Arc::clone(ctx);
        // Own thread: the bridge must answer 202 first (the request came from
        // the JVM we are about to stop), and `install` blocks then exits.
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            let expected = recorded_len(&ctx, &update.version);
            let result = fs::read(&path)
                .map_err(|e| format!("Could not read the downloaded update: {e}"))
                .and_then(|bytes| {
                    if Some(bytes.len() as u64) != expected {
                        discard_parked(&ctx, &update.version);
                        return Err("The downloaded update was damaged — download it again.".into());
                    }
                    // No signature re-check here (2.12 `install` does none);
                    // the size check above guards the parked file.
                    update.install(bytes).map_err(|e| e.to_string())
                });
            // Only reached when the installer did NOT start (success exits).
            let msg = result.err().unwrap_or_else(|| "The installer did not start.".into());
            log::error!("Update install failed: {msg}");
            if ctx.till_stopped.load(Ordering::SeqCst) {
                // The JVM and MariaDB are already down; the supervisor thread
                // has exited. Say so and close — reopening Kiosk boots normally.
                crate::show_error_dialog(
                    "Kiosk update",
                    &format!(
                        "The update could not be installed:\n{msg}\n\nKiosk will close now. \
                         Open it again to keep selling; your data is unchanged."
                    ),
                );
                std::process::exit(1);
            }
            // Failed before the till was touched (damaged file, temp folder
            // full, …): keep selling. The parked file is kept unless it was
            // damaged, so a transient error does not force a new download.
            set_phase(&ctx, Phase::Available, Some(format!("Install failed: {msg}")));
            ctx.busy.store(false, Ordering::SeqCst);
            // The window may have been closed while we tried (exit was held
            // back): finish that exit normally instead of running headless.
            if ctx.app.get_webview_window("main").is_none() {
                ctx.app.exit(0);
            }
        });
        Ok(())
    }

    /// `on_before_exit` hook: runs after the installer bytes are written to a
    /// temp file, right before the installer is launched and the
    /// process exits with `exit(0)` (which skips `RunEvent::ExitRequested`).
    fn stop_till_for_install(ctx: &Arc<Ctx>) {
        log::info!("Stopping the till for the update (JVM, then MariaDB)…");
        ctx.till_stopped.store(true, Ordering::SeqCst);
        // Same flag as window close: the watchdog stops instead of restarting
        // the stack, and an in-flight boot bails out.
        ctx.state.abort.store(true, Ordering::SeqCst);
        // Say goodbye for `<shop>.local` and drop the name file before we go.
        crate::lan_name::stop();
        crate::shutdown_children(&ctx.state, &ctx.supervisor);
        // java.exe / mariadbd.exe hold files in the install folder until they
        // are fully gone; the ports closing is the last sign of life.
        crate::wait_for_ports_free(&ctx.supervisor);
        log::info!("Till stopped; handing over to the installer.");
        log::logger().flush();
    }
}
