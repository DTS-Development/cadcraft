//! Simultaneous editing, the session side: the drawing's [`SimState`], what arrives from the
//! server while the drawing may not take it, undo of one's own steps only, and starting again
//! from a new snapshot with one's unordered edits.
//!
//! Nothing arrives into the drawing while a command has changed it and is not done (its undo
//! step, Esc and its own undo would take back what others did), nor while a LISP routine runs, a
//! transparent command waits, the Block Editor, REFEDIT or ARRAYEDIT Source is open, or an UNDO
//! BEgin group is open: it waits ([`Session::sim_flush`]). Nothing is sent then either, so no half
//! done command reaches the others. A command still at its first prompt (the drawing as it
//! started) takes what arrives, and starts from the drawing with it.

use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Weak};

use cadcraft_doc::IdLease;
use serde_json::Value;

use super::{Dropped, Item, Outgoing, Reg, SimState, min_from};
use crate::{DocState, Result, Session, Snapshot};

/// What arrived from the server, in its order.
#[derive(Clone, Debug)]
enum Held {
    /// The bundle in flight was ordered as this revision.
    Ack(u64),
    /// Another editor's bundle.
    Remote { base: u64, rev: u64, ops: Vec<Reg> },
    /// Things whose bundle the server refused for good: back to what it has ordered.
    Revert(HashSet<Item>),
}

/// A drawing edited together: its sync state and what waits to go into it.
#[derive(Clone, Debug)]
pub struct SimDoc {
    pub state: SimState,
    held: VecDeque<Held>,
    /// What is unsent, for the drawing (by pointer) and [`SimState::changes`] it was worked out
    /// for: a quiet frame asks several times, and a read-only drawing with edits not sent asks
    /// every frame (each answer compares the drawings).
    quiet: RefCell<Option<(Weak<cadcraft_doc::Drawing>, u64, Unsent)>>,
    /// Objects numbered outside the lease taken off the drawing unsent, not yet told.
    spare_dropped: usize,
    /// Records named too long to share whose changes were taken back, not yet told.
    long_dropped: usize,
}

/// What of a drawing is unsent: anything, and anything besides moved views.
#[derive(Clone, Copy, Debug)]
struct Unsent {
    any: bool,
    edits: bool,
}

impl SimDoc {
    /// What is kept about `doc`, if it is still about it.
    fn kept(&self, doc: &Arc<cadcraft_doc::Drawing>) -> Option<Unsent> {
        let q = self.quiet.borrow();
        let (d, n, u) = q.as_ref()?;
        (*n == self.state.changes() && std::ptr::eq(d.as_ptr(), Arc::as_ptr(doc))).then_some(*u)
    }

    fn keep(&self, doc: &Arc<cadcraft_doc::Drawing>, u: Unsent) {
        *self.quiet.borrow_mut() = Some((Arc::downgrade(doc), self.state.changes(), u));
    }

    /// What is unsent of `doc`, worked out once for it.
    fn unsent(&self, doc: &Arc<cadcraft_doc::Drawing>) -> Unsent {
        if let Some(u) = self.kept(doc) {
            return u;
        }
        let regs = self.state.unsent(doc);
        let u = Unsent { any: !regs.is_empty(), edits: regs.iter().any(|r| !super::model::view_write(doc, r)) };
        self.keep(doc, u);
        u
    }

    /// Lets go of what is kept, before `doc` is changed in place for a view (see
    /// `DocState::in_place_for_view`). Returns what still holds after the change, for
    /// [`SimDoc::viewed`]: a moved view adds no edit.
    pub(crate) fn forget_quiet(&self, doc: &Arc<cadcraft_doc::Drawing>) -> Option<bool> {
        let edits = self.kept(doc).map(|u| u.edits);
        self.quiet.borrow_mut().take();
        edits
    }

