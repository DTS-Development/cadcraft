//! Simultaneous editing, one editor's side of the ordering. Three views of the shared drawing
//! are kept: `confirmed` (what the server has ordered), `sent` (confirmed plus the bundle in
//! flight) and the drawing being edited, held by the caller. What is unsent is never stored: it
//! is `diff(sent, doc)`, so no local edit can be lost by bookkeeping. One bundle is in flight at a
//! time; the ordering state (the bundle in flight, the log of what was ordered, the revision) is
//! the shared [`craft_collab_ot::client::SyncClient`], whose buffer stays empty.
//!
//! A write of another editor never overwrites a property in flight or unsent here, and another
//! editor's delete wins over writes to the object's properties. Not quite where the object's
//! existence (`$`: moved to another space or block, or made another kind) is mine too: unsent,
//! the delete is not put over it and the next bundle makes the object again whole; in flight,
//! the object cannot be made from the few properties sent, and the ordered delete stays. Either
//! way every editor ends alike. Writes to different properties can still leave the views apart
//! where they meet on the drawing (a block deleted while another editor moves an entity out of
//! it): when this editor's bundle is ordered, the sent view is brought to the confirmed one and
//! the same writes go into the drawing (except over what is unsent), so every editor ends where
//! the server's order says.

use std::collections::{HashMap, HashSet};

use cadcraft_doc::{Drawing, LEASE_LIMIT};
use craft_collab_ot::client::{Entry, SyncClient};
use serde_json::Value;

use super::model::{ApplyCx, Idx, apply, diff, props_of, unchanged};
use super::{Item, P_ORDER, Reg, encode_ops};

/// How many writes go in one bundle at most (the server takes 2,000; moving a bundle over the
/// others' changes costs more the longer it is).
pub const MAX_BUNDLE_OPS: usize = 1_000;

/// A bundle to send: the writes, the revision they are written on and the editor's number for it.
pub struct Outgoing {
    pub ops: Vec<Reg>,
    pub base: u64,
    pub seq: u64,
    /// The length of `ops` as JSON (`encode_ops`), when it was measured (a bundle cut to a size).
    pub bytes: Option<usize>,
}

/// Unordered edits taken off a drawing that is being started again from the server's state.
pub struct Dropped {
    ops: Vec<Reg>,
    /// The writes that were in flight (as sent), with the value each was written over: the
    /// server may have ordered them already.
    flight: HashMap<(Item, String), Option<Value>>,
}

impl Dropped {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// How many writes were taken off.
    pub fn len(&self) -> usize {
        self.ops.len()
    }
}

#[derive(Clone, Debug)]
pub struct SimState {
    confirmed: Drawing,
    confirmed_idx: Idx,
    sent: Drawing,
    sent_idx: Idx,
    /// The order keys of the drawing being edited.
    local_idx: Idx,
    client: SyncClient<Reg>,
    /// Things with edits of mine not yet ordered that another editor deleted, not yet taken.
    lost_mine: usize,
    /// Goes up whenever the sent view or the keys of the drawing may have changed: what is
    /// unsent stays the same while it and the drawing do (see [`SimState::changes`]).
    changes: u64,
    /// Objects numbered outside the lease, and records named too long to read back, that
    /// [`SimState::take_outgoing`] found and did not send.
    spare: HashSet<Item>,
}

fn keys(ops: &[Reg]) -> HashSet<(Item, String)> {
    ops.iter().map(|r| (r.item.clone(), r.prop.clone())).collect()
}

/// How many of `ops` go in a bundle of about `max` bytes (as JSON) and at most `max_ops` writes:
/// whole runs of one item, at least one. With their length as JSON, when `max` is a size.
fn cut_at(ops: &[Reg], max: usize, max_ops: usize) -> (usize, Option<usize>) {
    let mut used = 0usize;
    let mut cut = 0usize;
    let mut i = 0;
    while i < ops.len() {
        let mut j = i;
        let mut run = 0usize;
        while j < ops.len() && ops[j].item == ops[i].item {
            if max != usize::MAX {
                run += encode_ops(std::slice::from_ref(&ops[j])).to_string().len() + 1;
            }
            j += 1;
        }
        if cut > 0 && (used.saturating_add(run) > max || j > max_ops) {
            break;
        }
        used = used.saturating_add(run);
        cut = j;
        i = j;
    }
    // Each write was counted in brackets of its own and with the comma after it: the bundle has
    // one pair of brackets and a comma fewer.
    (cut, (max != usize::MAX).then(|| used + 1 - 2 * cut))
}

