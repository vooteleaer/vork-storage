//! The CRDT's rules, split so they can run without the whole state in memory
//! (ADR-0042): per record ([`StampedRecord::apply`], [`StampedRecord::join`],
//! [`StampedRecord::visible`], [`StampedRecord::prunable`]) and the small
//! control part on its own ([`Control`]: the control timeline, the rights,
//! identities, nodes and rekeys it gives, and the highest data stamp).
//! [`State`](crate::ops::State) is a thin layer over these, so what every
//! node computes is defined once.

use std::collections::BTreeMap;

use crate::{
    ops::{
        grant_of, is_control, read_op, read_opt_stamp, read_stamp, write_op, write_stamp, Grant, Merged, Op, RekeyEvent, Right,
        Stamp, StampedRecord, WriterCommit, WriterKey,
    },
    record::{canonical, write_array_len, write_map_len, write_str, Reader, Record, RecordError, RecordId},
};

const ZERO: Stamp = (0, [0; 32], 0, 0);

/// A writer's rights from each stamp on (None: revoked).
type RightsTimeline = Vec<(Stamp, Option<Grant>)>;

/// A library's control part: every control operation seen (valid or not) by
/// stamp, what they mean, and the highest stamp of any data operation seen.
/// A new control operation is added in place only if it's newer than every
/// data operation seen; otherwise the library is rebuilt from its chains.
#[derive(Debug, Clone, Default)]
pub struct Control {
    creator: WriterKey,
    /// Every control operation seen, valid or not, by stamp.
    control: Vec<(Stamp, Op)>,
    /// The highest stamp of any data operation seen (applied or ignored).
    high: Option<Stamp>,
    ignored_control: usize,
    /// Each writer's rights over time.
    rights: BTreeMap<WriterKey, RightsTimeline>,
    identities: BTreeMap<WriterKey, [u8; 64]>,
    nodes: BTreeMap<WriterKey, [u8; 16]>,
    rekeys: Vec<RekeyEvent>,
}

impl Control {
    /// This control timeline (sorted here) with this highest data stamp.
    pub fn new(creator: &WriterKey, mut control: Vec<(Stamp, Op)>, high: Option<Stamp>) -> Control {
        control.sort_by_key(|(s, _)| *s);
        let mut c = Control { creator: *creator, control, high, ..Default::default() };
        c.timeline();
        c
    }

    /// Re-evaluates the control operations: rights, identities, rekeys.
    fn timeline(&mut self) {
        let creator = self.creator;
        self.rights = BTreeMap::from([(creator, vec![(ZERO, Some(Grant::full()))])]);
        self.identities.clear();
        self.nodes.clear();
        self.rekeys.clear();
        self.ignored_control = 0;
        let control = std::mem::take(&mut self.control);
        for (s, op) in &control {
            let writer = s.1;
            let can_grant = self.has(&writer, Right::Grant, s);
            match op {
                Op::Identity(p) => {
                    if p[32..] == writer {
                        self.identities.insert(writer, *p);
                    } else {
                        self.ignored_control += 1;
                    }
                }
                Op::Node(n) => {
                    self.nodes.insert(writer, *n);
                }
                Op::Rekey(epoch, entries) if can_grant => {
                    self.rekeys.push(RekeyEvent { epoch: *epoch, time_ms: s.0, by: writer, entries: entries.clone() })
                }
                Op::Grant(..) | Op::GrantLimited(..) if can_grant => {
                    let (w, granted, limits) = grant_of(op).expect("a grant");
                    if *w != creator {
                        let mut granted = granted.clone();
                        granted.sort();
                        granted.dedup();
                        let by = self.grant_at(&writer, s).map(|g| g.limits).unwrap_or_default();
                        self.rights.entry(*w).or_default().push((*s, Some(Grant { rights: granted, limits: by.narrowed(&limits) })));
                    }
                }
                Op::Revoke(w) if can_grant => {
                    if *w != creator {
                        self.rights.entry(*w).or_default().push((*s, None));
                    }
                }
                _ => self.ignored_control += 1,
            }
        }
        self.control = control;
    }

    /// Adds a control operation. Returns false, changing nothing, if a data
    /// operation already seen is newer: its meaning may change, so the caller
    /// rebuilds from the chains.
    pub fn add(&mut self, s: Stamp, op: Op) -> bool {
        if self.high.is_some_and(|h| h > s) {
            return false;
        }
        if self.control.iter().any(|(c, _)| *c == s) {
            return true;
        }
        let at = self.control.partition_point(|(c, _)| *c < s);
        self.control.insert(at, (s, op));
        self.timeline();
        true
    }

    /// Whether a data operation at stamp `s` counts: its writer held `write`
    /// just before it, unexpired, and its limits allow the operation.
    pub fn allows(&self, s: &Stamp, op: &Op) -> bool {
        self.grant_at(&s.1, s).is_some_and(|g| g.holds(Right::Write, s.0) && g.limits.allow(op, s.0))
    }

