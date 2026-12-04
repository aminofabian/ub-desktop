//! Kiosk Print Bridge — the Microsoft Store app (docs/plans/PRINT_BRIDGE_MICROSOFT_STORE_PLAN.md).
//!
//! Runs the shared print bridge (`print-bridge-core`) on 127.0.0.1:19500 so the
//! Kiosk web till in a browser can print receipts and open the cash drawer, and
//! gives the person a small window: is it running, which printers, a test
//! print and which websites may use it (ADR 0075). If the Till Print Bridge
//! from the direct download already runs on this PC, this app stands by and
//! takes the port if that one stops; the two are alternatives, not rivals.
//! Closing the window keeps the bridge running in the tray; Quit stops it.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod logging;
mod port_owner;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use kiosk_print_bridge::{
    Approvals, BridgeConfig, BridgeHandle, BridgeStatus, Request, SiteLists, DEFAULT_PORT,
};
use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, UserAttentionType, WindowEvent};

const TRAY_ID: &str = "bridge";
/// How often the watcher looks for new sites and a stuck port.
const WATCH_EVERY: Duration = Duration::from_secs(2);
/// Wait this long between tries to take a port another program held (the
/// downloaded bridge or Kiosk POS); when that one stops, this app takes over.
const RETRY_BIND_EVERY: Duration = Duration::from_secs(20);

struct Bridge {
    app_data: PathBuf,
    approvals: Arc<Approvals>,
    handle: Mutex<BridgeHandle>,
    started: Mutex<Instant>,
}

impl Bridge {
    fn start(app_data: PathBuf, approvals: Arc<Approvals>) -> BridgeHandle {
        let mut config = BridgeConfig::new(app_data);
        config.port = DEFAULT_PORT;
        config.app_name = "kiosk-print-bridge".to_string();
        config.engine_dirs = engine_dirs();
        config.approvals = approvals;
        config.port_busy_message = "another program is using it.".to_string();
        kiosk_print_bridge::start(config)
    }

    fn current(&self) -> BridgeHandle {
        self.handle.lock().unwrap().clone()
    }

    fn restart(&self) {
        log::info!("starting the bridge again");
        let next = Self::start(self.app_data.clone(), Arc::clone(&self.approvals));
        *self.handle.lock().unwrap() = next;
        *self.started.lock().unwrap() = Instant::now();
    }
}

/// Where the Windows PowerShell print engine lives: `print/` next to the exe in
/// the MSIX, `resources/print/` in a dev build, the web repo's scripts in a checkout.
fn engine_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        dirs.push(exe_dir.join("print"));
        dirs.push(exe_dir.join("resources").join("print"));
    }
    dirs.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("frontend")
            .join("scripts"),
    );
    dirs
}

fn app_data_dir() -> PathBuf {
    dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("Kiosk")
        .join("PrintBridge")
}

// ---------------------------------------------------------------------------
// Commands for the window
// ---------------------------------------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    /// `ready`, `starting` (port busy, still trying) or `failed`.
    state: &'static str,
    message: Option<String>,
    /// Who holds the port when this app could not take it.
    owner: Option<&'static str>,
    port: u16,
    version: &'static str,
    platform: String,
    /// The receipt printer saved on this PC (picked automatically on first run).
    saved_printer: Option<String>,
    /// Windows only: the PowerShell print engine is in the package.
    print_engine: bool,
}

#[tauri::command]
fn status(bridge: tauri::State<'_, Bridge>) -> Status {
    let handle = bridge.current();
    let health: serde_json::Value = serde_json::from_str(
        &handle.call(&Request { method: "GET".into(), path: "/health".into(), ..Request::default() }).body,
    )
    .unwrap_or_default();
    let (state, message, owner) = match handle.status() {
        BridgeStatus::Ready => ("ready", None, None),
        BridgeStatus::Starting => ("starting", None, Some(port_owner::probe(DEFAULT_PORT).code())),
        BridgeStatus::Failed(msg) => ("failed", Some(msg), Some(port_owner::probe(DEFAULT_PORT).code())),
    };
    Status {
        state,
        message,
        owner,
        port: DEFAULT_PORT,
        version: env!("CARGO_PKG_VERSION"),
        platform: health["platform"].as_str().unwrap_or("").to_string(),
        saved_printer: health["printerName"].as_str().map(str::to_string),
        print_engine: !cfg!(windows) || health["printEngine"].is_string(),
    }
}

