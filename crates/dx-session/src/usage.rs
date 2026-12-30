//! Durable historical usage ledger.
//!
//! The ledger is a rebuildable projection of session journals. Each model
//! request has a local request id; repeated records for the same request and
//! generation merge, while distinct request ids remain distinct billable
//! attempts. Costs use exact scaled integer arithmetic and missing values stay
//! unknown.

#[cfg(test)]
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use dx_core::journal::UsageRecord;
use dx_core::metrics::{ChargeSource, ChargesBySource, RequestKey, effective_charge_source};
use dx_core::usage::Usage;
use serde::{Deserialize, Serialize};

use crate::private_state;
use crate::session::SessionId;
use crate::state::{StatePaths, ensure_private_dir, ensure_private_file, open_private_append};

pub use dx_core::usage::Decimal;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LedgerEntry {
    #[serde(default = "ledger_version")]
    pub v: u64,
    pub session_id: String,
    pub request_id: String,
    #[serde(default)]
    pub generation_id: Option<String>,
    pub model: String,
    #[serde(default = "root_agent")]
    pub agent: String,
    #[serde(default = "turn_kind")]
    pub kind: String,
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default)]
    pub cost_usd: Option<String>,
    /// Provenance of the recorded cost; absent on old ledger lines, which are
    /// read as legacy/unknown rather than reported cash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_source: Option<ChargeSource>,
    #[serde(default)]
    pub recorded_at: u64,
}

impl LedgerEntry {
    /// The effective provenance of this entry's cost.
    pub fn effective_charge_source(&self) -> ChargeSource {
        effective_charge_source(self.cost_usd.as_deref(), self.charge_source)
    }

    /// The stable key correlating this entry with request measurements.
    pub fn request_key(&self) -> RequestKey {
        RequestKey::new(&self.session_id, &self.request_id)
    }
}

/// The same identity without cache fields, for matching an older ledger line
/// that predates cache persistence against its journal projection.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct LegacyRecordIdentity<'a> {
    v: u64,
    session_id: &'a str,
    request_id: &'a str,
    generation_id: Option<&'a str>,
    model: &'a str,
    agent: &'a str,
    kind: &'a str,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<&'a str>,
    charge_source: Option<ChargeSource>,
}

/// The fields that identify one journal record, borrowed from a ledger line.
///
/// A rebuild's journal scan and an append that waited on the writer lock both
/// project one journal record, and their lines differ only in `recorded_at`.
/// Two lines sharing this identity describe one record. `session_id` and
/// `request_id` stay in the key because they are what [`summarize`] merges on:
/// lines that differ there are separate billable attempts and both survive.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) struct RecordIdentity<'a> {
    v: u64,
    session_id: &'a str,
    request_id: &'a str,
    generation_id: Option<&'a str>,
    model: &'a str,
    agent: &'a str,
    kind: &'a str,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    cost_usd: Option<&'a str>,
    charge_source: Option<ChargeSource>,
}

impl<'a> From<&'a LedgerEntry> for RecordIdentity<'a> {
    fn from(entry: &'a LedgerEntry) -> Self {
        Self {
            v: entry.v,
            session_id: &entry.session_id,
            request_id: &entry.request_id,
            generation_id: entry.generation_id.as_deref(),
            model: &entry.model,
            agent: &entry.agent,
            kind: &entry.kind,
            input_tokens: entry.input_tokens,
            output_tokens: entry.output_tokens,
            cache_read_tokens: entry.cache_read_tokens,
            cache_write_tokens: entry.cache_write_tokens,
            cost_usd: entry.cost_usd.as_deref(),
            charge_source: entry.charge_source,
        }
    }
}

impl<'a> RecordIdentity<'a> {
    pub(crate) fn without_cache(&self) -> LegacyRecordIdentity<'a> {
        LegacyRecordIdentity {
            v: self.v,
            session_id: self.session_id,
            request_id: self.request_id,
            generation_id: self.generation_id,
            model: self.model,
            agent: self.agent,
            kind: self.kind,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cost_usd: self.cost_usd,
            charge_source: self.charge_source,
        }
    }
}

fn ledger_version() -> u64 {
    1
}

fn root_agent() -> String {
    "root".to_owned()
}