    /// `doc` was changed in place for a view: what was kept (`edits`, from
    /// [`SimDoc::forget_quiet`]) is kept again, the moved view unsent. So one who only watches
    /// and pans does not compare the drawings every frame.
    pub(crate) fn viewed(&self, doc: &Arc<cadcraft_doc::Drawing>, edits: Option<bool>) {
        if let Some(edits) = edits {
            self.keep(doc, Unsent { any: true, edits });
        }
    }

    /// Whether nothing of `doc` is unsent.
    fn nothing_unsent(&self, doc: &Arc<cadcraft_doc::Drawing>) -> bool {
        !self.unsent(doc).any
    }
}

/// What a drawing started again from a new snapshot keeps: the edits not ordered yet, and the
/// lease (its numbers not given out are still this editor's).
pub struct Carry {
    dropped: Dropped,
    ids: IdLease,
}

impl Carry {
    /// Whether there are edits to put back.
    pub fn is_empty(&self) -> bool {
        self.dropped.is_empty()
    }

    /// How many writes there are to put back.
    pub fn len(&self) -> usize {
        self.dropped.len()
    }

    /// Numbers left in the lease it keeps.
    pub fn ids_left(&self) -> u64 {
        self.ids.left()
    }
}

impl DocState {
    /// Undo or redo of a step while edited together (`snap.doc` the drawing to go back to,
    /// `after` the one the step left): only what the step changed goes back. Returns the
    /// opposite step.
    pub(crate) fn sim_step(&mut self, snap: Snapshot, after: Arc<cadcraft_doc::Drawing>) -> Snapshot {
        let shown = self.doc.clone();
        if let Some(sim) = self.sim.as_mut() {
            super::restore(Arc::make_mut(&mut self.doc), sim.state.local_idx_mut(), &snap.doc, &after);
        }
        let doc = &self.doc;
        let selection = std::mem::replace(&mut self.selection, snap.selection.into_iter().filter(|h| doc.entity(*h).is_some()).collect());
        self.follow_layout(&shown);
        self.reconcile_untiled_twist();
        self.revision += 1;
        Snapshot { label: snap.label, doc: after, selection, after: Some(snap.doc) }
    }
}

impl Session {
    /// Starts simultaneous editing on the active drawing as it is (the server's snapshot at
    /// revision `rev`; `meta` its order keys). `carry` is what [`Session::sim_take_carry`] took off
    /// the drawing this one replaces: its edits go back on and its lease stays. Returns how many
    /// of those edits had nowhere to go (what they changed was deleted meanwhile).
    pub fn sim_enable(&mut self, meta: Option<&Value>, rev: u64, last_seq: u64, carry: Option<Carry>) -> Result<usize> {
        let st = self.state_mut()?;
        let clean = Arc::ptr_eq(&st.doc, &st.saved);
        let (ids, dropped) = match carry {
            Some(c) => (c.ids, Some(c.dropped)),
            None => (IdLease::on(), None),
        };
        Arc::make_mut(&mut st.doc).attach_ids(ids);
        if clean {
            st.saved = st.doc.clone();
        }
        // Steps made before have no drawing after them: undo could only swap whole drawings.
        st.undo.clear();
        st.redo.clear();
        st.sim_undo = true;
        let mut state = SimState::new(&st.doc, meta, rev, last_seq);
        let mut lost = 0;
        if let Some(d) = dropped {
            lost = state.reapply(d, Arc::make_mut(&mut st.doc));
            st.revision += 1;
        }
        st.sim = Some(Box::new(SimDoc { state, held: VecDeque::new(), quiet: RefCell::new(None), spare_dropped: 0, long_dropped: 0 }));
        Ok(lost)
    }

    /// Stops simultaneous editing on the active drawing: it goes on alone, numbering new objects
    /// above every one it has.
    pub fn sim_off(&mut self) {
        let Ok(st) = self.state_mut() else { return };
        if st.sim.take().is_none() {
            return;
        }
        st.sim_undo = false;
        st.undo.clear();
        st.redo.clear();
        let clean = Arc::ptr_eq(&st.doc, &st.saved);
        let d = Arc::make_mut(st.drawing_arc_mut());
        d.handseed = d.handseed.max(min_from(d) + 1);
        d.ids = IdLease::default();
        if clean {
            st.saved = st.doc.clone();
        }
    }