#[tauri::command]
fn printers(bridge: tauri::State<'_, Bridge>) -> Result<serde_json::Value, String> {
    let r = bridge
        .current()
        .call(&Request { method: "GET".into(), path: "/printers".into(), ..Request::default() });
    if r.status != 200 {
        return Err(if r.body.trim().is_empty() {
            "Could not list printers on this PC.".into()
        } else {
            r.body
        });
    }
    serde_json::from_str(&r.body).map_err(|e| e.to_string())
}

fn job(bridge: &Bridge, path: &str, printer: &str, body: Vec<u8>) -> Result<(), String> {
    let name = printer.trim();
    if name.is_empty() {
        return Err("Choose a printer first.".into());
    }
    let mut req = Request { method: "POST".into(), path: path.into(), body, ..Request::default() };
    req.headers.insert("x-printer-cups-name".into(), name.to_string());
    let r = bridge.current().call(&req);
    if r.status == 200 {
        Ok(())
    } else {
        Err(if r.body.trim().is_empty() { format!("The printer did not accept the job (HTTP {}).", r.status) } else { r.body })
    }
}

/// A short slip: proves the printer, the driver queue and the cutter work.
fn test_receipt() -> Vec<u8> {
    let mut b = vec![0x1b, 0x40, 0x1b, 0x61, 0x01]; // init, centre
    b.extend_from_slice(b"\x1b\x45\x01Kiosk Print Bridge\x1b\x45\x00\n");
    b.extend_from_slice(b"Test print\n\n");
    b.extend_from_slice(b"This printer works with\nthe Kiosk till on this PC.\n");
    b.extend_from_slice(b"\n\n\n\n");
    b.extend_from_slice(&[0x1d, 0x56, 0x42, 0x00]); // feed and cut
    b
}

#[tauri::command]
fn test_print(bridge: tauri::State<'_, Bridge>, printer: String) -> Result<(), String> {
    job(&bridge, "/print", &printer, test_receipt())
}

#[tauri::command]
fn open_drawer(bridge: tauri::State<'_, Bridge>, printer: String) -> Result<(), String> {
    job(&bridge, "/drawer/kick", &printer, Vec::new())
}

#[tauri::command]
fn sites(bridge: tauri::State<'_, Bridge>) -> SiteLists {
    bridge.approvals.lists()
}

#[tauri::command]
fn allow_site(app: AppHandle, bridge: tauri::State<'_, Bridge>, origin: String) -> Result<SiteLists, String> {
    bridge.approvals.approve(&origin).map_err(|e| e.to_string())?;
    update_tray(&app, &bridge.approvals.lists());
    Ok(bridge.approvals.lists())
}

#[tauri::command]
fn remove_site(app: AppHandle, bridge: tauri::State<'_, Bridge>, origin: String) -> Result<SiteLists, String> {
    bridge.approvals.remove(&origin).map_err(|e| e.to_string())?;
    update_tray(&app, &bridge.approvals.lists());
    Ok(bridge.approvals.lists())
}

#[tauri::command]
fn dismiss_site(app: AppHandle, bridge: tauri::State<'_, Bridge>, origin: String) -> SiteLists {
    bridge.approvals.dismiss(&origin);
    let lists = bridge.approvals.lists();
    update_tray(&app, &lists);
    lists
}