    /// Notes a data operation seen (applied or not): raises the highest stamp.
    pub fn note_data(&mut self, s: Stamp) {
        if self.high.is_none_or(|h| s > h) {
            self.high = Some(s);
        }
    }

    /// The library's creator, whose rights the timeline starts from.
    pub fn creator(&self) -> &WriterKey {
        &self.creator
    }

    /// The highest stamp of any data operation seen.
    pub fn high(&self) -> Option<Stamp> {
        self.high
    }

    /// Every control operation seen, by stamp.
    pub fn control(&self) -> &[(Stamp, Op)] {
        &self.control
    }

    /// Whether `writer` held `grant` just before stamp `at` (and it hadn't expired).
    pub fn has_grant(&self, writer: &WriterKey, at: &Stamp) -> bool {
        self.has(writer, Right::Grant, at)
    }

    /// Whether `writer` was granted rights and its last grant was revoked.
    pub fn revoked(&self, writer: &WriterKey) -> bool {
        self.rights.get(writer).and_then(|t| t.last()).is_some_and(|(_, g)| g.is_none())
    }

    /// The grant `writer` held just before stamp `at`.
    fn grant_at(&self, writer: &WriterKey, at: &Stamp) -> Option<Grant> {
        self.rights.get(writer).and_then(|t| t.iter().rev().find(|(s, _)| s < at)).and_then(|(_, g)| g.clone())
    }

    fn has(&self, writer: &WriterKey, right: Right, at: &Stamp) -> bool {
        self.grant_at(writer, at).is_some_and(|g| g.holds(right, at.0))
    }

    /// Writers, limits, identities, nodes and rekeys, no records.
    /// `ignored_ops` counts only ignored control operations: ignored data is
    /// counted by whoever applies it.
    pub fn merged_meta(&self) -> Merged {
        Merged {
            identities: self.identities.clone(),
            nodes: self.nodes.clone(),
            rekeys: self.rekeys.clone(),
            records: Vec::new(),
            writers: self
                .rights
                .iter()
                .filter_map(|(w, t)| t.last().and_then(|(_, r)| r.clone()).map(|g| (*w, g.rights)))
                .collect(),
            limits: self
                .rights
                .iter()
                .filter_map(|(w, t)| t.last().and_then(|(_, r)| r.clone()).filter(|g| !g.limits.is_none()).map(|g| (*w, g.limits)))
                .collect(),
            ignored_ops: self.ignored_control,
            ignored_commits: 0,
        }
    }

    /// Each writer's write windows for pruning tombstones, given how far each
    /// writer's chain has been applied (`reach`: writer, seq, time). See
    /// [`State::prunable`](crate::ops::State::prunable).
    pub fn write_windows(&self, reach: &[(WriterKey, u64, u64)]) -> WriteWindows {
        let next: BTreeMap<WriterKey, Stamp> = reach.iter().map(|(w, seq, t)| (*w, (*t, *w, *seq, u32::MAX))).collect();
        let mut windows = Vec::new();
        for (w, timeline) in &self.rights {
            let after = next.get(w).copied().unwrap_or((0, *w, 0, 0));
            for (i, (from, grant)) in timeline.iter().enumerate() {
                if grant.as_ref().is_some_and(|g| g.rights.contains(&Right::Write)) {
                    windows.push((after, *from, timeline.get(i + 1).map(|(s, _)| *s)));
                }
            }
        }
        WriteWindows(windows)
    }

    /// The control operations and the highest data stamp, as checkpoints
    /// encode them:
    /// ```text
    /// control = { "control": [ [ stamp, op ], … ], "high": nil | stamp }
    /// ```
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        write_map_len(&mut out, 2);
        write_str(&mut out, "control");
        write_array_len(&mut out, self.control.len());
        for (s, op) in &self.control {
            write_array_len(&mut out, 2);
            write_stamp(&mut out, s);
            write_op(&mut out, op);
        }
        write_str(&mut out, "high");
        match &self.high {
            None => out.push(0xc0),
            Some(s) => write_stamp(&mut out, s),
        }
        out
    }

    pub fn decode(creator: &WriterKey, bytes: &[u8]) -> Result<Control, RecordError> {
        let bad = RecordError::Malformed;
        let mut r = Reader(bytes);
        if r.map_len()? != 2 || r.str()? != "control" {
            return Err(bad("control fields"));
        }
        let n = r.array_len()?;
        let mut control = Vec::with_capacity(n.min(1 << 12));
        for _ in 0..n {
            if r.array_len()? != 2 {
                return Err(bad("control entry"));
            }
            control.push((read_stamp(&mut r)?, read_op(&mut r)?));
        }
        if r.str()? != "high" {
            return Err(bad("control fields"));
        }
        let high = read_opt_stamp(&mut r)?;
        if !r.0.is_empty() {
            return Err(bad("trailing bytes"));
        }
        if !control.windows(2).all(|w| w[0].0 < w[1].0) {
            return Err(bad("control order"));
        }
        let c = Control::new(creator, control, high);
        canonical(bytes, c.encode())?;
        Ok(c)
    }
}