fn turn_kind() -> String {
    "turn".to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageTotals {
    pub requests: u64,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cost_usd: Decimal,
    pub unknown_input: u64,
    pub unknown_output: u64,
    pub unknown_cache_read: u64,
    pub unknown_cache_write: u64,
    pub unknown_cost: u64,
    pub merged_records: u64,
    pub duplicate_generations: u64,
    /// Exact costs by provenance, keeping legacy costs out of reported cash.
    pub charges: ChargesBySource,
}

impl Default for UsageTotals {
    fn default() -> Self {
        Self {
            requests: 0,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: Decimal::zero(),
            unknown_input: 0,
            unknown_output: 0,
            unknown_cache_read: 0,
            unknown_cache_write: 0,
            unknown_cost: 0,
            merged_records: 0,
            duplicate_generations: 0,
            charges: ChargesBySource::default(),
        }
    }
}

impl UsageTotals {
    #[cfg(test)]
    pub fn input_label(&self) -> String {
        match self.input_tokens {
            Some(value) if self.unknown_input == 0 => value.to_string(),
            Some(value) => format!("{value}+"),
            None => "unknown".to_owned(),
        }
    }

    #[cfg(test)]
    pub fn output_label(&self) -> String {
        match self.output_tokens {
            Some(value) if self.unknown_output == 0 => value.to_string(),
            Some(value) => format!("{value}+"),
            None => "unknown".to_owned(),
        }
    }

    #[cfg(test)]
    pub fn cache_read_label(&self) -> String {
        match self.cache_read_tokens {
            Some(value) if self.unknown_cache_read == 0 => value.to_string(),
            Some(value) => format!("{value}+"),
            None => "unknown".to_owned(),
        }
    }

    #[cfg(test)]
    pub fn cache_write_label(&self) -> String {
        match self.cache_write_tokens {
            Some(value) if self.unknown_cache_write == 0 => value.to_string(),
            Some(value) => format!("{value}+"),
            None => "unknown".to_owned(),
        }
    }

    #[cfg(test)]
    pub fn cost_label(&self) -> String {
        if self.unknown_cost > 0 {
            if self.cost_usd.is_zero() && self.requests > 0 && self.unknown_cost == self.requests {
                "unknown".to_owned()
            } else {
                format!("{} (partial)", self.cost_usd.render())
            }
        } else {
            self.cost_usd.render()
        }
    }
}

#[cfg(test)]
#[derive(Debug, Default, Clone)]
pub struct UsageSummary {
    pub totals: UsageTotals,
    pub by_model: BTreeMap<String, UsageTotals>,
    pub by_agent: BTreeMap<String, UsageTotals>,
    pub by_session: BTreeMap<String, UsageTotals>,
}

#[derive(Debug)]
pub struct UsageLedger {
    path: PathBuf,
    lock: PathBuf,
    /// Entries appended since the last barrier.
    unsynced: std::sync::atomic::AtomicBool,
}

impl UsageLedger {
    /// Point the ledger at the state directory.
    ///
    /// Nothing is created here: like the session journal and the diagnostic log,
    /// the usage directory appears with the first record it holds, so launching
    /// and quitting leaves no empty directory behind. Both writers create it
    /// under the lock they already take.
    pub fn open(paths: &StatePaths) -> Self {
        Self {
            path: paths.usage_ledger(),
            lock: paths.usage_lock(),
            unsynced: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) async fn append(
        &self,
        session: &SessionId,
        usage: &UsageRecord,
    ) -> Result<(), std::io::Error> {
        let entry = entry_from_record(session, usage);
        let lock_path = self.lock.clone();
        let path = self.path.clone();

        tokio::task::spawn_blocking(move || append_entry(&lock_path, &path, &entry))
            .await
            .map_err(std::io::Error::other)??;

        self.unsynced
            .store(true, std::sync::atomic::Ordering::Release);

        Ok(())
    }

    /// Put every entry appended since the last barrier on the disk.
    ///
    /// The ledger is a projection of the journals, so it rides their step
    /// barrier instead of paying a disk barrier per record. The barrier is
    /// skipped when nothing new was appended.
    pub async fn sync(&self) -> Result<(), std::io::Error> {
        if !self
            .unsynced
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Ok(());
        }

        let lock_path = self.lock.clone();
        let path = self.path.clone();
        let result = tokio::task::spawn_blocking(move || sync_entries(&lock_path, &path))
            .await
            .map_err(std::io::Error::other)?;

        if result.is_err() {
            self.unsynced
                .store(true, std::sync::atomic::Ordering::Release);
        }

        result
    }

    #[cfg(test)]
    pub fn entries(&self) -> Result<Vec<LedgerEntry>, String> {
        read_entries(&self.path)
    }

    /// Rebuild the projection from the session journals, and return it.
    ///
    /// The scan runs while the exclusive writer lock is held, so a session
    /// appending usage at the same moment either reaches the ledger before the
    /// scan — and the replacement contains its record — or waits for the
    /// replacement and appends afterwards. Nothing lands between the snapshot
    /// and the swap to be overwritten. The lock covers the whole journal scan,
    /// so an append that arrives meanwhile waits for it: do not move the scan
    /// outside the lock.
    pub(crate) fn rebuild(&self, paths: &StatePaths) -> Result<Vec<LedgerEntry>, RebuildError> {
        let lock_path = self.lock.clone();
        let path = self.path.clone();
        let paths = paths.clone();
        let entries = std::thread::spawn(move || rebuild_ledger(&lock_path, &path, &paths))
            .join()
            // A panicked rebuild replaced nothing, so the whole rebuild failed.
            .map_err(|_| {
                RebuildError::Scan("the usage ledger rebuild task panicked".to_owned())
            })??;

        // A replacement can share a length and timestamp with the old ledger;
        // the in-process snapshot cache is invalidated explicitly as well.
        crate::metrics::invalidate_snapshots();

        Ok(entries)
    }
}

fn append_entry(lock_path: &Path, path: &Path, entry: &LedgerEntry) -> std::io::Result<()> {
    let _lock = private_state::lock_exclusive(lock_path)
        .map_err(|error| std::io::Error::other(format!("usage ledger lock: {error}")))?;
    let mut file = open_private_append(path)?;
    let line = serde_json::to_vec(entry)
        .map_err(|error| std::io::Error::other(format!("usage entry: {error}")))?;

    file.write_all(&line)?;
    file.write_all(b"\n")?;
    ensure_private_file(path)?;

    Ok(())
}

/// Flush the ledger under the same lock a rebuild takes.
///
/// The path is read under the lock, so a rebuild that replaced the file between
/// the append and this barrier is the one that gets flushed, never an orphaned
/// inode.
fn sync_entries(lock_path: &Path, path: &Path) -> std::io::Result<()> {
    let _lock = private_state::lock_exclusive(lock_path)
        .map_err(|error| std::io::Error::other(format!("usage ledger lock: {error}")))?;
    let file = match std::fs::OpenOptions::new().append(true).open(path) {
        Ok(file) => file,
        // A ledger replaced or removed after its append has nothing of ours.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };

    file.sync_data()
}

/// Why a rebuild stopped: the journal scan, or the replacement that follows it.
///
/// The two variants are what the CLI reports as separate failures.
#[derive(Debug, PartialEq, Eq)]
pub enum RebuildError {
    Scan(String),
    Write(String),
}

impl std::fmt::Display for RebuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Scan(error) => write!(f, "cannot rebuild usage: {error}"),
            Self::Write(error) => write!(f, "cannot write the rebuilt usage ledger: {error}"),
        }
    }
}

