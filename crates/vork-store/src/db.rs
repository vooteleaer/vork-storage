//! The local record database (phase 2, ADR-0016): records per library and an
//! order-preserving index of their attribute values, for BeFS-style queries.
//!
//! ```text
//! NAMESPACES  name → ()
//! RECORDS     ns ‖ 0x00 ‖ id (16)                              → canonical record bytes
//! ATTRS       ns ‖ 0x00 ‖ key ‖ 0x00 ‖ sort key(value) ‖ id    → ()
//! ```
//! Sort keys order values within a type: ints and floats numerically, strings
//! and bytes bytewise. A list value is indexed once per element (`tags`).
//! Library names and attribute keys may not contain NUL.

use std::collections::{BTreeMap, BTreeSet};

use redb::{ReadableTable, TableDefinition};
use vork_core::record::{Record, RecordId, Value};

use crate::{SlabStore, StoreError};

const NAMESPACES: TableDefinition<&str, ()> = TableDefinition::new("namespaces");
pub(crate) const RECORDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("records");
pub(crate) const ATTRS: TableDefinition<&[u8], ()> = TableDefinition::new("attrs");

pub(crate) fn open_tables(w: &redb::WriteTransaction) -> Result<(), StoreError> {
    w.open_table(NAMESPACES)?;
    w.open_table(RECORDS)?;
    w.open_table(ATTRS)?;
    Ok(())
}

/// One condition of a query; a query is the AND of its terms.
///
/// A key may name fallbacks, `a|b` (as order and group keys do): the term
/// compares the first of them the record has a value for in the index
/// (`media.series|file.series="X"` matches a record whose `media.series` is
/// X, or which has no `media.series` and whose `file.series` is X).
#[derive(Debug, Clone, PartialEq)]
pub enum Term {
    Eq(String, Value),
    /// `key` within `lo ..= hi` (either bound open), same value type as the bounds.
    Range(String, Option<Value>, Option<Value>, bool, bool),
    Prefix(String, String),
    Has(String),
}

impl Term {
    /// Parses one term: `key=value`, `key>v`, `key>=v`, `key<v`, `key<=v`,
    /// `key^=prefix`, `has:key`. Values: `true`/`false`, integers, decimals,
    /// otherwise a string (quote with "" to force a string).
    pub fn parse(s: &str) -> Result<Term, String> {
        let t = Term::parse_one(s)?;
        if t.key().split('|').any(|k| k.trim().is_empty()) {
            return Err(format!("empty key in query term {s:?}"));
        }
        Ok(t)
    }

    fn parse_one(s: &str) -> Result<Term, String> {
        if let Some(k) = s.strip_prefix("has:") {
            return Ok(Term::Has(k.to_string()));
        }
        for op in ["^=", ">=", "<=", "=", ">", "<"] {
            if let Some(i) = s.find(op) {
                let (k, v) = (s[..i].to_string(), &s[i + op.len()..]);
                if k.is_empty() {
                    break;
                }
                return Ok(match op {
                    "^=" => Term::Prefix(k, unquote(v)),
                    "=" => Term::Eq(k, parse_value(v)),
                    ">" => Term::Range(k, Some(parse_value(v)), None, false, true),
                    ">=" => Term::Range(k, Some(parse_value(v)), None, true, true),
                    "<" => Term::Range(k, None, Some(parse_value(v)), true, false),
                    _ => Term::Range(k, None, Some(parse_value(v)), true, true),
                });
            }
        }
        Err(format!("can't parse query term {s:?}"))
    }
}

impl Term {
    /// The key it compares (`a|b` for fallbacks).
    pub fn key(&self) -> &str {
        match self {
            Term::Eq(k, _) | Term::Range(k, ..) | Term::Prefix(k, _) | Term::Has(k) => k,
        }
    }

    /// The fallbacks its key names, in order (one for a plain key).
    pub(crate) fn fallbacks(&self) -> Vec<&str> {
        self.key().split('|').map(str::trim).collect()
    }

    /// The same term on `key` alone.
    pub(crate) fn on_key(&self, key: &str) -> Term {
        let key = key.to_string();
        match self {
            Term::Eq(_, v) => Term::Eq(key, v.clone()),
            Term::Range(_, lo, hi, li, hi_i) => Term::Range(key, lo.clone(), hi.clone(), *li, *hi_i),
            Term::Prefix(_, p) => Term::Prefix(key, p.clone()),
            Term::Has(_) => Term::Has(key),
        }
    }

