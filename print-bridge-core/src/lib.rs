//! Local HTTP bridge for ESC/POS printers and cash drawers.
//!
//! Listens on `127.0.0.1` (port [`DEFAULT_PORT`] in production). Accepts raw
//! ESC/POS on `POST /print` and forwards it to a system queue
//! (`X-Printer-Cups-Name`), network :9100, or the target saved in
//! `conf/printer.json`. The web till in a browser calls it cross-origin, so
//! every response carries CORS headers.
//!
//! On Windows there is no CUPS. Queue listing and raw printing go through the
//! PowerShell engine the cloud Till Print Bridge ships
//! (`till-print-bridge-windows.ps1 -ListOnly`, `windows-raw-print.ps1`); the
//! host app says where it lives ([`BridgeConfig::engine_dirs`]). On first run
//! the bridge also picks the suggested receipt queue and writes
//! `conf/printer.json`, so a USB Xprinter works with no setup click.
//!
//! If the port is busy, the thread keeps retrying for [`BIND_RETRY_WINDOW`] and
//! shares the outcome through a [`BridgeStatus`] handle so the host app can
//! warn the user instead of the bridge dying silently.
//!
//! Used by Kiosk Desktop (`src-tauri/src/devices.rs`, which adds its own
//! token-protected routes through [`BridgeConfig::extra_routes`]) and by the
//! standalone Kiosk Print Bridge.

mod approvals;
mod engine;
mod http;
mod policy;

use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub use approvals::{ApprovalError, Approvals, ApprovedSite, PendingSite, SiteLists};
pub use http::{Request, Response};
pub use policy::PRINTER_PORTS;

use policy::{classify_site, host_header_ok, SiteDecision, TargetError};

use engine::{
    config_path, drawer_kick_job, health_platform, is_valid_queue_name, json_escape,
    load_config, lpstat_bin, query_drawer_pin, save_cups_config, send_raw_to, status_readable,
    valid_printer_host, Engine,
};

/// The port the web till calls (`frontend/lib/till-print-bridge.ts`).
pub const DEFAULT_PORT: u16 = 19500;

/// How long the bridge keeps retrying to bind before giving up. A previous
/// instance that is still winding down (or a stray process) holds the port;
/// killing it mid-retry lets this instance take over without a restart.
pub const BIND_RETRY_WINDOW: Duration = Duration::from_secs(30);
/// Delay between bind attempts while the port is busy.
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(750);
/// Read timeout for one request.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Bind outcome of the bridge, shared with the host app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStatus {
    /// First bind attempt hasn't settled yet (or the port is busy and the
    /// thread is still retrying in the background).
    Starting,
    /// The bridge is listening.
    Ready,
    /// The bridge gave up; the string explains why (and what to do).
    Failed(String),
}

/// Routes the host app adds. Called only for requests the bridge itself does
/// not handle; `None` means 404.
pub type ExtraRoutes = Box<dyn Fn(&Request) -> Option<Response> + Send + Sync>;

/// What the host app tells the bridge.
pub struct BridgeConfig {
    /// Holds `conf/printer.json`, `receipts.log` and `logs/print-bridge.log`.
    pub app_data: PathBuf,
    /// Loopback port to listen on; [`DEFAULT_PORT`] in production, `0` in tests.
    pub port: u16,
    /// Directories that may hold the Windows PowerShell engine, in order.
    /// `APP_DESKTOP_PRINT_ENGINE` overrides them for development.
    pub engine_dirs: Vec<PathBuf>,
    /// Shown (and logged) when the port stays busy for [`BIND_RETRY_WINDOW`].
    pub port_busy_message: String,
    /// Host-specific routes, e.g. the desktop shell's token-protected ones.
    pub extra_routes: Option<ExtraRoutes>,
    /// ADR 0075 §1–3: refuse sites that are not trusted or approved on this PC,
    /// and requests whose `Host` is not loopback. On by default.
    pub check_sites: bool,
    /// ADR 0075 §4: `X-Printer-Host` must be on the local network and the port
    /// in [`PRINTER_PORTS`]. On by default.
    pub check_printer_targets: bool,
    /// Approved and waiting sites. The host app keeps a clone of this `Arc` to
    /// show and change the lists.
    pub approvals: Arc<Approvals>,
    /// Reported as `app` on `/health`, so another app finding port 19500 taken
    /// can tell who holds it (`kiosk-desktop`, `kiosk-print-bridge`).
    pub app_name: String,
}

