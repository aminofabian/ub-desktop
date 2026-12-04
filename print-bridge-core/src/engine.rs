//! Printer back ends: the saved `conf/printer.json` target, system queues
//! (Windows spooler through the bundled PowerShell engine, CUPS elsewhere),
//! network :9100 and the cash-drawer status query.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde::Deserialize;

/// Init, both RJ12 pins, two line feeds, NUL-padded to a USB packet.
/// A 10-byte pulse is dropped by the tills this drawer is plugged into.
pub(crate) fn drawer_kick_job() -> Vec<u8> {
    let mut bytes = vec![
        0x1b, 0x40, // ESC @
        0x1b, 0x70, 0x00, 0x19, 0xfa, // pin 2
        0x1b, 0x70, 0x01, 0x19, 0xfa, // pin 5
        0x0a, 0x0a,
    ];
    bytes.resize(64, 0);
    bytes
}

/// ESC/POS GS r 2. Bit 0 of the reply is drawer-kick connector pin 3.
const DRAWER_STATUS_COMMAND: [u8; 3] = [0x1d, 0x72, 0x02];
const DRAWER_STATUS_TIMEOUT: Duration = Duration::from_millis(1200);

pub(crate) fn pin_high(raw: u8) -> bool {
    raw & 0x01 == 0x01
}

pub(crate) fn valid_printer_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ':')
}

/// Ask the printer at `addr` for its drawer switch. `addr` is already resolved
/// (and checked, when target checks are on) by the caller.
pub(crate) fn query_drawer_pin(addr: SocketAddr) -> std::io::Result<u8> {
    let mut stream = TcpStream::connect_timeout(&addr, DRAWER_STATUS_TIMEOUT)?;
    stream.set_read_timeout(Some(DRAWER_STATUS_TIMEOUT))?;
    stream.set_write_timeout(Some(DRAWER_STATUS_TIMEOUT))?;
    stream.write_all(&DRAWER_STATUS_COMMAND)?;
    stream.flush()?;
    let mut buf = [0u8; 1];
    stream.read_exact(&mut buf)?;
    Ok(buf[0])
}

const NETWORK_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const NETWORK_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

/// Raw ESC/POS to a network printer at an already resolved address
/// (`X-Printer-Host`), like the PowerShell bridge's network mode.
pub(crate) fn send_raw_to(addr: SocketAddr, data: &[u8]) -> std::io::Result<()> {
    let mut stream = TcpStream::connect_timeout(&addr, NETWORK_CONNECT_TIMEOUT)?;
    stream.set_write_timeout(Some(NETWORK_WRITE_TIMEOUT))?;
    stream.write_all(data)?;
    stream.flush()?;
    if data.len() < 128 {
        // A drawer pulse is tiny; give the printer a moment before the socket closes.
        thread::sleep(Duration::from_millis(200));
    }
    log::info!("sent {} bytes to network printer {addr}", data.len());
    Ok(())
}