    pub fn sim_on(&self) -> bool {
        self.state().is_ok_and(|s| s.sim.is_some())
    }

    fn sim(&self) -> Option<&SimDoc> {
        self.state().ok()?.sim.as_deref()
    }

    /// Whether the drawing may take what arrives and send what changed now (see the module).
    pub fn sim_quiet(&self) -> bool {
        let Ok(st) = self.state() else { return false };
        if st.block_edit.is_some() || st.doc.refedit.is_some() || st.undo_ctl.group.is_some() || crate::cmd::array::source_open(&st.doc) {
            return false;
        }
        if self.suspended.is_some() || self.lisp_running() || self.in_script {
            return false;
        }
        self.running.as_ref().is_none_or(|r| Arc::ptr_eq(&r.before, &st.doc))
    }

    /// The next bundle to send, when the drawing is quiet, nothing is in flight and something
    /// changed (see [`SimState::take_outgoing`]).
    pub fn sim_take_outgoing(&mut self, max_bytes: usize, max_ops: usize) -> Option<Outgoing> {
        if !self.sim_quiet() {
            return None;
        }
        let st = self.state_mut().ok()?;
        let sim = st.sim.as_mut()?;
        // A command that took numbers outside the lease is being refused.
        if !sim.held.is_empty() || st.doc.ids.overrun() {
            return None;
        }
        if !sim.state.inflight() && sim.kept(&st.doc).is_some_and(|u| !u.any) {
            return None;
        }
        let out = sim.state.take_outgoing(&st.doc, max_bytes, max_ops);
        let spare = sim.state.take_spare();
        if !spare.is_empty() {
            // Taken back (the drawing is quiet), with the rest sent next time.
            let long = spare.iter().filter(|i| i.name_too_long()).count();
            sim.long_dropped += long;
            sim.spare_dropped += spare.len() - long;
            sim.held.push_back(Held::Revert(spare));
            let _ = self.sim_flush();
            return None;
        }
        // Nothing went and nothing is in flight: nothing is unsent.
        if out.is_none() && !sim.state.inflight() {
            sim.keep(&st.doc, Unsent { any: false, edits: false });
        }
        out
    }

    /// The bundle in flight was ordered as `rev`. An error means this editor is out of step and
    /// has to start again from the server's state.
    pub fn sim_ack(&mut self, rev: u64) -> std::result::Result<(), String> {
        self.sim_hold(Held::Ack(rev))
    }

    /// Another editor's bundle, ordered as `rev`, written on `base`. Errors as [`Session::sim_ack`].
    pub fn sim_receive(&mut self, base: u64, rev: u64, ops: Vec<Reg>) -> std::result::Result<(), String> {
        self.sim_hold(Held::Remote { base, rev, ops })
    }

    fn sim_hold(&mut self, h: Held) -> std::result::Result<(), String> {
        let st = self.state_mut().map_err(|e| e.to_string())?;
        let Some(sim) = st.sim.as_mut() else { return Ok(()) };
        sim.held.push_back(h);
        self.sim_flush().map(|_| ())
    }