    /// Whether a record satisfies this term, the same way the index answers it
    /// (for records held in memory, e.g. an older version's snapshot). With
    /// fallback keys, only the first the index holds a value for counts.
    pub fn matches(&self, r: &Record) -> bool {
        let keys = self.fallbacks();
        if keys.len() == 1 {
            return self.matches_key(r);
        }
        match keys.into_iter().find(|k| r.attrs.get(*k).is_some_and(|v| !index_values(v).is_empty())) {
            Some(k) => self.on_key(k).matches_key(r),
            None => false,
        }
    }

    fn matches_key(&self, r: &Record) -> bool {
        let keys = |k: &str| r.attrs.get(k).map(index_values).unwrap_or_default();
        match self {
            Term::Has(k) => r.attrs.contains_key(k),
            Term::Eq(k, v) => sort_key(v).is_some_and(|want| keys(k).contains(&want)),
            Term::Prefix(k, p) => keys(k).iter().any(|sk| sk.first() == Some(&4) && sk[1..].starts_with(p.as_bytes())),
            Term::Range(k, lo, hi, lo_incl, hi_incl) => {
                let tag = lo.as_ref().or(hi.as_ref()).and_then(sort_key).map(|s| s[0]);
                let (lo, hi) = (lo.as_ref().and_then(sort_key), hi.as_ref().and_then(sort_key));
                keys(k).iter().any(|sk| {
                    Some(sk[0]) == tag
                        && lo.as_ref().is_none_or(|l| if *lo_incl { sk >= l } else { sk > l })
                        && hi.as_ref().is_none_or(|h| if *hi_incl { sk <= h } else { sk < h })
                })
            }
        }
    }
}

fn unquote(v: &str) -> String {
    v.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(v).to_string()
}

/// A value typed on the command line: bool, integer, decimal or string.
pub fn parse_value(v: &str) -> Value {
    if v.starts_with('"') && v.ends_with('"') && v.len() >= 2 {
        return Value::Str(unquote(v));
    }
    match v {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => v
            .parse::<i64>()
            .map(Value::Int)
            .or_else(|_| v.parse::<f64>().ok().filter(|f| f.is_finite()).map(Value::Float).ok_or(()))
            .unwrap_or_else(|_| Value::Str(v.to_string())),
    }
}

/// Order-preserving encoding of a scalar value (type tag first).
pub(crate) fn sort_key(v: &Value) -> Option<Vec<u8>> {
    Some(match v {
        Value::Null => vec![0],
        Value::Bool(b) => vec![1, *b as u8],
        Value::Int(i) => [&[2u8][..], &((*i as u64) ^ (1 << 63)).to_be_bytes()].concat(),
        Value::Float(f) => {
            let bits = f.to_bits();
            let ordered = if bits >> 63 == 1 { !bits } else { bits | (1 << 63) };
            [&[3u8][..], &ordered.to_be_bytes()].concat()
        }
        Value::Str(s) => [&[4u8][..], s.as_bytes()].concat(),
        Value::Bytes(b) => [&[5u8][..], b].concat(),
        Value::List(_) => return None,
    })
}

pub(crate) fn index_values(v: &Value) -> Vec<Vec<u8>> {
    match v {
        Value::List(items) => items.iter().filter_map(sort_key).collect(),
        other => sort_key(other).into_iter().collect(),
    }
}

pub(crate) fn ns_prefix(ns: &str) -> Vec<u8> {
    [ns.as_bytes(), &[0]].concat()
}

pub(crate) fn attr_prefix(ns: &str, key: &str) -> Vec<u8> {
    [ns.as_bytes(), &[0], key.as_bytes(), &[0]].concat()
}

fn index_keys(ns: &str, r: &Record) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for (k, v) in &r.attrs {
        for sk in index_values(v) {
            out.push([attr_prefix(ns, k).as_slice(), &sk, &r.id].concat());
        }
    }
    out
}

