//! Local HTTP bridge for ESC/POS printers and cash drawers (DESKTOP_INSTALLATION.md §5.6).
//!
//! The bridge itself (port 19500, `/health`, `/printers`, `/print`,
//! `/drawer/kick`, `/drawer/status`, the Windows PowerShell engine, first-run
//! printer pick) lives in `print-bridge-core`, shared with the standalone
//! Kiosk Print Bridge. This module adds what only the desktop shell needs:
//! where the bundled print engine is, and the shell routes below.
//!
//! Shell routes (never reachable from a web page except `/restart` and
//! `/open-data-folder`, which only act on this till):
//! * `POST /restart` — Settings → Desktop → "Restart backend".
//! * `POST /open-data-folder` — opens APP_DATA in the file manager.
//! * `POST /open-url` — token only; opens the desktop-licence pay page.
//! * `/update…` — token only; the in-app updater (updater.rs).
//! * `/origins…` — token only; sites allowed to use the bridge (ADR 0075):
//!   `GET /origins`, `POST /origins/approve|remove|dismiss` with the site as body.
//!
//! ADR 0075 site and printer-target checks are **off** here until the till's
//! Settings → Desktop screen can allow sites and the port measurement is in
//! (rollout steps 1–2). Turning them on is one line in `start_device_server`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use kiosk_print_bridge::{ApprovalError, Approvals, BridgeConfig, Request, Response};

pub use kiosk_print_bridge::{BridgeHandle, BridgeStatus, DEFAULT_PORT as DEVICE_PORT};

/// Spawn the ESC/POS bridge thread and return a handle to its bind status.
/// Non-blocking: the boot path calls [`BridgeHandle::wait_for_bind`] with a
/// short timeout instead of blocking on the full retry window.
///
/// `restart_flag` is shared with the shell's watchdog: `POST /restart` sets it,
/// and the supervisor then tears the stack down and boots it again.
pub fn start_device_server(app_data: PathBuf, restart_flag: Arc<AtomicBool>) -> BridgeHandle {
    let mut config = BridgeConfig::new(app_data.clone());
    config.port = DEVICE_PORT;
    config.engine_dirs = windows_print_engine_dirs();
    config.app_name = "kiosk-desktop".to_string();
    config.port_busy_message = "port already in use. Another Kiosk instance is likely \
                                running — close it, or kill the stray kiosk-desktop process \
                                in Task Manager, then relaunch. Printing and cash-drawer \
                                control stay unavailable until the port is free."
        .to_string();
    // ADR 0075: off until Settings → Desktop can allow sites (see module docs).
    config.check_sites = false;
    config.check_printer_targets = false;
    let approvals = Arc::clone(&config.approvals);
    config.extra_routes = Some(Box::new(move |req: &Request| {
        shell_route(req, &app_data, &restart_flag, &approvals)
    }));
    kiosk_print_bridge::start(config)
}

/// Candidate directories for `till-print-bridge-windows.ps1` and
/// `windows-raw-print.ps1`. Bundled as `resources/print/` by
/// tauri.windows.conf.json; `APP_DESKTOP_PRINT_ENGINE` (read by the bridge)
/// overrides them for development.
fn windows_print_engine_dirs() -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(bundle) = crate::bundle::bundle_resources_dir() {
        candidates.push(bundle.join("print"));
    }
    if let Some(exe_dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        candidates.push(exe_dir.join("resources").join("print"));
        candidates.push(exe_dir.join("print"));
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("Resources-windows")
            .join("print"),
    );
    candidates
}