impl BridgeConfig {
    pub fn new(app_data: PathBuf) -> Self {
        Self {
            port: DEFAULT_PORT,
            engine_dirs: Vec::new(),
            port_busy_message: "port already in use by another program. Printing and \
                                cash-drawer control stay unavailable until it is free."
                .to_string(),
            extra_routes: None,
            check_sites: true,
            check_printer_targets: true,
            approvals: Arc::new(Approvals::load(&app_data)),
            app_name: "kiosk-print-bridge".to_string(),
            app_data,
        }
    }

    fn engine(&self) -> Engine<'_> {
        Engine {
            app_data: &self.app_data,
            engine_dirs: &self.engine_dirs,
        }
    }
}

/// Handle to a running bridge.
#[derive(Clone)]
pub struct BridgeHandle {
    status: Arc<Mutex<BridgeStatus>>,
    local_port: Arc<Mutex<Option<u16>>>,
    config: Arc<BridgeConfig>,
}

impl BridgeHandle {
    /// Run a request through the bridge's routes in-process, as a trusted local
    /// caller (no `Origin`). For the host app's own buttons: list printers,
    /// test print, open the drawer.
    pub fn call(&self, req: &Request) -> Response {
        let mut local = req.clone();
        local.headers.remove("origin");
        local.headers.remove("host");
        handle(&self.config, &local)
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.config
    }

    pub fn status(&self) -> BridgeStatus {
        self.status.lock().unwrap().clone()
    }

    /// The bound port once [`BridgeStatus::Ready`] (differs from the
    /// configured one only when that was `0`).
    pub fn local_port(&self) -> Option<u16> {
        *self.local_port.lock().unwrap()
    }

    /// Wait up to `timeout` for the first definite bind outcome. Returns
    /// [`BridgeStatus::Starting`] when the port is busy and the thread is still
    /// retrying in the background.
    pub fn wait_for_bind(&self, timeout: Duration) -> BridgeStatus {
        let deadline = Instant::now() + timeout;
        loop {
            let state = self.status();
            if state != BridgeStatus::Starting {
                return state;
            }
            if Instant::now() >= deadline {
                return BridgeStatus::Starting;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Spawn the bridge thread. Non-blocking: call
/// [`BridgeHandle::wait_for_bind`] with a short timeout instead of blocking on
/// the full retry window.
pub fn start(config: BridgeConfig) -> BridgeHandle {
    let handle = BridgeHandle {
        status: Arc::new(Mutex::new(BridgeStatus::Starting)),
        local_port: Arc::new(Mutex::new(None)),
        config: Arc::new(config),
    };
    let for_thread = handle.clone();
    thread::spawn(move || {
        if let Err(e) = run_server(&for_thread.config, &for_thread) {
            log::error!("print bridge exited: {e}");
        }
    });
    handle
}

fn run_server(config: &BridgeConfig, handle: &BridgeHandle) -> std::io::Result<()> {
    let addr = format!("127.0.0.1:{}", config.port);
    let listener = bind_with_retry(&addr, &config.port_busy_message, &handle.status)?;
    let bound = listener.local_addr()?.port();
    *handle.local_port.lock().unwrap() = Some(bound);
    log::info!("Print bridge listening on http://127.0.0.1:{bound}");
    spawn_first_run_printer_pick(config.app_data.clone(), config.engine_dirs.clone());

    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                if let Err(e) = serve_one(s, config) {
                    log::warn!("print bridge request failed: {e}");
                }
            }
            Err(e) => log::warn!("print bridge accept error: {e}"),
        }
    }
    Ok(())
}

/// Bind the listener, retrying while the port is busy (a previous instance
/// may be winding down and about to release it). Gives up after
/// [`BIND_RETRY_WINDOW`] and records the failure on the shared status.
fn bind_with_retry(
    addr: &str,
    busy_message: &str,
    status: &Mutex<BridgeStatus>,
) -> std::io::Result<TcpListener> {
    let deadline = Instant::now() + BIND_RETRY_WINDOW;
    let mut warned = false;
    loop {
        match TcpListener::bind(addr) {
            Ok(listener) => {
                *status.lock().unwrap() = BridgeStatus::Ready;
                return Ok(listener);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                if !warned {
                    log::warn!(
                        "{addr} is busy — another instance may be running; \
                         retrying for up to {}s",
                        BIND_RETRY_WINDOW.as_secs()
                    );
                    warned = true;
                }
                if Instant::now() >= deadline {
                    let msg = format!("could not bind {addr}: {busy_message}");
                    *status.lock().unwrap() = BridgeStatus::Failed(msg.clone());
                    return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, msg));
                }
                thread::sleep(BIND_RETRY_INTERVAL);
            }
            Err(e) => {
                *status.lock().unwrap() = BridgeStatus::Failed(e.to_string());
                return Err(e);
            }
        }
    }
}

