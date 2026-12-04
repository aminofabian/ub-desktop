//! Sites a person allowed on this PC, and sites waiting to be allowed (ADR 0075).
//!
//! Approved sites live in `conf/approved-origins.json` (`[{origin, approvedAt}]`,
//! `approvedAt` in Unix milliseconds). Waiting sites are kept in memory only: a
//! site the person dismissed comes back after the bridge restarts. Only the host
//! app (its window, or a token-only route) changes the lists — never a request
//! from a web page.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::policy::approvable_origin;

/// Bounds so a page cannot grow the lists without limit.
const MAX_APPROVED: usize = 50;
const MAX_PENDING: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedSite {
    pub origin: String,
    pub approved_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingSite {
    pub origin: String,
    /// Unix milliseconds of the first refused request.
    pub first_seen: u64,
    /// Unix milliseconds of the latest refused request.
    pub last_seen: u64,
    pub requests: u64,
}

/// Snapshot for the host app's screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteLists {
    pub approved: Vec<ApprovedSite>,
    pub pending: Vec<PendingSite>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalError {
    /// Not an https site that can be approved (kiosk.ke and loopback never need it).
    InvalidOrigin,
    TooMany,
    Io(String),
}

impl std::fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOrigin => write!(f, "only an https site address can be allowed"),
            Self::TooMany => write!(f, "too many allowed sites; remove one first"),
            Self::Io(e) => write!(f, "could not save allowed sites: {e}"),
        }
    }
}

struct State {
    approved: Vec<ApprovedSite>,
    pending: BTreeMap<String, PendingSite>,
    dismissed: Vec<String>,
}

pub struct Approvals {
    path: PathBuf,
    state: Mutex<State>,
}