pub(crate) fn status_readable(raw: u8) -> String {
    format!(
        r#"{{"readable":true,"pinHigh":{},"raw":{}}}"#,
        pin_high(raw),
        raw
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct PrinterConfig {
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub path: String,
    /// CUPS / system queue name when `mode` is `cups`.
    #[serde(default, alias = "cupsName")]
    pub cups_name: String,
}

fn default_mode() -> String {
    "file".to_string()
}

fn default_port() -> u16 {
    9100
}

/// Where the bridge finds the Windows PowerShell print engine
/// (`till-print-bridge-windows.ps1`, `windows-raw-print.ps1`).
pub(crate) struct Engine<'a> {
    pub app_data: &'a Path,
    pub engine_dirs: &'a [PathBuf],
}

impl Engine<'_> {
    /// `APP_DESKTOP_PRINT_ENGINE` (development override) wins, then the first
    /// configured directory that holds the engine.
    pub fn windows_engine_dir(&self) -> Option<PathBuf> {
        if let Ok(dir) = std::env::var("APP_DESKTOP_PRINT_ENGINE") {
            let p = PathBuf::from(dir);
            if p.join("till-print-bridge-windows.ps1").exists() {
                return Some(p);
            }
        }
        self.engine_dirs
            .iter()
            .find(|c| c.join("till-print-bridge-windows.ps1").exists())
            .cloned()
    }

    fn print_engine_log(&self) -> PathBuf {
        self.app_data.join("logs").join("print-bridge.log")
    }

    /// `/printers`: Windows → bundled PowerShell engine; elsewhere → CUPS.
    pub fn list_printers_json(&self) -> std::io::Result<String> {
        if cfg!(windows) {
            return self.windows_list_printers_json();
        }
        list_cups_printers_json()
    }

    /// Raw ESC/POS to a named system queue: Windows spooler or CUPS.
    pub fn send_to_queue(&self, name: &str, data: &[u8]) -> std::io::Result<()> {
        if cfg!(windows) {
            return self.windows_send_raw(name, data);
        }
        send_to_cups(name, data)
    }

    /// `till-print-bridge-windows.ps1 -ListOnly`: lists spooler queues, creates a
    /// Generic / Text Only queue for a bare USB receipt printer, and returns the
    /// same JSON the cloud bridge does (`printers`, `suggested`, `defaultName`).
    fn windows_list_printers_json(&self) -> std::io::Result<String> {
        let dir = self.windows_engine_dir().ok_or_else(missing_engine)?;
        let script = dir.join("till-print-bridge-windows.ps1");
        let log = self.print_engine_log();
        if let Some(parent) = log.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let out = powershell_command()
            .arg("-File")
            .arg(&script)
            .arg("-ListOnly")
            .env("TILL_PRINT_BRIDGE_LOG", &log)
            .current_dir(&dir)
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        // The script logs with Write-Host before the JSON; keep only the JSON.
        let json = stdout
            .rfind("{\"ok\":")
            .map(|i| stdout[i..].trim().to_string())
            .unwrap_or_default();
        if json.is_empty() || !json.ends_with('}') {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                if err.is_empty() {
                    "printer list script returned no result".to_string()
                } else {
                    err
                },
            ));
        }
        Ok(json)
    }

    /// `windows-raw-print.ps1`: raw bytes to a spooler queue (RAW datatype, with
    /// the Epson/ePOS USB bypass the cloud bridge uses).
    fn windows_send_raw(&self, name: &str, data: &[u8]) -> std::io::Result<()> {
        let dir = self.windows_engine_dir().ok_or_else(missing_engine)?;
        let helper = dir.join("windows-raw-print.ps1");
        let file = temp_job_file();
        fs::write(&file, data)?;
        let output = powershell_command()
            .arg("-File")
            .arg(&helper)
            .arg("-PrinterName")
            .arg(name)
            .arg("-FilePath")
            .arg(&file)
            .env("TILL_PRINT_BRIDGE_LOG", self.print_engine_log())
            .current_dir(&dir)
            .output();
        let _ = fs::remove_file(&file);
        match output {
            Ok(out) if out.status.success() => {
                log::info!("sent {} bytes to Windows queue {name}", data.len());
                Ok(())
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    if err.is_empty() {
                        format!("print to {name} failed (exit {:?})", out.status.code())
                    } else {
                        err
                    },
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// Print to the saved target in `conf/printer.json`.
    pub fn send_to_printer(&self, data: &[u8]) -> std::io::Result<()> {
        let cfg = load_config(self.app_data);
        match cfg.mode.as_str() {
            "none" => {
                log::info!("printer mode=none — dropped {} bytes", data.len());
                Ok(())
            }
            "network" => {
                if cfg.host.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "printer.json: host required for network mode",
                    ));
                }
                let addr = format!("{}:{}", cfg.host, cfg.port);
                let mut stream = TcpStream::connect(&addr)?;
                stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                stream.write_all(data)?;
                stream.flush()?;
                if data.len() < 128 {
                    thread::sleep(Duration::from_millis(200));
                }
                log::info!("sent {} bytes to printer at {addr}", data.len());
                Ok(())
            }
            "cups" => {
                if cfg.cups_name.is_empty() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "printer.json: cupsName required for cups mode",
                    ));
                }
                if !is_valid_queue_name(&cfg.cups_name) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "printer.json: invalid printer name",
                    ));
                }
                self.send_to_queue(&cfg.cups_name, data)
            }
            _ => {
                let path = if cfg.path.is_empty() {
                    self.app_data.join("receipts.log")
                } else {
                    PathBuf::from(&cfg.path)
                };
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
                file.write_all(data)?;
                file.flush()?;
                log::info!("appended {} bytes to {}", data.len(), path.display());
                Ok(())
            }
        }
    }
}