impl SimState {
    /// Starts on `doc` as the server's snapshot at revision `rev`; `meta` is the snapshot's order
    /// keys (without usable ones every editor makes the same from the file's order).
    pub fn new(doc: &Drawing, meta: Option<&Value>, rev: u64, last_seq: u64) -> SimState {
        let idx = meta.and_then(|m| Idx::from_json(m, doc)).unwrap_or_else(|| Idx::init(doc));
        SimState {
            confirmed: doc.clone(),
            confirmed_idx: idx.clone(),
            sent: doc.clone(),
            sent_idx: idx.clone(),
            local_idx: idx,
            client: SyncClient::new(rev, last_seq),
            lost_mine: 0,
            changes: 0,
            spare: HashSet::new(),
        }
    }

    /// The last revision applied.
    pub fn rev(&self) -> u64 {
        self.client.rev()
    }

    /// Whether a bundle is in flight (sent, not yet ordered).
    pub fn inflight(&self) -> bool {
        self.client.has_pending()
    }

    /// The revision to say on joining and in heartbeats (below the bundle in flight's base).
    pub fn safe_rev(&self) -> u64 {
        self.client.safe_rev()
    }

    /// The server's floor at a (re)connection.
    pub fn welcome_floor(&mut self, floor: u64) {
        self.client.welcome_floor(floor);
    }

    /// The floor the server announced with a batch of changes.
    pub fn set_floor(&mut self, floor: u64) {
        self.client.set_floor(floor);
    }

    /// A count that goes up with every change of this state that can change what is unsent of
    /// the same drawing, so a caller can keep [`SimState::unsent`]'s answer until either changes.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// What is edited here and not sent.
    pub fn unsent(&self, doc: &Drawing) -> Vec<Reg> {
        if unchanged(&self.sent, doc) {
            return vec![];
        }
        let mut idx = self.local_idx.scratch();
        diff(&self.sent, &self.sent_idx, doc, &mut idx)
    }

    /// Whether anything is in flight or unsent.
    pub fn pending(&self, doc: &Drawing) -> bool {
        self.client.has_pending() || !self.unsent(doc).is_empty()
    }

    /// The next bundle when nothing is in flight and something changed, of about `max_bytes` (as
    /// JSON) and at most `max_ops` writes: a bigger change is cut between items and the rest goes
    /// in the bundles after it. It is in flight until [`SimState::ack`] or [`SimState::fail`].
    pub fn take_outgoing(&mut self, doc: &Drawing, max_bytes: usize, max_ops: usize) -> Option<Outgoing> {
        if self.client.has_pending() || unchanged(&self.sent, doc) {
            return None;
        }
        self.changes += 1;
        let mut ops = diff(&self.sent, &self.sent_idx, doc, &mut self.local_idx);
        // Objects numbered outside the lease (a command that ran out of numbers was not undone)
        // may take another editor's numbers, and a record named too long (read from a file) would
        // be refused by every reader: they never go; the caller takes them back. Only entity
        // numbers are looked at: names and ids made from numbers (`*U…`, `*A…`, `A$C…`,
        // constraints) come from the same command, which the overrun refuses whole first
        // (`refuse_non_finite`); this is the guard behind it, for the objects themselves.
        let spare: HashSet<Item> =
            ops.iter().filter(|r| matches!(r.item, Item::Ent(h) if h >= LEASE_LIMIT) || r.item.name_too_long()).map(|r| r.item.clone()).collect();
        if !spare.is_empty() {
            self.spare = spare;
            return None;
        }
        let (cut, bytes) = cut_at(&ops, max_bytes, max_ops.max(1));
        if cut >= ops.len() {
            // All of it goes: the sent view is the drawing again (sharing its lists).
            self.sent = doc.clone();
            self.sent_idx = self.local_idx.clone();
        } else {
            ops.truncate(cut);
            apply(&mut self.sent, &mut self.sent_idx, &ops, &mut ApplyCx::default());
        }
        if ops.is_empty() {
            return None;
        }
        let n = ops.len();
        self.client.local_edit(ops);
        let b = self.client.next_send()?;
        // Nothing was in flight: the bundle is these writes (measured only if it is just them).
        let bytes = bytes.filter(|_| b.ops.len() == n);
        Some(Outgoing { ops: b.ops, base: b.base, seq: b.seq, bytes })
    }

