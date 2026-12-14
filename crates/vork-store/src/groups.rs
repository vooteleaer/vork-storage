//! Group views (ADR-0041, Decision 2): a view's records grouped by a bucket
//! of one key (a month, a folder, an album, a person), each group with its
//! count and its first record in the view's order as representative.
//!
//! Like a live view ([`crate::Live`]), a group set is kept current from the
//! change log and answers clients a few versions behind with the ops since.

use std::collections::{BTreeSet, HashMap, VecDeque};

use vork_core::record::{Record, RecordId, Value};

use crate::views::{Filter, Order, Since, OPS_KEPT};
use crate::{SlabStore, StoreError};

/// What a record's value is grouped by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bucket {
    /// The value as is.
    Value,
    /// `2024`, `2024-08`, `2024-08-15` of an Int in ms since the epoch or of
    /// a string's leading ISO date `YYYY-MM-DD`, both UTC.
    Year,
    Month,
    Day,
    /// A path's parent folder, without a trailing slash (`/` for the root).
    Dir,
    /// The first n characters, lowercased.
    Prefix(usize),
    /// Attribute names starting with this prefix (`person:`); the group's
    /// value is the whole name. The view's keys are not used.
    Keys(String),
}

impl Bucket {
    /// `value|year|month|day|dir|prefix(N)|keys(P)`.
    pub fn parse(s: &str) -> Result<Bucket, String> {
        let s = s.trim();
        Ok(match s {
            "value" => Bucket::Value,
            "year" => Bucket::Year,
            "month" => Bucket::Month,
            "day" => Bucket::Day,
            "dir" => Bucket::Dir,
            _ => {
                if let Some(n) = s.strip_prefix("prefix(").and_then(|r| r.strip_suffix(')')) {
                    let n: usize = n.trim().parse().map_err(|_| format!("bad prefix length in {s:?}"))?;
                    if n == 0 {
                        return Err(format!("prefix length must be at least 1: {s:?}"));
                    }
                    Bucket::Prefix(n)
                } else if let Some(p) = s.strip_prefix("keys(").and_then(|r| r.strip_suffix(')')) {
                    Bucket::Keys(p.to_string())
                } else {
                    return Err(format!("unknown bucket {s:?}"));
                }
            }
        })
    }

    /// The distinct groups `r` falls in: under the first of `keys` it has
    /// (each element of a list), or by its attribute names for `Keys`.
    /// Values the bucket can't read are left out.
    fn of(&self, keys: &[String], r: &Record) -> BTreeSet<String> {
        if let Bucket::Keys(p) = self {
            return r.attrs.keys().filter(|k| k.starts_with(p.as_str())).cloned().collect();
        }
        let Some(v) = keys.iter().find_map(|k| r.attrs.get(k)) else { return BTreeSet::new() };
        match v {
            Value::List(items) => items.iter().filter_map(|v| self.render(v)).collect(),
            v => self.render(v).into_iter().collect(),
        }
    }

    fn render(&self, v: &Value) -> Option<String> {
        match self {
            Bucket::Value => plain(v),
            Bucket::Year => date_of(v).map(|(y, _, _)| format!("{y:04}")),
            Bucket::Month => date_of(v).map(|(y, m, _)| format!("{y:04}-{m:02}")),
            Bucket::Day => date_of(v).map(|(y, m, d)| format!("{y:04}-{m:02}-{d:02}")),
            Bucket::Dir => match v {
                Value::Str(p) => parent_dir(p),
                _ => None,
            },
            Bucket::Prefix(n) => plain(v).map(|s| s.to_lowercase().chars().take(*n).collect()),
            Bucket::Keys(_) => None,
        }
    }
}

/// A scalar as text; `None` for null and lists.
fn plain(v: &Value) -> Option<String> {
    Some(match v {
        Value::Null | Value::List(_) => return None,
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Str(s) => s.clone(),
        Value::Bytes(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    })
}

/// The UTC date of ms since the epoch, or of a string's leading `YYYY-MM-DD`.
fn date_of(v: &Value) -> Option<(i64, u32, u32)> {
    match v {
        Value::Int(ms) => Some(civil_from_days(ms.div_euclid(86_400_000))),
        Value::Str(s) => {
            let b = s.as_bytes();
            if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
                return None;
            }
            let digits = |r: std::ops::Range<usize>| -> Option<u32> {
                let part = &s[r];
                part.bytes().all(|c| c.is_ascii_digit()).then(|| part.parse().ok()).flatten()
            };
            let (y, m, d) = (digits(0..4)?, digits(5..7)?, digits(8..10)?);
            ((1..=12).contains(&m) && (1..=31).contains(&d)).then_some((y as i64, m, d))
        }
        _ => None,
    }
}