/// Scan the journals and replace the ledger without releasing the writer lock.
fn rebuild_ledger(
    lock_path: &Path,
    path: &Path,
    paths: &StatePaths,
) -> Result<Vec<LedgerEntry>, RebuildError> {
    // The rebuild names the directory it could not create; the lock creates it
    // too, for the append path that does not scan journals.
    ensure_private_dir(lock_path.parent().unwrap_or_else(|| Path::new("."))).map_err(|error| {
        RebuildError::Write(format!("cannot create the usage directory: {error}"))
    })?;

    let _lock = private_state::lock_exclusive(lock_path)
        .map_err(|error| RebuildError::Write(format!("usage ledger lock: {error}")))?;
    let entries = rebuild_entries(paths).map_err(RebuildError::Scan)?;

    replace_entries(path, &entries).map_err(RebuildError::Write)?;

    Ok(entries)
}

/// Write the projection atomically. The caller holds the writer lock.
fn replace_entries(path: &Path, entries: &[LedgerEntry]) -> Result<(), String> {
    let mut payload = Vec::new();

    for entry in entries {
        let line = serde_json::to_vec(entry)
            .map_err(|error| format!("cannot serialize a usage entry: {error}"))?;

        payload.extend_from_slice(&line);
        payload.push(b'\n');
    }

    private_state::publish(path, &payload)
        .map_err(|error| format!("cannot replace the usage ledger: {error}"))
}

#[cfg(test)]
fn read_entries(path: &Path) -> Result<Vec<LedgerEntry>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut entries = Vec::new();

    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }

        let entry = serde_json::from_str::<LedgerEntry>(line).map_err(|error| {
            format!(
                "usage ledger {} is malformed at line {}: {error}",
                path.display(),
                index + 1
            )
        })?;

        entries.push(entry);
    }

    Ok(keep_first_of_each_record(entries))
}

/// Drop the second and later ledger lines of one journal record.
///
/// A rebuild scans a journal record whose ledger append is still waiting on the
/// writer lock, and the waiting append then writes it again. Both lines are one
/// record: keep the first and merge nothing new. The identities borrow the
/// entries, so the pass records the line numbers it keeps instead of copying
/// every entry into a second, provisional list.
#[cfg(test)]
fn keep_first_of_each_record(entries: Vec<LedgerEntry>) -> Vec<LedgerEntry> {
    let mut seen = HashSet::new();
    let mut kept_indices = Vec::with_capacity(entries.len());

    for (index, entry) in entries.iter().enumerate() {
        if seen.insert(RecordIdentity::from(entry)) {
            kept_indices.push(index);
        }
    }

    if kept_indices.len() == entries.len() {
        return entries;
    }

    let mut ordered = kept_indices.into_iter();
    let mut next_kept = ordered.next();

    entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            if Some(index) != next_kept {
                return None;
            }

            next_kept = ordered.next();

            Some(entry)
        })
        .collect()
}

/// Fill the fields a repeated record for one request identity left unknown.
///
/// Returns whether any field changed. Both the historical summary and the v1
/// snapshot reducer merge through this one function so billing cannot drift.
pub(crate) fn merge_entry(existing: &mut LedgerEntry, incoming: &LedgerEntry) -> bool {
    let mut changed = false;

    if existing.input_tokens.is_none() {
        existing.input_tokens = incoming.input_tokens;
        changed = true;
    }

    if existing.output_tokens.is_none() {
        existing.output_tokens = incoming.output_tokens;
        changed = true;
    }

    if existing.cache_read_tokens.is_none() {
        existing.cache_read_tokens = incoming.cache_read_tokens;
        changed = true;
    }

    if existing.cache_write_tokens.is_none() {
        existing.cache_write_tokens = incoming.cache_write_tokens;
        changed = true;
    }

    if existing.cost_usd.is_none() {
        existing.cost_usd.clone_from(&incoming.cost_usd);
        changed = true;
    }

    if existing.charge_source.is_none() {
        existing.charge_source = incoming.charge_source;
        changed = true;
    }

    if existing.generation_id.is_none() {
        existing.generation_id.clone_from(&incoming.generation_id);
        changed = true;
    }

    changed
}