/// Writes record `id`'s view in library `ns`: its row in `RECORDS` and its
/// `ATTRS` entries, the old ones removed first; `None` removes the record.
/// A record equal to the one stored is left as it is. Returns whether the
/// view changed. Shared by the record writes here and the merge engine
/// (ADR-0042), so the view is written one way.
pub(crate) fn write_view(
    records: &mut redb::Table<&'static [u8], &'static [u8]>,
    attrs: &mut redb::Table<&'static [u8], ()>,
    ns: &str,
    id: &RecordId,
    rec: Option<&Record>,
) -> Result<bool, StoreError> {
    let key = [ns_prefix(ns).as_slice(), id].concat();
    let new = rec.map(Record::encode);
    let old = records.get(key.as_slice())?.map(|v| v.value().to_vec());
    if old == new {
        return Ok(false);
    }
    if let Some(old) = old {
        records.remove(key.as_slice())?;
        if let Ok(old) = Record::decode(&old) {
            for k in index_keys(ns, &old) {
                attrs.remove(k.as_slice())?;
            }
        }
    }
    if let (Some(rec), Some(bytes)) = (rec, new) {
        records.insert(key.as_slice(), bytes.as_slice())?;
        for k in index_keys(ns, rec) {
            attrs.insert(k.as_slice(), ())?;
        }
    }
    Ok(true)
}

/// Notes library `ns` as one with records.
pub(crate) fn note_namespace(w: &redb::WriteTransaction, ns: &str) -> Result<(), StoreError> {
    w.open_table(NAMESPACES)?.insert(ns, ())?;
    Ok(())
}

/// Keys starting with `prefix`: `prefix ..` its successor.
/// Which value parts of index keys a term keeps.
type ValueFilter = Box<dyn Fn(&[u8]) -> bool>;

pub(crate) fn after(prefix: &[u8]) -> Vec<u8> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if last < 0xff {
            end.push(last + 1);
            return end;
        }
    }
    vec![0xff; prefix.len() + 1]
}

impl SlabStore {
    pub fn create_namespace(&self, ns: &str) -> Result<(), StoreError> {
        if ns.is_empty() || ns.contains('\0') {
            return Err(StoreError::Full("namespace names are non-empty, without NUL"));
        }
        let w = self.write()?;
        w.open_table(NAMESPACES)?.insert(ns, ())?;
        w.commit()?;
        Ok(())
    }

    /// Removes library `ns` and every record and index entry of it (leaving
    /// it, `leave_namespace`).
    pub(crate) fn remove_records_of(&self, ns: &str) -> Result<(), StoreError> {
        let start = ns_prefix(ns);
        let end = after(&start);
        let w = self.write()?;
        {
            w.open_table(NAMESPACES)?.remove(ns)?;
            let mut records = w.open_table(RECORDS)?;
            let keys: Vec<Vec<u8>> = records.range(start.as_slice()..end.as_slice())?.filter_map(|e| e.ok().map(|(k, _)| k.value().to_vec())).collect();
            for k in keys {
                records.remove(k.as_slice())?;
            }
            let mut attrs = w.open_table(ATTRS)?;
            let keys: Vec<Vec<u8>> = attrs.range(start.as_slice()..end.as_slice())?.filter_map(|e| e.ok().map(|(k, _)| k.value().to_vec())).collect();
            for k in keys {
                attrs.remove(k.as_slice())?;
            }
        }
        crate::merge::drop_state_of(&w, ns)?;
        w.commit()?;
        Ok(())
    }

    /// The libraries here: those with records, and those joined that have
    /// none yet (a lazy join before anything is fetched).
    pub fn namespaces(&self) -> Result<Vec<String>, StoreError> {
        let r = self.db.begin_read()?;
        let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for e in r.open_table(NAMESPACES)?.iter()? {
            names.insert(e?.0.value().to_string());
        }
        for e in r.open_table(crate::namespaces::NS_INFO)?.iter()? {
            names.insert(e?.0.value().to_string());
        }
        Ok(names.into_iter().collect())
    }