fn serve_one(mut stream: TcpStream, config: &BridgeConfig) -> std::io::Result<()> {
    stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT))?;
    let request = http::read_request(&mut stream)?;
    let response = handle(config, &request);
    http::write_response(&mut stream, &response, request.header("origin"))
}

/// Route one request. Public so host apps and tests can exercise the routes
/// without a socket.
pub fn handle(config: &BridgeConfig, req: &Request) -> Response {
    // Preflights always pass: the decision is made on the real request, and the
    // web till must be able to read a refusal (ADR 0075 §1).
    if req.method == "OPTIONS" {
        return Response::text(204, "");
    }
    let path = req.path.as_str();
    let route = path.strip_suffix('/').filter(|p| !p.is_empty()).unwrap_or(path);

    if config.check_sites {
        if !host_header_ok(req.header("host")) {
            return Response::json(403, r#"{"error":"host-not-allowed"}"#);
        }
        let decision = classify_site(req.header("origin"), |o| config.approvals.is_approved(o));
        if let SiteDecision::NotApproved(origin) = decision {
            config.approvals.note_refused(&origin);
            if req.method == "GET" && route == "/health" {
                return Response::json(
                    200,
                    format!(r#"{{"ok":true,"approved":false,"port":{}}}"#, config.port),
                );
            }
            return Response::json(
                403,
                format!(
                    r#"{{"error":"origin-not-approved","origin":"{}"}}"#,
                    json_escape(&origin)
                ),
            );
        }
    }

    let engine = config.engine();
    match (req.method.as_str(), route) {
        ("GET", "/health") => health(config, &engine),
        ("GET", "/printers") => match engine.list_printers_json() {
            Ok(json) => Response::json(200, json),
            Err(e) => {
                log::warn!("list printers failed: {e}");
                Response::text(500, e.to_string())
            }
        },
        ("POST", "/print") => {
            if req.body.is_empty() {
                return Response::text(400, "empty body");
            }
            print_job(config, &engine, req, &req.body, "printed")
        }
        ("POST", "/drawer/status") => drawer_status(config, req),
        ("POST", "/drawer/kick") => print_job(config, &engine, req, &drawer_kick_job(), "drawer"),
        _ => config
            .extra_routes
            .as_ref()
            .and_then(|extra| extra(req))
            .unwrap_or_else(|| Response::text(404, "not found")),
    }
}

fn health(config: &BridgeConfig, engine: &Engine<'_>) -> Response {
    let has_lpstat = lpstat_bin().is_some();
    let win_engine = if cfg!(windows) && engine.windows_engine_dir().is_some() {
        r#","spooler":true,"powershell":true,"networkRaw":true,"printEngine":"v5-bypass-epson","listEngine":"usb-pnp-v2""#
    } else {
        ""
    };
    let printer_name = {
        let cfg = load_config(&config.app_data);
        if cfg.mode == "cups" && !cfg.cups_name.is_empty() {
            format!(r#","printerName":"{}""#, json_escape(&cfg.cups_name))
        } else {
            String::new()
        }
    };
    // Reaching here with site checks on means the site is trusted or approved.
    let approved = if config.check_sites { r#","approved":true"# } else { "" };
    Response::json(
        200,
        format!(
            r#"{{"ok":true,"app":"{app}","cups":{lpstat},"lpstat":{lpstat},"platform":"{platform}","port":{port}{win_engine}{printer_name}{approved}}}"#,
            app = json_escape(&config.app_name),
            lpstat = has_lpstat,
            platform = health_platform(),
            port = config.port,
        ),
    )
}

/// `X-Printer-Port`, defaulting to 9100 like the web till.
fn header_port(req: &Request) -> u16 {
    req.header("x-printer-port")
        .and_then(|raw| raw.trim().parse().ok())
        .filter(|port: &u16| *port > 0)
        .unwrap_or(9100)
}

/// Where an `X-Printer-Host` request may connect: checked against ADR 0075 §4
/// when target checks are on, otherwise just resolved.
fn network_target(config: &BridgeConfig, req: &Request, host: &str) -> Result<std::net::SocketAddr, Response> {
    if !valid_printer_host(host.trim_start_matches('[').trim_end_matches(']')) {
        return Err(Response::text(400, "Invalid X-Printer-Host"));
    }
    let port = header_port(req);
    let checked = if config.check_printer_targets {
        policy::check_printer_target(host, port)
    } else {
        policy::resolve(host, port).and_then(|addrs| {
            addrs
                .into_iter()
                .next()
                .ok_or_else(|| TargetError::Resolve("printer host did not resolve".into()))
        })
    };
    checked.map_err(|e| match e {
        TargetError::Port | TargetError::Address => {
            log::warn!("refused network printer target on port {port}");
            Response::json(400, r#"{"error":"printer-target-not-allowed"}"#)
        }
        TargetError::Resolve(msg) => Response::text(500, msg),
    })
}

/// `X-Printer-Host` → that network printer (checked); else `X-Printer-Cups-Name`
/// → that system queue; else the saved target. Host first, like the PowerShell
/// bridge the web till was written against.
fn print_job(
    config: &BridgeConfig,
    engine: &Engine<'_>,
    req: &Request,
    data: &[u8],
    ok_body: &str,
) -> Response {
    let host = req.header("x-printer-host").unwrap_or_default().trim();
    let result = if !host.is_empty() {
        match network_target(config, req, host) {
            Ok(addr) => send_raw_to(addr, data),
            Err(refused) => return refused,
        }
    } else {
        match req.header("x-printer-cups-name") {
            Some(queue) => {
                if !is_valid_queue_name(queue) {
                    return Response::text(400, "invalid printer name");
                }
                engine.send_to_queue(queue, data)
            }
            None => engine.send_to_printer(data),
        }
    };
    match result {
        Ok(()) => Response::text(200, ok_body),
        Err(e) => {
            log::warn!("{ok_body} job failed: {e}");
            Response::text(500, e.to_string())
        }
    }
}

fn drawer_status(config: &BridgeConfig, req: &Request) -> Response {
    let host = req.header("x-printer-host").unwrap_or_default().trim();
    if !host.is_empty() {
        return match network_target(config, req, host) {
            Ok(addr) => pin_response(addr),
            Err(refused) => refused,
        };
    }
    if req.header("x-printer-cups-name").is_some() {
        return Response::json(200, r#"{"readable":false,"reason":"queue"}"#);
    }
    // A printer the owner saved in printer.json is trusted configuration (§4).
    let cfg = load_config(&config.app_data);
    if cfg.mode == "network" && valid_printer_host(cfg.host.trim()) {
        return match policy::resolve(cfg.host.trim(), cfg.port)
            .ok()
            .and_then(|a| a.into_iter().next())
        {
            Some(addr) => pin_response(addr),
            None => Response::json(200, r#"{"readable":false,"reason":"timeout"}"#),
        };
    }
    let reason = if cfg.mode == "cups" { "queue" } else { "no-printer" };
    Response::json(200, format!(r#"{{"readable":false,"reason":"{reason}"}}"#))
}

fn pin_response(addr: std::net::SocketAddr) -> Response {
    match query_drawer_pin(addr) {
        Ok(raw) => Response::json(200, status_readable(raw)),
        Err(e) => {
            log::warn!("drawer status unreadable: {e}");
            Response::json(200, r#"{"readable":false,"reason":"timeout"}"#)
        }
    }
}

/// First run: no `printer.json` yet → ask the OS for its suggested receipt
/// queue and save it as the till printer. Without this the default `file`
/// mode swallows every receipt into `receipts.log` while the UI reports "Sent
/// to printer". Runs on its own thread (driver install can take a while) and
/// never overrides a saved choice.
fn spawn_first_run_printer_pick(app_data: PathBuf, engine_dirs: Vec<PathBuf>) {
    if config_path(&app_data).exists() {
        return;
    }
    thread::spawn(move || {
        let engine = Engine {
            app_data: &app_data,
            engine_dirs: &engine_dirs,
        };
        match engine.list_printers_json() {
            Ok(json) => {
                let suggested = serde_json::from_str::<serde_json::Value>(&json)
                    .ok()
                    .and_then(|v| v.get("suggested").and_then(|s| s.as_str()).map(str::to_string))
                    .filter(|s| !s.is_empty() && is_valid_queue_name(s));
                match suggested {
                    Some(name) => match save_cups_config(&app_data, &name) {
                        Ok(()) => log::info!("first run: receipt printer set to {name}"),
                        Err(e) => log::warn!("first run: could not save printer.json: {e}"),
                    },
                    None => log::info!("first run: no receipt printer found yet (Detect later)"),
                }
            }
            Err(e) => log::warn!("first run: printer detection failed: {e}"),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    fn temp_app_data(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kpb-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn req(method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Request {
        Request {
            method: method.into(),
            path: path.into(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                .collect(),
            body: body.to_vec(),
        }
    }

    #[test]
    fn options_preflight_is_204() {
        let cfg = BridgeConfig::new(temp_app_data("opt"));
        assert_eq!(handle(&cfg, &req("OPTIONS", "/print", &[], b"")).status, 204);
    }

    #[test]
    fn health_reports_port_and_platform_with_or_without_slash() {
        let mut cfg = BridgeConfig::new(temp_app_data("health"));
        cfg.port = 19555;
        for path in ["/health", "/health/"] {
            let r = handle(&cfg, &req("GET", path, &[], b""));
            assert_eq!(r.status, 200);
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(v["ok"], true);
            assert_eq!(v["port"], 19555);
            assert_eq!(v["platform"], health_platform());
        }
    }

    #[test]
    fn health_names_the_saved_queue() {
        let dir = temp_app_data("health-name");
        save_cups_config(&dir, "XP-80C").unwrap();
        let cfg = BridgeConfig::new(dir);
        let v: serde_json::Value =
            serde_json::from_str(&handle(&cfg, &req("GET", "/health", &[], b"")).body).unwrap();
        assert_eq!(v["printerName"], "XP-80C");
    }

    #[test]
    fn print_rejects_empty_body_and_bad_queue_name() {
        let cfg = BridgeConfig::new(temp_app_data("bad"));
        assert_eq!(handle(&cfg, &req("POST", "/print", &[], b"")).status, 400);
        let r = handle(
            &cfg,
            &req("POST", "/print", &[("X-Printer-Cups-Name", "a\"b")], b"x"),
        );
        assert_eq!(r.status, 400);
        assert_eq!(r.body, "invalid printer name");
    }

    #[test]
    fn print_without_saved_printer_appends_to_receipts_log() {
        let dir = temp_app_data("file");
        let cfg = BridgeConfig::new(dir.clone());
        let r = handle(&cfg, &req("POST", "/print/", &[], b"\x1b@hello"));
        assert_eq!((r.status, r.body.as_str()), (200, "printed"));
        let r = handle(&cfg, &req("POST", "/drawer/kick", &[], b""));
        assert_eq!((r.status, r.body.as_str()), (200, "drawer"));
        let log = std::fs::read(dir.join("receipts.log")).unwrap();
        assert_eq!(&log[..7], b"\x1b@hello");
        assert_eq!(log.len(), 7 + 64);
    }

    #[test]
    fn drawer_status_without_printer_and_for_queues() {
        let cfg = BridgeConfig::new(temp_app_data("drawer"));
        let r = handle(&cfg, &req("POST", "/drawer/status", &[], b""));
        assert_eq!(r.body, r#"{"readable":false,"reason":"no-printer"}"#);
        let r = handle(
            &cfg,
            &req("POST", "/drawer/status", &[("X-Printer-Cups-Name", "XP")], b""),
        );
        assert_eq!(r.body, r#"{"readable":false,"reason":"queue"}"#);
        let r = handle(
            &cfg,
            &req("POST", "/drawer/status", &[("X-Printer-Host", "bad host")], b""),
        );
        assert_eq!(r.status, 400);
    }

    #[test]
    fn unknown_routes_go_to_extra_routes_then_404() {
        let mut cfg = BridgeConfig::new(temp_app_data("extra"));
        assert_eq!(handle(&cfg, &req("POST", "/restart", &[], b"")).status, 404);
        cfg.extra_routes = Some(Box::new(|r: &Request| {
            (r.path == "/restart").then(|| Response::json(202, r#"{"restarting":true}"#))
        }));
        assert_eq!(handle(&cfg, &req("POST", "/restart", &[], b"")).status, 202);
        assert_eq!(handle(&cfg, &req("GET", "/nope", &[], b"")).status, 404);
        // Core routes are never handed to the host app.
        assert_eq!(handle(&cfg, &req("GET", "/health", &[], b"")).status, 200);
    }

    const CUSTOM: &str = "https://duka.example.co.ke";

    #[test]
    fn unapproved_site_gets_only_a_bare_health_and_is_listed() {
        let cfg = BridgeConfig::new(temp_app_data("unapproved"));
        let origin = [("Origin", CUSTOM), ("Host", "127.0.0.1:19500")];

        let r = handle(&cfg, &req("GET", "/health", &origin, b""));
        assert_eq!(r.status, 200);
        assert_eq!(r.body, r#"{"ok":true,"approved":false,"port":19500}"#);

        for (method, path) in [
            ("GET", "/printers"),
            ("POST", "/print"),
            ("POST", "/drawer/kick"),
            ("POST", "/drawer/status"),
        ] {
            let r = handle(&cfg, &req(method, path, &origin, b"x"));
            assert_eq!(r.status, 403, "{path}");
            assert_eq!(
                r.body,
                r#"{"error":"origin-not-approved","origin":"https://duka.example.co.ke"}"#
            );
        }
        let lists = cfg.approvals.lists();
        assert_eq!(lists.pending.len(), 1);
        assert_eq!(lists.pending[0].origin, CUSTOM);
        assert_eq!(lists.pending[0].requests, 5);
    }

    #[test]
    fn approved_and_trusted_sites_reach_the_routes() {
        let cfg = BridgeConfig::new(temp_app_data("approved"));
        cfg.approvals.approve(CUSTOM).unwrap();
        for origin in [CUSTOM, "https://palmart.kiosk.ke", "http://127.0.0.1:5050"] {
            let r = handle(&cfg, &req("GET", "/health", &[("Origin", origin)], b""));
            let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(v["approved"], true, "{origin}");
            assert!(v.get("platform").is_some(), "{origin}");
            let r = handle(&cfg, &req("POST", "/print", &[("Origin", origin)], b"x"));
            assert_eq!(r.status, 200, "{origin}");
        }
        assert!(cfg.approvals.lists().pending.is_empty());
    }

    #[test]
    fn preflight_always_passes() {
        let cfg = BridgeConfig::new(temp_app_data("preflight"));
        let r = handle(&cfg, &req("OPTIONS", "/print", &[("Origin", "https://evil.example")], b""));
        assert_eq!(r.status, 204);
    }

    #[test]
    fn host_header_must_be_loopback_when_checking_sites() {
        let cfg = BridgeConfig::new(temp_app_data("host"));
        let r = handle(&cfg, &req("GET", "/health", &[("Host", "rebind.evil.example:19500")], b""));
        assert_eq!(r.status, 403);
        assert_eq!(r.body, r#"{"error":"host-not-allowed"}"#);
    }

    #[test]
    fn host_app_routes_are_behind_the_site_check_too() {
        let mut cfg = BridgeConfig::new(temp_app_data("extra-sites"));
        cfg.extra_routes = Some(Box::new(|_: &Request| Some(Response::json(202, "{}"))));
        let r = handle(&cfg, &req("POST", "/restart", &[("Origin", "https://evil.example")], b""));
        assert_eq!(r.status, 403);
        let r = handle(&cfg, &req("POST", "/restart", &[], b""));
        assert_eq!(r.status, 202);
    }

    #[test]
    fn site_checks_off_keeps_the_old_open_behaviour() {
        let mut cfg = BridgeConfig::new(temp_app_data("open"));
        cfg.check_sites = false;
        let r = handle(&cfg, &req("POST", "/print", &[("Origin", "https://evil.example")], b"x"));
        assert_eq!(r.status, 200);
        let r = handle(&cfg, &req("GET", "/health", &[("Host", "evil.example")], b""));
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert!(v.get("approved").is_none());
        assert!(cfg.approvals.lists().pending.is_empty());
    }

    #[test]
    fn network_targets_outside_the_lan_or_printer_ports_are_refused() {
        let cfg = BridgeConfig::new(temp_app_data("targets"));
        for (host, port) in [("8.8.8.8", "9100"), ("127.0.0.1", "9100"), ("192.168.1.50", "22"), ("192.168.1.50", "9110")] {
            for path in ["/print", "/drawer/kick", "/drawer/status"] {
                let r = handle(
                    &cfg,
                    &req("POST", path, &[("X-Printer-Host", host), ("X-Printer-Port", port)], b"x"),
                );
                assert_eq!(r.status, 400, "{host}:{port} {path}");
                assert_eq!(r.body, r#"{"error":"printer-target-not-allowed"}"#);
            }
        }
        let r = handle(&cfg, &req("POST", "/print", &[("X-Printer-Host", "bad host")], b"x"));
        assert_eq!(r.status, 400);
    }

    #[test]
    fn network_print_sends_raw_bytes_to_the_header_target() {
        // Target checks off so the test can use a loopback "printer".
        let printer = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = printer.local_addr().unwrap().port().to_string();
        let mut cfg = BridgeConfig::new(temp_app_data("netprint"));
        cfg.check_printer_targets = false;
        let reader = thread::spawn(move || {
            let (mut s, _) = printer.accept().unwrap();
            let mut got = Vec::new();
            s.read_to_end(&mut got).unwrap();
            got
        });
        let r = handle(
            &cfg,
            &req(
                "POST",
                "/print",
                &[
                    ("X-Printer-Host", "127.0.0.1"),
                    ("X-Printer-Port", &port),
                    // Host wins over a queue name, like the PowerShell bridge.
                    ("X-Printer-Cups-Name", "XP-80C"),
                ],
                b"\x1b@receipt",
            ),
        );
        assert_eq!((r.status, r.body.as_str()), (200, "printed"));
        assert_eq!(reader.join().unwrap(), b"\x1b@receipt");
    }

    #[test]
    fn serves_over_a_real_socket() {
        let mut cfg = BridgeConfig::new(temp_app_data("socket"));
        cfg.port = 0;
        // Leave a printer.json so the first-run pick does not call lpstat.
        save_cups_config(&cfg.app_data, "XP-80C").unwrap();
        let bridge = start(cfg);
        assert_eq!(bridge.wait_for_bind(Duration::from_secs(5)), BridgeStatus::Ready);
        let port = bridge.local_port().expect("bound port");
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://palmart.kiosk.ke\r\n\r\n")
            .unwrap();
        let mut text = String::new();
        s.read_to_string(&mut text).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert!(text.contains("Access-Control-Allow-Private-Network: true"));
        assert!(text.contains(r#""printerName":"XP-80C""#));
        assert!(text.contains("Access-Control-Allow-Origin: https://palmart.kiosk.ke\r\n"));
    }

    #[test]
    fn in_process_calls_are_trusted_even_with_a_foreign_origin() {
        let mut cfg = BridgeConfig::new(temp_app_data("call"));
        cfg.port = 0;
        save_cups_config(&cfg.app_data, "XP-80C").unwrap();
        let bridge = start(cfg);
        assert_eq!(bridge.wait_for_bind(Duration::from_secs(5)), BridgeStatus::Ready);
        let r = bridge.call(&req("GET", "/health", &[("Origin", "https://evil.example")], b""));
        let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
        assert_eq!(v["app"], "kiosk-print-bridge");
        assert_eq!(v["approved"], true);
        assert!(bridge.config().approvals.lists().pending.is_empty());
    }

    #[test]
    fn busy_port_is_retried_until_free() {
        let holder = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = holder.local_addr().unwrap().to_string();
        let status = Mutex::new(BridgeStatus::Starting);
        // While the port is held the bridge keeps retrying; once it is
        // released the next attempt binds.
        let binder = thread::spawn(move || {
            bind_with_retry(&addr, "busy", &status).map(|_| ()).map_err(|e| e.kind())
        });
        thread::sleep(Duration::from_millis(300));
        assert!(!binder.is_finished());
        drop(holder);
        assert!(binder.join().unwrap().is_ok());
    }
}