/// Days since 1970-01-01 to (year, month, day) in the proleptic Gregorian
/// calendar (H. Hinnant's `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// `/Music/Asia/a.flac` → `/Music/Asia`; `/a.flac` → `/`; no slash: none.
fn parent_dir(p: &str) -> Option<String> {
    let p = p.trim_end_matches('/');
    let i = p.rfind('/')?;
    Some(if i == 0 { "/".to_string() } else { p[..i].to_string() })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// The bucket as text: `2024-08`, `/Music/Asia`, `person:4f…`.
    pub value: String,
    pub count: u64,
    /// The group's first record in the view's order: `(library, id)`.
    pub first: (String, RecordId),
}

/// One step of a group set's change: positions count in the list as it
/// stands after every earlier op.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupOp {
    /// The group at this position: it replaces the one there if that has the
    /// same value, else it is inserted there.
    Upsert(usize, Group),
    Remove(usize),
}

/// A record's place in a group: its order key, library and ID.
type Member = (Vec<u8>, String, RecordId);

/// The groups of a view's records, ordered by value (as bytes), and kept
/// current from the change log.
#[derive(Debug, Clone)]
pub struct GroupSet {
    pub libs: Vec<String>,
    pub filter: Filter,
    /// The key and its fallbacks: the first a record has decides.
    pub key: Vec<String>,
    pub bucket: Bucket,
    /// Orders each group's records; its first is the representative.
    pub order: Order,
    /// Groups by value descending rather than ascending.
    pub desc: bool,
    pub groups: Vec<Group>,
    /// 1 when built; one more per catch-up that changed the groups.
    pub version: u64,
    /// Each library's change count the groups are current to.
    pub counts: HashMap<String, u64>,
    ops: VecDeque<(u64, GroupOp)>,
    /// The oldest version the ring still holds every later op for.
    complete_from: u64,
    /// Each group's records, sorted (the first is the representative).
    members: HashMap<String, BTreeSet<Member>>,
    /// Each grouped record's order key and groups.
    placed: HashMap<(String, RecordId), (Vec<u8>, BTreeSet<String>)>,
}

impl SlabStore {
    /// The records of `libs` matching `filter`, grouped by `bucket` of the
    /// first of `key` each has; groups ordered by value, `desc` or not.
    pub fn build_groups(
        &self,
        libs: &[String],
        filter: Filter,
        key: Vec<String>,
        bucket: Bucket,
        order: Order,
        desc: bool,
    ) -> Result<GroupSet, StoreError> {
        let mut set = GroupSet {
            libs: libs.to_vec(),
            filter,
            key,
            bucket,
            order,
            desc,
            groups: Vec::new(),
            version: 1,
            counts: HashMap::new(),
            ops: VecDeque::new(),
            complete_from: 1,
            members: HashMap::new(),
            placed: HashMap::new(),
        };
        for ns in libs {
            // Before reading anything: a change that lands meanwhile is then
            // replayed from the log rather than missed.
            set.counts.insert(ns.clone(), self.change_count(ns)?);
            for id in self.view_candidates(ns, &set.filter)? {
                let rec = self.get_record(ns, &id)?;
                set.place(rec, ns, id, &mut BTreeSet::new());
            }
        }
        let mut groups: Vec<Group> = set.members.keys().filter_map(|v| set.group(v)).collect();
        groups.sort_by(|a, b| set.cmp_values(&a.value, &b.value));
        set.groups = groups;
        Ok(set)
    }
}

impl GroupSet {
    /// Ops after `version`, or `Reset` when the ring no longer holds them all
    /// (or `version` is not one this set had).
    pub fn since(&self, version: u64) -> Since<GroupOp> {
        if version < self.complete_from || version > self.version {
            return Since::Reset;
        }
        Since::Ops(self.ops.iter().filter(|(v, _)| *v > version).map(|(_, op)| op.clone()).collect())
    }

    /// Brings the groups up to their libraries' change logs; whether they
    /// changed. A log that can't tell what changed rebuilds the set, and
    /// every older client must start over.
    pub fn catch_up(&mut self, store: &SlabStore) -> Result<bool, StoreError> {
        self.catch_up_reading(store, |ns, id| store.get_record(ns, id))
    }

