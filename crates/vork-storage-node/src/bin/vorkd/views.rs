//! Live views kept by vorkd (ADR-0041). Each open is a handle of its own,
//! with its own id, projection (`keys`, `blocks`) and idle time; handles of
//! the same definition share one live state, kept current from the change
//! log when asked and dropped with its last handle.
//!
//! The registry knows nothing of apps: every method takes `may_read`, which
//! says whether the caller may read a library, and checks it on each of the
//! view's libraries on every call (an app can't reach another's view of a
//! library it can't read). Store work runs under the shared state's own
//! lock, never under the registry's; the async callers run it in
//! `spawn_blocking`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError, Weak};
use std::time::{Duration, Instant};

use libvork::{GroupOpView, GroupRow, Request, Response, ViewOp, ViewRow, WindowSpec};
use tokio::sync::Notify;
use vork_core::record::RecordId;
use vork_store::{Anchor, Bucket, Filter, GroupOp, GroupSet, Live, Op, Order, Since, SlabStore, ViewSet, Window};

use super::{hex, parse_record_id, view};

/// How often the sweeper looks, and how long a handle may go untouched.
pub const SWEEP_EVERY: Duration = Duration::from_secs(30);
pub const IDLE_LIMIT: Duration = Duration::from_secs(120);

const NO_SUCH_VIEW: &str = "no such view";
const ANCHOR_NOT_IN_VIEW: &str = "anchor not in view";

/// Builds a new view's contents over its libraries.
type Build<'a> = Box<dyn FnOnce(&[String]) -> Result<Kind, String> + 'a>;

enum Kind {
    Rows(Live),
    Groups(GroupSet),
}

/// The live state of one definition, shared by every handle opened on it.
/// A panic under its lock poisons it for good: its handles then answer "no
/// such view" and go, and the next open of the definition builds anew.
pub struct Shared {
    libs: Vec<String>,
    groups: bool,
    state: Mutex<Kind>,
}

impl Shared {
    /// Its live state, `None` once poisoned.
    fn state(&self) -> Option<MutexGuard<'_, Kind>> {
        self.state.lock().ok()
    }

    fn usable(&self) -> bool {
        !self.state.is_poisoned()
    }
}

/// One open of a view: the id a client holds.
pub struct Handle {
    shared: Arc<Shared>,
    /// The attributes its rows carry (empty: the ID only; `*`: all).
    keys: Vec<String>,
    blocks: bool,
    last_touch: Mutex<Instant>,
    /// Waits parked on it now: the sweeper leaves it while any is.
    waiters: AtomicU32,
}

impl Handle {
    fn touch(&self) {
        *self.last_touch.lock().unwrap() = Instant::now();
    }
}

/// Counts a wait on a handle for as long as it lasts.
struct Waiting(Arc<Handle>);

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.touch();
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct Views {
    /// Handles by id. Ids come from `next` and are never reused: a handle
    /// swept or closed answers "no such view", and its client opens again.
    by_id: Mutex<HashMap<u64, Arc<Handle>>>,
    /// Canonical definition → its shared state while any handle holds it.
    by_def: Mutex<HashMap<String, Weak<Shared>>>,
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

/// The rows a window asks for. An anchor that has left the view is placed
/// by its `key`; without one it is an error, both ways.
fn row_window<'a>(set: &'a ViewSet, w: &Window) -> Result<(usize, &'a [vork_store::Entry]), String> {
    if let Window::After(a, _) | Window::Before(a, _) = w
        && a.key.is_none()
        && set.position(&a.ns, &a.id).is_none()
    {
        return Err(ANCHOR_NOT_IN_VIEW.into());
    }
    Ok(set.window(w))
}

