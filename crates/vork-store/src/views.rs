//! Views (ADR-0041, Decision 1): an ordered, filtered list of the records of
//! one or more libraries, built from the attribute index.
//!
//! A view's order is materialized as one byte string per record (`Entry::key`)
//! so that later changes can be placed by binary search. Per order key the
//! string holds:
//!
//! ```text
//! present, asc    01 ‖ esc(sort key) ‖ 00 00
//! present, desc   01 ‖ !(esc(sort key) ‖ 00 00)      (every byte inverted)
//! missing         02                                  (after every value, both ways)
//! ```
//!
//! `esc` turns each `00` byte into `00 01`, so the `00 00` terminator is below
//! any continuation: a value sorts before a longer one it prefixes (asc), and
//! after it once inverted (desc). Components are self-delimiting, so several
//! order keys just concatenate.

use std::collections::{BTreeSet, HashMap, VecDeque};

use vork_core::record::{Record, RecordId, Value};

use crate::db::{after, attr_prefix, index_values, ns_prefix, sort_key, ATTRS, RECORDS};
use crate::{SlabStore, StoreError, Term};

/// The AND of its groups; a group is the OR of its terms, all on one key.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Filter(pub Vec<Vec<Term>>);

fn term_key(t: &Term) -> &str {
    t.key()
}

impl Filter {
    /// Each item is a term (`type=photo`), or alternatives for one key
    /// separated by ` | ` (`type^=image/ | type=photo`). A term's key may name
    /// fallbacks, `a|b` (no spaces): the first one a record has counts.
    pub fn parse(terms: &[String]) -> Result<Filter, String> {
        let mut groups = Vec::new();
        for item in terms {
            let group = item.split(" | ").map(|t| Term::parse(t.trim())).collect::<Result<Vec<_>, _>>()?;
            if let Some(first) = group.first()
                && group.iter().any(|t| term_key(t) != term_key(first))
            {
                return Err(format!("alternatives must be on one key: {item:?}"));
            }
            groups.push(group);
        }
        Ok(Filter(groups))
    }

    pub fn matches(&self, r: &Record) -> bool {
        self.0.iter().all(|g| g.iter().any(|t| t.matches(r)))
    }
}

/// One order key: the first of `keys` a record has, ascending or descending.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderKey {
    pub keys: Vec<String>,
    pub desc: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Order(pub Vec<OrderKey>);

impl Order {
    /// Items like `"taken|mtime desc"` or `"title"` (ascending by default).
    pub fn parse(spec: &[String]) -> Result<Order, String> {
        let mut out = Vec::new();
        for item in spec {
            let item = item.trim();
            let (keys, desc) = match item.rsplit_once(char::is_whitespace) {
                Some((k, "desc")) => (k.trim(), true),
                Some((k, "asc")) => (k.trim(), false),
                _ => (item, false),
            };
            let keys: Vec<String> = keys.split('|').map(|k| k.trim().to_string()).collect();
            if keys.iter().any(|k| k.is_empty()) {
                return Err(format!("empty order key in {item:?}"));
            }
            out.push(OrderKey { keys, desc });
        }
        Ok(Order(out))
    }

    /// A record's composed sort key, as [`SlabStore::build_view`] makes it
    /// from the attribute index.
    pub fn key_of(&self, r: &Record) -> Vec<u8> {
        let mut out = Vec::new();
        for ok in &self.0 {
            let value = ok.keys.iter().find_map(|k| record_value(r, k));
            push_component(&mut out, value.flatten().as_deref(), ok.desc);
        }
        out
    }
}