fn temp_job_file() -> PathBuf {
    std::env::temp_dir().join(format!(
        "kiosk-escpos-{}-{}.bin",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ))
}

fn powershell_command() -> Command {
    let mut exe = PathBuf::from("powershell.exe");
    if let Ok(root) = std::env::var("SystemRoot") {
        let full = PathBuf::from(root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");
        if full.exists() {
            exe = full;
        }
    }
    let mut cmd = Command::new(exe);
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn missing_engine() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "Windows print engine (resources/print/till-print-bridge-windows.ps1) is missing from this install",
    )
}

pub(crate) fn health_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        "unknown"
    }
}

pub(crate) fn lpstat_bin() -> Option<&'static str> {
    if Path::new("/usr/bin/lpstat").exists() {
        Some("/usr/bin/lpstat")
    } else if Path::new("/bin/lpstat").exists() {
        Some("/bin/lpstat")
    } else {
        None
    }
}

/// Queue names the bridge will hand to the OS. CUPS names are strict; Windows
/// queue names routinely carry spaces and parentheses ("Xprinter (USB002)"),
/// so there we only refuse control characters and quoting-sensitive ones.
pub(crate) fn is_valid_queue_name(name: &str) -> bool {
    if cfg!(windows) {
        is_valid_windows_queue_name(name)
    } else {
        is_valid_cups_name(name)
    }
}

fn is_valid_windows_queue_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && name
            .chars()
            .all(|c| !c.is_control() && c != '"' && c != '\\' && c != ',' && c != '!')
}

fn is_valid_cups_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

pub(crate) fn config_path(app_data: &Path) -> PathBuf {
    app_data.join("conf").join("printer.json")
}

pub(crate) fn load_config(app_data: &Path) -> PrinterConfig {
    let path = config_path(app_data);
    let file_default = || PrinterConfig {
        mode: "file".to_string(),
        host: String::new(),
        port: 9100,
        path: app_data.join("receipts.log").display().to_string(),
        cups_name: String::new(),
    };
    if !path.exists() {
        return file_default();
    }
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
            log::warn!("invalid printer.json: {e}");
            file_default()
        }),
        Err(_) => PrinterConfig {
            mode: "none".to_string(),
            host: String::new(),
            port: 9100,
            path: String::new(),
            cups_name: String::new(),
        },
    }
}

