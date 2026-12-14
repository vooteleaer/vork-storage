//! Group views (ADR-0041, Decision 2): a view's records grouped by a bucket
//! of one key (a month, a folder, an album, a person), each group with its
//! count and its first record in the view's order as representative.
//!
//! Like a live view ([`crate::Live`]), a group set is kept current from the
//! change log and answers clients a few versions behind with the ops since.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use vork_core::record::{Record, RecordId, Value};

use crate::db::sort_key;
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
    /// The first n characters, lowercased; ordered by value type, then text.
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
    /// Values the bucket can't read are left out. Each group comes with its
    /// sort key (the smallest, if two values of the record render alike).
    fn of(&self, keys: &[String], r: &Record) -> BTreeMap<String, Vec<u8>> {
        let mut out = BTreeMap::new();
        if let Bucket::Keys(p) = self {
            for k in r.attrs.keys().filter(|k| k.starts_with(p.as_str())) {
                out.insert(k.clone(), k.as_bytes().to_vec());
            }
            return out;
        }
        let Some(v) = keys.iter().find_map(|k| r.attrs.get(k)) else { return out };
        let items = match v {
            Value::List(items) => items.as_slice(),
            v => std::slice::from_ref(v),
        };
        for (value, sort) in items.iter().filter_map(|v| self.render(v)) {
            match out.get_mut(&value) {
                Some(s) if *s <= sort => {}
                Some(s) => *s = sort,
                None => {
                    out.insert(value, sort);
                }
            }
        }
        out
    }

    /// A scalar's group, as text, and the key that orders the group: the
    /// index encoding of the value (ints numerically, before strings) for
    /// `Value`; its type tag and the text for `Prefix`; the text itself,
    /// already in date or path order, for the others.
    fn render(&self, v: &Value) -> Option<(String, Vec<u8>)> {
        let text = |t: String| {
            let sort = t.as_bytes().to_vec();
            (t, sort)
        };
        match self {
            Bucket::Value => Some((plain(v)?, sort_key(v)?)),
            Bucket::Year => date_of(v).map(|(y, _, _)| text(format!("{y:04}"))),
            Bucket::Month => date_of(v).map(|(y, m, _)| text(format!("{y:04}-{m:02}"))),
            Bucket::Day => date_of(v).map(|(y, m, d)| text(format!("{y:04}-{m:02}-{d:02}"))),
            Bucket::Dir => match v {
                Value::Str(p) => parent_dir(p).map(text),
                _ => None,
            },
            Bucket::Prefix(n) => {
                let tag = *sort_key(v)?.first()?;
                let t: String = plain(v)?.to_lowercase().chars().take(*n).collect();
                let sort = [&[tag][..], t.as_bytes()].concat();
                Some((t, sort))
            }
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
/// Years outside 0..=9999 are none (they would not render as four digits).
fn date_of(v: &Value) -> Option<(i64, u32, u32)> {
    match v {
        Value::Int(ms) => Some(civil_from_days(ms.div_euclid(86_400_000))).filter(|(y, _, _)| (0..=9999).contains(y)),
        Value::Str(s) => {
            // Bytes, not str slices: a multi-byte character may sit anywhere.
            let b = s.as_bytes();
            if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
                return None;
            }
            let digits = |r: std::ops::Range<usize>| -> Option<u32> {
                b[r].iter().try_fold(0u32, |n, c| c.is_ascii_digit().then(|| n * 10 + u32::from(c - b'0')))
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

/// A record's order key and its groups, each with the sort key it gave.
type Placed = (Vec<u8>, BTreeMap<String, Vec<u8>>);

/// The groups of a view's records, ordered like rows by their values (see
/// [`Bucket`] for each bucket's sort key, ties by the text), and kept current
/// from the change log.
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
    /// Each group's members' sort keys, counted: the smallest orders the
    /// group (values of different types may render alike).
    sorts: HashMap<String, BTreeMap<Vec<u8>, u64>>,
    /// The sort key each group in `groups` was placed by.
    listed: HashMap<String, Vec<u8>>,
    /// Each grouped record's order key and groups with their sort keys.
    placed: HashMap<(String, RecordId), Placed>,
    /// How many group memberships catch-ups have taken out or put in (what
    /// a change costs; tests read it).
    #[doc(hidden)]
    pub moved: u64,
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
            sorts: HashMap::new(),
            listed: HashMap::new(),
            placed: HashMap::new(),
            moved: 0,
        };
        for ns in libs {
            // Before reading anything: a change that lands meanwhile is then
            // replayed from the log rather than missed.
            set.counts.insert(ns.clone(), self.change_count(ns)?);
            for id in self.view_candidates(ns, &set.filter)? {
                let rec = self.get_record(ns, &id)?;
                set.place(rec, ns, id, &mut BTreeSet::new(), &mut BTreeSet::new());
            }
        }
        let mut groups: Vec<(Vec<u8>, Group)> =
            set.members.keys().filter_map(|v| Some((set.sort_of(v)?, set.group(v)?))).collect();
        groups.sort_by(|a, b| set.cmp_groups((&a.0, &a.1.value), (&b.0, &b.1.value)));
        set.listed = groups.iter().map(|(s, g)| (g.value.clone(), s.clone())).collect();
        set.groups = groups.into_iter().map(|(_, g)| g).collect();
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
        // More changes than the ring keeps reset every older client anyway:
        // built anew, in one pass, rather than placed one by one.
        if changed.iter().map(|(_, _, ids)| ids.len()).sum::<usize>() > OPS_KEPT {
            return self.rebuild(store).map(|_| true);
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
        let mut refresh = BTreeSet::new();
        for (ns, count, recs) in read_all {
            for (id, r) in recs {
                self.place(r, &ns, id, &mut touched, &mut refresh);
            }
            self.counts.insert(ns, count);
        }
        let mut ops = Vec::new();
        for value in touched {
            let force = refresh.contains(&value);
            self.update_group(&value, force, &mut ops);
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

    /// Groups compare by sort key, then by text; `desc` reverses both.
    fn cmp_groups(&self, a: (&[u8], &str), b: (&[u8], &str)) -> std::cmp::Ordering {
        let c = (a.0, a.1.as_bytes()).cmp(&(b.0, b.1.as_bytes()));
        if self.desc { c.reverse() } else { c }
    }

    /// The key that orders a group now: its members' smallest.
    fn sort_of(&self, value: &str) -> Option<Vec<u8>> {
        self.sorts.get(value)?.keys().next().cloned()
    }

    /// Where a group with this sort key and value sits (or would) in `groups`.
    fn search(&self, sort: &[u8], value: &str) -> Result<usize, usize> {
        self.groups.binary_search_by(|g| {
            let gs = self.listed.get(&g.value).map(Vec::as_slice).unwrap_or_default();
            self.cmp_groups((gs, &g.value), (sort, value))
        })
    }

    /// A group as its members make it, `None` when it has none.
    fn group(&self, value: &str) -> Option<Group> {
        let members = self.members.get(value)?;
        let (_, ns, id) = members.first()?;
        Some(Group { value: value.to_string(), count: members.len() as u64, first: (ns.clone(), *id) })
    }

    /// Moves one record to the groups it now falls in (none if gone or
    /// filtered out), noting every group it left or joined in `touched`, and
    /// in `refresh` the groups it was the representative of (its own keys
    /// may have changed even where the group's numbers didn't).
    /// A record whose order key and groups are unchanged stays where it is:
    /// only the groups it represents are refreshed.
    fn place(&mut self, rec: Option<Record>, ns: &str, id: RecordId, touched: &mut BTreeSet<String>, refresh: &mut BTreeSet<String>) {
        let slot = (ns.to_string(), id);
        let now: Option<Placed> = rec
            .filter(|r| self.filter.matches(r))
            .map(|r| (self.order.key_of(&r), self.bucket.of(&self.key, &r)))
            .filter(|(_, values)| !values.is_empty());
        if let Some(now) = &now
            && let Some(was) = self.placed.get(&slot)
            && was == now
        {
            let member = (now.0.clone(), slot.0.clone(), id);
            for v in now.1.keys() {
                if self.members.get(v).and_then(|m| m.first()) == Some(&member) {
                    refresh.insert(v.clone());
                    touched.insert(v.clone());
                }
            }
            return;
        }
        if let Some((key, values)) = self.placed.remove(&slot) {
            let member = (key, slot.0.clone(), id);
            for (v, sort) in values {
                if let Some(m) = self.members.get_mut(&v) {
                    if m.first() == Some(&member) {
                        refresh.insert(v.clone());
                    }
                    m.remove(&member);
                    self.moved += 1;
                    if m.is_empty() {
                        self.members.remove(&v);
                    }
                }
                if let Some(s) = self.sorts.get_mut(&v) {
                    if let Some(n) = s.get_mut(&sort) {
                        *n -= 1;
                        if *n == 0 {
                            s.remove(&sort);
                        }
                    }
                    if s.is_empty() {
                        self.sorts.remove(&v);
                    }
                }
                touched.insert(v);
            }
        }
        let Some((key, values)) = now else { return };
        for (v, sort) in &values {
            self.members.entry(v.clone()).or_default().insert((key.clone(), slot.0.clone(), id));
            self.moved += 1;
            *self.sorts.entry(v.clone()).or_default().entry(sort.clone()).or_default() += 1;
            touched.insert(v.clone());
        }
        self.placed.insert(slot, (key, values));
    }

    /// Brings `value`'s entry in `groups` in line with its members, pushing
    /// the ops that tell it: none if it didn't change, unless `force` (its
    /// representative changed in place).
    fn update_group(&mut self, value: &str, force: bool, ops: &mut Vec<GroupOp>) {
        let now = self.group(value).zip(self.sort_of(value));
        // A listed group sits in `groups` at its sort key; should that ever
        // not hold, it is found by value, or taken as not listed (never a
        // panic: a panic would break the view for every handle on it).
        let old = self.listed.get(value).cloned().and_then(|s| {
            let pos = self.search(&s, value).ok().or_else(|| self.groups.iter().position(|g| g.value == value));
            Some((pos?, s))
        });
        if old.is_none() {
            self.listed.remove(value);
        }
        match (old, now) {
            (None, None) => {}
            (Some((pos, _)), None) => {
                self.groups.remove(pos);
                self.listed.remove(value);
                ops.push(GroupOp::Remove(pos));
            }
            (Some((pos, s)), Some((g, sort))) if s == sort => {
                if force || self.groups[pos] != g {
                    self.groups[pos] = g.clone();
                    ops.push(GroupOp::Upsert(pos, g));
                }
            }
            (old, Some((g, sort))) => {
                // New, or its sort key changed: (re)placed where it now sorts.
                if let Some((pos, _)) = old {
                    self.groups.remove(pos);
                    self.listed.remove(value);
                    ops.push(GroupOp::Remove(pos));
                }
                let pos = self.search(&sort, value).unwrap_or_else(|p| p);
                self.groups.insert(pos, g.clone());
                self.listed.insert(value.to_string(), sort);
                ops.push(GroupOp::Upsert(pos, g));
            }
        }
    }
}