    /// Stores (or replaces) a record and reindexes its attributes.
    pub fn put_record(&self, ns: &str, rec: &Record) -> Result<(), StoreError> {
        if rec.attrs.keys().any(|k| k.contains('\0')) {
            return Err(StoreError::Full("attribute keys may not contain NUL"));
        }
        let key = [ns_prefix(ns).as_slice(), &rec.id].concat();
        let w = self.write()?;
        {
            w.open_table(NAMESPACES)?.insert(ns, ())?;
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            if let Some(old) = records.get(key.as_slice())?.map(|v| v.value().to_vec())
                && let Ok(old) = Record::decode(&old)
            {
                for k in index_keys(ns, &old) {
                    attrs.remove(k.as_slice())?;
                }
            }
            records.insert(key.as_slice(), rec.encode().as_slice())?;
            for k in index_keys(ns, rec) {
                attrs.insert(k.as_slice(), ())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Puts (`Some`) and deletes (`None`) many records in one transaction: a
    /// merge that changed 500 records writes the view once, not 500 times
    /// (each with its own sync to disk). The touched records are logged as
    /// one change of the library in the same transaction (ADR-0040): its
    /// change count after it. Nothing to apply: the count as it is.
    pub fn apply_records(&self, ns: &str, changes: &[(RecordId, Option<Record>)]) -> Result<u64, StoreError> {
        self.apply_logged(ns, changes, false)
    }

    /// [`Self::apply_records`], the log started afresh instead of the
    /// change listed when `fresh` (too many records to list).
    fn apply_logged(&self, ns: &str, changes: &[(RecordId, Option<Record>)], fresh: bool) -> Result<u64, StoreError> {
        if changes.is_empty() {
            return self.change_count(ns);
        }
        if changes.iter().any(|(_, r)| r.as_ref().is_some_and(|r| r.attrs.keys().any(|k| k.contains('\0')))) {
            return Err(StoreError::Full("attribute keys may not contain NUL"));
        }
        let w = self.write()?;
        {
            w.open_table(NAMESPACES)?.insert(ns, ())?;
            let mut records = w.open_table(RECORDS)?;
            let mut attrs = w.open_table(ATTRS)?;
            for (id, rec) in changes {
                write_view(&mut records, &mut attrs, ns, id, rec.as_ref())?;
            }
        }
        let count = if fresh {
            crate::changes::log_fresh(&w, ns)?
        } else {
            let ids: Vec<RecordId> = changes.iter().map(|(id, _)| *id).collect();
            crate::changes::log_change(&w, ns, &ids)?
        };
        w.commit()?;
        Ok(count)
    }

    pub fn get_record(&self, ns: &str, id: &RecordId) -> Result<Option<Record>, StoreError> {
        let r = self.db.begin_read()?;
        let key = [ns_prefix(ns).as_slice(), id].concat();
        Ok(r.open_table(RECORDS)?.get(key.as_slice())?.and_then(|v| Record::decode(v.value()).ok()))
    }

    pub fn delete_record(&self, ns: &str, id: &RecordId) -> Result<bool, StoreError> {
        let key = [ns_prefix(ns).as_slice(), id].concat();
        let w = self.write()?;
        let found = {
            let mut records = w.open_table(RECORDS)?;
            let old = records.remove(key.as_slice())?.map(|v| v.value().to_vec());
            if let Some(old) = &old
                && let Ok(old) = Record::decode(old)
            {
                let mut attrs = w.open_table(ATTRS)?;
                for k in index_keys(ns, &old) {
                    attrs.remove(k.as_slice())?;
                }
            }
            old.is_some()
        };
        w.commit()?;
        Ok(found)
    }

    /// All records of a library, by ID.
    pub fn records(&self, ns: &str) -> Result<Vec<Record>, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(RECORDS)?;
        let start = ns_prefix(ns);
        let end = after(&start);
        t.range(start.as_slice()..end.as_slice())?
            .filter_map(|e| e.ok().and_then(|(_, v)| Record::decode(v.value()).ok()).map(Ok))
            .collect()
    }

    /// How many records a library has, none of them decoded.
    pub fn record_count(&self, ns: &str) -> Result<usize, StoreError> {
        let r = self.db.begin_read()?;
        let t = r.open_table(RECORDS)?;
        let start = ns_prefix(ns);
        let end = after(&start);
        Ok(t.range(start.as_slice()..end.as_slice())?.count())
    }

    /// Records matching every term, by ID.
    pub fn query(&self, ns: &str, terms: &[Term]) -> Result<Vec<Record>, StoreError> {
        let mut ids: Option<BTreeSet<RecordId>> = None;
        for t in terms {
            let found = self.term_ids(ns, t)?;
            ids = Some(match ids {
                None => found,
                Some(prev) => prev.intersection(&found).copied().collect(),
            });
            if ids.as_ref().is_some_and(|s| s.is_empty()) {
                break;
            }
        }
        let mut out = Vec::new();
        match ids {
            None => out = self.records(ns)?,
            Some(ids) => {
                for id in ids {
                    if let Some(r) = self.get_record(ns, &id)? {
                        out.push(r);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Index keys are `namespace ‖ key ‖ value ‖ record id (16)`. Values have
    /// no terminator, so a scan from a string value also passes longer strings
    /// that start with it (`a7` then `a74`): the scan is wide enough, and each
    /// key's value part (unambiguous: the ID is the last 16 bytes) is compared
    /// exactly, the same way [`Term::matches`] does.
    pub(crate) fn term_ids(&self, ns: &str, t: &Term) -> Result<BTreeSet<RecordId>, StoreError> {
        let keys = t.fallbacks();
        if keys.len() == 1 {
            return self.key_term_ids(ns, t);
        }
        // Fallbacks: each key's matches, less the records an earlier key has
        // a value for (that one decides for them), as [`Term::matches`].
        let (mut out, mut decided) = (BTreeSet::new(), BTreeSet::new());
        for (i, k) in keys.iter().enumerate() {
            out.extend(self.key_term_ids(ns, &t.on_key(k))?.into_iter().filter(|id| !decided.contains(id)));
            if i + 1 < keys.len() {
                decided.extend(self.key_term_ids(ns, &Term::Has(k.to_string()))?);
            }
        }
        Ok(out)
    }

    fn key_term_ids(&self, ns: &str, t: &Term) -> Result<BTreeSet<RecordId>, StoreError> {
        let r = self.db.begin_read()?;
        let attrs = r.open_table(ATTRS)?;
        let base = match t {
            Term::Has(k) | Term::Eq(k, _) | Term::Prefix(k, _) | Term::Range(k, ..) => attr_prefix(ns, k),
        };
        let at = |v: &[u8]| [base.as_slice(), v].concat();
        // Which value parts count, and the (inclusive) byte range holding them.
        let (lo, hi, keep): (Vec<u8>, Vec<u8>, ValueFilter) = match t {
            Term::Has(_) => (base.clone(), after(&base), Box::new(|_| true)),
            Term::Eq(_, v) => {
                let Some(sk) = sort_key(v) else { return Ok(BTreeSet::new()) };
                (at(&sk), after(&at(&sk)), Box::new(move |vb| vb == sk.as_slice()))
            }
            Term::Prefix(_, s) => {
                let p = [&[4u8][..], s.as_bytes()].concat();
                (at(&p), after(&at(&p)), Box::new(move |vb| vb.starts_with(&p)))
            }
            Term::Range(_, lo, hi, lo_incl, hi_incl) => {
                // The type of the bounds limits the range to that type.
                let tag = lo.as_ref().or(hi.as_ref()).and_then(sort_key).map(|s| s[0]).unwrap_or(0);
                let (lo, hi) = (lo.as_ref().and_then(sort_key), hi.as_ref().and_then(sort_key));
                let lo_key = at(lo.as_deref().unwrap_or(&[tag]));
                let hi_key = after(&at(hi.as_deref().unwrap_or(&[tag])));
                let (lo_incl, hi_incl) = (*lo_incl, *hi_incl);
                let keep = move |vb: &[u8]| {
                    vb.first() == Some(&tag)
                        && lo.as_deref().is_none_or(|l| if lo_incl { vb >= l } else { vb > l })
                        && hi.as_deref().is_none_or(|h| if hi_incl { vb <= h } else { vb < h })
                };
                (lo_key, hi_key, Box::new(keep))
            }
        };
        let mut out = BTreeSet::new();
        if lo >= hi {
            return Ok(out);
        }
        for e in attrs.range(lo.as_slice()..hi.as_slice())? {
            let (k, _) = e?;
            let k = k.value();
            if k.len() >= base.len() + 16 && keep(&k[base.len()..k.len() - 16]) {
                out.insert(k[k.len() - 16..].try_into().unwrap());
            }
        }
        Ok(out)
    }

    /// Replaces a library's records with a snapshot's (a followed channel's
    /// new version, or a rewrite of the view): the records that differ are
    /// logged as one change, or the log starts afresh when they are more
    /// than it keeps. Its change count after it.
    pub fn replace_namespace(&self, ns: &str, records: &[Record]) -> Result<u64, StoreError> {
        // One transaction for the whole library (a rebuild of 100,000
        // records wrote and synced each one on its own).
        let keep: BTreeMap<RecordId, &Record> = records.iter().map(|r| (r.id, r)).collect();
        let mut changes: Vec<(RecordId, Option<Record>)> =
            self.records(ns)?.into_iter().filter(|old| !keep.contains_key(&old.id)).map(|old| (old.id, None)).collect();
        for r in records {
            if self.get_record(ns, &r.id)?.as_ref() != Some(r) {
                changes.push((r.id, Some(r.clone())));
            }
        }
        let fresh = changes.len() > crate::CHANGE_LOG_MAX;
        self.apply_logged(ns, &changes, fresh)
    }
}
