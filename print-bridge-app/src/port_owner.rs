//! Who holds port 19500 when this app cannot bind it.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// The program answering on the bridge port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortOwner {
    /// Kiosk POS desktop: it has the same bridge built in, so printing works.
    KioskDesktop,
    /// The PowerShell / Node helper from the old download.
    OldHelper,
    /// Another copy of this app (another Windows user signed in, say).
    PrintBridge,
    /// Something else, or nothing that answers HTTP.
    Unknown,
}

impl PortOwner {
    pub fn code(self) -> &'static str {
        match self {
            Self::KioskDesktop => "kiosk-desktop",
            Self::OldHelper => "old-helper",
            Self::PrintBridge => "kiosk-print-bridge",
            Self::Unknown => "unknown",
        }
    }
}

/// Ask whoever is on `127.0.0.1:port` for `/health` and classify the answer.
pub fn probe(port: u16) -> PortOwner {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) else {
        return PortOwner::Unknown;
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(800)));
    if s
        .write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .is_err()
    {
        return PortOwner::Unknown;
    }
    let mut buf = Vec::new();
    let _ = s.take(16 * 1024).read_to_end(&mut buf);
    classify(&String::from_utf8_lossy(&buf))
}

fn classify(response: &str) -> PortOwner {
    let body = response.split("\r\n\r\n").nth(1).unwrap_or("");
    let json: serde_json::Value = serde_json::from_str(body.trim()).unwrap_or_default();
    match json.get("app").and_then(|a| a.as_str()) {
        Some("kiosk-desktop") => return PortOwner::KioskDesktop,
        Some("kiosk-print-bridge") => return PortOwner::PrintBridge,
        _ => {}
    }
    if json.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return PortOwner::Unknown;
    }
    // Old helpers: PowerShell (`noNode`, `powershell`), Windows 7 (`win7`), Node.
    // Kiosk desktop builds older than the `app` field report `cups`/`lpstat`.
    if json.get("noNode").is_some() || json.get("win7").is_some() || json.get("selfUpdate").is_some() {
        PortOwner::OldHelper
    } else if json.get("lpstat").is_some() {
        PortOwner::KioskDesktop
    } else {
        PortOwner::OldHelper
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{body}")
    }

    #[test]
    fn tells_the_helpers_apart() {
        assert_eq!(classify(&http(r#"{"ok":true,"app":"kiosk-desktop"}"#)), PortOwner::KioskDesktop);
        assert_eq!(classify(&http(r#"{"ok":true,"app":"kiosk-print-bridge"}"#)), PortOwner::PrintBridge);
        assert_eq!(
            classify(&http(r#"{"ok":true,"platform":"win32","powershell":true,"noNode":true}"#)),
            PortOwner::OldHelper
        );
        assert_eq!(
            classify(&http(r#"{"ok":true,"cups":false,"lpstat":false,"platform":"win32","port":19500}"#)),
            PortOwner::KioskDesktop
        );
        // The self-updating macOS/Linux Node helper, as it answers today.
        assert_eq!(
            classify(&http(r#"{"ok":true,"platform":"darwin","cups":true,"lpstat":true,"spooler":false,"powershell":false,"networkRaw":true,"printEngine":"cups-or-network","drawerSwitch":"queue","selfUpdate":true,"build":"dcdc4494427f","port":19500}"#)),
            PortOwner::OldHelper
        );
        assert_eq!(classify("garbage"), PortOwner::Unknown);
        assert_eq!(classify(&http("<html>")), PortOwner::Unknown);
    }

    #[test]
    fn nothing_listening_is_unknown() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        assert_eq!(probe(port), PortOwner::Unknown);
    }
}