/// Writes `printer.json` for a system queue — only when none exists, so a
/// saved choice is never overridden.
pub(crate) fn save_cups_config(app_data: &Path, cups_name: &str) -> std::io::Result<()> {
    let path = config_path(app_data);
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let cfg = serde_json::json!({
        "mode": "cups",
        "host": "",
        "port": 9100,
        "path": "",
        "cupsName": cups_name,
    });
    fs::write(&path, serde_json::to_string_pretty(&cfg)?)
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn is_likely_thermal(name: &str, uri: &str) -> bool {
    let hay = format!("{name} {uri}").to_ascii_lowercase();
    const HINTS: &[&str] = &[
        "caysn",
        "xprinter",
        "x-printer",
        "epson",
        "tm-",
        "tm_",
        "star",
        "bixolon",
        "citizen",
        "pos-80",
        "pos80",
        "receipt",
        "thermal",
        "rongta",
        "gprinter",
        "munbyn",
        "rp58",
        "rp80",
        "xp-",
    ];
    HINTS.iter().any(|h| hay.contains(h))
}

fn is_noise_printer(name: &str, uri: &str) -> bool {
    let hay = format!("{name} {uri}").to_ascii_lowercase();
    const NOISE: &[&str] = &[
        "pdf",
        "fax",
        "airprint",
        "microsoft print to pdf",
        "onenote",
        "send to onenote",
        "microsoft xps",
    ];
    NOISE.iter().any(|n| hay.contains(n))
}

/// JSON shape matches the cloud Till Print Bridge `/printers` response.
fn list_cups_printers_json() -> std::io::Result<String> {
    let platform = health_platform();
    let Some(lpstat) = lpstat_bin() else {
        return Ok(format!(
            r#"{{"ok":true,"platform":"{platform}","printers":[],"suggested":null,"defaultName":null}}"#
        ));
    };

    let devices = Command::new(lpstat).arg("-v").output()?;
    let default_out = Command::new(lpstat).arg("-d").output().ok();
    let devices_text = String::from_utf8_lossy(&devices.stdout);
    let default_text = default_out
        .as_ref()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    Ok(cups_printers_json(platform, &devices_text, &default_text))
}

/// Builds the `/printers` JSON from `lpstat -v` and `lpstat -d` output.
fn cups_printers_json(platform: &str, devices_text: &str, default_text: &str) -> String {
    let default_name = default_text
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();
            let idx = lower.find("system default destination:")?;
            Some(line[idx + "system default destination:".len()..].trim().to_string())
        })
        .filter(|n| !n.is_empty());

    let mut printers: Vec<(String, String, bool, bool)> = Vec::new();
    for line in devices_text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("device for ")
            .or_else(|| trimmed.strip_prefix("Device for "))
        else {
            continue;
        };
        let Some((name, uri)) = rest.split_once(':') else {
            continue;
        };
        let name = name.trim();
        if !is_valid_cups_name(name) {
            continue;
        }
        let uri = uri.trim().to_string();
        let is_default = default_name.as_deref() == Some(name);
        let likely = is_likely_thermal(name, &uri) && !is_noise_printer(name, &uri);
        printers.push((name.to_string(), uri, is_default, likely));
    }

    printers.sort_by(|a, b| {
        b.3.cmp(&a.3)
            .then_with(|| {
                let a_noise = is_noise_printer(&a.0, &a.1);
                let b_noise = is_noise_printer(&b.0, &b.1);
                a_noise.cmp(&b_noise)
            })
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let suggested = printers
        .iter()
        .find(|p| p.3)
        .or_else(|| {
            printers
                .iter()
                .find(|p| p.2 && !is_noise_printer(&p.0, &p.1))
        })
        .or_else(|| printers.iter().find(|p| !is_noise_printer(&p.0, &p.1)))
        .or_else(|| {
            if printers.len() == 1 {
                printers.first()
            } else {
                None
            }
        })
        .map(|p| p.0.clone());

    let mut arr = String::from("[");
    for (i, (name, uri, is_default, likely)) in printers.iter().enumerate() {
        if i > 0 {
            arr.push(',');
        }
        arr.push_str(&format!(
            r#"{{"name":{},"uri":{},"isDefault":{},"likelyThermal":{}}}"#,
            serde_json::to_string(name).unwrap_or_else(|_| "\"\"".into()),
            serde_json::to_string(uri).unwrap_or_else(|_| "\"\"".into()),
            if *is_default { "true" } else { "false" },
            if *likely { "true" } else { "false" },
        ));
    }
    arr.push(']');

    let suggested_json = suggested
        .as_ref()
        .map(|s| serde_json::to_string(s).unwrap_or_else(|_| "null".into()))
        .unwrap_or_else(|| "null".into());
    let default_json = default_name
        .as_ref()
        .map(|s| serde_json::to_string(s).unwrap_or_else(|_| "null".into()))
        .unwrap_or_else(|| "null".into());

    format!(
        r#"{{"ok":true,"platform":"{platform}","printers":{arr},"suggested":{suggested_json},"defaultName":{default_json}}}"#
    )
}

fn send_to_cups(name: &str, data: &[u8]) -> std::io::Result<()> {
    let lp = if Path::new("/usr/bin/lp").exists() {
        "/usr/bin/lp"
    } else if Path::new("/bin/lp").exists() {
        "/bin/lp"
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "CUPS lp not found (expected /usr/bin/lp)",
        ));
    };

    let file = temp_job_file();
    fs::write(&file, data)?;

    let output = Command::new(lp)
        .args([
            "-d",
            name,
            "-o",
            "raw",
            "-o",
            "document-format=application/vnd.cups-raw",
            &file.to_string_lossy(),
        ])
        .output();

    let _ = fs::remove_file(&file);

    match output {
        Ok(out) if out.status.success() => {
            log::info!("sent {} bytes to CUPS queue {name}", data.len());
            Ok(())
        }
        Ok(out) => Err(std::io::Error::new(
            std::io::ErrorKind::Other,
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        )),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_high_is_bit_0() {
        assert!(!pin_high(0x00));
        assert!(pin_high(0x01));
        assert!(pin_high(0x11));
    }

    #[test]
    fn printer_host_rejects_blanks_and_spaces() {
        assert!(valid_printer_host("192.168.1.20"));
        assert!(valid_printer_host("printer.local"));
        assert!(!valid_printer_host(""));
        assert!(!valid_printer_host("192.168.1.20/raw"));
        assert!(!valid_printer_host("bad host"));
    }

    #[test]
    fn drawer_kick_is_one_usb_packet() {
        let job = drawer_kick_job();
        assert_eq!(job.len(), 64);
        assert_eq!(&job[..2], &[0x1b, 0x40]);
    }

    #[test]
    fn queue_names_by_platform_rules() {
        assert!(is_valid_cups_name("XP-80C"));
        assert!(!is_valid_cups_name("Xprinter (USB002)"));
        assert!(is_valid_windows_queue_name("Xprinter (USB002)"));
        assert!(!is_valid_windows_queue_name("a\"b"));
        assert!(!is_valid_windows_queue_name("a\\b"));
        assert!(!is_valid_windows_queue_name(""));
        assert!(!is_valid_windows_queue_name(&"x".repeat(121)));
    }

    #[test]
    fn json_escape_quotes_and_controls() {
        assert_eq!(json_escape(r#"a"b\c"#), r#"a\"b\\c"#);
        assert_eq!(json_escape("a\u{1}"), "a\\u0001");
    }

    #[test]
    fn cups_list_prefers_thermal_over_default_and_skips_pdf() {
        let devices = "device for Office_Laser: ipp://10.0.0.5/ipp\n\
                       device for PDF: cups-pdf:/\n\
                       device for XP-80C: usb://Xprinter/XP-80C\n";
        let default = "system default destination: Office_Laser\n";
        let json = cups_printers_json("darwin", devices, default);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["suggested"], "XP-80C");
        assert_eq!(v["defaultName"], "Office_Laser");
        assert_eq!(v["printers"][0]["name"], "XP-80C");
        assert_eq!(v["printers"][0]["likelyThermal"], true);
        assert_eq!(v["printers"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn cups_list_empty() {
        let v: serde_json::Value =
            serde_json::from_str(&cups_printers_json("linux", "", "")).unwrap();
        assert_eq!(v["printers"].as_array().unwrap().len(), 0);
        assert!(v["suggested"].is_null());
    }

    #[test]
    fn save_config_never_overrides_and_load_reads_alias() {
        let dir = std::env::temp_dir().join(format!("kpb-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        save_cups_config(&dir, "XP-80C").unwrap();
        save_cups_config(&dir, "Other").unwrap();
        let cfg = load_config(&dir);
        assert_eq!(cfg.mode, "cups");
        assert_eq!(cfg.cups_name, "XP-80C");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_config_means_file_mode() {
        let dir = std::env::temp_dir().join(format!("kpb-none-{}", std::process::id()));
        let cfg = load_config(&dir);
        assert_eq!(cfg.mode, "file");
        assert!(cfg.path.ends_with("receipts.log"));
    }
}
