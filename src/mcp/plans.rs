//! In-memory `PlanStore` implementing one-time, TTL-bounded plan tokens (`plan_id`)
//! for two-phase MCP commits (design doc §5.3 & §8 #6).
//!
//! - Default TTL: 15 minutes (`DEFAULT_PLAN_TTL`).
//! - Default capacity: 32 entries with LRU eviction (`DEFAULT_PLAN_CAPACITY`).
//! - Consuming a plan via [`PlanStore::take`] removes it atomically so a `plan_id`
//!   can never be executed twice.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::metadata::edit::{BatchEditPlan, RenamePlan};
use crate::metadata::journal::UndoPlan;
use crate::metadata::model::{FileDiff, FileRevision};
use crate::pipeline::convert::ConvertJob;

/// Default plan lifetime (15 minutes, design doc §5.3).
pub const DEFAULT_PLAN_TTL: Duration = Duration::from_secs(15 * 60);
/// Default maximum concurrent live plans held in memory (32, design doc §5.3).
pub const DEFAULT_PLAN_CAPACITY: usize = 32;

const MAX_REMEMBERED_RETIRED_IDS: usize = 128;

static PLAN_SEQ: AtomicU64 = AtomicU64::new(1);

/// One planned audio conversion job bound to a `plan_id`.
#[derive(Debug, Clone)]
pub struct PlannedConvertItem {
    pub job: ConvertJob,
    pub expected_input_revision: FileRevision,
    pub metadata_diff: FileDiff,
    pub warnings: Vec<String>,
}

/// Complete batch conversion plan stored in [`PlanStore`].
#[derive(Debug, Clone)]
pub struct ConvertBatchPlan {
    pub jobs: Vec<PlannedConvertItem>,
    pub warnings: Vec<String>,
}

/// Actionable operation bound to a `plan_id` token.
#[derive(Debug, Clone)]
pub enum StoredPlan {
    Edit {
        summary: String,
        plan: BatchEditPlan,
    },
    Rename {
        plan: RenamePlan,
    },
    Convert {
        plan: ConvertBatchPlan,
    },
    Undo {
        batch_id: String,
        plan: UndoPlan,
    },
}

impl StoredPlan {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Edit { .. } => "edit",
            Self::Rename { .. } => "rename",
            Self::Convert { .. } => "convert",
            Self::Undo { .. } => "undo",
        }
    }
}

/// Metadata returned when a plan is registered in [`PlanStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanTicket {
    pub plan_id: String,
    pub expires_at: String,
    pub expires_at_unix_ms: u64,
}

/// Reason why a `plan_id` could not be consumed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanLookupError {
    NotFound,
    Consumed,
    Expired,
}

#[derive(Debug)]
struct PlanEntry {
    plan_id: String,
    expires_at: Instant,
    plan: StoredPlan,
}

#[derive(Debug)]
struct PlanStoreInner {
    entries: VecDeque<PlanEntry>,
    expired_ids: VecDeque<String>,
    consumed_ids: VecDeque<String>,
}

/// Thread-safe, one-time, TTL-bounded plan registry for the MCP server.
#[derive(Debug)]
pub struct PlanStore {
    ttl: Duration,
    capacity: usize,
    inner: Mutex<PlanStoreInner>,
}

impl Default for PlanStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanStore {
    #[must_use]
    pub fn new() -> Self {
        Self::with_config(DEFAULT_PLAN_TTL, DEFAULT_PLAN_CAPACITY)
    }

    #[must_use]
    pub fn with_config(ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            capacity: capacity.max(1),
            inner: Mutex::new(PlanStoreInner {
                entries: VecDeque::new(),
                expired_ids: VecDeque::new(),
                consumed_ids: VecDeque::new(),
            }),
        }
    }

    /// Registers `plan` and returns a fresh one-time [`PlanTicket`].
    pub fn insert(&self, plan: StoredPlan) -> PlanTicket {
        let now_instant = Instant::now();
        let now_system = SystemTime::now();
        let expires_instant = now_instant + self.ttl;
        let expires_system = now_system + self.ttl;
        let expires_at_unix_ms = system_time_to_unix_ms(expires_system);
        let expires_at = format_rfc3339_utc(expires_system);
        let plan_id = generate_plan_id(system_time_to_unix_ms(now_system));

        let mut inner = self.inner.lock().expect("plan store mutex poisoned");
        sweep_expired(&mut inner, now_instant);

        while inner.entries.len() >= self.capacity {
            if let Some(evicted) = inner.entries.pop_front() {
                push_bounded(&mut inner.expired_ids, evicted.plan_id);
            }
        }

        inner.entries.push_back(PlanEntry {
            plan_id: plan_id.clone(),
            expires_at: expires_instant,
            plan,
        });

        PlanTicket {
            plan_id,
            expires_at,
            expires_at_unix_ms,
        }
    }

    /// Atomically removes and returns the plan identified by `plan_id`.
    /// Enforces TTL expiration and single-use consumption.
    pub fn take(&self, plan_id: &str) -> Result<StoredPlan, PlanLookupError> {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("plan store mutex poisoned");
        sweep_expired(&mut inner, now);

        if let Some(pos) = inner.entries.iter().position(|e| e.plan_id == plan_id) {
            let entry = inner.entries.remove(pos).expect("index verified");
            if now >= entry.expires_at {
                push_bounded(&mut inner.expired_ids, entry.plan_id);
                return Err(PlanLookupError::Expired);
            }
            push_bounded(&mut inner.consumed_ids, entry.plan_id);
            return Ok(entry.plan);
        }

        if inner.expired_ids.iter().any(|id| id == plan_id) {
            return Err(PlanLookupError::Expired);
        }
        if inner.consumed_ids.iter().any(|id| id == plan_id) {
            return Err(PlanLookupError::Consumed);
        }
        Err(PlanLookupError::NotFound)
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        let now = Instant::now();
        let mut inner = self.inner.lock().expect("plan store mutex poisoned");
        sweep_expired(&mut inner, now);
        inner.entries.len()
    }
}