/// Merge records for the same attempt and generation, then summarize.
#[cfg(test)]
pub fn summarize(entries: &[LedgerEntry]) -> UsageSummary {
    let mut merged: BTreeMap<(String, String), LedgerEntry> = BTreeMap::new();
    let mut merged_records = 0_u64;

    for entry in entries {
        let key = (entry.session_id.clone(), entry.request_id.clone());

        match merged.get_mut(&key) {
            Some(existing) => {
                if merge_entry(existing, entry) {
                    merged_records += 1;
                }
            }
            None => {
                merged.insert(key, entry.clone());
            }
        }
    }

    let mut summary = UsageSummary::default();
    let mut generations: BTreeMap<String, u64> = BTreeMap::new();

    for entry in merged.values() {
        let totals = request_totals(entry);

        add_totals(&mut summary.totals, &totals);
        add_totals(
            summary.by_model.entry(entry.model.clone()).or_default(),
            &totals,
        );
        add_totals(
            summary.by_agent.entry(entry.agent.clone()).or_default(),
            &totals,
        );
        add_totals(
            summary
                .by_session
                .entry(entry.session_id.clone())
                .or_default(),
            &totals,
        );

        if let Some(generation) = &entry.generation_id {
            *generations.entry(generation.clone()).or_default() += 1;
        }
    }

    summary.totals.merged_records = merged_records;
    summary.totals.duplicate_generations =
        generations.values().filter(|count| **count > 1).count() as u64;

    summary
}

/// Exact token and charge totals for one merged ledger entry.
///
/// Shared with the snapshot reducer so missing values and charge provenance
/// follow the existing billing summary's rules.
pub(crate) fn request_totals(entry: &LedgerEntry) -> UsageTotals {
    let mut totals = UsageTotals {
        requests: 1,
        input_tokens: dx_core::usage::uncached_input_tokens(
            entry.input_tokens,
            entry.cache_read_tokens,
            entry.cache_write_tokens,
        ),
        output_tokens: entry.output_tokens,
        cache_read_tokens: entry.cache_read_tokens,
        cache_write_tokens: entry.cache_write_tokens,
        ..UsageTotals::default()
    };

    if entry.input_tokens.is_none() {
        totals.unknown_input = 1;
    }

    if entry.output_tokens.is_none() {
        totals.unknown_output = 1;
    }

    if entry.cache_read_tokens.is_none() {
        totals.unknown_cache_read = 1;
    }

    if entry.cache_write_tokens.is_none() {
        totals.unknown_cache_write = 1;
    }

    if let Some(cost) = &entry.cost_usd {
        match Decimal::parse(cost) {
            Some(cost) => totals.cost_usd = cost,
            None => totals.unknown_cost = 1,
        }
    } else {
        totals.unknown_cost = 1;
    }

    totals
        .charges
        .record_cost(entry.cost_usd.as_deref(), entry.charge_source);

    totals
}

#[cfg(test)]
fn add_totals(target: &mut UsageTotals, value: &UsageTotals) {
    target.requests += value.requests;
    target.input_tokens = add_optional(target.input_tokens, value.input_tokens);
    target.output_tokens = add_optional(target.output_tokens, value.output_tokens);
    target.cache_read_tokens = add_optional(target.cache_read_tokens, value.cache_read_tokens);
    target.cache_write_tokens = add_optional(target.cache_write_tokens, value.cache_write_tokens);
    target.cost_usd = target.cost_usd.plus(value.cost_usd);
    target.unknown_input += value.unknown_input;
    target.unknown_output += value.unknown_output;
    target.unknown_cache_read += value.unknown_cache_read;
    target.unknown_cache_write += value.unknown_cache_write;
    target.unknown_cost += value.unknown_cost;
    target.charges.merge(&value.charges);
}

#[cfg(test)]
fn add_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
    }
}

/// Project every journaled usage record into one ledger entry list.
///
/// The scan is read-only and tolerant of torn tails and unlinked children via
/// the shared history scanner. Callers that replace the ledger use
/// [`UsageLedger::rebuild`], which holds the writer lock across this scan.
pub fn rebuild_entries(paths: &StatePaths) -> Result<Vec<LedgerEntry>, String> {
    crate::metrics::history::rebuild_entries(paths)
}

pub(crate) fn entry_from_usage(
    session_id: &str,
    request_id: &str,
    model: &str,
    agent: &str,
    kind: &str,
    usage: &Usage,
    recorded_at: u64,
) -> LedgerEntry {
    LedgerEntry {
        v: 1,
        session_id: session_id.to_owned(),
        request_id: request_id.to_owned(),
        generation_id: usage
            .generation_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        model: model.to_owned(),
        agent: agent.to_owned(),
        kind: kind.to_owned(),
        input_tokens: usage.input_tokens,
        output_tokens: usage.output_tokens,
        cache_read_tokens: usage.cache_read_tokens,
        cache_write_tokens: usage.cache_write_tokens,
        cost_usd: usage.cost_usd.clone(),
        charge_source: usage.charge_source,
        recorded_at,
    }
}