    /// Puts what arrived into the drawing when it is quiet (call it again when a command ends).
    /// Returns whether anything went in.
    pub fn sim_flush(&mut self) -> std::result::Result<bool, String> {
        if self.sim().is_none_or(|s| s.held.is_empty()) || !self.sim_quiet() {
            return Ok(false);
        }
        let at_prompt = self.running.is_some();
        let st = self.state_mut().map_err(|e| e.to_string())?;
        let Some(sim) = st.sim.as_mut() else { return Ok(false) };
        let clean = Arc::ptr_eq(&st.doc, &st.saved);
        // Worked on a copy (the lists stay shared): the drawing changes only when a write went in.
        let mut doc = (*st.doc).clone();
        let mut changed = false;
        let mut res = Ok(());
        while let Some(h) = sim.held.pop_front() {
            let r = match h {
                Held::Ack(rev) => sim.state.ack(rev, &mut doc),
                Held::Remote { base, rev, ops } => sim.state.receive(base, rev, &ops, &mut doc),
                Held::Revert(items) => Ok(sim.state.revert(&items, &mut doc)),
            };
            match r {
                Ok(w) => changed |= !w.is_empty(),
                Err(e) => {
                    sim.held.clear();
                    res = Err(e);
                    break;
                }
            }
        }
        if changed {
            st.doc = Arc::new(doc);
            let d = &st.doc;
            st.selection.retain(|h| d.entity(*h).is_some());
            st.previous_selection.retain(|h| d.entity(*h).is_some());
            if clean {
                st.saved = st.doc.clone();
            }
            st.revision += 1;
            // A command at its first prompt starts from the drawing with what arrived.
            if at_prompt {
                let doc = st.doc.clone();
                if let Some(r) = self.running.as_mut() {
                    r.before = doc;
                }
            }
        }
        res.map(|()| changed)
    }

    /// The bundle in flight again, as it was sent (after a reconnect).
    pub fn sim_resend(&self) -> Option<Outgoing> {
        self.sim()?.state.resend()
    }

    /// The bundle in flight was refused: it goes again with the rest.
    pub fn sim_fail(&mut self) {
        if let Ok(st) = self.state_mut()
            && let Some(sim) = st.sim.as_mut()
        {
            sim.state.fail();
        }
    }

    /// The bundle in flight was refused for good (see [`Session::sim_inflight_items`]): it is not
    /// sent again, and what it wrote goes back to the server's state on the drawing (once it is
    /// quiet, like what arrives; undo steps are left as they are). The rest goes on being sent.
    /// Errors as [`Session::sim_ack`] (what waited before it may not fit).
    pub fn sim_refuse(&mut self) -> std::result::Result<(), String> {
        if let Ok(st) = self.state_mut()
            && let Some(sim) = st.sim.as_mut()
        {
            let items = sim.state.refuse();
            sim.held.push_back(Held::Revert(items));
        }
        self.sim_flush().map(|_| ())
    }

    /// How many things the bundle in flight writes (one alone cannot be cut smaller).
    pub fn sim_inflight_items(&self) -> usize {
        self.sim().and_then(|s| s.state.resend()).map_or(0, |o| o.ops.iter().map(|r| &r.item).collect::<HashSet<_>>().len())
    }

    pub fn sim_rev(&self) -> u64 {
        self.sim().map_or(0, |s| s.state.rev())
    }

    pub fn sim_safe_rev(&self) -> u64 {
        self.sim().map_or(0, |s| s.state.safe_rev())
    }

    pub fn sim_inflight(&self) -> bool {
        self.sim().is_some_and(|s| s.state.inflight())
    }

    pub fn sim_welcome_floor(&mut self, floor: u64) {
        if let Ok(st) = self.state_mut()
            && let Some(sim) = st.sim.as_mut()
        {
            sim.state.welcome_floor(floor);
        }
    }

    pub fn sim_set_floor(&mut self, floor: u64) {
        if let Ok(st) = self.state_mut()
            && let Some(sim) = st.sim.as_mut()
        {
            sim.state.set_floor(floor);
        }
    }

    /// Whether this editor has edits the server has not ordered yet (in flight or unsent).
    pub fn sim_unconfirmed(&self) -> bool {
        let Ok(st) = self.state() else { return false };
        st.sim.as_ref().is_some_and(|sim| sim.state.inflight() || !sim.nothing_unsent(st.drawing()))
    }

    /// As [`Session::sim_unconfirmed`], leaving out moved views (a viewport's pan and zoom, the
    /// model view's turn): what one who only watches has is never sent and is nothing to save.
    pub fn sim_unconfirmed_edits(&self) -> bool {
        let Ok(st) = self.state() else { return false };
        st.sim.as_ref().is_some_and(|sim| sim.state.inflight() || sim.unsent(st.drawing()).edits)
    }