impl Approvals {
    /// Load `conf/approved-origins.json` under `app_data`. A missing or broken
    /// file means no approved sites (logged), never a crash.
    pub fn load(app_data: &Path) -> Self {
        let path = app_data.join("conf").join("approved-origins.json");
        let approved = match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Vec<ApprovedSite>>(&text) {
                Ok(list) => list
                    .into_iter()
                    .filter_map(|s| {
                        approvable_origin(&s.origin).map(|origin| ApprovedSite {
                            origin,
                            approved_at: s.approved_at,
                        })
                    })
                    .take(MAX_APPROVED)
                    .collect(),
                Err(e) => {
                    log::warn!("ignoring unreadable {}: {e}", path.display());
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        Self {
            path,
            state: Mutex::new(State {
                approved,
                pending: BTreeMap::new(),
                dismissed: Vec::new(),
            }),
        }
    }

    pub fn is_approved(&self, origin: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .approved
            .iter()
            .any(|s| s.origin == origin)
    }

    /// Record a refused request from a site that could be approved. Others
    /// (`null`, http, garbage) are not listed: they can never be allowed.
    pub fn note_refused(&self, origin: &str) {
        let Some(origin) = approvable_origin(origin) else {
            return;
        };
        let now = now_ms();
        let mut st = self.state.lock().unwrap();
        if st.dismissed.contains(&origin) || st.approved.iter().any(|s| s.origin == origin) {
            return;
        }
        if let Some(p) = st.pending.get_mut(&origin) {
            p.last_seen = now;
            p.requests = p.requests.saturating_add(1);
            return;
        }
        if st.pending.len() >= MAX_PENDING {
            // Drop the stalest so a flood of sites cannot hide the real one.
            if let Some(oldest) = st
                .pending
                .values()
                .min_by_key(|p| p.last_seen)
                .map(|p| p.origin.clone())
            {
                st.pending.remove(&oldest);
            }
        }
        st.pending.insert(
            origin.clone(),
            PendingSite {
                origin,
                first_seen: now,
                last_seen: now,
                requests: 1,
            },
        );
    }

    pub fn lists(&self) -> SiteLists {
        let st = self.state.lock().unwrap();
        let mut pending: Vec<PendingSite> = st.pending.values().cloned().collect();
        pending.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        SiteLists {
            approved: st.approved.clone(),
            pending,
        }
    }

    /// Allow a site on this PC and save the list. Idempotent.
    pub fn approve(&self, origin: &str) -> Result<String, ApprovalError> {
        let origin = approvable_origin(origin).ok_or(ApprovalError::InvalidOrigin)?;
        let mut st = self.state.lock().unwrap();
        st.pending.remove(&origin);
        st.dismissed.retain(|o| o != &origin);
        if st.approved.iter().any(|s| s.origin == origin) {
            return Ok(origin);
        }
        if st.approved.len() >= MAX_APPROVED {
            return Err(ApprovalError::TooMany);
        }
        let mut next = st.approved.clone();
        next.push(ApprovedSite {
            origin: origin.clone(),
            approved_at: now_ms(),
        });
        self.save(&next)?;
        st.approved = next;
        log::info!("print bridge: allowed {origin}");
        Ok(origin)
    }

    /// Withdraw an approval and save. Removing an unknown site is not an error.
    pub fn remove(&self, origin: &str) -> Result<(), ApprovalError> {
        let Some(origin) = approvable_origin(origin) else {
            return Ok(());
        };
        let mut st = self.state.lock().unwrap();
        if !st.approved.iter().any(|s| s.origin == origin) {
            return Ok(());
        }
        let next: Vec<ApprovedSite> = st
            .approved
            .iter()
            .filter(|s| s.origin != origin)
            .cloned()
            .collect();
        self.save(&next)?;
        st.approved = next;
        log::info!("print bridge: removed {origin}");
        Ok(())
    }

    /// "Don't allow": stop listing the site until the bridge restarts.
    pub fn dismiss(&self, origin: &str) {
        let Some(origin) = approvable_origin(origin) else {
            return;
        };
        let mut st = self.state.lock().unwrap();
        st.pending.remove(&origin);
        if !st.dismissed.contains(&origin) {
            st.dismissed.push(origin);
        }
    }

    /// Write via a temp file and rename, so a crash never leaves half a list.
    fn save(&self, list: &[ApprovedSite]) -> Result<(), ApprovalError> {
        let io = |e: std::io::Error| ApprovalError::Io(e.to_string());
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(list).map_err(|e| ApprovalError::Io(e.to_string()))?;
        fs::write(&tmp, json).map_err(io)?;
        fs::rename(&tmp, &self.path).map_err(io)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kpb-appr-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn approve_persists_and_reloads() {
        let d = dir("persist");
        let a = Approvals::load(&d);
        assert_eq!(a.approve("https://Duka.example.co.ke").unwrap(), "https://duka.example.co.ke");
        assert!(a.approve("https://duka.example.co.ke").is_ok()); // idempotent
        let b = Approvals::load(&d);
        assert!(b.is_approved("https://duka.example.co.ke"));
        assert_eq!(b.lists().approved.len(), 1);
        b.remove("https://duka.example.co.ke").unwrap();
        assert!(!Approvals::load(&d).is_approved("https://duka.example.co.ke"));
    }

    #[test]
    fn refuses_sites_that_cannot_be_approved() {
        let a = Approvals::load(&dir("invalid"));
        for bad in ["http://duka.example.co.ke", "https://x.kiosk.ke", "null", "http://localhost:3000"] {
            assert_eq!(a.approve(bad), Err(ApprovalError::InvalidOrigin), "{bad}");
        }
    }

    #[test]
    fn refused_sites_are_listed_until_approved_or_dismissed() {
        let a = Approvals::load(&dir("pending"));
        a.note_refused("https://duka.example.co.ke");
        a.note_refused("https://duka.example.co.ke");
        a.note_refused("null");
        a.note_refused("http://plain.example");
        let l = a.lists();
        assert_eq!(l.pending.len(), 1);
        assert_eq!(l.pending[0].requests, 2);

        a.dismiss("https://duka.example.co.ke");
        a.note_refused("https://duka.example.co.ke");
        assert!(a.lists().pending.is_empty());

        a.approve("https://duka.example.co.ke").unwrap();
        assert!(a.lists().pending.is_empty());
        assert_eq!(a.lists().approved.len(), 1);
    }

    #[test]
    fn pending_list_is_bounded() {
        let a = Approvals::load(&dir("bounded"));
        for i in 0..(MAX_PENDING + 5) {
            a.note_refused(&format!("https://site{i}.example"));
        }
        assert_eq!(a.lists().pending.len(), MAX_PENDING);
    }

    #[test]
    fn broken_file_means_no_approvals() {
        let d = dir("broken");
        fs::create_dir_all(d.join("conf")).unwrap();
        fs::write(d.join("conf").join("approved-origins.json"), "{not json").unwrap();
        assert!(Approvals::load(&d).lists().approved.is_empty());
        // Entries that are not approvable are dropped on load.
        fs::write(
            d.join("conf").join("approved-origins.json"),
            r#"[{"origin":"http://x.example","approvedAt":1},{"origin":"https://ok.example","approvedAt":2}]"#,
        )
        .unwrap();
        let l = Approvals::load(&d).lists();
        assert_eq!(l.approved.len(), 1);
        assert_eq!(l.approved[0].origin, "https://ok.example");
    }
}