/// What the index makes of `r`'s `key`: `None` if it holds no entry (the
/// next fallback key counts), else the value that orders the record (one
/// entry: it; several, a list: its first element, which may be unorderable).
fn record_value(r: &Record, key: &str) -> Option<Option<Vec<u8>>> {
    let mut vals = index_values(r.attrs.get(key)?);
    match vals.len() {
        0 => None,
        1 => Some(vals.pop()),
        _ => Some(first_value(r, key)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The composed sort bytes (see the module docs).
    pub key: Vec<u8>,
    pub ns: String,
    pub id: RecordId,
}

#[derive(Debug, Clone)]
pub struct ViewSet {
    pub libs: Vec<String>,
    pub filter: Filter,
    pub order: Order,
    /// Sorted by `(key, ns, id)`.
    pub entries: Vec<Entry>,
    /// Each library's change count when the view was built.
    pub counts: HashMap<String, u64>,
}

impl ViewSet {
    pub fn position(&self, ns: &str, id: &RecordId) -> Option<usize> {
        self.entries.iter().position(|e| e.ns == ns && e.id == *id)
    }

    /// Where `(key, ns, id)` sorts among the entries (binary search).
    pub fn insertion_point(&self, key: &[u8], ns: &str, id: &RecordId) -> usize {
        self.entries.partition_point(|e| (e.key.as_slice(), e.ns.as_str(), &e.id) < (key, ns, id))
    }

    /// The slice a window asks for, with its start position. Windows past
    /// either end are clamped, never an error.
    pub fn window(&self, w: &Window) -> (usize, &[Entry]) {
        let n = self.entries.len();
        let (start, end) = match w {
            Window::Start(pos, len) => {
                let s = (*pos).min(n);
                (s, s.saturating_add(*len).min(n))
            }
            Window::End(len) => (n.saturating_sub(*len), n),
            Window::After(a, len) => {
                let s = self.anchor_after(a);
                (s, s.saturating_add(*len).min(n))
            }
            Window::Before(a, len) => {
                let e = self.anchor_before(a);
                (e.saturating_sub(*len), e)
            }
        };
        (start, &self.entries[start..end])
    }

    /// The first position after the anchor (or where it would have been).
    fn anchor_after(&self, a: &Anchor) -> usize {
        match self.position(&a.ns, &a.id) {
            Some(p) => p + 1,
            None => a.key.as_deref().map_or(0, |k| self.insertion_point(k, &a.ns, &a.id)),
        }
    }

    /// The position of the anchor (or where it would have been): what lies
    /// before it ends here.
    fn anchor_before(&self, a: &Anchor) -> usize {
        match self.position(&a.ns, &a.id) {
            Some(p) => p,
            None => a.key.as_deref().map_or(0, |k| self.insertion_point(k, &a.ns, &a.id)),
        }
    }
}

/// A row a window is counted from, exclusive. `key` is the row's composed
/// sort key when the client knows it, so an anchor that has left the view
/// still answers from its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor {
    pub ns: String,
    pub id: RecordId,
    pub key: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Window {
    /// `(position, len)`.
    Start(usize, usize),
    /// The last `len` entries.
    End(usize),
    After(Anchor, usize),
    Before(Anchor, usize),
}

/// Whether an attribute name is asked for: an exact key, or `prefix*`.
fn key_wanted(keys: &[String], name: &str) -> bool {
    keys.iter().any(|k| match k.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => k == name,
    })
}

/// Appends one order key's component to `out`; `value` is the value's sort key.
fn push_component(out: &mut Vec<u8>, value: Option<&[u8]>, desc: bool) {
    let Some(v) = value else {
        out.push(2);
        return;
    };
    let mut body = Vec::with_capacity(v.len() + 2);
    for &b in v {
        body.push(b);
        if b == 0 {
            body.push(1);
        }
    }
    body.extend([0, 0]);
    out.push(1);
    if desc {
        out.extend(body.iter().map(|b| !b));
    } else {
        out.extend(body);
    }
}

/// A record's value for `key` as its index holds it (a list: its first element).
fn first_value(r: &Record, key: &str) -> Option<Vec<u8>> {
    match r.attrs.get(key)? {
        Value::List(items) => items.first().and_then(sort_key),
        v => sort_key(v),
    }
}

impl SlabStore {
    /// The records of `libs` matching `filter`, ordered by `order`. Candidates
    /// and order values come from the attribute index; a record is decoded
    /// only to read the first element of a list value.
    pub fn build_view(&self, libs: &[String], filter: Filter, order: Order) -> Result<ViewSet, StoreError> {
        let mut counts = HashMap::new();
        let mut entries = Vec::new();
        for ns in libs {
            // Before reading anything: a change that lands meanwhile is then
            // replayed from the log rather than missed.
            counts.insert(ns.clone(), self.change_count(ns)?);
            let candidates = self.view_candidates(ns, &filter)?;
            // Per order key and fallback: id → (value, how many index entries).
            let mut cols: Vec<Vec<HashMap<RecordId, (Vec<u8>, usize)>>> = Vec::new();
            for ok in &order.0 {
                let mut per_key = Vec::new();
                for key in &ok.keys {
                    per_key.push(self.order_values(ns, key, &candidates)?);
                }
                cols.push(per_key);
            }
            for id in candidates {
                let mut composed = Vec::new();
                for (ok, per_key) in order.0.iter().zip(&cols) {
                    let mut value = None;
                    for (key, col) in ok.keys.iter().zip(per_key) {
                        match col.get(&id) {
                            None => continue,
                            Some((v, 1)) => value = Some(v.clone()),
                            // Several index entries: a list, whose first element counts.
                            Some(_) => value = self.get_record(ns, &id)?.and_then(|r| first_value(&r, key)),
                        }
                        break;
                    }
                    push_component(&mut composed, value.as_deref(), ok.desc);
                }
                entries.push(Entry { key: composed, ns: ns.clone(), id });
            }
        }
        entries.sort_by(|a, b| (&a.key, &a.ns, a.id).cmp(&(&b.key, &b.ns, b.id)));
        Ok(ViewSet { libs: libs.to_vec(), filter, order, entries, counts })
    }

    /// A record with only the asked attributes (`prefix*` matches by prefix);
    /// its blocks whole when `with_blocks`, else none.
    pub fn project(&self, ns: &str, id: &RecordId, keys: &[String], with_blocks: bool) -> Result<Option<Record>, StoreError> {
        let Some(mut r) = self.get_record(ns, id)? else { return Ok(None) };
        r.attrs.retain(|k, _| key_wanted(keys, k));
        if !with_blocks {
            r.blocks.clear();
        }
        Ok(Some(r))
    }

    pub(crate) fn view_candidates(&self, ns: &str, filter: &Filter) -> Result<BTreeSet<RecordId>, StoreError> {
        let mut ids: Option<BTreeSet<RecordId>> = None;
        for group in &filter.0 {
            let mut found = BTreeSet::new();
            for t in group {
                found.extend(self.term_ids(ns, t)?);
            }
            ids = Some(match ids {
                None => found,
                Some(prev) => prev.intersection(&found).copied().collect(),
            });
        }
        if let Some(ids) = ids {
            return Ok(ids);
        }
        let r = self.db.begin_read()?;
        let t = r.open_table(RECORDS)?;
        let start = ns_prefix(ns);
        let end = after(&start);
        let mut out = BTreeSet::new();
        for e in t.range(start.as_slice()..end.as_slice())? {
            let (k, _) = e?;
            let k = k.value();
            if k.len() == start.len() + 16 {
                out.insert(k[k.len() - 16..].try_into().unwrap());
            }
        }
        Ok(out)
    }

    /// For the candidates that have `key`: the value (the smallest, for a list;
    /// `build_view` re-reads lists) and how many values the index holds.
    fn order_values(&self, ns: &str, key: &str, candidates: &BTreeSet<RecordId>) -> Result<HashMap<RecordId, (Vec<u8>, usize)>, StoreError> {
        let r = self.db.begin_read()?;
        let attrs = r.open_table(ATTRS)?;
        let base = attr_prefix(ns, key);
        let end = after(&base);
        let mut out: HashMap<RecordId, (Vec<u8>, usize)> = HashMap::new();
        for e in attrs.range(base.as_slice()..end.as_slice())? {
            let (k, _) = e?;
            let k = k.value();
            if k.len() < base.len() + 16 {
                continue;
            }
            let id: RecordId = k[k.len() - 16..].try_into().unwrap();
            if !candidates.contains(&id) {
                continue;
            }
            let v = k[base.len()..k.len() - 16].to_vec();
            out.entry(id).and_modify(|(_, n)| *n += 1).or_insert((v, 1));
        }
        Ok(out)
    }
}

/// One step of a view's change: positions count in the list as it stands
/// after every earlier op, so applying them in order gives the new list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Op {
    Insert(usize, String, RecordId),
    Remove(usize),
    /// The row at this position changed but kept its place.
    Update(usize, String, RecordId),
}

