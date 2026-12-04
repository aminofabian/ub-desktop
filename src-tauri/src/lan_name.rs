//! Advertise the LAN-shared till as `<shop>.local` over mDNS.
//!
//! Browser tills on tablets used to save `http://192.168.x.x:5050`. When the
//! router hands this PC a new IP (reboot, lease renewal) every saved till
//! breaks. With a name, tablets save `http://kiosk.local:5050` and the name
//! follows the PC: `mdns-sd` re-announces the new address by itself
//! (`enable_addr_auto`). iPadOS/iOS, macOS and Windows 10+ resolve `.local`;
//! Android support depends on the version, so Settings keeps the IP as a
//! fallback. On Windows the backend opens inbound UDP 5353 for us
//! (`DesktopLanService`), or queries from tablets never arrive.
//!
//! - The label comes from the shop's custom domain (`mamashop.co.ke` →
//!   `mamashop.local`, a leading `www.` skipped), read from the backend's
//!   `/api/v1/desktop/setup/status` (unauthenticated; the domain is public).
//!   A shop without a custom domain is `kiosk.local`: the storefront slug can
//!   be a throwaway (`test`) and must not leak onto the LAN. Nothing is
//!   advertised before setup is done.
//! - A failed or slow lookup never changes the name: we keep advertising what
//!   we had, because a rename strands every tablet saved on the old name.
//! - If another device already answers for that name, mdns-sd picks
//!   `<label>-2.local` (RFC 6762 §9) and we record that instead. Two Kiosk
//!   Desktop PCs of the same shop on one network therefore get `kiosk` and
//!   `kiosk-2` in boot order.
//! - The name actually advertised is written to `APP_DATA/conf/lan-mdns-host`
//!   for the backend to show in Settings; the file is removed when we stop and
//!   at process start ([`clear_stale`]).
//! - IPv4 only: the backend binds `0.0.0.0`, so an IPv6 address would be a
//!   dead end for the tablet. Loopback is never advertised.
//!
//! [`sync`] is idempotent and runs after every healthy backend boot, so turning
//! LAN sharing on/off (which already needs a restart) is picked up then.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mdns_sd::{DaemonEvent, IfKind, ServiceDaemon, ServiceInfo};

const SERVICE_TYPE: &str = "_http._tcp.local.";
const INSTANCE_NAME: &str = "Kiosk till";
/// Shop set up, but with no custom domain.
const FALLBACK_LABEL: &str = "kiosk";
/// DNS label limit (RFC 1035).
const MAX_LABEL_LEN: usize = 63;
const HOST_FILE: &str = "lan-mdns-host";
/// The first requests after a JVM boot can be slow on a modest PC.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);
const LOOKUP_ATTEMPTS: u32 = 4;
const LOOKUP_RETRY_WAIT: Duration = Duration::from_secs(3);

struct Advertiser {
    daemon: ServiceDaemon,
    label: String,
    fullname: String,
    host_file: PathBuf,
    /// Cleared on stop so the rename watcher can't rewrite the file afterwards.
    active: Arc<AtomicBool>,
}

static CURRENT: Mutex<Option<Advertiser>> = Mutex::new(None);
/// Set by [`stop`]: the app is going away, never start advertising again.
static EXITING: AtomicBool = AtomicBool::new(false);

/// What the backend says about the shop's name.
#[derive(Debug, PartialEq)]
enum ShopName {
    Known(String),
    NotSetUp,
    /// No usable answer (timeout, error): keep whatever we have.
    Unknown,
}

/// Remove a name file left by a previous run that didn't stop cleanly.
pub fn clear_stale(app_data: &Path) {
    let _ = fs::remove_file(app_data.join("conf").join(HOST_FILE));
}

