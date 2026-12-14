//! Live views kept by vorkd (ADR-0041): the open views and group views,
//! shared by every client that opens the same definition, each kept current
//! from the change log when asked, and dropped when no one has asked for a
//! while.
//!
//! The registry knows nothing of apps: every method takes `may_read`, which
//! says whether the caller may read a library, and checks it on each of the
//! view's libraries on every call (an app can't reach another's view of a
//! library it can't read). Store work runs under the view's own lock; the
//! async callers run it in `spawn_blocking`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use libvork::{GroupOpView, GroupRow, Request, Response, ViewOp, ViewRow, WindowSpec};
use tokio::sync::Notify;
use vork_core::record::RecordId;
use vork_store::{Anchor, Bucket, Filter, GroupOp, GroupSet, Live, Op, Order, Since, SlabStore, Window};

use super::{hex, parse_record_id, view};

/// How often the sweeper looks, and how long a view may go untouched.
pub const SWEEP_EVERY: Duration = Duration::from_secs(30);
pub const IDLE_LIMIT: Duration = Duration::from_secs(120);

const NO_SUCH_VIEW: &str = "no such view";

/// Builds a new view's contents over its libraries.
type Build<'a> = Box<dyn FnOnce(&[String]) -> Result<Kind, String> + 'a>;

enum Kind {
    Rows(Live),
    Groups(GroupSet),
}

/// An open view's fixed parts, read without waiting for its store work,
/// and the entry itself behind its own lock.
pub struct Slot {
    def: String,
    libs: Vec<String>,
    groups: bool,
    entry: Mutex<Entry>,
}

/// One open view. `keys`/`blocks` are what its rows carry: the union of what
/// its openers asked for (rows may carry more keys than one asked).
pub struct Entry {
    kind: Kind,
    keys: Vec<String>,
    blocks: bool,
    /// Opens not yet closed: closed by all, the view goes.
    opens: u32,
    last_touch: Instant,
}

pub struct Views {
    /// Ids come from `next` and are never reused: a view swept or closed
    /// answers "no such view", and its clients open it again.
    by_id: Mutex<HashMap<u64, Arc<Slot>>>,
    /// Canonical definition → id, so the same view is built once.
    by_def: Mutex<HashMap<String, u64>>,
    next: AtomicU64,
}

/// `-taken` → `taken desc` (the API's shorthand), else as is.
fn order_items(order: &[String]) -> Vec<String> {
    order
        .iter()
        .map(|o| match o.trim().strip_prefix('-') {
            Some(k) => format!("{} desc", k.trim()),
            None => o.trim().to_string(),
        })
        .collect()
}

/// Empty asks for every attribute.
fn keys_or_all(keys: Vec<String>) -> Vec<String> {
    if keys.is_empty() { vec!["*".to_string()] } else { keys }
}

/// The union of two key lists (`*` covers all).
fn merge_keys(have: &mut Vec<String>, more: &[String]) {
    if have.iter().any(|k| k == "*") {
        return;
    }
    if more.iter().any(|k| k == "*") {
        *have = vec!["*".to_string()];
        return;
    }
    for k in more {
        if !have.contains(k) {
            have.push(k.clone());
        }
    }
}

fn libraries(mut libs: Vec<String>) -> Result<Vec<String>, String> {
    libs.sort();
    libs.dedup();
    if libs.is_empty() {
        return Err("a view needs at least one library".into());
    }
    Ok(libs)
}

fn check(libs: &[String], may_read: &dyn Fn(&str) -> bool) -> Result<(), String> {
    match libs.iter().find(|ns| !may_read(ns)) {
        Some(ns) => Err(format!("may not use library {ns}")),
        None => Ok(()),
    }
}