fn entry_from_record(session: &SessionId, usage: &UsageRecord) -> LedgerEntry {
    entry_from_usage(
        session.as_str(),
        &usage.request_id,
        &usage.model,
        &usage.agent,
        &usage.kind,
        &usage.usage,
        now_seconds(),
    )
}

fn now_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// The ledger rides the journal's step barrier instead of its own.
#[cfg(test)]
mod sync_tests {
    use dx_core::journal::UsageRecord;
    use dx_core::usage::Usage;

    use super::UsageLedger;
    use crate::session::SessionId;
    use crate::state::StatePaths;

    fn state() -> (tempfile::TempDir, StatePaths) {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("state");
        let paths = StatePaths {
            sessions: root.join("sessions"),
            usage: root.join("usage"),
            root,
        };

        (dir, paths)
    }

    fn record(request: &str) -> UsageRecord {
        UsageRecord {
            request_id: request.to_owned(),
            model: "test/model".to_owned(),
            agent: "root".to_owned(),
            kind: "turn".to_owned(),
            usage: Usage {
                input_tokens: Some(1),
                ..Usage::default()
            },
        }
    }

    #[tokio::test]
    async fn appended_entries_are_readable_and_ordered_after_the_barrier() {
        let (_dir, paths) = state();
        let ledger = UsageLedger::open(&paths);
        let session = SessionId::parse("session").unwrap();

        ledger.append(&session, &record("first")).await.unwrap();
        ledger.append(&session, &record("second")).await.unwrap();
        ledger.sync().await.unwrap();

        let requests: Vec<String> = ledger
            .entries()
            .unwrap()
            .into_iter()
            .map(|entry| entry.request_id)
            .collect();

        assert_eq!(requests, vec!["first", "second"]);

        // A barrier with no new entry behind it is a no-op, not an error.
        ledger.sync().await.unwrap();
        assert_eq!(ledger.entries().unwrap().len(), 2);
    }
}