fn sweep_expired(inner: &mut PlanStoreInner, now: Instant) {
    let mut i = 0_usize;
    while i < inner.entries.len() {
        if now >= inner.entries[i].expires_at {
            let removed = inner.entries.remove(i).expect("index in bounds");
            push_bounded(&mut inner.expired_ids, removed.plan_id);
        } else {
            i += 1;
        }
    }
}

fn push_bounded(queue: &mut VecDeque<String>, value: String) {
    if queue.len() >= MAX_REMEMBERED_RETIRED_IDS {
        let _ = queue.pop_front();
    }
    queue.push_back(value);
}

fn generate_plan_id(now_ms: u64) -> String {
    let seq = PLAN_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    format!("pln_{now_ms:012x}_{pid:04x}_{seq:04x}")
}

fn system_time_to_unix_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Formats a [`SystemTime`] as an RFC 3339 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`)
/// using Howard Hinnant's civil-from-days algorithm (zero external dependencies).
#[must_use]
pub fn format_rfc3339_utc(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_rfc3339(secs)
}

#[must_use]
pub fn format_unix_ms_rfc3339(unix_ms: u64) -> String {
    format_unix_secs_rfc3339(unix_ms / 1000)
}

fn format_unix_secs_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::edit::BatchEditOptions;

    fn dummy_edit_plan() -> StoredPlan {
        StoredPlan::Edit {
            summary: "test".into(),
            plan: BatchEditPlan {
                items: Vec::new(),
                affected_count: 0,
                unchanged_count: 0,
                rename_count: 0,
                c2pa_removal_count: 0,
                warnings: Vec::new(),
                options: BatchEditOptions::default(),
            },
        }
    }

    #[test]
    fn enforces_one_time_consumption_and_reports_unknown_ids() {
        let store = PlanStore::new();
        let ticket = store.insert(dummy_edit_plan());
        assert!(ticket.plan_id.starts_with("pln_"));
        assert!(ticket.expires_at.ends_with('Z'));
        assert_eq!(store.active_count(), 1);

        assert!(store.take(&ticket.plan_id).is_ok());
        assert_eq!(store.active_count(), 0);
        assert_eq!(
            store.take(&ticket.plan_id).unwrap_err(),
            PlanLookupError::Consumed
        );
        assert_eq!(
            store.take("pln_nonexistent").unwrap_err(),
            PlanLookupError::NotFound
        );
    }

    #[test]
    fn evicts_oldest_plan_at_capacity_and_expires_after_ttl() {
        let store = PlanStore::with_config(Duration::from_secs(60), 2);
        let t1 = store.insert(dummy_edit_plan());
        let t2 = store.insert(dummy_edit_plan());
        let t3 = store.insert(dummy_edit_plan());
        assert_eq!(store.active_count(), 2);
        assert_eq!(
            store.take(&t1.plan_id).unwrap_err(),
            PlanLookupError::Expired
        );
        assert!(store.take(&t2.plan_id).is_ok());
        assert!(store.take(&t3.plan_id).is_ok());

        let short_store = PlanStore::with_config(Duration::from_millis(15), 4);
        let expiring = short_store.insert(dummy_edit_plan());
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(
            short_store.take(&expiring.plan_id).unwrap_err(),
            PlanLookupError::Expired
        );
    }

    #[test]
    fn formats_known_utc_timestamps_accurately() {
        assert_eq!(format_unix_secs_rfc3339(0), "1970-01-01T00:00:00Z");
        // 2026-11-29T05:15:44Z = 1795929344? Let's verify 2024-02-29T12:34:56Z (leap day):
        // 2024-02-29 00:00:00 UTC is 1709164800.
        assert_eq!(
            format_unix_secs_rfc3339(1_709_164_800 + 12 * 3600 + 34 * 60 + 56),
            "2024-02-29T12:34:56Z"
        );
    }
}