/// Start, keep or stop advertising to match the LAN marker file.
pub fn sync(app_data: &Path, port: u16) {
    if EXITING.load(Ordering::SeqCst) {
        return;
    }
    let conf = app_data.join("conf");
    let host_file = conf.join(HOST_FILE);

    if !conf.join("lan-enabled").exists() {
        stop_current();
        let _ = fs::remove_file(&host_file);
        return;
    }

    // Outside the lock: this can take several seconds, and `stop()` on the
    // exit path must not wait for it.
    let name = lookup_shop_name(port);

    let mut current = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if EXITING.load(Ordering::SeqCst) {
        return;
    }
    let label = match name {
        ShopName::Known(label) => label,
        ShopName::NotSetUp => {
            if let Some(adv) = current.take() {
                adv.stop();
            }
            let _ = fs::remove_file(&host_file);
            log::info!("LAN name: shop not set up yet; not advertising a name.");
            return;
        }
        ShopName::Unknown => {
            if current.is_none() {
                log::warn!(
                    "LAN name: could not read the shop name; tablets can use the IP address until the next start."
                );
            }
            return;
        }
    };
    if current.as_ref().is_some_and(|adv| adv.label == label) {
        return;
    }
    if let Some(adv) = current.take() {
        adv.stop();
    }
    let _ = fs::remove_file(&host_file);
    match Advertiser::start(&label, port, host_file) {
        Ok(adv) => *current = Some(adv),
        Err(e) => log::warn!(
            "LAN name: could not advertise {label}.local ({e}); tablets can still use the IP address."
        ),
    }
}

/// Say goodbye on the network (so tablets drop the name quickly), remove the
/// name file, and refuse to start again. Called when the app exits or an
/// update stops the till.
pub fn stop() {
    EXITING.store(true, Ordering::SeqCst);
    stop_current();
}

fn stop_current() {
    let adv = CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(adv) = adv {
        adv.stop();
    }
}

impl Advertiser {
    fn start(label: &str, port: u16, host_file: PathBuf) -> Result<Self, String> {
        let daemon = ServiceDaemon::new().map_err(|e| e.to_string())?;
        match Self::register(&daemon, label, port, &host_file) {
            Ok((fullname, active)) => {
                write_host_file(&host_file, &format!("{label}.local"));
                log::info!("LAN name: advertising http://{label}.local:{port}");
                Ok(Advertiser {
                    daemon,
                    label: label.to_string(),
                    fullname,
                    host_file,
                    active,
                })
            }
            Err(e) => {
                // Dropping the daemon doesn't end its thread or free 5353.
                if let Ok(done) = daemon.shutdown() {
                    let _ = done.recv_timeout(Duration::from_secs(1));
                }
                Err(e)
            }
        }
    }