/// What a client at some version must do: apply these ops, or start over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since<T> {
    Ops(Vec<T>),
    Reset,
}

/// How many ops a live view keeps for clients catching up.
pub const OPS_KEPT: usize = 256;

/// A view kept current from the change log (ADR-0041, Decision 3), with
/// the latest ops for clients that are a few versions behind.
#[derive(Debug, Clone)]
pub struct Live {
    pub set: ViewSet,
    /// 1 when built; one more per catch-up that changed the list.
    pub version: u64,
    ops: VecDeque<(u64, Op)>,
    /// The oldest version the ring still holds every later op for.
    complete_from: u64,
    /// Each entry's sort key, to find it by binary search.
    keys: HashMap<(String, RecordId), Vec<u8>>,
    /// How many entries catch-ups have shifted in `entries` (what a change
    /// costs; tests read it).
    #[doc(hidden)]
    pub shifted: u64,
}

impl Live {
    pub fn new(set: ViewSet) -> Live {
        let keys = set.entries.iter().map(|e| ((e.ns.clone(), e.id), e.key.clone())).collect();
        Live { set, version: 1, ops: VecDeque::new(), complete_from: 1, keys, shifted: 0 }
    }

    /// Ops after `version`, or `Reset` when the ring no longer holds them all
    /// (or `version` is not one this view had).
    pub fn since(&self, version: u64) -> Since<Op> {
        if version < self.complete_from || version > self.version {
            return Since::Reset;
        }
        Since::Ops(self.ops.iter().filter(|(v, _)| *v > version).map(|(_, op)| op.clone()).collect())
    }