    /// What [`SimState::take_outgoing`] last found numbered outside the lease or named too long,
    /// to take back with [`SimState::revert`].
    pub fn take_spare(&mut self) -> HashSet<Item> {
        std::mem::take(&mut self.spare)
    }

    /// The bundle in flight again, as it was sent (after a reconnect).
    pub fn resend(&self) -> Option<Outgoing> {
        let b = self.client.resend()?;
        Some(Outgoing { ops: b.ops, base: b.base, seq: b.seq, bytes: None })
    }

    /// The bundle in flight was refused: it goes again with the rest, from what the server has.
    /// The client keeps its log, so a change written on an earlier revision still comes in after.
    pub fn fail(&mut self) {
        self.changes += 1;
        let _ = self.client.abandon();
        self.sent = self.confirmed.clone();
        self.sent_idx = self.confirmed_idx.clone();
    }

    /// The bundle in flight was refused for good (one thing alone the server will never take):
    /// it is not sent again. Returns the things it wrote, for [`SimState::revert`].
    pub fn refuse(&mut self) -> HashSet<Item> {
        let items = self.client.resend().map(|b| b.ops.into_iter().map(|r| r.item).collect()).unwrap_or_default();
        self.fail();
        items
    }

    /// Takes `items` on `doc` back to what the server has ordered (made ones go, changed ones take
    /// the confirmed values again), so nothing of them is unsent. Returns the writes that went in.
    pub fn revert(&mut self, items: &HashSet<Item>, doc: &mut Drawing) -> Vec<Reg> {
        if items.is_empty() {
            return vec![];
        }
        self.changes += 1;
        let mut idx = self.confirmed_idx.scratch();
        let mut ops = diff(doc, &self.local_idx, &self.confirmed, &mut idx);
        ops.retain(|r| items.contains(&r.item));
        apply(doc, &mut self.local_idx, &ops, &mut ApplyCx::default());
        ops
    }

    /// The server ordered the bundle in flight as revision `rev`. Returns the writes that went
    /// into `doc` (what the server's order settled differently from what was sent), for the
    /// copies of the drawing the caller keeps (undo steps…).
    pub fn ack(&mut self, rev: u64, doc: &mut Drawing) -> Result<Vec<Reg>, String> {
        let Some(b) = self.client.resend() else { return Err("no bundle in flight".into()) };
        self.changes += 1;
        let r = self.client.receive(&Entry { rev, base: b.base, own: true, ops: b.ops }).map_err(|e| e.to_string())?;
        apply(&mut self.confirmed, &mut self.confirmed_idx, &r.confirmed, &mut ApplyCx::default());
        if self.client.has_pending() {
            return Ok(vec![]);
        }
        // Nothing in flight: the sent view must be the confirmed one.
        let mut idx = self.confirmed_idx.scratch();
        let fix = diff(&self.sent, &self.sent_idx, &self.confirmed, &mut idx);
        if fix.is_empty() {
            self.share_if_sent(doc);
            return Ok(vec![]);
        }
        let mine = keys(&self.unsent(doc));
        self.sent = self.confirmed.clone();
        self.sent_idx = self.confirmed_idx.clone();
        self.write_doc(doc, &fix, &mine);
        self.share_if_sent(doc);
        Ok(fix)
    }