    /// [`Self::catch_up`] with changed records read by `read` (tests make it fail).
    #[doc(hidden)]
    pub fn catch_up_reading(
        &mut self,
        store: &SlabStore,
        mut read: impl FnMut(&str, &RecordId) -> Result<Option<Record>, StoreError>,
    ) -> Result<bool, StoreError> {
        let mut changed: Vec<(String, u64, Vec<RecordId>)> = Vec::new();
        for ns in &self.libs {
            let was = self.counts.get(ns).copied().unwrap_or(0);
            let (count, ids) = store.changes_since(ns, was)?;
            if count == was {
                continue;
            }
            match ids {
                Some(ids) => changed.push((ns.clone(), count, ids)),
                None => return self.rebuild(store).map(|_| true),
            }
        }
        // Every changed record is read before the groups are touched: a read
        // that fails leaves nothing half applied, and the set is built anew.
        let mut read_all = Vec::new();
        for (ns, count, ids) in changed {
            let mut recs = Vec::with_capacity(ids.len());
            for id in ids {
                match read(&ns, &id) {
                    Ok(r) => recs.push((id, r)),
                    Err(_) => return self.rebuild(store).map(|_| true),
                }
            }
            read_all.push((ns, count, recs));
        }
        let mut touched = BTreeSet::new();
        for (ns, count, recs) in read_all {
            for (id, r) in recs {
                self.place(r, &ns, id, &mut touched);
            }
            self.counts.insert(ns, count);
        }
        let mut ops = Vec::new();
        for value in touched {
            self.update_group(&value, &mut ops);
        }
        if ops.is_empty() {
            return Ok(false);
        }
        self.version += 1;
        self.ops.extend(ops.into_iter().map(|op| (self.version, op)));
        while self.ops.len() > OPS_KEPT {
            if let Some((v, _)) = self.ops.pop_front() {
                self.complete_from = self.complete_from.max(v);
            }
        }
        Ok(true)
    }

    fn rebuild(&mut self, store: &SlabStore) -> Result<(), StoreError> {
        let set = store.build_groups(&self.libs, self.filter.clone(), self.key.clone(), self.bucket.clone(), self.order.clone(), self.desc)?;
        let version = self.version + 1;
        *self = set;
        self.version = version;
        self.complete_from = version;
        Ok(())
    }

    fn cmp_values(&self, a: &str, b: &str) -> std::cmp::Ordering {
        let c = a.as_bytes().cmp(b.as_bytes());
        if self.desc { c.reverse() } else { c }
    }

    /// A group as its members make it, `None` when it has none.
    fn group(&self, value: &str) -> Option<Group> {
        let members = self.members.get(value)?;
        let (_, ns, id) = members.first()?;
        Some(Group { value: value.to_string(), count: members.len() as u64, first: (ns.clone(), *id) })
    }

    /// Moves one record to the groups it now falls in (none if gone or
    /// filtered out), noting every group it left or joined in `touched`.
    fn place(&mut self, rec: Option<Record>, ns: &str, id: RecordId, touched: &mut BTreeSet<String>) {
        let slot = (ns.to_string(), id);
        if let Some((key, values)) = self.placed.remove(&slot) {
            let member = (key, slot.0.clone(), id);
            for v in values {
                if let Some(m) = self.members.get_mut(&v) {
                    m.remove(&member);
                    if m.is_empty() {
                        self.members.remove(&v);
                    }
                }
                touched.insert(v);
            }
        }
        let Some(r) = rec.filter(|r| self.filter.matches(r)) else { return };
        let values = self.bucket.of(&self.key, &r);
        if values.is_empty() {
            return;
        }
        let key = self.order.key_of(&r);
        for v in &values {
            self.members.entry(v.clone()).or_default().insert((key.clone(), slot.0.clone(), id));
            touched.insert(v.clone());
        }
        self.placed.insert(slot, (key, values));
    }

    /// Brings `value`'s entry in `groups` in line with its members, pushing
    /// the op that tells it (none if it didn't change).
    fn update_group(&mut self, value: &str, ops: &mut Vec<GroupOp>) {
        let now = self.group(value);
        let found = self.groups.binary_search_by(|g| self.cmp_values(&g.value, value));
        match (found, now) {
            (Ok(pos), None) => {
                self.groups.remove(pos);
                ops.push(GroupOp::Remove(pos));
            }
            (Ok(pos), Some(g)) => {
                if self.groups[pos] != g {
                    self.groups[pos] = g.clone();
                    ops.push(GroupOp::Upsert(pos, g));
                }
            }
            (Err(pos), Some(g)) => {
                self.groups.insert(pos, g.clone());
                ops.push(GroupOp::Upsert(pos, g));
            }
            (Err(_), None) => {}
        }
    }
}