    /// Brings the view up to its libraries' change logs; whether the list
    /// changed. A log that can't tell what changed rebuilds the view, and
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
        for ns in &self.set.libs {
            let was = self.set.counts.get(ns).copied().unwrap_or(0);
            let (count, ids) = store.changes_since(ns, was)?;
            if count == was {
                continue;
            }
            match ids {
                Some(ids) => changed.push((ns.clone(), count, ids)),
                None => return self.rebuild(store).map(|_| true),
            }
        }
        // More changes than the ring keeps reset every older client anyway
        // (a library's first sync logs tens of thousands): built anew, in
        // one pass, rather than placed one by one.
        if changed.iter().map(|(_, _, ids)| ids.len()).sum::<usize>() > OPS_KEPT {
            return self.rebuild(store).map(|_| true);
        }
        // Every changed record is read before the view is touched: a read
        // that fails leaves nothing half applied. The view is then built
        // anew (clients start over) rather than retried forever.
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
        let mut ops = Vec::new();
        for (ns, count, recs) in read_all {
            for (id, r) in recs {
                self.apply_change(r, &ns, id, &mut ops);
            }
            self.set.counts.insert(ns, count);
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
        let set = store.build_view(&self.set.libs, self.set.filter.clone(), self.set.order.clone())?;
        let version = self.version + 1;
        *self = Live::new(set);
        self.version = version;
        self.complete_from = version;
        Ok(())
    }

    /// Places one changed record anew, pushing the ops that tell it. A row
    /// that keeps its place is updated where it is, and one that moves
    /// shifts only the rows between its old and new place: the cost follows
    /// the change, not the view's size.
    fn apply_change(&mut self, rec: Option<Record>, ns: &str, id: RecordId, ops: &mut Vec<Op>) {
        let new_key = rec.filter(|r| self.set.filter.matches(r)).map(|r| self.set.order.key_of(&r));
        let slot = (ns.to_string(), id);
        let old = self.keys.get(&slot).map(|k| {
            let pos = self.set.insertion_point(k, ns, &id);
            debug_assert!(self.set.entries.get(pos).is_some_and(|e| e.ns == ns && e.id == id));
            pos
        });
        match (old, new_key) {
            (None, None) => {}
            (Some(p), None) => {
                self.keys.remove(&slot);
                self.set.entries.remove(p);
                self.shifted += (self.set.entries.len() - p) as u64;
                ops.push(Op::Remove(p));
            }
            (None, Some(key)) => {
                let pos = self.set.insertion_point(&key, ns, &id);
                self.shifted += (self.set.entries.len() - pos) as u64;
                self.set.entries.insert(pos, Entry { key: key.clone(), ns: ns.to_string(), id });
                self.keys.insert(slot, key);
                ops.push(Op::Insert(pos, ns.to_string(), id));
            }
            (Some(p), Some(key)) => {
                // Where it goes once taken out: the insertion point among
                // the others (the list still holds it at `p`).
                let at = self.set.insertion_point(&key, ns, &id);
                let q = if at > p { at - 1 } else { at };
                if q > p {
                    self.set.entries[p..=q].rotate_left(1);
                } else if q < p {
                    self.set.entries[q..=p].rotate_right(1);
                }
                self.shifted += p.abs_diff(q) as u64;
                self.set.entries[q].key.clone_from(&key);
                self.keys.insert(slot, key);
                if q == p {
                    ops.push(Op::Update(p, ns.to_string(), id));
                } else {
                    ops.push(Op::Remove(p));
                    ops.push(Op::Insert(q, ns.to_string(), id));
                }
            }
        }
    }
}