fn to_usize(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn window(w: WindowSpec) -> Result<Window, String> {
    Ok(match w {
        WindowSpec::Start { pos, len } => Window::Start(to_usize(pos), to_usize(len)),
        WindowSpec::End { len } => Window::End(to_usize(len)),
        WindowSpec::After { library, id, len, key } => Window::After(Anchor { ns: library, id: parse_record_id(&id)?, key }, to_usize(len)),
        WindowSpec::Before { library, id, len, key } => Window::Before(Anchor { ns: library, id: parse_record_id(&id)?, key }, to_usize(len)),
    })
}

/// A record's row, projected; a record gone meanwhile shows as its id alone.
fn row(store: &SlabStore, ns: &str, id: &RecordId, key: Vec<u8>, keys: &[String], blocks: bool) -> Result<ViewRow, String> {
    let record = match store.project(ns, id, keys, blocks).map_err(|e| e.to_string())? {
        Some(r) => view(&r),
        None => libvork::RecordView { id: hex(id), attrs: vec![], blocks: vec![] },
    };
    Ok(ViewRow { library: ns.to_string(), record, key })
}

fn group_row(store: &SlabStore, set: &GroupSet, g: &vork_store::Group, keys: &[String], blocks: bool) -> Result<GroupRow, String> {
    let (ns, id) = &g.first;
    let key = store.get_record(ns, id).map_err(|e| e.to_string())?.map(|r| set.order.key_of(&r)).unwrap_or_default();
    Ok(GroupRow { value: g.value.clone(), count: g.count, first: row(store, ns, id, key, keys, blocks)? })
}

/// The groups a window asks for, with the start position; an anchor is the
/// group whose first record it names (none found: from the start).
fn group_window(set: &GroupSet, w: &Window) -> (usize, usize) {
    let n = set.groups.len();
    let find = |a: &Anchor| set.groups.iter().position(|g| g.first.0 == a.ns && g.first.1 == a.id);
    match w {
        Window::Start(pos, len) => {
            let s = (*pos).min(n);
            (s, s.saturating_add(*len).min(n))
        }
        Window::End(len) => (n.saturating_sub(*len), n),
        Window::After(a, len) => {
            let s = find(a).map_or(0, |p| p + 1);
            (s, s.saturating_add(*len).min(n))
        }
        Window::Before(a, len) => {
            let e = find(a).unwrap_or(0);
            (e.saturating_sub(*len), e)
        }
    }
}

impl Entry {
    fn answer(&self, store: &SlabStore, id: u64, w: &Window) -> Result<Response, String> {
        match &self.kind {
            Kind::Rows(live) => {
                let (start, entries) = live.set.window(w);
                let rows = entries.iter().map(|e| row(store, &e.ns, &e.id, e.key.clone(), &self.keys, self.blocks)).collect::<Result<_, _>>()?;
                Ok(Response::View { view: id, version: live.version, total: live.set.entries.len() as u64, start: start as u64, rows })
            }
            Kind::Groups(set) => {
                let (start, end) = group_window(set, w);
                let groups = set.groups[start..end].iter().map(|g| group_row(store, set, g, &self.keys, self.blocks)).collect::<Result<_, _>>()?;
                Ok(Response::Groups { view: id, version: set.version, total: set.groups.len() as u64, start: start as u64, groups })
            }
        }
    }

    fn catch_up(&mut self, store: &SlabStore) -> Result<(), String> {
        match &mut self.kind {
            Kind::Rows(live) => live.catch_up(store),
            Kind::Groups(set) => set.catch_up(store),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    fn version(&self) -> u64 {
        match &self.kind {
            Kind::Rows(live) => live.version,
            Kind::Groups(set) => set.version,
        }
    }

    /// The ops since `version` (none: start over). A row comes with an op
    /// only where its position lies inside the window `w` of the list now.
    fn changed(&self, store: &SlabStore, version: u64, w: &Window) -> Result<Response, String> {
        match &self.kind {
            Kind::Rows(live) => {
                let total = live.set.entries.len() as u64;
                let ops = match live.since(version) {
                    Since::Reset => None,
                    Since::Ops(ops) => {
                        let (start, slice) = live.set.window(w);
                        let inside = |p: usize| p >= start && p < start + slice.len();
                        let fill = |p: usize, ns: &str, id: &RecordId| -> Result<Option<ViewRow>, String> {
                            if !inside(p) {
                                return Ok(None);
                            }
                            // Its key as the list holds it now (none: it left again later).
                            let Some(pos) = live.set.position(ns, id) else { return Ok(None) };
                            row(store, ns, id, live.set.entries[pos].key.clone(), &self.keys, self.blocks).map(Some)
                        };
                        let mut out = Vec::with_capacity(ops.len());
                        for op in ops {
                            out.push(match op {
                                Op::Insert(p, ns, id) => ViewOp::Insert { pos: p as u64, row: fill(p, &ns, &id)? },
                                Op::Update(p, ns, id) => ViewOp::Update { pos: p as u64, row: fill(p, &ns, &id)? },
                                Op::Remove(p) => ViewOp::Remove { pos: p as u64 },
                            });
                        }
                        Some(out)
                    }
                };
                Ok(Response::ViewChanged { version: live.version, total, ops })
            }
            Kind::Groups(set) => {
                let total = set.groups.len() as u64;
                let ops = match set.since(version) {
                    Since::Reset => None,
                    Since::Ops(ops) => Some(
                        ops.into_iter()
                            .map(|op| {
                                Ok(match op {
                                    GroupOp::Upsert(p, g) => GroupOpView::Upsert { pos: p as u64, group: group_row(store, set, &g, &self.keys, self.blocks)? },
                                    GroupOp::Remove(p) => GroupOpView::Remove { pos: p as u64 },
                                })
                            })
                            .collect::<Result<Vec<_>, String>>()?,
                    ),
                };
                Ok(Response::GroupsChanged { version: set.version, total, ops })
            }
        }
    }
}

impl Default for Views {
    fn default() -> Self {
        Self::new()
    }
}

impl Views {
    pub fn new() -> Views {
        Views { by_id: Mutex::new(HashMap::new()), by_def: Mutex::new(HashMap::new()), next: AtomicU64::new(1) }
    }

    /// The libraries of view `id`, if it is open.
    pub fn libraries(&self, id: u64) -> Option<Vec<String>> {
        Some(self.by_id.lock().unwrap().get(&id)?.libs.clone())
    }

    /// Opens (or joins) a view or group view: `req` is a `ViewOpen` or a
    /// `GroupOpen`. Answers its first window.
    pub fn open(&self, store: &SlabStore, req: Request, may_read: &dyn Fn(&str) -> bool) -> Result<Response, String> {
        let (libs, def, keys, blocks, w, build): (_, _, _, _, _, Build) = match req {
            Request::ViewOpen { libraries: libs, terms, order, keys, blocks, window: w } => {
                let libs = libraries(libs)?;
                let order = order_items(&order);
                let filter = Filter::parse(&terms)?;
                let parsed = Order::parse(&order)?;
                let def = format!("rows\n{:?}\n{:?}\n{:?}", libs, terms, order);
                let build = Box::new(move |libs: &[String]| store.build_view(libs, filter, parsed).map(|s| Kind::Rows(Live::new(s))).map_err(|e| e.to_string()));
                (libs, def, keys, blocks, w, build as Build)
            }
            Request::GroupOpen { libraries: libs, terms, key, bucket, order, desc, keys, window: w } => {
                let libs = libraries(libs)?;
                let order = order_items(&order);
                let filter = Filter::parse(&terms)?;
                let parsed = Order::parse(&order)?;
                let b = Bucket::parse(&bucket)?;
                let key: Vec<String> = key.split('|').map(|k| k.trim().to_string()).collect();
                if key.iter().any(|k| k.is_empty()) && !matches!(b, Bucket::Keys(_)) {
                    return Err("a group view needs a key".into());
                }
                let def = format!("groups\n{:?}\n{:?}\n{:?}\n{}\n{:?}\n{}", libs, terms, key, bucket.trim(), order, desc);
                let build = Box::new(move |libs: &[String]| {
                    store.build_groups(libs, filter, key, b, parsed, desc).map(Kind::Groups).map_err(|e| e.to_string())
                });
                (libs, def, keys, false, w, build as Build)
            }
            _ => return Err("not a view request".into()),
        };
        check(&libs, may_read)?;
        let w = window(w)?;
        let keys = keys_or_all(keys);
        // Open already: joined, caught up.
        let open = self.by_def.lock().unwrap().get(&def).copied();
        if let Some(id) = open
            && let Some(slot) = self.by_id.lock().unwrap().get(&id).cloned()
        {
            let mut e = slot.entry.lock().unwrap();
            e.opens += 1;
            e.last_touch = Instant::now();
            merge_keys(&mut e.keys, &keys);
            e.blocks |= blocks;
            e.catch_up(store)?;
            return e.answer(store, id, &w);
        }
        let groups = matches!(def.split('\n').next(), Some("groups"));
        let kind = build(&libs)?;
        let entry = Mutex::new(Entry { kind, keys: keys.clone(), blocks, opens: 1, last_touch: Instant::now() });
        let slot = Arc::new(Slot { def: def.clone(), libs, groups, entry });
        // Another open of it may have won meanwhile: then that one is joined.
        let mut by_def = self.by_def.lock().unwrap();
        let mut by_id = self.by_id.lock().unwrap();
        if let Some(other) = by_def.get(&def).and_then(|id| by_id.get(id).map(|e| (*id, e.clone()))) {
            drop((by_id, by_def));
            let (id, other) = other;
            let mut e = other.entry.lock().unwrap();
            e.opens += 1;
            e.last_touch = Instant::now();
            merge_keys(&mut e.keys, &keys);
            e.blocks |= blocks;
            e.catch_up(store)?;
            return e.answer(store, id, &w);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        by_def.insert(def, id);
        by_id.insert(id, slot.clone());
        drop((by_id, by_def));
        let e = slot.entry.lock().unwrap();
        e.answer(store, id, &w)
    }

    /// View `id`, checked: the caller may read all its libraries, and it is
    /// of the kind asked for (`groups` or rows).
    fn slot(&self, id: u64, groups: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Arc<Slot>, String> {
        let slot = self.by_id.lock().unwrap().get(&id).cloned().ok_or(NO_SUCH_VIEW)?;
        check(&slot.libs, may_read)?;
        if slot.groups != groups {
            return Err(if groups { "not a group view".into() } else { "not a row view".into() });
        }
        Ok(slot)
    }

    /// Another window of view `id`, caught up first.
    pub fn read(&self, store: &SlabStore, id: u64, w: WindowSpec, groups: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Response, String> {
        let w = window(w)?;
        let slot = self.slot(id, groups, may_read)?;
        let mut e = slot.entry.lock().unwrap();
        e.last_touch = Instant::now();
        e.catch_up(store)?;
        e.answer(store, id, &w)
    }

    /// Catches view `id` up; if it is past `version` (or `last`), what
    /// changed since, else none.
    #[allow(clippy::too_many_arguments)]
    pub fn poll(&self, store: &SlabStore, id: u64, version: u64, w: &WindowSpec, groups: bool, last: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Option<Response>, String> {
        let w = window(w.clone())?;
        let slot = self.slot(id, groups, may_read)?;
        let mut e = slot.entry.lock().unwrap();
        e.last_touch = Instant::now();
        e.catch_up(store)?;
        if e.version() == version && !last {
            return Ok(None);
        }
        e.changed(store, version, &w).map(Some)
    }

    /// Waits, for at most `timeout`, until view `id` is past `version`,
    /// looking again whenever `changed` wakes; then answers what changed
    /// (nothing, at the end of the wait). Store work runs off the runtime.
    #[allow(clippy::too_many_arguments)]
    pub async fn wait(
        self: &Arc<Self>,
        store: &Arc<SlabStore>,
        changed: &Notify,
        id: u64,
        version: u64,
        w: WindowSpec,
        groups: bool,
        timeout: Duration,
        may_read: &(dyn Fn(&str) -> bool + Sync),
    ) -> Result<Response, String> {
        let deadline = tokio::time::Instant::now() + timeout;
        // Rights don't change during a wait; checked once, with the caller's closure.
        self.slot(id, groups, may_read)?;
        loop {
            // Registered before looking, so a change in between isn't missed.
            let notified = changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let last = tokio::time::Instant::now() >= deadline;
            let (views, st, w2) = (self.clone(), store.clone(), w.clone());
            let polled = tokio::task::spawn_blocking(move || views.poll(&st, id, version, &w2, groups, last, &|_| true))
                .await
                .map_err(|e| format!("view work failed: {e}"))??;
            if let Some(r) = polled {
                return Ok(r);
            }
            let _ = tokio::time::timeout_at(deadline, notified).await;
        }
    }

    /// One opener is done with view `id`; the last one's close drops it.
    pub fn close(&self, id: u64, may_read: &dyn Fn(&str) -> bool) -> Result<(), String> {
        let slot = self.by_id.lock().unwrap().get(&id).cloned().ok_or(NO_SUCH_VIEW)?;
        check(&slot.libs, may_read)?;
        let gone = {
            let mut e = slot.entry.lock().unwrap();
            e.opens = e.opens.saturating_sub(1);
            e.last_touch = Instant::now();
            e.opens == 0
        };
        if gone {
            self.remove(id, &slot.def);
        }
        Ok(())
    }

    fn remove(&self, id: u64, def: &str) {
        let mut by_def = self.by_def.lock().unwrap();
        if by_def.get(def) == Some(&id) {
            by_def.remove(def);
        }
        self.by_id.lock().unwrap().remove(&id);
    }

    /// Drops the views untouched for `idle` (a view busy now is in use).
    pub fn sweep(&self, idle: Duration) {
        let all: Vec<(u64, Arc<Slot>)> = self.by_id.lock().unwrap().iter().map(|(id, s)| (*id, s.clone())).collect();
        for (id, slot) in all {
            let idle_now = match slot.entry.try_lock() {
                Ok(e) => e.last_touch.elapsed() >= idle,
                Err(_) => false,
            };
            if idle_now {
                self.remove(id, &slot.def);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use libvork::{GroupOpView, Request, Response, ViewOp, WindowSpec};
    use tokio::sync::Notify;
    use vork_core::record::{Record, Value};
    use vork_store::SlabStore;

    struct TempStore(std::path::PathBuf, Arc<SlabStore>);

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn store(name: &str) -> TempStore {
        let dir = std::env::temp_dir().join(format!("vorkd-views-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut st = SlabStore::open(&dir).unwrap();
        st.set_sync(false);
        TempStore(dir, Arc::new(st))
    }

    fn put(st: &SlabStore, ns: &str, id: u8, attrs: &[(&str, Value)]) {
        let r = Record { id: [id; 16], attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect::<BTreeMap<_, _>>(), blocks: vec![] };
        st.apply_records(ns, &[(r.id, Some(r))]).unwrap();
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn all(_: &str) -> bool {
        true
    }

    fn open_photos(views: &Views, st: &SlabStore, libs: &[&str]) -> Result<Response, String> {
        let req = Request::ViewOpen {
            libraries: strs(libs),
            terms: vec![],
            order: strs(&["taken desc"]),
            keys: strs(&["taken"]),
            blocks: false,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        views.open(st, req, &all)
    }

    fn view_of(r: &Response) -> (u64, u64, u64) {
        match r {
            Response::View { view, version, total, .. } => (*view, *version, *total),
            r => panic!("not a view: {r:?}"),
        }
    }

    #[tokio::test]
    async fn view_open_read_and_wait_sees_an_insert() {
        let t = store("insert");
        let st = t.1.clone();
        put(&st, "p", 1, &[("taken", Value::Int(10))]);
        put(&st, "p", 2, &[("taken", Value::Int(20))]);
        let views = Arc::new(Views::new());
        let (id, version, total) = view_of(&open_photos(&views, &st, &["p"]).unwrap());
        assert_eq!(total, 2);
        let changed = Arc::new(Notify::new());
        let (st2, ch2) = (st.clone(), changed.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            put(&st2, "p", 3, &[("taken", Value::Int(30)), ("other", Value::Int(1))]);
            ch2.notify_waiters();
        });
        let window = WindowSpec::Start { pos: 0, len: 10 };
        let r = views.wait(&st, &changed, id, version, window, false, Duration::from_secs(10), &all).await.unwrap();
        let Response::ViewChanged { version: v2, total: t2, ops: Some(ops) } = r else { panic!("{r:?}") };
        assert!(v2 > version);
        assert_eq!(t2, total + 1);
        assert_eq!(ops.len(), 1);
        let ViewOp::Insert { pos: 0, row: Some(row) } = &ops[0] else { panic!("{ops:?}") };
        assert_eq!(row.library, "p");
        assert_eq!(row.record.id, "03".repeat(16));
        // Only the asked keys.
        assert_eq!(row.record.attrs.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["taken"]);
        // A read sees it first.
        let r = views.read(&st, id, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap();
        let Response::View { rows, total, start, .. } = r else { panic!() };
        assert_eq!((total, start), (3, 0));
        assert_eq!(rows[0].record.id, "03".repeat(16));
        // An insert outside the window comes without its row.
        put(&st, "p", 4, &[("taken", Value::Int(1))]);
        let r = views.wait(&st, &changed, id, v2, WindowSpec::Start { pos: 0, len: 2 }, false, Duration::from_secs(1), &all).await.unwrap();
        let Response::ViewChanged { ops: Some(ops), .. } = r else { panic!("{r:?}") };
        assert_eq!(ops, [ViewOp::Insert { pos: 3, row: None }]);
    }

    #[tokio::test]
    async fn view_wait_times_out_with_no_ops() {
        let t = store("timeout");
        let st = t.1.clone();
        put(&st, "p", 1, &[("taken", Value::Int(10))]);
        let views = Arc::new(Views::new());
        let (id, version, _) = view_of(&open_photos(&views, &st, &["p"]).unwrap());
        let r = views.wait(&st, &Notify::new(), id, version, WindowSpec::Start { pos: 0, len: 10 }, false, Duration::from_millis(50), &all).await.unwrap();
        let Response::ViewChanged { version: v, total: 1, ops: Some(ops) } = r else { panic!("{r:?}") };
        assert_eq!(v, version);
        assert!(ops.is_empty());
    }

    #[test]
    fn view_needs_read_on_every_library() {
        let t = store("rights");
        let st = &t.1;
        put(st, "a", 1, &[("taken", Value::Int(10))]);
        put(st, "b", 2, &[("taken", Value::Int(20))]);
        let views = Views::new();
        let only_a = |ns: &str| ns == "a";
        let req = Request::ViewOpen {
            libraries: strs(&["a", "b"]),
            terms: vec![],
            order: strs(&["taken desc"]),
            keys: vec![],
            blocks: false,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        assert!(views.open(st, req, &only_a).is_err());
        // Another's view of both, reached by its id: refused too.
        let (id, version, _) = view_of(&open_photos(&views, st, &["a", "b"]).unwrap());
        assert!(views.read(st, id, WindowSpec::Start { pos: 0, len: 10 }, false, &only_a).is_err());
        assert!(views.poll(st, id, version, &WindowSpec::Start { pos: 0, len: 10 }, false, true, &only_a).is_err());
        assert!(views.close(id, &only_a).is_err());
        assert_eq!(views.libraries(id), Some(strs(&["a", "b"])));
        assert!(views.read(st, id, WindowSpec::Start { pos: 0, len: 10 }, false, &all).is_ok());
    }

    #[test]
    fn same_definition_shares_one_view() {
        let t = store("share");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10))]);
        let views = Views::new();
        let (a, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        let (b, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        assert_eq!(a, b);
        // Another order is another view.
        let req = Request::ViewOpen {
            libraries: strs(&["p"]),
            terms: vec![],
            order: strs(&["taken"]),
            keys: vec![],
            blocks: false,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        let (c, ..) = view_of(&views.open(st, req, &all).unwrap());
        assert_ne!(a, c);
        // Shared: closed once, it stays for the other opener; closed again, gone.
        views.close(a, &all).unwrap();
        assert!(views.read(st, a, WindowSpec::Start { pos: 0, len: 1 }, false, &all).is_ok());
        views.close(a, &all).unwrap();
        assert_eq!(views.read(st, a, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap_err(), "no such view");
        // A new open never reuses an id.
        let (d, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        assert!(d != a && d != c);
    }

    #[test]
    fn idle_view_is_dropped() {
        let t = store("idle");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10))]);
        let views = Views::new();
        let (id, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        views.sweep(Duration::from_secs(120));
        assert!(views.read(st, id, WindowSpec::Start { pos: 0, len: 1 }, false, &all).is_ok());
        views.sweep(Duration::ZERO);
        assert_eq!(views.read(st, id, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap_err(), "no such view");
        assert_eq!(views.libraries(id), None);
    }

    #[tokio::test]
    async fn group_wait_sees_a_count_change() {
        let t = store("groups");
        let st = t.1.clone();
        put(&st, "p", 1, &[("album", Value::Str("x".into())), ("track", Value::Int(1))]);
        put(&st, "p", 2, &[("album", Value::Str("y".into())), ("track", Value::Int(1))]);
        let views = Arc::new(Views::new());
        let req = Request::GroupOpen {
            libraries: strs(&["p"]),
            terms: vec![],
            key: "album".into(),
            bucket: "value".into(),
            order: strs(&["track"]),
            desc: false,
            keys: strs(&["album"]),
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        let r = views.open(&st, req.clone(), &all).unwrap();
        let Response::Groups { view: id, version, total: 2, start: 0, groups } = r else { panic!("{r:?}") };
        assert_eq!(groups.iter().map(|g| (g.value.as_str(), g.count)).collect::<Vec<_>>(), [("x", 1), ("y", 1)]);
        assert_eq!(groups[0].first.record.id, "01".repeat(16));
        // The same group definition is shared, and a group id is not a row view.
        let Response::Groups { view: again, .. } = views.open(&st, req, &all).unwrap() else { panic!() };
        assert_eq!(again, id);
        assert!(views.read(&st, id, WindowSpec::Start { pos: 0, len: 1 }, false, &all).is_err());

        let changed = Arc::new(Notify::new());
        let (st2, ch2) = (st.clone(), changed.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            put(&st2, "p", 3, &[("album", Value::Str("y".into())), ("track", Value::Int(0))]);
            ch2.notify_waiters();
        });
        let r = views.wait(&st, &changed, id, version, WindowSpec::Start { pos: 0, len: 10 }, true, Duration::from_secs(10), &all).await.unwrap();
        let Response::GroupsChanged { version: v2, total: 2, ops: Some(ops) } = r else { panic!("{r:?}") };
        assert!(v2 > version);
        assert_eq!(ops.len(), 1);
        let GroupOpView::Upsert { pos: 1, group } = &ops[0] else { panic!("{ops:?}") };
        assert_eq!((group.value.as_str(), group.count), ("y", 2));
        // The new first of y (track 0).
        assert_eq!(group.first.record.id, "03".repeat(16));
        assert_eq!(group.first.library, "p");
    }
}