    fn register(
        daemon: &ServiceDaemon,
        label: &str,
        port: u16,
        host_file: &Path,
    ) -> Result<(String, Arc<AtomicBool>), String> {
        daemon
            .disable_interface(vec![IfKind::IPv6, IfKind::LoopbackV4])
            .map_err(|e| e.to_string())?;
        let host = format!("{label}.local.");
        let properties: HashMap<String, String> =
            HashMap::from([("path".to_string(), "/".to_string())]);
        let info = ServiceInfo::new(SERVICE_TYPE, INSTANCE_NAME, &host, (), port, properties)
            .map_err(|e| e.to_string())?
            .enable_addr_auto();
        let fullname = info.get_fullname().to_string();

        // Watch for a rename forced by a name clash before registering, so
        // the event can't be missed.
        let events = daemon.monitor().map_err(|e| e.to_string())?;
        let active = Arc::new(AtomicBool::new(true));
        let watcher_active = Arc::clone(&active);
        let watched_host = host.clone();
        let watched_file = host_file.to_path_buf();
        std::thread::Builder::new()
            .name("lan-name".into())
            .spawn(move || {
                // Ends when the daemon shuts down and drops the sender.
                while let Ok(event) = events.recv() {
                    if let DaemonEvent::NameChange(change) = event {
                        if change.original.eq_ignore_ascii_case(&watched_host)
                            && watcher_active.load(Ordering::SeqCst)
                        {
                            log::info!(
                                "LAN name: {} is taken on {}; using {}.",
                                change.original,
                                change.intf_name,
                                change.new_name
                            );
                            write_host_file(&watched_file, &change.new_name);
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        daemon.register(info).map_err(|e| e.to_string())?;
        Ok((fullname, active))
    }

    fn stop(self) {
        self.active.store(false, Ordering::SeqCst);
        if let Ok(done) = self.daemon.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        if let Ok(done) = self.daemon.shutdown() {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        let _ = fs::remove_file(&self.host_file);
        log::info!("LAN name: stopped advertising {}.local", self.label);
    }
}

/// `palmart.local.` → file content `palmart.local`.
fn write_host_file(path: &Path, host: &str) {
    let name = host.trim_end_matches('.');
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Err(e) = fs::write(path, name) {
        log::warn!("LAN name: could not write {}: {e}", path.display());
    }
}

/// Ask the backend for the shop's name, retrying while it warms up.
fn lookup_shop_name(port: u16) -> ShopName {
    let url = format!("http://127.0.0.1:{port}/api/v1/desktop/setup/status");
    for attempt in 1..=LOOKUP_ATTEMPTS {
        if EXITING.load(Ordering::SeqCst) {
            return ShopName::Unknown;
        }
        let body = ureq::get(&url)
            .timeout(LOOKUP_TIMEOUT)
            .call()
            .ok()
            .and_then(|r| r.into_string().ok());
        if let Some(name) = body.as_deref().and_then(parse_setup_status) {
            return name;
        }
        if attempt < LOOKUP_ATTEMPTS {
            std::thread::sleep(LOOKUP_RETRY_WAIT);
        }
    }
    ShopName::Unknown
}

/// `None` when the body isn't the setup status we expect.
fn parse_setup_status(body: &str) -> Option<ShopName> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    match value.get("setupRequired")?.as_bool()? {
        true => Some(ShopName::NotSetUp),
        false => Some(ShopName::Known(label_from_custom_domain(
            value.get("customDomain").and_then(|v| v.as_str()),
        ))),
    }
}

/// First label of the custom domain (after a leading `www.`), cut down to a
/// valid DNS label: lowercase ASCII letters, digits and single inner hyphens,
/// at most 63 characters. `kiosk` when there is no domain or nothing usable
/// is left.
pub(crate) fn label_from_custom_domain(domain: Option<&str>) -> String {
    let domain = domain.map(|d| d.trim().to_ascii_lowercase()).unwrap_or_default();
    let domain = domain.strip_prefix("www.").unwrap_or(&domain);
    let first = domain.split('.').next().unwrap_or("");
    let mut out = String::new();
    for c in first.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= MAX_LABEL_LEN {
            break;
        }
    }
    let out = out.trim_end_matches('-');
    if out.is_empty() {
        FALLBACK_LABEL.to_string()
    } else {
        out.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{label_from_custom_domain, parse_setup_status, ShopName};

    #[test]
    fn reads_the_setup_status() {
        assert_eq!(
            parse_setup_status(
                r#"{"setupRequired":false,"shopHost":"mamashop.co.ke","customDomain":"mamashop.co.ke"}"#
            ),
            Some(ShopName::Known("mamashop".into()))
        );
        assert_eq!(
            parse_setup_status(r#"{"setupRequired":false}"#),
            Some(ShopName::Known("kiosk".into()))
        );
        assert_eq!(
            parse_setup_status(r#"{"setupRequired":true}"#),
            Some(ShopName::NotSetUp)
        );
    }

    #[test]
    fn a_kiosk_subdomain_is_not_the_lan_name() {
        // No custom domain: the slug (`test`) must not become `test.local`.
        assert_eq!(
            parse_setup_status(
                r#"{"setupRequired":false,"shopHost":"test.kiosk.ke","customDomain":null}"#
            ),
            Some(ShopName::Known("kiosk".into()))
        );
    }

    #[test]
    fn an_unexpected_answer_is_not_a_name() {
        assert_eq!(parse_setup_status("<html>502</html>"), None);
        assert_eq!(parse_setup_status(r#"{"error":"busy"}"#), None);
        assert_eq!(parse_setup_status(r#"{"setupRequired":"no"}"#), None);
    }

    #[test]
    fn uses_the_first_label_of_the_custom_domain() {
        assert_eq!(label_from_custom_domain(Some("mamashop.co.ke")), "mamashop");
        assert_eq!(label_from_custom_domain(Some("WWW.MamaShop.com")), "mamashop");
    }

    #[test]
    fn falls_back_to_kiosk() {
        assert_eq!(label_from_custom_domain(None), "kiosk");
        assert_eq!(label_from_custom_domain(Some("")), "kiosk");
        assert_eq!(label_from_custom_domain(Some("www.")), "kiosk");
        assert_eq!(label_from_custom_domain(Some("---.co.ke")), "kiosk");
    }

    #[test]
    fn makes_a_valid_dns_label() {
        assert_eq!(label_from_custom_domain(Some("Mama_Njeri  Shop.co.ke")), "mama-njeri-shop");
        assert_eq!(label_from_custom_domain(Some("duka-la-wote-.com")), "duka-la-wote");
        let long = "a".repeat(80);
        assert_eq!(label_from_custom_domain(Some(&long)).len(), 63);
    }
}