    /// A bundle of another editor, ordered as revision `rev`, written on revision `base`. Returns
    /// the writes that went into `doc`. An error means this editor is out of step and has to
    /// start again from the server's state.
    pub fn receive(&mut self, base: u64, rev: u64, ops: &[Reg], doc: &mut Drawing) -> Result<Vec<Reg>, String> {
        let r = self.client.receive(&Entry { rev, base, own: false, ops: ops.to_vec() }).map_err(|e| e.to_string())?;
        if r.old {
            return Ok(vec![]);
        }
        self.changes += 1;
        apply(&mut self.confirmed, &mut self.confirmed_idx, &r.confirmed, &mut ApplyCx::default());
        let flight = keys(&self.client.pending());
        let mut mine = flight.clone();
        mine.extend(keys(&self.unsent(doc)));
        apply(&mut self.sent, &mut self.sent_idx, &r.local, &mut ApplyCx { skip: Some(&flight), dropped: 0 });
        self.write_doc(doc, &r.local, &mine);
        self.share_if_sent(doc);
        Ok(r.local)
    }

    /// Writes `ops` into the drawing being edited, except over `mine` (in flight or unsent).
    fn write_doc(&mut self, doc: &mut Drawing, ops: &[Reg], mine: &HashSet<(Item, String)>) {
        let things: HashSet<&Item> = mine.iter().map(|(i, _)| i).filter(|i| matches!(i, Item::Ent(_) | Item::Rec(..))).collect();
        let had: Vec<&Item> = things.iter().copied().filter(|i| exists(doc, i)).collect();
        apply(doc, &mut self.local_idx, ops, &mut ApplyCx { skip: Some(mine), dropped: 0 });
        // Delete wins: what I had changed on a thing another editor deleted is gone with it.
        self.lost_mine += had.into_iter().filter(|i| !exists(doc, i)).count();
    }

    /// With nothing unsent, the sent view takes the drawing's lists again, so comparing the two
    /// stays cheap.
    fn share_if_sent(&mut self, doc: &Drawing) {
        if !unchanged(&self.sent, doc) && self.unsent(doc).is_empty() {
            self.sent = doc.clone();
            self.sent_idx = self.local_idx.clone();
        }
    }

    /// How many things this editor had unordered changes on that others deleted since the last
    /// call (the changes went with them).
    pub fn take_lost(&mut self) -> usize {
        std::mem::take(&mut self.lost_mine)
    }

    /// The drawing as the server has ordered it.
    pub fn confirmed(&self) -> &Drawing {
        &self.confirmed
    }

    /// The order keys of the confirmed drawing, as a snapshot's meta carries them.
    pub fn meta(&self) -> Value {
        self.confirmed_idx.to_json(&self.confirmed)
    }

    /// What a saved file is made from: the confirmed drawing, its order keys and the revision it
    /// stands for, read in one go so they can never come from different moments.
    pub fn snapshot(&self) -> (Drawing, Value, u64) {
        (self.confirmed.clone(), self.meta(), self.client.rev())
    }

    /// The order keys of the drawing being edited.
    pub fn local_idx(&self) -> &Idx {
        &self.local_idx
    }

    pub fn local_idx_mut(&mut self) -> &mut Idx {
        self.changes += 1;
        &mut self.local_idx
    }

    /// What this editor has made that the server has not ordered (in flight and unsent), to be
    /// put back on a new drawing after a restart from the server.
    pub fn take_dropped(&self, doc: &Drawing) -> Dropped {
        let mut idx = self.local_idx.scratch();
        let ops = diff(&self.confirmed, &self.confirmed_idx, doc, &mut idx);
        let pending = self.client.pending();
        let sent: HashMap<(&Item, &str), &Option<Value>> = pending.iter().map(|r| ((&r.item, r.prop.as_str()), &r.val)).collect();
        let mut was = Values::new(&self.confirmed, &self.confirmed_idx);
        let flight = ops
            .iter()
            .filter(|r| sent.get(&(&r.item, r.prop.as_str())) == Some(&&r.val))
            .map(|r| ((r.item.clone(), r.prop.clone()), was.get(&r.item, &r.prop)))
            .collect();
        Dropped { ops, flight }
    }

