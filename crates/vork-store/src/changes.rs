//! Each library's change log, kept in the index (ADR-0040): its change
//! count, and which records each of its last changes touched, so a front
//! end that last read the library at count N asks only for what changed
//! since, also after vorkd restarted.
//!
//! ```text
//! CHANGE_META  ns                       → (from, count)   "" → (0, highest count given)
//! CHANGE_LOG   ns ‖ 0x00 ‖ count (BE)   → touched IDs (16 bytes each)
//! ```
//! Written in the transaction that applies the records, so the log always
//! matches them.

use redb::{ReadableTable, TableDefinition, WriteTransaction};
use vork_core::record::RecordId;

use crate::{SlabStore, StoreError};

const CHANGE_META: TableDefinition<&str, (u64, u64)> = TableDefinition::new("change_meta");
const CHANGE_LOG: TableDefinition<&[u8], &[u8]> = TableDefinition::new("change_log");

/// The most record IDs a library's log keeps: beyond, the oldest changes go,
/// and a count from before them gets "read it all".
pub const CHANGE_LOG_MAX: usize = 50_000;

/// The `CHANGE_META` key marking a close by a vorkd that kept the logs (a library name can't hold NUL).
const CLOSED_MARK: &str = "\0closed";

pub(crate) fn open_tables(w: &WriteTransaction) -> Result<(), StoreError> {
    w.open_table(CHANGE_META)?;
    w.open_table(CHANGE_LOG)?;
    Ok(())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn log_key(ns: &str, count: u64) -> Vec<u8> {
    [ns.as_bytes(), &[0], &count.to_be_bytes()].concat()
}

fn log_range(ns: &str) -> (Vec<u8>, Vec<u8>) {
    ([ns.as_bytes(), &[0]].concat(), [ns.as_bytes(), &[1]].concat())
}

/// Starts `ns`'s log afresh, above every count the store gave: `max(now,
/// highest + 1)`, so no count from an older log is ever taken for a new one.
pub(crate) fn log_fresh(w: &WriteTransaction, ns: &str) -> Result<u64, StoreError> {
    let mut meta = w.open_table(CHANGE_META)?;
    let highest = meta.get("")?.map(|v| v.value().1).unwrap_or(0);
    let start = now_ms().max(highest + 1);
    meta.insert("", (0, start))?;
    meta.insert(ns, (start, start))?;
    drop(meta);
    let mut log = w.open_table(CHANGE_LOG)?;
    let (lo, hi) = log_range(ns);
    let keys: Vec<Vec<u8>> = log.range(lo.as_slice()..hi.as_slice())?.filter_map(|e| e.ok().map(|(k, _)| k.value().to_vec())).collect();
    for k in keys {
        log.remove(k.as_slice())?;
    }
    Ok(start)
}

/// `ns`'s count, its log made at first use.
pub(crate) fn count_or_start(w: &WriteTransaction, ns: &str) -> Result<u64, StoreError> {
    let known = w.open_table(CHANGE_META)?.get(ns)?.map(|v| v.value().1);
    match known {
        Some(c) => Ok(c),
        None => log_fresh(w, ns),
    }
}

/// Logs one change of `ns` touching `ids`: its count now. The oldest
/// changes go once the log holds more than [`CHANGE_LOG_MAX`] IDs.
pub(crate) fn log_change(w: &WriteTransaction, ns: &str, ids: &[RecordId]) -> Result<u64, StoreError> {
    let count = count_or_start(w, ns)? + 1;
    let mut meta = w.open_table(CHANGE_META)?;
    let (mut from, _) = meta.get(ns)?.map(|v| v.value()).unwrap_or((count - 1, count - 1));
    let highest = meta.get("")?.map(|v| v.value().1).unwrap_or(0);
    meta.insert("", (0, highest.max(count)))?;
    let mut log = w.open_table(CHANGE_LOG)?;
    log.insert(log_key(ns, count).as_slice(), ids.concat().as_slice())?;
    // Trim: the oldest first, until the rest fit.
    let (lo, hi) = log_range(ns);
    let sizes: Vec<(Vec<u8>, usize)> =
        log.range(lo.as_slice()..hi.as_slice())?.filter_map(|e| e.ok().map(|(k, v)| (k.value().to_vec(), v.value().len() / 16))).collect();
    let mut total: usize = sizes.iter().map(|(_, n)| n).sum();
    for (k, n) in sizes {
        if total <= CHANGE_LOG_MAX {
            break;
        }
        log.remove(k.as_slice())?;
        total -= n;
        from = u64::from_be_bytes(k[k.len() - 8..].try_into().unwrap());
    }
    meta.insert(ns, (from, count))?;
    Ok(count)
}

/// Drops `ns`'s log (the library left).
pub(crate) fn drop_log(w: &WriteTransaction, ns: &str) -> Result<(), StoreError> {
    w.open_table(CHANGE_META)?.remove(ns)?;
    let mut log = w.open_table(CHANGE_LOG)?;
    let (lo, hi) = log_range(ns);
    let keys: Vec<Vec<u8>> = log.range(lo.as_slice()..hi.as_slice())?.filter_map(|e| e.ok().map(|(k, _)| k.value().to_vec())).collect();
    for k in keys {
        log.remove(k.as_slice())?;
    }
    Ok(())
}

impl SlabStore {
    /// `ns`'s change count; its log is made at first use, so a library that
    /// never changes keeps one count across restarts.
    pub fn change_count(&self, ns: &str) -> Result<u64, StoreError> {
        let r = self.db.begin_read()?;
        if let Some(v) = r.open_table(CHANGE_META)?.get(ns)? {
            return Ok(v.value().1);
        }
        drop(r);
        let w = self.write()?;
        let c = count_or_start(&w, ns)?;
        w.commit()?;
        Ok(c)
    }

    /// What changed in `ns` since count `since`: the count now, and the IDs
    /// touched since (sorted, once each); `None` when the log can't tell
    /// (`since` from before it, or above the count).
    pub fn changes_since(&self, ns: &str, since: u64) -> Result<(u64, Option<Vec<RecordId>>), StoreError> {
        let count = self.change_count(ns)?;
        let r = self.db.begin_read()?;
        let (from, _) = r.open_table(CHANGE_META)?.get(ns)?.map(|v| v.value()).unwrap_or((count, count));
        if since == count {
            return Ok((count, Some(Vec::new())));
        }
        if since < from || since > count {
            return Ok((count, None));
        }
        let log = r.open_table(CHANGE_LOG)?;
        let (lo, hi) = (log_key(ns, since + 1), log_range(ns).1);
        let mut ids: Vec<RecordId> = Vec::new();
        for e in log.range(lo.as_slice()..hi.as_slice())? {
            let (_, v) = e?;
            ids.extend(v.value().chunks_exact(16).map(|c| <RecordId>::try_from(c).unwrap()));
        }
        ids.sort_unstable();
        ids.dedup();
        Ok((count, Some(ids)))
    }

    /// Whether the store was last closed by a vorkd that keeps these logs
    /// ([`Self::mark_logged_close`]); the mark is taken, so a run that
    /// doesn't close it so (an older vorkd, a crash) leaves it unmarked.
    /// Unmarked: records may have changed without the logs, and every
    /// library's log must start afresh.
    pub fn take_logged_close(&self) -> Result<bool, StoreError> {
        let w = self.write()?;
        let was = w.open_table(CHANGE_META)?.remove(CLOSED_MARK)?.is_some();
        w.commit()?;
        Ok(was)
    }

    /// Marks the store closed by a vorkd that kept its logs (at a clean stop).
    pub fn mark_logged_close(&self) -> Result<(), StoreError> {
        let w = self.write()?;
        w.open_table(CHANGE_META)?.insert(CLOSED_MARK, (0, 0))?;
        w.commit()?;
        Ok(())
    }

    /// Starts `ns`'s log afresh (it changed in a way the log can't list):
    /// its new count, above every earlier one.
    pub fn log_afresh(&self, ns: &str) -> Result<u64, StoreError> {
        let w = self.write()?;
        let c = log_fresh(&w, ns)?;
        w.commit()?;
        Ok(c)
    }
}