/// The groups a window asks for, as `start..end`; an anchor is the group
/// whose first record it names. Groups have no sort key to place a missing
/// anchor by: one not found is an error.
fn group_window(set: &GroupSet, w: &Window) -> Result<(usize, usize), String> {
    let n = set.groups.len();
    let find = |a: &Anchor| set.groups.iter().position(|g| g.first.0 == a.ns && g.first.1 == a.id).ok_or(ANCHOR_NOT_IN_VIEW);
    Ok(match w {
        Window::Start(pos, len) => {
            let s = (*pos).min(n);
            (s, s.saturating_add(*len).min(n))
        }
        Window::End(len) => (n.saturating_sub(*len), n),
        Window::After(a, len) => {
            let s = find(a)? + 1;
            (s, s.saturating_add(*len).min(n))
        }
        Window::Before(a, len) => {
            let e = find(a)?;
            (e.saturating_sub(*len), e)
        }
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

impl Kind {
    fn catch_up(&mut self, store: &SlabStore) -> Result<(), String> {
        match self {
            Kind::Rows(live) => live.catch_up(store),
            Kind::Groups(set) => set.catch_up(store),
        }
        .map(|_| ())
        .map_err(|e| e.to_string())
    }

    fn version(&self) -> u64 {
        match self {
            Kind::Rows(live) => live.version,
            Kind::Groups(set) => set.version,
        }
    }

    /// Window `w`, projected for handle `h` (whose id answers).
    fn answer(&self, store: &SlabStore, id: u64, h: &Handle, w: &Window) -> Result<Response, String> {
        match self {
            Kind::Rows(live) => {
                let (start, entries) = row_window(&live.set, w)?;
                let rows = entries.iter().map(|e| row(store, &e.ns, &e.id, e.key.clone(), &h.keys, h.blocks)).collect::<Result<_, _>>()?;
                Ok(Response::View { view: id, version: live.version, total: live.set.entries.len() as u64, start: start as u64, rows })
            }
            Kind::Groups(set) => {
                let (start, end) = group_window(set, w)?;
                let groups = set.groups[start..end].iter().map(|g| group_row(store, set, g, &h.keys, h.blocks)).collect::<Result<_, _>>()?;
                Ok(Response::Groups { view: id, version: set.version, total: set.groups.len() as u64, start: start as u64, groups })
            }
        }
    }

    /// The ops since `version` (none: start over). A row comes with an op
    /// only where its position lies inside the window `w` of the list now
    /// (an anchor no longer in the view: no rows).
    fn changed(&self, store: &SlabStore, h: &Handle, version: u64, w: &Window) -> Result<Response, String> {
        match self {
            Kind::Rows(live) => {
                let total = live.set.entries.len() as u64;
                let ops = match live.since(version) {
                    Since::Reset => None,
                    Since::Ops(ops) => {
                        let range = row_window(&live.set, w).map(|(start, slice)| start..start + slice.len()).unwrap_or(0..0);
                        let fill = |p: usize, ns: &str, id: &RecordId| -> Result<Option<ViewRow>, String> {
                            if !range.contains(&p) {
                                return Ok(None);
                            }
                            // Its key as the list holds it now (none: it left again later).
                            let Some(pos) = live.set.position(ns, id) else { return Ok(None) };
                            row(store, ns, id, live.set.entries[pos].key.clone(), &h.keys, h.blocks).map(Some)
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
                                    GroupOp::Upsert(p, g) => GroupOpView::Upsert { pos: p as u64, group: group_row(store, set, &g, &h.keys, h.blocks)? },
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
        let handle = self.by_id.lock().unwrap().get(&id).cloned()?;
        Some(handle.shared.libs.clone())
    }

    /// How many live states the open handles share (tests).
    #[cfg(test)]
    fn shared_states(&self) -> usize {
        self.by_def.lock().unwrap().values().filter(|w| w.strong_count() > 0).count()
    }

    /// Opens a view or group view (`req` is a `ViewOpen` or a `GroupOpen`):
    /// a new handle, on the live state of the same definition if one is
    /// open. Answers its first window.
    pub fn open(&self, store: &SlabStore, req: Request, may_read: &dyn Fn(&str) -> bool) -> Result<Response, String> {
        let (libs, def, groups, keys, blocks, w, build): (_, _, _, _, _, _, Build) = match req {
            Request::ViewOpen { libraries: libs, terms, order, keys, blocks, window: w } => {
                let libs = libraries(libs)?;
                let order = order_items(&order);
                let filter = Filter::parse(&terms)?;
                let parsed = Order::parse(&order)?;
                let def = format!("rows\n{:?}\n{:?}\n{:?}", libs, terms, order);
                let build = Box::new(move |libs: &[String]| store.build_view(libs, filter, parsed).map(|s| Kind::Rows(Live::new(s))).map_err(|e| e.to_string()));
                (libs, def, false, keys, blocks, w, build as Build)
            }
            Request::GroupOpen { libraries: libs, terms, key, bucket, order, desc, keys, blocks, window: w } => {
                let libs = libraries(libs)?;
                let order = order_items(&order);
                let filter = Filter::parse(&terms)?;
                let parsed = Order::parse(&order)?;
                let b = Bucket::parse(&bucket)?;
                let key: Vec<String> = key.split('|').map(|k| k.trim().to_string()).collect();
                if key.iter().any(|k| k.is_empty()) && !matches!(b, Bucket::Keys(_)) {
                    return Err("a group view needs a key".into());
                }
                let def = format!("groups\n{:?}\n{:?}\n{:?}\n{}\n{:?}\n{}\n{}", libs, terms, key, bucket.trim(), order, desc, blocks);
                let build = Box::new(move |libs: &[String]| {
                    store.build_groups(libs, filter, key, b, parsed, desc).map(Kind::Groups).map_err(|e| e.to_string())
                });
                (libs, def, true, keys, blocks, w, build as Build)
            }
            _ => return Err("not a view request".into()),
        };
        check(&libs, may_read)?;
        // A name the store doesn't know is refused before anything is
        // built: building would start a change log for it.
        for ns in &libs {
            if store.ns_info(ns).map_err(|e| e.to_string())?.is_none() {
                return Err(format!("no such library: {ns}"));
            }
        }
        let w = window(w)?;
        // Bound first: no registry lock is held over store work. A poisoned
        // state is not joined: a fresh one replaces it.
        let open = self.by_def.lock().unwrap().get(&def).and_then(Weak::upgrade).filter(|s| s.usable());
        let shared = match open {
            Some(s) => s,
            None => {
                let kind = build(&libs)?;
                let fresh = Arc::new(Shared { libs, groups, state: Mutex::new(kind) });
                // Another open of it may have won meanwhile: then that one.
                let mut by_def = self.by_def.lock().unwrap();
                match by_def.get(&def).and_then(Weak::upgrade).filter(|s| s.usable()) {
                    Some(other) => other,
                    None => {
                        by_def.retain(|_, w| w.strong_count() > 0);
                        by_def.insert(def, Arc::downgrade(&fresh));
                        fresh
                    }
                }
            }
        };
        let handle = Arc::new(Handle { shared, keys, blocks, last_touch: Mutex::new(Instant::now()), waiters: AtomicU32::new(0) });
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let answer = {
            let mut st = handle.shared.state().ok_or(NO_SUCH_VIEW)?;
            st.catch_up(store)?;
            st.answer(store, id, &handle, &w)?
        };
        self.by_id.lock().unwrap().insert(id, handle);
        Ok(answer)
    }

    /// Handle `id`, checked: the caller may read all its libraries, and it
    /// is of the kind asked for (`groups` or rows).
    fn handle(&self, id: u64, groups: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Arc<Handle>, String> {
        let handle = self.by_id.lock().unwrap().get(&id).cloned().ok_or(NO_SUCH_VIEW)?;
        check(&handle.shared.libs, may_read)?;
        if handle.shared.groups != groups {
            return Err(if groups { "not a group view".into() } else { "not a row view".into() });
        }
        Ok(handle)
    }

    /// Handle `id`'s live state, locked; a poisoned one takes the handle
    /// with it ("no such view": the client opens again).
    fn state<'h>(&self, id: u64, handle: &'h Handle) -> Result<MutexGuard<'h, Kind>, String> {
        match handle.shared.state() {
            Some(st) => Ok(st),
            None => {
                self.remove(id);
                Err(NO_SUCH_VIEW.into())
            }
        }
    }

    /// Another window of view `id`, caught up first.
    pub fn read(&self, store: &SlabStore, id: u64, w: WindowSpec, groups: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Response, String> {
        let w = window(w)?;
        let handle = self.handle(id, groups, may_read)?;
        handle.touch();
        let mut st = self.state(id, &handle)?;
        st.catch_up(store)?;
        st.answer(store, id, &handle, &w)
    }

    /// Catches view `id` up; if it is past `version` (or `last`), what
    /// changed since, else none.
    #[allow(clippy::too_many_arguments)]
    pub fn poll(&self, store: &SlabStore, id: u64, version: u64, w: &WindowSpec, groups: bool, last: bool, may_read: &dyn Fn(&str) -> bool) -> Result<Option<Response>, String> {
        let w = window(w.clone())?;
        let handle = self.handle(id, groups, may_read)?;
        handle.touch();
        let mut st = self.state(id, &handle)?;
        st.catch_up(store)?;
        if st.version() == version && !last {
            return Ok(None);
        }
        st.changed(store, &handle, version, &w).map(Some)
    }

    /// Waits, for at most `timeout`, until view `id` is past `version`,
    /// looking again whenever `changed` wakes; then answers what changed
    /// (nothing, at the end of the wait). The handle isn't swept meanwhile.
    /// Store work runs off the runtime.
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
        let handle = self.handle(id, groups, may_read)?;
        handle.waiters.fetch_add(1, Ordering::SeqCst);
        let _waiting = Waiting(handle);
        // Swept just before it counted: gone (see `sweep`).
        if !self.by_id.lock().unwrap().contains_key(&id) {
            return Err(NO_SUCH_VIEW.into());
        }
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

    /// Closes handle `id`; its live state goes with its last handle.
    pub fn close(&self, id: u64, may_read: &dyn Fn(&str) -> bool) -> Result<(), String> {
        let handle = self.by_id.lock().unwrap().get(&id).cloned().ok_or(NO_SUCH_VIEW)?;
        check(&handle.shared.libs, may_read)?;
        drop(handle);
        self.remove(id);
        Ok(())
    }

    fn remove(&self, id: u64) {
        let gone = self.by_id.lock().unwrap().remove(&id);
        drop(gone);
        self.by_def.lock().unwrap().retain(|_, w| w.strong_count() > 0);
    }

    /// Removes handle `id` unless a wait counted itself on it meanwhile
    /// (looked at under the registry lock: a wait counts itself, then
    /// checks its handle is still there).
    fn remove_idle(&self, id: u64) {
        let gone = {
            let mut by_id = self.by_id.lock().unwrap();
            match by_id.get(&id) {
                Some(h) if h.waiters.load(Ordering::SeqCst) == 0 => by_id.remove(&id),
                _ => None,
            }
        };
        if gone.is_some() {
            drop(gone);
            self.by_def.lock().unwrap().retain(|_, w| w.strong_count() > 0);
        }
    }

    /// Drops the handles untouched for `idle`, unless a wait is parked on
    /// one or its view is busy now. A poisoned view is never busy again:
    /// idle, its handles go.
    pub fn sweep(&self, idle: Duration) {
        let all: Vec<(u64, Arc<Handle>)> = self.by_id.lock().unwrap().iter().map(|(id, h)| (*id, h.clone())).collect();
        for (id, handle) in all {
            let locked = matches!(handle.shared.state.try_lock(), Err(TryLockError::WouldBlock));
            let busy = handle.waiters.load(Ordering::SeqCst) > 0 || locked;
            let idle_now = handle.last_touch.lock().unwrap().elapsed() >= idle;
            if !busy && idle_now {
                drop(handle);
                self.remove_idle(id);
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
        // A library the store knows, as vorkd makes one.
        st.set_ns_info(ns, &[1; 32], &[2; 32]).unwrap();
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
        // Two handles, one live state: a catch-up through one serves both.
        assert_ne!(a, b);
        assert_eq!(views.shared_states(), 1);
        put(st, "p", 2, &[("taken", Value::Int(20))]);
        let (_, va, ta) = view_of(&views.read(st, a, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap());
        let (_, vb, tb) = view_of(&views.read(st, b, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap());
        assert_eq!((va, ta), (vb, tb));
        assert_eq!(tb, 2);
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
        assert_eq!(views.shared_states(), 2);
        // A close closes its own handle only; a repeat of it is refused.
        views.close(a, &all).unwrap();
        assert_eq!(views.read(st, a, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap_err(), "no such view");
        assert_eq!(views.close(a, &all).unwrap_err(), "no such view");
        assert!(views.read(st, b, WindowSpec::Start { pos: 0, len: 1 }, false, &all).is_ok());
        assert_eq!(views.shared_states(), 2);
        // The last handle's close drops the live state.
        views.close(b, &all).unwrap();
        assert_eq!(views.shared_states(), 1);
        // A new open never reuses an id.
        let (d, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        assert!(d != a && d != b && d != c);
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
            blocks: false,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        let r = views.open(&st, req.clone(), &all).unwrap();
        let Response::Groups { view: id, version, total: 2, start: 0, groups } = r else { panic!("{r:?}") };
        assert_eq!(groups.iter().map(|g| (g.value.as_str(), g.count)).collect::<Vec<_>>(), [("x", 1), ("y", 1)]);
        assert_eq!(groups[0].first.record.id, "01".repeat(16));
        // The same group definition is shared, and a group id is not a row view.
        let Response::Groups { view: again, .. } = views.open(&st, req, &all).unwrap() else { panic!() };
        assert_ne!(again, id);
        assert_eq!(views.shared_states(), 1);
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

    fn open_groups(views: &Views, st: &SlabStore, blocks: bool) -> Response {
        let req = Request::GroupOpen {
            libraries: strs(&["p"]),
            terms: vec![],
            key: "g".into(),
            bucket: "value".into(),
            order: strs(&["n desc"]),
            desc: false,
            keys: strs(&["block:*"]),
            blocks,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        views.open(st, req, &all).unwrap()
    }

    #[test]
    fn group_rows_carry_blocks_when_asked() {
        let t = store("groupblocks");
        let st = &t.1;
        put(st, "p", 1, &[("g", Value::Str("a".into())), ("n", Value::Int(1))]);
        // The first of group a (n 2) has a content block.
        let r = Record {
            id: [2; 16],
            attrs: [("g".to_string(), Value::Str("a".into())), ("n".to_string(), Value::Int(2))].into_iter().collect(),
            blocks: vec![vork_core::FileRef {
                root: vork_core::Cid::from_bytes([1u8; 33]).expect("CID version"),
                seed: vork_core::Seed([3u8; 32]),
                size: 5,
            }],
        };
        st.apply_records("p", &[(r.id, Some(r))]).unwrap();
        let views = Views::new();
        let Response::Groups { groups, .. } = open_groups(&views, st, true) else { panic!() };
        assert_eq!(groups[0].first.record.id, "02".repeat(16));
        assert!(!groups[0].first.record.blocks.is_empty());
        let Response::Groups { groups, .. } = open_groups(&views, st, false) else { panic!() };
        assert!(groups[0].first.record.blocks.is_empty());
        // Opens differing only in blocks do not share a view.
        assert_eq!(views.shared_states(), 2);
    }

    #[tokio::test]
    async fn a_waiting_view_is_not_swept() {
        let t = store("sweepwait");
        let st = t.1.clone();
        put(&st, "p", 1, &[("taken", Value::Int(10))]);
        let views = Arc::new(Views::new());
        let (id, version, _) = view_of(&open_photos(&views, &st, &["p"]).unwrap());
        let changed = Arc::new(Notify::new());
        let (st2, ch2, v2) = (st.clone(), changed.clone(), views.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            v2.sweep(Duration::ZERO);
            tokio::time::sleep(Duration::from_millis(50)).await;
            put(&st2, "p", 2, &[("taken", Value::Int(20))]);
            ch2.notify_waiters();
        });
        let r = views.wait(&st, &changed, id, version, WindowSpec::Start { pos: 0, len: 10 }, false, Duration::from_secs(10), &all).await.unwrap();
        let Response::ViewChanged { ops: Some(ops), .. } = r else { panic!("{r:?}") };
        assert_eq!(ops.len(), 1);
        // Once the wait is over, idle sweeps take it.
        views.sweep(Duration::ZERO);
        assert_eq!(views.libraries(id), None);
    }

    #[test]
    fn each_handle_has_its_own_keys() {
        let t = store("keys");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10)), ("title", Value::Str("x".into()))]);
        let views = Views::new();
        let open = |keys: &[&str]| {
            let req = Request::ViewOpen {
                libraries: strs(&["p"]),
                terms: vec![],
                order: strs(&["taken desc"]),
                keys: strs(keys),
                blocks: false,
                window: WindowSpec::Start { pos: 0, len: 10 },
            };
            match views.open(st, req, &all).unwrap() {
                Response::View { view, rows, .. } => (view, rows),
                r => panic!("{r:?}"),
            }
        };
        let names = |rows: &[ViewRow]| rows[0].record.attrs.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        let (a, rows) = open(&["taken"]);
        assert_eq!(names(&rows), ["taken"]);
        // Empty: the ID only (and the sort key).
        let (_, rows) = open(&[]);
        assert!(names(&rows).is_empty());
        assert_eq!(rows[0].record.id, "01".repeat(16));
        assert!(!rows[0].key.is_empty());
        let (_, rows) = open(&["*"]);
        assert_eq!(names(&rows), ["taken", "title"]);
        assert_eq!(views.shared_states(), 1);
        // The first handle still gets what it asked for.
        let Response::View { rows, .. } = views.read(st, a, WindowSpec::Start { pos: 0, len: 10 }, false, &all).unwrap() else { panic!() };
        assert_eq!(names(&rows), ["taken"]);
    }

    #[test]
    fn an_anchor_not_in_the_view_needs_its_key() {
        let t = store("anchor");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10))]);
        put(st, "p", 2, &[("taken", Value::Int(20))]);
        let views = Views::new();
        let (id, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        let gone = "09".repeat(16);
        for w in [
            WindowSpec::After { library: "p".into(), id: gone.clone(), len: 5, key: None },
            WindowSpec::Before { library: "p".into(), id: gone.clone(), len: 5, key: None },
        ] {
            assert_eq!(views.read(st, id, w, false, &all).unwrap_err(), "anchor not in view");
        }
        // With its key, placed where it would sort: taken 15 lies between 20 and 10.
        let key = vork_store::Order::parse(&strs(&["taken desc"])).unwrap().key_of(&Record {
            id: [9; 16],
            attrs: [("taken".to_string(), Value::Int(15))].into_iter().collect(),
            blocks: vec![],
        });
        let w = WindowSpec::After { library: "p".into(), id: gone, len: 5, key: Some(key) };
        let Response::View { start, rows, .. } = views.read(st, id, w, false, &all).unwrap() else { panic!() };
        assert_eq!(start, 1);
        assert_eq!(rows[0].record.id, "01".repeat(16));
        // A present anchor needs no key.
        let w = WindowSpec::After { library: "p".into(), id: "02".repeat(16), len: 5, key: None };
        let Response::View { start, .. } = views.read(st, id, w, false, &all).unwrap() else { panic!() };
        assert_eq!(start, 1);
    }

    /// A panic under a view's lock poisons its shared state: its handles
    /// answer "no such view" (their clients open again) and are swept, and
    /// a new open builds a fresh state instead of joining the broken one.
    #[test]
    fn a_poisoned_view_is_swept_and_opened_afresh() {
        let t = store("poison");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10))]);
        let views = Views::new();
        let (a, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        let (b, ..) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        let shared = views.by_id.lock().unwrap()[&a].shared.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _held = shared.state.lock().unwrap();
            panic!("view work panicked");
        }));
        assert!(shared.state.is_poisoned());
        drop(shared);
        std::thread::sleep(Duration::from_millis(60));
        let (c, _, total) = view_of(&open_photos(&views, st, &["p"]).unwrap());
        assert_eq!(total, 1);
        assert!(views.read(st, c, WindowSpec::Start { pos: 0, len: 1 }, false, &all).is_ok());
        assert_eq!(views.read(st, b, WindowSpec::Start { pos: 0, len: 1 }, false, &all).unwrap_err(), "no such view");
        // Poisoned is idle, not busy: the sweep takes the old handle, not the fresh one.
        views.sweep(Duration::from_millis(50));
        assert_eq!(views.libraries(a), None);
        assert_eq!(views.libraries(b), None);
        assert_eq!(views.libraries(c), Some(strs(&["p"])));
        assert_eq!(views.shared_states(), 1);
    }

    /// A view over a library the store doesn't know is refused, and the
    /// store is left as it was (no change log made for the name).
    #[test]
    fn a_view_over_an_unknown_library_is_refused_and_writes_nothing() {
        let t = store("unknown");
        let st = &t.1;
        put(st, "p", 1, &[("taken", Value::Int(10)), ("album", Value::Str("x".into()))]);
        let views = Views::new();
        let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        assert_eq!(open_photos(&views, st, &["p", "nope"]).unwrap_err(), "no such library: nope");
        let req = Request::GroupOpen {
            libraries: strs(&["nope"]),
            terms: vec![],
            key: "album".into(),
            bucket: "value".into(),
            order: vec![],
            desc: false,
            keys: vec![],
            blocks: false,
            window: WindowSpec::Start { pos: 0, len: 10 },
        };
        assert_eq!(views.open(st, req, &all).unwrap_err(), "no such library: nope");
        assert_eq!(views.shared_states(), 0);
        // Had the opens made the name's log, its count would date from them;
        // made only now, it is later.
        std::thread::sleep(Duration::from_millis(30));
        assert!(st.change_count("nope").unwrap() >= before + 30, "an open wrote a change log for an unknown library");
    }
}