    /// Puts what [`SimState::take_dropped`] returned onto `doc` (started again from the server's
    /// state with this state): the writes go into what is edited, so they go out as new changes.
    /// A write that was in flight goes back only where `doc` still has the value it was written
    /// over: else the server ordered it already (`doc` has it) or someone changed that since (their
    /// later edit stays). A write left out that way is not counted as lost: most often it was
    /// ordered and its answer never came. Returns how many writes had nowhere to go.
    pub fn reapply(&mut self, d: Dropped, doc: &mut Drawing) -> usize {
        self.changes += 1;
        let mut now = Values::new(doc, &self.local_idx);
        let ops: Vec<Reg> = d
            .ops
            .into_iter()
            .filter(|r| match d.flight.get(&(r.item.clone(), r.prop.clone())) {
                Some(base) => near(now.get(&r.item, &r.prop).as_ref(), base.as_ref()),
                None => true,
            })
            .collect();
        let mut cx = ApplyCx::default();
        apply(doc, &mut self.local_idx, &ops, &mut cx);
        cx.dropped
    }
}

/// How far apart two numbers may be (relative to their size, at least 1) and still be the same
/// value: a drawing read from a saved file (one joining or starting again gets the server's that
/// way) has angles written in degrees and read back in radians, hatch lines rotated and scaled
/// and back, a few units in the last place off (1e-14 on 45°); an edit moves them far more.
const NEAR: f64 = 1e-9;

/// Whether `a` and `b` are the same value, real numbers within [`NEAR`] (see there).
pub(super) fn near(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        // Whole numbers (counts, flags) only when equal: the drift is in real ones.
        (Some(Value::Number(x)), Some(Value::Number(y))) => match (x.as_f64(), y.as_f64()) {
            (Some(fx), Some(fy)) if x.is_f64() || y.is_f64() => (fx - fy).abs() <= NEAR * fx.abs().max(fy.abs()).max(1.0),
            _ => x == y,
        },
        (Some(Value::Array(x)), Some(Value::Array(y))) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| near(Some(x), Some(y))),
        (Some(Value::Object(x)), Some(Value::Object(y))) => x.len() == y.len() && x.iter().all(|(k, v)| near(Some(v), y.get(k))),
        _ => a == b,
    }
}

/// The values of a drawing (order keys `idx`) for one pass, each item's properties worked out
/// once: a big object written in many properties is not read whole for each of them.
struct Values<'a> {
    doc: &'a Drawing,
    idx: &'a Idx,
    props: HashMap<Item, Option<serde_json::Map<String, Value>>>,
}

impl<'a> Values<'a> {
    fn new(doc: &'a Drawing, idx: &'a Idx) -> Self {
        Values { doc, idx, props: HashMap::new() }
    }

    /// The value `prop` of `item` has (none: no such item or property).
    fn get(&mut self, item: &Item, prop: &str) -> Option<Value> {
        if prop == P_ORDER {
            return self.idx.get(item).map(|k| Value::String(k.to_string()));
        }
        let doc = self.doc;
        self.props.entry(item.clone()).or_insert_with(|| props_of(doc, item)).as_ref()?.get(prop).cloned()
    }
}

fn exists(doc: &Drawing, i: &Item) -> bool {
    use super::Tab;
    match i {
        Item::Ent(h) => {
            let h = cadcraft_doc::Handle(*h);
            doc.model.contains(h) || doc.layouts.iter().any(|l| l.entities.contains(h)) || doc.blocks.values().any(|b| b.entities.contains(h))
        }
        Item::Rec(Tab::Block, n) => doc.block(n).is_some(),
        Item::Rec(Tab::Layer, n) => doc.layers.iter().any(|l| l.name.eq_ignore_ascii_case(n)),
        Item::Rec(Tab::Layout, n) => doc.layout(n).is_some(),
        _ => true,
    }
}