/// Routes only the desktop shell serves. `None` → 404.
fn shell_route(
    req: &Request,
    app_data: &Path,
    restart_flag: &AtomicBool,
    approvals: &Approvals,
) -> Option<Response> {
    let path = req.path.trim_end_matches('/');
    match (req.method.as_str(), path) {
        // Settings → Desktop → "Restart backend". The flag is consumed by the
        // shell's health watchdog, which tears the stack down and boots it
        // again; the bridge itself keeps listening across the restart.
        ("POST", "/restart") => {
            restart_flag.store(true, Ordering::SeqCst);
            log::info!("Restart requested via the device bridge.");
            Some(Response::json(202, r#"{"restarting":true}"#))
        }
        // Open the desktop-licence payment page in the system browser (the
        // WebView cannot). Only https links to that page are accepted: the
        // bridge has no auth, so it must not become a general URL opener.
        ("POST", "/open-url") => {
            // Only our own JVM knows this per-launch secret, so a web page in
            // any browser on this PC cannot drive the route (no CORS needed).
            if !has_bridge_token(req) {
                return Some(Response::text(403, "forbidden"));
            }
            let url = String::from_utf8_lossy(&req.body).trim().to_string();
            if !is_allowed_open_url(&url) {
                return Some(Response::text(400, "url not allowed"));
            }
            Some(match open_url_in_browser(&url) {
                Ok(()) => Response::json(200, r#"{"opened":true}"#),
                Err(e) => {
                    log::warn!("open url failed: {e}");
                    Response::json(500, r#"{"opened":false}"#)
                }
            })
        }
        // Settings → Desktop → "Open data folder". Opens APP_DATA in the OS file
        // manager (the JVM is headless, so it cannot do this itself).
        ("POST", "/open-data-folder") => Some(match open_in_file_manager(app_data) {
            Ok(()) => Response::json(200, r#"{"opened":true}"#),
            Err(e) => {
                log::warn!("open data folder failed: {e}");
                Response::json(
                    500,
                    format!(r#"{{"opened":false,"error":"{}"}}"#, e),
                )
            }
        }),
        // Settings → Desktop → "Updates" (updater.rs). Token-only, like
        // /open-url: installing restarts the till, so no web page may reach it.
        // Sites allowed to use the bridge (ADR 0075). Token-only: a web page
        // must never be able to allow itself.
        (method, p) if p == "/origins" || p.starts_with("/origins/") => {
            if !has_bridge_token(req) {
                return Some(Response::text(403, "forbidden"));
            }
            Some(origins_route(method, p, &req.body, approvals))
        }
        (method, p) if p == "/update" || p.starts_with("/update/") => {
            if !has_bridge_token(req) {
                return Some(Response::text(403, "forbidden"));
            }
            let (status, json) = crate::updater::handle_bridge(method, p);
            Some(Response::json(status, json))
        }
        _ => None,
    }
}

fn origins_route(method: &str, path: &str, body: &[u8], approvals: &Approvals) -> Response {
    let site = String::from_utf8_lossy(body).trim().to_string();
    let lists = || match serde_json::to_string(&approvals.lists()) {
        Ok(json) => Response::json(200, json),
        Err(e) => Response::text(500, e.to_string()),
    };
    match (method, path) {
        ("GET", "/origins") => lists(),
        ("POST", "/origins/approve") => match approvals.approve(&site) {
            Ok(_) => lists(),
            Err(e @ (ApprovalError::InvalidOrigin | ApprovalError::TooMany)) => {
                Response::text(400, e.to_string())
            }
            Err(e) => Response::text(500, e.to_string()),
        },
        ("POST", "/origins/remove") => match approvals.remove(&site) {
            Ok(()) => lists(),
            Err(e) => Response::text(500, e.to_string()),
        },
        ("POST", "/origins/dismiss") => {
            approvals.dismiss(&site);
            lists()
        }
        _ => Response::text(404, "not found"),
    }
}

fn has_bridge_token(req: &Request) -> bool {
    req.header("x-kiosk-bridge-token") == Some(bridge_token())
}

/// Per-launch secret shared with the JVM (`APP_DESKTOP_BRIDGE_TOKEN`), required
/// by routes that must not be reachable from web pages (`/open-url`).
pub fn bridge_token() -> &'static str {
    static TOKEN: OnceLock<String> = OnceLock::new();
    TOKEN.get_or_init(|| {
        use rand::Rng;
        let bytes: [u8; 24] = rand::thread_rng().gen();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// https only, a `/desktop-licence/pay` page, no characters a shell or the
/// Windows URL handler could misread, no `user@host` trick, bounded length.
fn is_allowed_open_url(url: &str) -> bool {
    if url.len() > 2048 || !url.starts_with("https://") {
        return false;
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control() || "\"'<>`^{}|\\@".contains(c)) {
        return false;
    }
    let rest = &url["https://".len()..];
    match rest.find('/') {
        Some(slash) => rest[slash..].starts_with("/desktop-licence/pay"),
        None => false,
    }
}

/// Open an https URL in the default browser. Detached, like the folder opener.
fn open_url_in_browser(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(target_os = "windows")]
    let mut cmd = {
        // rundll32 hands the URL to the default browser without a shell, so
        // `&` and `?` in the link are not interpreted.
        let mut c = Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler").arg(url);
        c
    };
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let mut cmd = {
        let mut c = Command::new("xdg-open");
        c.arg(url);
        c
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map(|_| ())
}

/// Open `path` in the OS file manager. Detaches so a long-lived opener never
/// blocks the bridge thread; a failure to spawn is surfaced to the caller.
fn open_in_file_manager(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    let program = "xdg-open";

    let mut cmd = Command::new(program);
    cmd.arg(path);
    // Windows: don't flash a console window for the opener.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.spawn().map(|_| ())
}

#[cfg(test)]
mod open_url_tests {
    use super::is_allowed_open_url;

    #[test]
    fn allows_the_pay_page_only() {
        assert!(is_allowed_open_url("https://palmart.co.ke/desktop-licence/pay#t=abc_-123"));
        assert!(!is_allowed_open_url("http://palmart.co.ke/desktop-licence/pay#t=x"));
        assert!(!is_allowed_open_url("https://palmart.co.ke/login"));
        assert!(!is_allowed_open_url("https://palmart.co.ke"));
        assert!(!is_allowed_open_url("https://kiosk.ke@evil.com/desktop-licence/pay"));
        assert!(!is_allowed_open_url("https://a.ke/desktop-licence/pay\" --x"));
        assert!(!is_allowed_open_url("https://a.ke/desktop-licence/pay x"));
        assert!(!is_allowed_open_url("file:///C:/Windows/desktop-licence/pay"));
    }
}

#[cfg(test)]
mod shell_route_tests {
    use super::*;

    fn approvals() -> Approvals {
        let dir = std::env::temp_dir().join(format!("kd-origins-{}", std::process::id()));
        Approvals::load(&dir)
    }

    fn req(method: &str, path: &str, token: Option<&str>) -> Request {
        let mut r = Request {
            method: method.into(),
            path: path.into(),
            ..Request::default()
        };
        if let Some(t) = token {
            r.headers.insert("x-kiosk-bridge-token".into(), t.into());
        }
        r
    }

    #[test]
    fn restart_sets_the_flag() {
        let flag = AtomicBool::new(false);
        let r = shell_route(&req("POST", "/restart/", None), Path::new("/tmp"), &flag, &approvals()).unwrap();
        assert_eq!(r.status, 202);
        assert!(flag.load(Ordering::SeqCst));
    }

    #[test]
    fn token_routes_refuse_web_pages() {
        let flag = AtomicBool::new(false);
        for path in ["/open-url", "/update", "/update/check", "/origins", "/origins/approve"] {
            let r = shell_route(&req("POST", path, None), Path::new("/tmp"), &flag, &approvals()).unwrap();
            assert_eq!(r.status, 403, "{path}");
            let r = shell_route(&req("POST", path, Some("wrong")), Path::new("/tmp"), &flag, &approvals())
                .unwrap();
            assert_eq!(r.status, 403, "{path}");
        }
    }

    #[test]
    fn open_url_with_token_still_checks_the_url() {
        let flag = AtomicBool::new(false);
        let mut r = req("POST", "/open-url", Some(bridge_token()));
        r.body = b"https://evil.example/login".to_vec();
        assert_eq!(shell_route(&r, Path::new("/tmp"), &flag, &approvals()).unwrap().status, 400);
    }

    #[test]
    fn origins_routes_allow_list_and_remove_sites() {
        let flag = AtomicBool::new(false);
        let dir = std::env::temp_dir().join(format!("kd-origins-flow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let approvals = Approvals::load(&dir);
        let call = |method: &str, path: &str, body: &[u8]| {
            let mut r = req(method, path, Some(bridge_token()));
            r.body = body.to_vec();
            shell_route(&r, Path::new("/tmp"), &flag, &approvals).unwrap()
        };

        approvals.note_refused("https://duka.example.co.ke");
        let v: serde_json::Value = serde_json::from_str(&call("GET", "/origins", b"").body).unwrap();
        assert_eq!(v["pending"][0]["origin"], "https://duka.example.co.ke");

        let r = call("POST", "/origins/approve", b"https://duka.example.co.ke");
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["approved"][0]["origin"], "https://duka.example.co.ke");
        assert_eq!(v["pending"].as_array().unwrap().len(), 0);

        assert_eq!(call("POST", "/origins/approve", b"http://plain.example").status, 400);

        let r = call("POST", "/origins/remove/", b"https://duka.example.co.ke");
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["approved"].as_array().unwrap().len(), 0);
        assert_eq!(call("POST", "/origins/nope", b"").status, 404);
    }

    #[test]
    fn unknown_paths_fall_through() {
        let flag = AtomicBool::new(false);
        assert!(shell_route(&req("GET", "/nope", None), Path::new("/tmp"), &flag, &approvals()).is_none());
        assert!(shell_route(&req("GET", "/updates-feed", None), Path::new("/tmp"), &flag, &approvals()).is_none());
    }
}