    /// Whether what is unsent of the drawing is kept (not worked out again when asked).
    #[cfg(test)]
    pub(crate) fn sim_kept(&self) -> bool {
        let Ok(st) = self.state() else { return false };
        st.sim.as_ref().is_some_and(|sim| sim.kept(&st.doc).is_some())
    }

    /// Whether anything is in flight, waiting to go in, or unsent.
    pub fn sim_pending(&self) -> bool {
        let Ok(st) = self.state() else { return false };
        let Some(sim) = st.sim.as_ref() else { return false };
        sim.state.inflight() || !sim.held.is_empty() || !sim.nothing_unsent(st.drawing())
    }

    /// What a saved file is made from: the confirmed drawing, its order keys and its revision.
    pub fn sim_snapshot(&self) -> Option<(cadcraft_doc::Drawing, Value, u64)> {
        Some(self.sim()?.state.snapshot())
    }

    /// How many things this editor had unordered changes on that others deleted since the last call.
    pub fn sim_take_lost(&mut self) -> usize {
        self.state_mut().ok().and_then(|st| st.sim.as_mut()).map_or(0, |s| s.state.take_lost())
    }

    /// How many objects numbered outside the lease were taken off the drawing unsent since the
    /// last call (a command that ran out of numbers was not undone).
    pub fn sim_take_spare_dropped(&mut self) -> usize {
        self.state_mut().ok().and_then(|st| st.sim.as_mut()).map_or(0, |s| std::mem::take(&mut s.spare_dropped))
    }

    /// How many records named too long to share had their changes taken back since the last call.
    pub fn sim_take_long_dropped(&mut self) -> usize {
        self.state_mut().ok().and_then(|st| st.sim.as_mut()).map_or(0, |s| std::mem::take(&mut s.long_dropped))
    }

    /// Numbers left in the lease.
    pub fn sim_ids_left(&self) -> u64 {
        self.state().map_or(0, |st| st.drawing().ids.left())
    }

    /// How many more numbers than the lease held commands asked for since the last call (they
    /// were refused): the next lease asked for holds that many more.
    pub fn sim_take_short(&self) -> u64 {
        self.state().map_or(0, |st| st.drawing().ids.take_short())
    }

    /// The number of the bundle in flight.
    pub fn sim_inflight_seq(&self) -> Option<(u64, usize)> {
        self.sim()?.state.resend().map(|o| (o.seq, o.ops.len()))
    }

    /// The lowest a lease may start above (see [`min_from`]).
    pub fn sim_min_from(&self) -> u64 {
        self.state().map_or(0, |st| min_from(st.drawing()))
    }

    /// Takes the server's lease of `count` numbers from `from`. A lease that does not start above
    /// every number the drawing holds is refused (new objects would take old ones' numbers).
    pub fn sim_add_ids(&mut self, from: u64, count: u64) -> bool {
        let Ok(st) = self.state() else { return false };
        let d = st.drawing();
        if st.sim.is_none() || from <= min_from(d) {
            return false;
        }
        d.ids.add(from, count);
        true
    }

    /// Before the drawing starts again from a new snapshot: stops the command, closes the Block
    /// Editor (its changes not saved into the block are dropped) and takes what this editor has
    /// not had ordered, with its lease, for [`Session::sim_enable`] on the new drawing.
    pub fn sim_take_carry(&mut self) -> Option<Carry> {
        self.sim()?;
        while self.running.is_some() || self.lisp_running() {
            let before = (self.running.is_some(), self.lisp_running());
            self.cancel();
            if (self.running.is_some(), self.lisp_running()) == before {
                break;
            }
        }
        let st = self.state_mut().ok()?;
        if st.block_edit.is_some() {
            let _ = st.close_block_editor(false);
        }
        let sim = st.sim.take()?;
        st.sim_undo = false;
        Some(Carry { dropped: sim.state.take_dropped(&st.doc), ids: st.doc.ids.clone() })
    }
}