/// Every writer's write windows, from [`Control::write_windows`]: (applied
/// up to, from, until), until None while the grant lasts.
#[derive(Debug, Clone)]
pub struct WriteWindows(Vec<(Stamp, Stamp, Option<Stamp>)>);

/// Operations with their stamps.
pub type StampedOps = Vec<(Stamp, Op)>;

/// Commits' control operations (sorted by stamp) and data operations (in
/// commit order), with their stamps. Checkpoint and lost markers change
/// nothing and are left out.
pub fn split_commits(commits: &[(WriterKey, &WriterCommit)]) -> (StampedOps, StampedOps) {
    let mut control = Vec::new();
    let mut data = Vec::new();
    for (w, c) in commits {
        for (i, op) in c.ops.iter().enumerate() {
            let s = (c.time_ms, *w, c.seq, i as u32);
            if is_control(op) {
                control.push((s, op.clone()));
            } else if !matches!(op, Op::Checkpoint(_) | Op::Lost(_)) {
                data.push((s, op.clone()));
            }
        }
    }
    control.sort_by_key(|(s, _)| *s);
    (control, data)
}

impl StampedRecord {
    /// Applies one data operation of a writer already allowed (see
    /// [`Control::allows`]); any order gives the same record. Returns whether
    /// the record changed.
    pub fn apply(&mut self, s: Stamp, op: &Op) -> bool {
        let newer = |old: Option<&Stamp>| old.is_none_or(|o| s > *o);
        let mut changed = false;
        match op {
            Op::Set(_, k, v) => {
                if newer(self.fields.get(k).map(|(st, _)| st)) {
                    self.fields.insert(k.clone(), (s, Some(v.clone())));
                    changed = true;
                }
                if newer(self.live.as_ref()) {
                    self.live = Some(s);
                    changed = true;
                }
            }
            Op::Unset(_, k) => {
                if newer(self.fields.get(k).map(|(st, _)| st)) {
                    self.fields.insert(k.clone(), (s, None));
                    changed = true;
                }
            }
            Op::Blocks(_, b) => {
                if newer(self.blocks.as_ref().map(|(st, _)| st)) {
                    self.blocks = Some((s, b.clone()));
                    changed = true;
                }
                if newer(self.live.as_ref()) {
                    self.live = Some(s);
                    changed = true;
                }
            }
            Op::Delete(_) if newer(self.deleted.as_ref()) => {
                self.deleted = Some(s);
                changed = true;
            }
            _ => {}
        }
        changed
    }

    /// Merges another copy of the same record's state: per field, for the
    /// blocks, `live` and `deleted`, the newer stamp wins.
    pub fn join(&mut self, other: &StampedRecord) {
        let newer = |mine: Option<&Stamp>, theirs: &Stamp| mine.is_none_or(|m| theirs > m);
        for (k, (s, v)) in &other.fields {
            if newer(self.fields.get(k).map(|(m, _)| m), s) {
                self.fields.insert(k.clone(), (*s, v.clone()));
            }
        }
        if let Some((s, b)) = &other.blocks
            && newer(self.blocks.as_ref().map(|(m, _)| m), s)
        {
            self.blocks = Some((*s, b.clone()));
        }
        if let Some(s) = &other.live
            && newer(self.live.as_ref(), s)
        {
            self.live = Some(*s);
        }
        if let Some(s) = &other.deleted
            && newer(self.deleted.as_ref(), s)
        {
            self.deleted = Some(*s);
        }
    }

    /// The record as it's visible now, if it is: set (or given content)
    /// after its latest delete, with what was set after that delete.
    pub fn visible(&self, id: RecordId) -> Option<Record> {
        let live = self.live.as_ref()?;
        let deleted = self.deleted.as_ref();
        if deleted.is_some_and(|d| live <= d) {
            return None;
        }
        let after_delete = |s: &Stamp| deleted.is_none_or(|d| s > d);
        let mut r = Record { id, attrs: BTreeMap::new(), blocks: Vec::new() };
        for (k, (s, v)) in &self.fields {
            if let Some(v) = v
                && after_delete(s)
            {
                r.attrs.insert(k.clone(), v.clone());
            }
        }
        if let Some((s, b)) = &self.blocks
            && after_delete(s)
        {
            r.blocks = b.clone();
        }
        Some(r)
    }

    /// Whether this record is a tombstone no writer can still bring back or
    /// change by an operation stamped before its deletion (see
    /// [`State::prunable`](crate::ops::State::prunable)).
    pub fn prunable(&self, windows: &WriteWindows) -> bool {
        let Some(d) = &self.deleted else { return false };
        if self.live.is_some_and(|l| l > *d) {
            return false;
        }
        !windows.0.iter().any(|(after, from, until)| {
            let lo = (*after).max(*from);
            let hi = until.map_or(*d, |u| u.min(*d));
            lo < hi
        })
    }
}