#[tauri::command]
fn open_log_folder(bridge: tauri::State<'_, Bridge>) -> Result<(), String> {
    let dir = bridge.app_data.join("logs");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(&dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Window, tray, watcher
// ---------------------------------------------------------------------------

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

fn update_tray(app: &AppHandle, lists: &SiteLists) {
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let tip = match lists.pending.len() {
            0 => "Kiosk Print Bridge — ready".to_string(),
            1 => "Kiosk Print Bridge — 1 website is asking to print".to_string(),
            n => format!("Kiosk Print Bridge — {n} websites are asking to print"),
        };
        let _ = tray.set_tooltip(Some(tip));
    }
}

/// A new site asked to print: tell the window, and if it is hidden, put it on
/// the taskbar minimised and flashing — never in front of the till mid-sale.
fn announce_new_site(app: &AppHandle, lists: &SiteLists) {
    update_tray(app, lists);
    let _ = app.emit("sites-changed", lists);
    if let Some(w) = app.get_webview_window("main") {
        if !w.is_visible().unwrap_or(false) {
            let _ = w.show();
            let _ = w.minimize();
        }
        let _ = w.request_user_attention(Some(UserAttentionType::Informational));
    }
}

fn spawn_watcher(app: AppHandle) {
    thread::spawn(move || {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        loop {
            thread::sleep(WATCH_EVERY);
            let bridge = app.state::<Bridge>();
            let lists = bridge.approvals.lists();
            let now: BTreeSet<String> = lists.pending.iter().map(|p| p.origin.clone()).collect();
            if now.iter().any(|o| !seen.contains(o)) {
                let app2 = app.clone();
                let lists2 = lists.clone();
                let _ = app.run_on_main_thread(move || announce_new_site(&app2, &lists2));
            } else if now != seen {
                let _ = app.emit("sites-changed", &lists);
                update_tray(&app, &lists);
            }
            seen = now;

            let failed = matches!(bridge.current().status(), BridgeStatus::Failed(_));
            let waited = bridge.started.lock().unwrap().elapsed() >= RETRY_BIND_EVERY;
            if failed && waited {
                bridge.restart();
            }
        }
    });
}

/// Windows launches the app at sign-in (MSIX startup task); then it should sit
/// in the tray. Opened by a person, it shows its window.
fn launched_at_sign_in() -> bool {
    #[cfg(windows)]
    {
        // SAFETY: GetTickCount64 has no preconditions.
        let uptime_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
        uptime_ms < 5 * 60 * 1000
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn main() {
    let app_data = app_data_dir();
    let _ = std::fs::create_dir_all(&app_data);
    logging::init(&app_data);
    log::info!("Kiosk Print Bridge {} starting; data in {}", env!("CARGO_PKG_VERSION"), app_data.display());

    let approvals = Arc::new(Approvals::load(&app_data));
    let handle = Bridge::start(app_data.clone(), Arc::clone(&approvals));
    let bridge = Bridge {
        app_data,
        approvals,
        handle: Mutex::new(handle),
        started: Mutex::new(Instant::now()),
    };

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| show_window(app)))
        .manage(bridge)
        .invoke_handler(tauri::generate_handler![
            status,
            printers,
            test_print,
            open_drawer,
            sites,
            allow_site,
            remove_site,
            dismiss_site,
            open_log_folder
        ])
        .setup(|app| {
            let open = MenuItem::with_id(app, "open", "Open Kiosk Print Bridge", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "Quit (stops printing from the till)", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &quit])?;
            let mut tray = TrayIconBuilder::with_id(TRAY_ID)
                .tooltip("Kiosk Print Bridge — ready")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => show_window(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_window(tray.app_handle());
                    }
                });
            if let Some(icon) = app.default_window_icon() {
                tray = tray.icon(icon.clone());
            }
            tray.build(app)?;

            if let Some(w) = app.get_webview_window("main") {
                let hide_on_close = w.clone();
                w.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        // Closing keeps the bridge running; Quit is in the tray menu.
                        api.prevent_close();
                        let _ = hide_on_close.hide();
                    }
                });
                if !launched_at_sign_in() {
                    let _ = w.show();
                }
            }
            spawn_watcher(app.handle().clone());
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running Kiosk Print Bridge");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_receipt_initialises_and_cuts() {
        let r = test_receipt();
        assert_eq!(&r[..2], &[0x1b, 0x40]);
        assert_eq!(&r[r.len() - 4..], &[0x1d, 0x56, 0x42, 0x00]);
    }

    #[test]
    fn engine_dirs_look_next_to_the_exe_first() {
        let dirs = engine_dirs();
        assert!(dirs[0].ends_with("print"));
        assert!(dirs.last().unwrap().ends_with("scripts"));
    }
}