pub fn rebuild_usage(paths: &StatePaths) -> Result<(), String> {
    UsageLedger::open(paths)
        .rebuild(paths)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use dx_core::ids::GenerationId;
    use dx_core::journal::UsageRecord;
    use dx_core::policy::Mode;
    use dx_core::usage::Usage;
    use tempfile::TempDir;

    use super::{LedgerEntry, RebuildError, UsageLedger, summarize};
    use crate::session::{JournalRecord, SessionId};
    use crate::state::StatePaths;

    fn entry(
        request: &str,
        generation: Option<&str>,
        input: Option<u64>,
        cost: Option<&str>,
    ) -> LedgerEntry {
        LedgerEntry {
            v: 1,
            session_id: "session".to_owned(),
            request_id: request.to_owned(),
            generation_id: generation.map(str::to_owned),
            model: "model".to_owned(),
            agent: "root".to_owned(),
            kind: "turn".to_owned(),
            input_tokens: input,
            output_tokens: Some(2),
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: cost.map(str::to_owned),
            charge_source: None,
            recorded_at: 0,
        }
    }

    fn state() -> (TempDir, StatePaths) {
        let dir = TempDir::new().expect("state directory");
        let root = dir.path().join("state");
        let paths = StatePaths {
            sessions: root.join("sessions"),
            usage: root.join("usage"),
            root,
        };

        (dir, paths)
    }

    fn session() -> SessionId {
        SessionId::parse("session").expect("session id")
    }

    fn usage_record(
        request: &str,
        input: Option<u64>,
        output: Option<u64>,
        cost: Option<&str>,
    ) -> UsageRecord {
        UsageRecord {
            request_id: request.to_owned(),
            model: "test/model".to_owned(),
            agent: "root".to_owned(),
            kind: "turn".to_owned(),
            usage: Usage {
                input_tokens: input,
                output_tokens: output,
                cost_usd: cost.map(str::to_owned),
                generation_id: Some(GenerationId::new(format!("{request}-generation"))),
                ..Usage::default()
            },
        }
    }

    /// Journal the usage records a session wrote, as the session wrote them.
    fn journal(paths: &StatePaths, session: &SessionId, records: &[UsageRecord]) {
        let path = paths.journal_path(session.as_str());

        std::fs::create_dir_all(path.parent().expect("session directory"))
            .expect("session directory");
        let mut text = serde_json::to_string(&JournalRecord::Header {
            session_id: session.as_str().to_owned(),
            project_root: "/project".to_owned(),
            created_at: 0,
            model: None,
            mode: Mode::Coding,
        })
        .expect("journal header");

        text.push('\n');

        for record in records {
            let line = serde_json::to_string(&JournalRecord::Usage {
                record: record.clone(),
            })
            .expect("usage record");

            text.push_str(&line);
            text.push('\n');
        }

        std::fs::write(&path, text).expect("journal");
    }

    /// The lines the ledger file holds on disk, blank lines excluded.
    fn ledger_lines(paths: &StatePaths) -> Vec<String> {
        std::fs::read_to_string(paths.usage_ledger())
            .expect("ledger file")
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn each_rebuild_error_keeps_its_own_cli_message() {
        let cases = [
            (
                RebuildError::Scan("cannot list sessions: not a directory".to_owned()),
                "cannot rebuild usage: cannot list sessions: not a directory",
            ),
            (
                RebuildError::Write("cannot replace the usage ledger: disk full".to_owned()),
                "cannot write the rebuilt usage ledger: cannot replace the usage ledger: disk full",
            ),
        ];

        for (error, message) in cases {
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn a_failed_journal_scan_is_reported_as_a_rebuild_failure() {
        let (_dir, paths) = state();
        let ledger = UsageLedger::open(&paths);

        // A regular file where the sessions directory belongs makes the scan
        // fail to list it, while the ledger itself stays writable.
        std::fs::create_dir_all(&paths.root).expect("state root");
        std::fs::write(&paths.sessions, "not a directory").expect("sessions file");

        let error = ledger.rebuild(&paths).expect_err("rebuild error");

        match &error {
            RebuildError::Scan(detail) => assert!(
                detail.starts_with("cannot list sessions:"),
                "unexpected scan detail: {detail}"
            ),
            RebuildError::Write(detail) => {
                panic!("a failed journal scan reported as a write error: {detail}")
            }
        }
    }

    #[test]
    fn unknown_values_are_not_zero() {
        let summary = summarize(&[entry("a", None, None, None)]);

        assert_eq!(summary.totals.unknown_input, 1);
        assert_eq!(summary.totals.unknown_cost, 1);
        assert_eq!(summary.totals.input_label(), "unknown");
        assert_eq!(summary.totals.output_label(), "2");
        assert_eq!(summary.totals.cost_label(), "unknown");
    }

    #[test]
    fn metrics_ledger_keeps_charge_provenance_and_legacy_costs_unknown() {
        use dx_core::metrics::ChargeSource;
        use dx_core::usage::Decimal;

        let mut allowance = entry("go", Some("gen-go"), Some(10), Some("0.0001"));
        allowance.charge_source = Some(ChargeSource::GoAllowance);
        let mut fallback = entry("fallback", Some("gen-fb"), Some(20), Some("0.0002"));
        fallback.charge_source = Some(ChargeSource::GoListCostFallback);
        let legacy: LedgerEntry = serde_json::from_value(serde_json::json!({
            "v": 1,
            "session_id": "session",
            "request_id": "old",
            "generation_id": "gen-old",
            "model": "model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 5,
            "output_tokens": 2,
            "cost_usd": "0.25",
            "recorded_at": 1
        }))
        .expect("legacy ledger line");

        assert_eq!(
            legacy.effective_charge_source(),
            ChargeSource::LegacyUnknown
        );
        assert_eq!(legacy.request_key().request_id, "old");

        let contradictory: LedgerEntry = serde_json::from_value(serde_json::json!({
            "v": 1,
            "session_id": "session",
            "request_id": "mixed",
            "model": "model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 1,
            "output_tokens": 1,
            "cost_usd": "0.75",
            "charge_source": "unavailable",
            "recorded_at": 1
        }))
        .expect("contradictory ledger line");

        assert_eq!(
            contradictory.effective_charge_source(),
            ChargeSource::LegacyUnknown
        );

        let mixed_summary = summarize(std::slice::from_ref(&contradictory));

        assert_eq!(mixed_summary.totals.charges.unavailable.value(), None);
        assert_eq!(mixed_summary.totals.charges.unavailable.eligible(), 0);
        assert_eq!(
            mixed_summary
                .totals
                .charges
                .legacy_unknown
                .value()
                .map(Decimal::render),
            Some("0.75".to_owned())
        );

        let summary = summarize(&[allowance, fallback, legacy]);

        assert_eq!(
            summary
                .totals
                .charges
                .go_allowance
                .value()
                .map(Decimal::render),
            Some("0.0001".to_owned())
        );
        assert_eq!(
            summary
                .totals
                .charges
                .go_list_cost_fallback
                .value()
                .map(Decimal::render),
            Some("0.0002".to_owned())
        );
        assert_eq!(
            summary
                .totals
                .charges
                .legacy_unknown
                .value()
                .map(Decimal::render),
            Some("0.25".to_owned())
        );
        assert_eq!(summary.totals.charges.reported_usd.value(), None);
        assert_eq!(summary.totals.charges.reported_usd.eligible(), 0);
    }

    #[test]
    fn repeated_records_for_one_attempt_merge_without_losing_attempts() {
        let summary = summarize(&[
            entry("a", Some("gen-1"), Some(10), None),
            entry("a", Some("gen-1"), None, Some("0.25")),
            entry("b", Some("gen-1"), Some(3), Some("0.5")),
        ]);

        assert_eq!(summary.totals.requests, 2);
        assert_eq!(summary.totals.input_tokens, Some(13));
        assert_eq!(summary.totals.cost_usd.render(), "0.75");
        assert_eq!(summary.totals.merged_records, 1);
        assert_eq!(summary.totals.duplicate_generations, 1);
    }

    #[tokio::test]
    async fn an_append_that_waited_for_a_rebuild_keeps_one_copy_of_its_record() {
        let (_dir, paths) = state();
        let session = session();
        let record = usage_record("r1", Some(10), Some(2), Some("0.5"));

        journal(&paths, &session, std::slice::from_ref(&record));

        let ledger = UsageLedger::open(&paths);
        let rebuilt = ledger.rebuild(&paths).expect("rebuild");

        // The session journaled the record before the scan but reached the
        // ledger only after the replacement landed.
        ledger.append(&session, &record).await.expect("append");

        let entries = ledger.entries().expect("entries");

        assert_eq!(rebuilt.len(), 1);
        assert_eq!(entries, rebuilt);

        let summary = summarize(&entries);

        assert_eq!(summary.totals.requests, 1);
        assert_eq!(summary.totals.input_tokens, Some(10));
        assert_eq!(summary.totals.cost_usd.render(), "0.5");
        assert_eq!(summary.totals.merged_records, 0);
    }

    #[tokio::test]
    async fn a_rebuild_replaces_the_ledger_and_keeps_the_record_appended_before_it() {
        let (_dir, paths) = state();
        let session = session();
        let appended = usage_record("r1", Some(10), Some(2), Some("0.5"));
        let journaled_only = usage_record("r2", Some(4), Some(2), Some("0.25"));

        journal(&paths, &session, &[appended.clone(), journaled_only]);

        let ledger = UsageLedger::open(&paths);

        ledger.append(&session, &appended).await.expect("append");

        let rebuilt = ledger.rebuild(&paths).expect("rebuild");
        let entries = ledger.entries().expect("entries");

        assert_eq!(rebuilt.len(), 2);
        assert_eq!(entries, rebuilt);

        // The rebuild replaces the ledger with one line per journal record, so
        // the copy the earlier append wrote is gone rather than appended to.
        assert_eq!(ledger_lines(&paths).len(), 2);

        let summary = summarize(&entries);

        assert_eq!(summary.totals.requests, 2);
        assert_eq!(summary.totals.input_tokens, Some(14));
        assert_eq!(summary.totals.cost_usd.render(), "0.75");
    }

    #[tokio::test]
    async fn a_rebuild_keeps_the_distinct_records_of_one_request() {
        let (_dir, paths) = state();
        let session = session();
        let partial = usage_record("r1", Some(10), None, None);
        let complete = usage_record("r1", Some(10), Some(2), Some("0.5"));

        // A provider that reports tokens before it reports the cost journals two
        // records for one request, and the ledger merges them.
        journal(&paths, &session, &[partial.clone(), complete]);

        let ledger = UsageLedger::open(&paths);

        ledger.rebuild(&paths).expect("rebuild");
        ledger.append(&session, &partial).await.expect("append");

        let entries = ledger.entries().expect("entries");

        assert_eq!(entries.len(), 2);

        let summary = summarize(&entries);

        assert_eq!(summary.totals.requests, 1);
        assert_eq!(summary.totals.merged_records, 1);
        assert_eq!(summary.totals.cost_usd.render(), "0.5");
    }

    #[test]
    fn a_rebuild_holds_the_writer_lock_across_the_scan_and_the_swap() {
        let (_dir, paths) = state();
        let ledger = UsageLedger::open(&paths);
        let stale = entry("stale", None, Some(1), Some("0.1"));

        std::fs::create_dir_all(&paths.usage).expect("usage directory");
        std::fs::write(
            paths.usage_ledger(),
            format!("{}\n", serde_json::to_string(&stale).expect("stale entry")),
        )
        .expect("stale ledger");

        let lock_file = crate::state::open_private_append(&paths.usage_lock()).expect("lock file");
        let guard = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusive)
            .map_err(|(_, error)| error)
            .expect("lock");
        let (finished, completion) = mpsc::channel();
        let worker = std::thread::spawn({
            let paths = paths.clone();

            move || {
                let rebuilt = UsageLedger::open(&paths).rebuild(&paths);

                finished.send(rebuilt).ok();
            }
        });

        assert!(
            completion.recv_timeout(Duration::from_millis(250)).is_err(),
            "the rebuild finished while the writer lock was held"
        );

        // A record journaled while the rebuild waits for the lock belongs to the
        // scan that runs under it, so it is neither lost nor counted twice.
        journal(
            &paths,
            &session(),
            &[usage_record("r1", Some(10), Some(2), Some("0.5"))],
        );

        assert_eq!(ledger.entries().expect("entries"), vec![stale.clone()]);

        drop(guard);

        let rebuilt = completion
            .recv_timeout(Duration::from_secs(10))
            .expect("the rebuild finished")
            .expect("rebuild");

        worker.join().expect("rebuild worker");

        // The preexisting ledger-only bill must survive the swap too.
        assert_eq!(rebuilt.len(), 2);
        assert!(rebuilt.contains(&stale));
        assert!(rebuilt.iter().any(|entry| entry.request_id == "r1"));
        assert_eq!(ledger.entries().expect("entries"), rebuilt);
    }
    #[test]
    fn ledger_entries_persist_cache_and_merge_old_lines() {
        let legacy: LedgerEntry = serde_json::from_value(serde_json::json!({
            "v": 1,
            "session_id": "session",
            "request_id": "old",
            "model": "model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 10,
            "output_tokens": 2,
            "cost_usd": "0.25",
            "recorded_at": 1
        }))
        .expect("legacy ledger line");

        assert_eq!(legacy.cache_read_tokens, None);
        assert_eq!(legacy.cache_write_tokens, None);
        let encoded = serde_json::to_value(&legacy).expect("legacy line encodes");

        assert!(encoded.get("cache_read_tokens").is_none());
        assert!(encoded.get("cache_write_tokens").is_none());

        let mut cached = entry("cache", Some("gen-cache"), Some(10), Some("0.25"));
        cached.cache_read_tokens = Some(64);
        cached.cache_write_tokens = Some(16);
        let encoded = serde_json::to_value(&cached).expect("cached line encodes");

        assert_eq!(encoded["cache_read_tokens"], serde_json::json!(64));
        assert_eq!(encoded["cache_write_tokens"], serde_json::json!(16));

        let decoded: LedgerEntry = serde_json::from_value(encoded).expect("cached line decodes");

        assert_eq!(decoded.cache_read_tokens, Some(64));
        assert_eq!(decoded.cache_write_tokens, Some(16));

        // A repeated partial record fills only the cache fields it knows.
        let mut existing = entry("merge", Some("gen-merge"), Some(10), None);
        let mut incoming = entry("merge", Some("gen-merge"), None, Some("0.25"));
        incoming.cache_read_tokens = Some(64);
        incoming.cache_write_tokens = Some(16);

        assert!(super::merge_entry(&mut existing, &incoming));
        assert_eq!(existing.cache_read_tokens, Some(64));
        assert_eq!(existing.cache_write_tokens, Some(16));
        assert_eq!(existing.input_tokens, Some(10));
        assert_eq!(existing.cost_usd.as_deref(), Some("0.25"));

        let mut later = entry("merge", Some("gen-merge"), None, None);
        later.cache_read_tokens = Some(99);
        later.cache_write_tokens = Some(99);

        super::merge_entry(&mut existing, &later);
        assert_eq!(existing.cache_read_tokens, Some(64));
        assert_eq!(existing.cache_write_tokens, Some(16));
        assert_eq!(existing.input_tokens, Some(10));
        assert_eq!(existing.cost_usd.as_deref(), Some("0.25"));

        let summary = summarize(&[cached, entry("partial", None, Some(5), None)]);

        assert_eq!(summary.totals.cache_read_tokens, Some(64));
        assert_eq!(summary.totals.cache_write_tokens, Some(16));
        assert_eq!(summary.totals.unknown_cache_read, 1);
        assert_eq!(summary.totals.unknown_cache_write, 1);
        assert_eq!(summary.totals.cache_read_label(), "64+");
        assert_eq!(summary.totals.cache_write_label(), "16+");

        let unknown = summarize(&[entry("unknown", None, Some(1), None)]);

        assert_eq!(unknown.totals.cache_read_tokens, None);
        assert_eq!(unknown.totals.cache_write_tokens, None);
        assert_eq!(unknown.totals.cache_read_label(), "unknown");
        assert_eq!(unknown.totals.cache_write_label(), "unknown");
        assert_eq!(unknown.totals.unknown_cache_read, 1);
        assert_eq!(unknown.totals.unknown_cache_write, 1);
    }

    #[tokio::test]
    async fn usage_ledger_rebuild_preserves_cache_tokens() {
        let (_dir, paths) = state();
        let session = session();
        let mut record = usage_record("r-cache", Some(120), Some(30), Some("0.42"));
        record.usage.cache_read_tokens = Some(64);
        record.usage.cache_write_tokens = Some(16);
        journal(&paths, &session, std::slice::from_ref(&record));

        let ledger = UsageLedger::open(&paths);

        ledger.append(&session, &record).await.expect("append");
        let appended = ledger.entries().expect("entries");

        assert_eq!(appended.len(), 1);
        assert_eq!(appended[0].cache_read_tokens, Some(64));
        assert_eq!(appended[0].cache_write_tokens, Some(16));
        let line = &ledger_lines(&paths)[0];

        assert!(line.contains("\"cache_read_tokens\":64"), "{line}");
        assert!(line.contains("\"cache_write_tokens\":16"), "{line}");

        // A line written before cache persistence has no cache fields; a
        // rebuild must replace it with the journal projection, not duplicate it.
        let old_line = serde_json::json!({
            "v": 1,
            "session_id": "session",
            "request_id": "r-cache",
            "generation_id": "r-cache-generation",
            "model": "test/model",
            "agent": "root",
            "kind": "turn",
            "input_tokens": 120,
            "output_tokens": 30,
            "cost_usd": "0.42",
            "recorded_at": 0
        });
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(paths.usage_ledger())
                .expect("ledger append");
            writeln!(file, "{old_line}").expect("old line");
        }
        assert_eq!(ledger_lines(&paths).len(), 2);

        let rebuilt = ledger.rebuild(&paths).expect("rebuild");
        let entries = ledger.entries().expect("entries");

        assert_eq!(entries, rebuilt);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cache_read_tokens, Some(64));
        assert_eq!(entries[0].cache_write_tokens, Some(16));

        let summary = summarize(&entries);

        assert_eq!(summary.totals.requests, 1);
        assert_eq!(summary.totals.cache_read_tokens, Some(64));
        assert_eq!(summary.totals.cache_write_tokens, Some(16));
        assert_eq!(summary.totals.input_tokens, Some(40));
        assert_eq!(summary.totals.unknown_cache_read, 0);
        assert_eq!(summary.totals.unknown_cache_write, 0);
        assert_eq!(summary.totals.cache_read_label(), "64");
        assert_eq!(summary.totals.cache_write_label(), "16");
    }
}
