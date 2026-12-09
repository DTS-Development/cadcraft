//! Simultaneous editing on sessions: what arrives waits for a command that changed the drawing,
//! undo takes back only one's own step, a reset keeps what was not ordered.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::sync::Arc;

use cadcraft_color::Color;
use cadcraft_doc::{Drawing, Entity, EntityKind, Handle, Line};
use cadcraft_geom::Vec3;
use serde_json::{Map, Value, json};

use super::model::canon;
use super::*;
use crate::Session;

enum Msg {
    Ack(u64),
    Remote(u64, u64, Vec<Reg>),
}

/// Editors of one drawing and a server that orders what they send (delivered when asked).
struct Net {
    s: Vec<Session>,
    rev: u64,
    inbox: Vec<VecDeque<Msg>>,
}

const L1: u64 = 0x100;
const L2: u64 = 0x101;
const L3: u64 = 0x102;

fn base() -> Drawing {
    let mut d = Drawing::new_metric();
    for (i, h) in [L1, L2, L3].into_iter().enumerate() {
        let y = i as f64 * 10.0;
        d.model.push(Entity::new(Handle(h), EntityKind::Line(Line { a: Vec3::new(0.0, y, 0.0), b: Vec3::new(10.0, y, 0.0) })));
    }
    d.handseed = 0x103;
    d
}

fn editor(d: Drawing, meta: Option<&Value>, rev: u64, from: u64) -> Session {
    let mut s = Session::empty();
    s.open_drawing(d, "shared", None);
    s.sim_enable(meta, rev, 0, None).unwrap();
    assert!(s.sim_add_ids(from, 0x1000));
    s
}

impl Net {
    fn start(n: usize) -> Net {
        let s = (0..n).map(|i| editor(base(), None, 0, 0x10000 * (i as u64 + 1))).collect();
        Net { s, rev: 0, inbox: (0..n).map(|_| VecDeque::new()).collect() }
    }

    /// Editor `i` sends what it has, if it may; the server orders it.
    fn send(&mut self, i: usize) -> bool {
        let Some(o) = self.s[i].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS) else { return false };
        self.rev += 1;
        for (j, inbox) in self.inbox.iter_mut().enumerate() {
            inbox.push_back(if j == i { Msg::Ack(self.rev) } else { Msg::Remote(o.base, self.rev, o.ops.clone()) });
        }
        true
    }

    fn deliver(&mut self, i: usize) {
        while let Some(m) = self.inbox[i].pop_front() {
            match m {
                Msg::Ack(rev) => self.s[i].sim_ack(rev).unwrap(),
                Msg::Remote(base, rev, ops) => self.s[i].sim_receive(base, rev, ops).unwrap(),
            }
        }
    }

    /// Everyone sends and takes everything until nothing moves.
    fn settle(&mut self) {
        loop {
            let mut moved = false;
            for i in 0..self.s.len() {
                moved |= self.send(i);
            }
            for i in 0..self.s.len() {
                moved |= !self.inbox[i].is_empty();
                self.deliver(i);
                moved |= self.s[i].sim_flush().unwrap();
            }
            if !moved {
                break;
            }
        }
    }

    fn converged(&self) -> Value {
        let c = canon(self.s[0].doc().unwrap());
        for s in &self.s[1..] {
            assert_eq!(canon(s.doc().unwrap()), c);
        }
        c
    }
}

fn set(s: &mut Session, h: u64, p: Value) {
    let mut p = p;
    p["handles"] = json!([Handle(h).hex()]);
    s.execute("properties.set", &p).unwrap();
}

fn ent(s: &Session, h: u64) -> Option<Arc<Entity>> {
    s.doc().unwrap().entity(Handle(h)).cloned()
}

fn color(s: &Session, h: u64) -> String {
    format!("{:?}", ent(s, h).unwrap().common.color)
}

fn order(s: &Session) -> Vec<u64> {
    s.doc().unwrap().model.iter().map(|e| e.handle.0).collect()
}

/// A takes back its colour; B's thickness on the same line and colour on another stay. Undo
/// that swapped the whole drawing back took B's changes back too, for everyone.
#[test]
fn undo_takes_back_my_step_only_and_redo_brings_it_again() {
    let run = |selective: bool| {
        let mut n = Net::start(2);
        n.s[0].state_mut().unwrap().sim_undo = selective;
        let red0 = color(&n.s[0], L1);
        set(&mut n.s[0], L1, json!({"color": 1}));
        n.settle();
        set(&mut n.s[1], L1, json!({"thickness": 2.0}));
        set(&mut n.s[1], L2, json!({"color": 3}));
        n.settle();
        n.s[0].undo().unwrap();
        n.settle();
        n.converged();
        let a = &n.s[0];
        (color(a, L1) == red0, ent(a, L1).unwrap().common.thickness, color(a, L2), n)
    };
    let (back, thick, c2, _) = run(false);
    assert!(back);
    assert_eq!(thick, 0.0, "the whole drawing swapped back: B's thickness is gone");
    let (back, thick, c2_kept, mut n) = run(true);
    assert!(back, "my colour went back");
    assert_eq!(thick, 2.0, "B's thickness stays");
    assert_ne!(c2_kept, c2);
    n.s[0].redo().unwrap();
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[1], L1), format!("{:?}", Color::from_aci(1)));
    assert_eq!(ent(&n.s[1], L1).unwrap().common.thickness, 2.0);
}

/// Undo of ERASE brings the line back where it was in the draw order, with what B added since
/// on top, on every editor.
#[test]
fn undo_of_erase_puts_it_back_in_its_place() {
    let mut n = Net::start(2);
    n.s[0].execute("erase", &json!({"handles": [Handle(L2).hex()]})).unwrap();
    n.settle();
    n.s[1].execute("line", &json!({"points": [[0, 50], [10, 50]]})).unwrap();
    n.settle();
    n.s[0].undo().unwrap();
    n.settle();
    n.converged();
    let o = order(&n.s[0]);
    assert_eq!(o.len(), 4);
    assert_eq!(&o[..3], &[L1, L2, L3]);
    // Redo erases it again, B's line stays.
    n.s[0].redo().unwrap();
    n.settle();
    n.converged();
    assert_eq!(order(&n.s[1]).len(), 3);
    assert!(ent(&n.s[1], L2).is_none());
}

/// An UNDO BEgin…End group is one step: undone, both changes go back. What arrived while it was
/// open waited and stays.
#[test]
fn undo_of_a_group_takes_back_its_steps() {
    let mut n = Net::start(2);
    let c0 = color(&n.s[0], L1);
    n.s[0].state_mut().unwrap().begin_undo_group();
    set(&mut n.s[0], L1, json!({"color": 1}));
    set(&mut n.s[0], L3, json!({"color": 2}));
    set(&mut n.s[1], L2, json!({"color": 5}));
    n.send(1);
    n.deliver(0);
    assert_ne!(color(&n.s[0], L2), color(&n.s[1], L2), "held while the group is open");
    n.s[0].state_mut().unwrap().end_undo_group();
    n.settle();
    n.s[0].undo().unwrap();
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[0], L1), c0);
    assert_eq!(color(&n.s[0], L3), c0);
    assert_eq!(color(&n.s[0], L2), format!("{:?}", Color::from_aci(5)));
}

/// BSAVE is one step of the drawing: undone, the block goes. The Block Editor keeps no second
/// sync state.
#[test]
fn a_block_saved_in_the_block_editor_can_be_undone() {
    let mut n = Net::start(2);
    let st = n.s[0].state_mut().unwrap();
    st.open_block_editor("PART", true).unwrap();
    assert!(st.block_edit.as_ref().unwrap().host.sim.is_none());
    assert!(st.sim.is_some());
    n.s[0].execute("line", &json!({"points": [[0, 0], [1, 1]]})).unwrap();
    let st = n.s[0].state_mut().unwrap();
    st.save_block_editor(None).unwrap();
    st.close_block_editor(false).unwrap();
    n.settle();
    assert!(n.s[1].doc().unwrap().block("PART").is_some());
    n.s[0].undo().unwrap();
    n.settle();
    n.converged();
    assert!(n.s[1].doc().unwrap().block("PART").is_none());
}

/// What arrives while a command has changed the drawing waits until it ends; Esc then keeps it.
#[test]
fn what_arrives_during_a_command_waits_and_esc_keeps_it() {
    for finish in [true, false] {
        let mut n = Net::start(2);
        n.s[0].cmdline("line 0,30 5,30 5,35").unwrap();
        assert!(n.s[0].running.is_some());
        set(&mut n.s[1], L1, json!({"color": 4}));
        n.settle();
        let blue = format!("{:?}", Color::from_aci(4));
        assert_ne!(color(&n.s[0], L1), blue, "waits while LINE runs");
        assert_eq!(order(&n.s[1]).len(), 3, "and LINE's segments are not sent while it runs");
        if finish {
            n.s[0].cmdline("").unwrap();
        } else {
            n.s[0].cancel();
        }
        assert!(n.s[0].running.is_none());
        n.settle();
        n.converged();
        assert_eq!(color(&n.s[0], L1), blue);
        // LINE keeps the segments drawn when it is cancelled, as in AutoCAD.
        assert_eq!(order(&n.s[1]).len(), 5);
    }
}

/// A command still at its first prompt takes what arrives and starts from it: Esc keeps it.
#[test]
fn a_command_at_its_first_prompt_takes_what_arrives() {
    let mut n = Net::start(2);
    n.s[0].cmdline("line").unwrap();
    set(&mut n.s[1], L1, json!({"color": 4}));
    n.settle();
    let blue = format!("{:?}", Color::from_aci(4));
    assert_eq!(color(&n.s[0], L1), blue);
    assert!(Arc::ptr_eq(&n.s[0].running.as_ref().unwrap().before, &n.s[0].state().unwrap().doc));
    n.s[0].cancel();
    assert_eq!(color(&n.s[0], L1), blue);
}

/// Others' edits do not make the drawing unsaved here.
#[test]
fn what_arrives_keeps_a_saved_drawing_saved() {
    let mut n = Net::start(2);
    assert!(!n.s[0].state().unwrap().is_dirty());
    set(&mut n.s[1], L1, json!({"color": 4}));
    n.settle();
    assert!(!n.s[0].state().unwrap().is_dirty());
    assert!(n.s[1].state().unwrap().is_dirty());
}

/// Starting again from a new snapshot keeps what was not ordered and the lease.
#[test]
fn a_reset_keeps_my_unsent_edits_and_lease() {
    let mut n = Net::start(2);
    set(&mut n.s[1], L2, json!({"color": 5}));
    n.settle();
    set(&mut n.s[0], L1, json!({"color": 1}));
    n.s[0].execute("line", &json!({"points": [[0, 70], [9, 70]]})).unwrap();
    let mine = *order(&n.s[0]).last().unwrap();
    // Meanwhile B changed more; A starts again from B's snapshot.
    set(&mut n.s[1], L3, json!({"color": 6}));
    n.send(1);
    n.inbox[0].clear();
    n.deliver(1);
    let (snap, meta, rev) = n.s[1].sim_snapshot().unwrap();
    let carry = n.s[0].sim_take_carry().unwrap();
    assert!(!carry.is_empty());
    let mut a = Session::empty();
    a.open_drawing(snap, "shared", None);
    assert_eq!(a.sim_enable(Some(&meta), rev, 0, Some(carry)).unwrap(), 0);
    n.s[0] = a;
    assert!(ent(&n.s[0], mine).is_some());
    assert_eq!(color(&n.s[0], L3), format!("{:?}", Color::from_aci(6)));
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[1], L1), format!("{:?}", Color::from_aci(1)));
    assert!(ent(&n.s[1], mine).is_some());
    // The lease went on: the next line is numbered after the first.
    n.s[0].execute("line", &json!({"points": [[0, 80], [9, 80]]})).unwrap();
    assert_eq!(*order(&n.s[0]).last().unwrap(), mine + 1);
}

/// Three editors drawing, recolouring, erasing, undoing and redoing at random, with bundles
/// arriving late: they end with the same drawing.
#[test]
fn random_edits_with_undo_converge() {
    for seed in 1..=30u64 {
        let mut r = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut next = |m: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r % m
        };
        let mut n = Net::start(3);
        for _ in 0..60 {
            let i = next(3) as usize;
            let hs: Vec<u64> = order(&n.s[i]);
            match next(8) {
                0 | 1 => {
                    let y = next(100) as f64;
                    n.s[i].execute("line", &json!({"points": [[0, y], [5, y]]})).unwrap();
                }
                2 if !hs.is_empty() => set(&mut n.s[i], hs[next(hs.len() as u64) as usize], json!({"color": next(7) + 1})),
                3 if !hs.is_empty() => set(&mut n.s[i], hs[next(hs.len() as u64) as usize], json!({"thickness": next(5) as f64})),
                4 if hs.len() > 1 => {
                    n.s[i].execute("erase", &json!({"handles": [Handle(hs[next(hs.len() as u64) as usize]).hex()]})).unwrap();
                }
                5 => {
                    n.s[i].undo().unwrap();
                }
                6 => {
                    n.s[i].redo().unwrap();
                }
                _ => {
                    n.send(i);
                    let j = next(3) as usize;
                    n.deliver(j);
                }
            }
        }
        n.settle();
        n.converged();
    }
}

/// What is kept about a quiet drawing (so a quiet frame compares nothing) never hides an edit:
/// one made while a bundle is in flight goes after it, one refused goes again, and one that
/// arrives from another editor is not taken for mine.
#[test]
fn a_drawing_kept_as_quiet_still_sends_what_comes_after() {
    let mut n = Net::start(2);
    assert!(!n.s[0].sim_unconfirmed() && !n.send(0));
    set(&mut n.s[0], L1, json!({"color": 1}));
    assert!(n.s[0].sim_unconfirmed());
    assert!(n.send(0));
    set(&mut n.s[0], L2, json!({"color": 2}));
    assert!(!n.send(0), "one bundle in flight at a time");
    n.deliver(0);
    assert!(n.s[0].sim_unconfirmed());
    assert!(n.send(0));
    n.deliver(0);
    assert!(!n.s[0].sim_unconfirmed() && !n.send(0));
    // Refused: it goes again.
    set(&mut n.s[0], L3, json!({"color": 3}));
    let first = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS).unwrap();
    n.s[0].sim_fail();
    assert!(n.s[0].sim_unconfirmed());
    let again = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS).unwrap();
    assert_eq!(super::encode_ops(&first.ops), super::encode_ops(&again.ops));
    n.s[0].sim_fail();
    n.settle();
    // Another editor's change leaves me with nothing of mine.
    set(&mut n.s[1], L1, json!({"color": 4}));
    n.settle();
    assert!(!n.s[0].sim_unconfirmed() && !n.send(0));
    n.converged();
    assert_eq!([L1, L2, L3].map(|h| color(&n.s[1], h)), [4, 2, 3].map(|i| format!("{:?}", Color::Index(i))));
}

/// A bundle refused for good: what it changed goes back to the server's state (while a command
/// runs, once it ends), nothing of it is sent again, and the editors agree.
#[test]
fn a_change_refused_for_good_goes_back_to_the_servers_state() {
    let mut n = Net::start(2);
    let first = color(&n.s[0], L1);
    set(&mut n.s[0], L1, json!({"color": 1}));
    let o = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS).unwrap();
    assert!(o.ops.iter().all(|r| r.item == o.ops[0].item));
    assert_eq!(n.s[0].sim_inflight_items(), 1);
    set(&mut n.s[0], L2, json!({"color": 3}));
    n.s[0].cmdline("line 0,30 5,30 5,35").unwrap();
    n.s[0].sim_refuse().unwrap();
    assert!(!n.s[0].sim_inflight());
    assert_ne!(color(&n.s[0], L1), first, "waits while LINE runs");
    n.s[0].cmdline("").unwrap();
    n.s[0].sim_flush().unwrap();
    assert_eq!(color(&n.s[0], L1), first);
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[1], L1), first);
    assert_eq!(color(&n.s[1], L2), format!("{:?}", Color::from_aci(3)));
    assert!(!n.s[0].sim_pending());
}

/// The last guard: an object numbered outside the lease that a command left on the drawing (its
/// number may be another editor's) is never sent; it is taken off and the rest goes.
#[test]
fn an_object_numbered_outside_the_lease_is_never_sent() {
    let mut n = Net::start(2);
    let spare = cadcraft_doc::LEASE_LIMIT + 7;
    {
        let st = n.s[0].state_mut().unwrap();
        let line = Entity::new(Handle(spare), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(1.0, 0.0, 0.0) }));
        Arc::make_mut(&mut st.doc).model.push(line);
    }
    set(&mut n.s[0], L1, json!({"color": 2}));
    let mut sent = vec![];
    for _ in 0..3 {
        if let Some(o) = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS) {
            sent.extend(o.ops.iter().map(|r| r.item.clone()));
            n.s[0].sim_fail();
        }
    }
    assert!(!sent.contains(&Item::Ent(spare)), "{sent:?}");
    assert!(sent.contains(&Item::Ent(L1)));
    assert!(ent(&n.s[0], spare).is_none(), "taken off the drawing");
    n.settle();
    n.converged();
    assert!(!n.s[0].sim_pending());
}

/// A layer read from a file with a name longer than a bundle reads back: changing it is never
/// sent (every editor would refuse it and start again); it goes back and the rest goes.
#[test]
fn a_record_named_too_long_is_never_sent() {
    let name: String = std::iter::repeat_n('가', 400).collect();
    let mut d = base();
    d.layers.push(cadcraft_doc::Layer::new(&name));
    let mut n = Net::start(2);
    n.s = (0..2).map(|i| editor(d.clone(), None, 0, 0x10000 * (i as u64 + 1))).collect();
    let layer_color = |s: &Session| format!("{:?}", s.doc().unwrap().layer(&name).unwrap().color);
    let first = layer_color(&n.s[0]);
    n.s[0].execute("layer.set", &json!({ "name": name, "color": 3 })).unwrap();
    assert_ne!(layer_color(&n.s[0]), first);
    set(&mut n.s[0], L1, json!({"color": 2}));
    let mut sent = vec![];
    for _ in 0..3 {
        if let Some(o) = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS) {
            sent.extend(o.ops.iter().map(|r| r.item.clone()));
            n.s[0].sim_fail();
        }
    }
    assert!(!sent.iter().any(Item::name_too_long), "{sent:?}");
    assert!(sent.contains(&Item::Ent(L1)));
    assert_eq!(layer_color(&n.s[0]), first, "taken back");
    assert_eq!(n.s[0].sim_take_long_dropped(), 1);
    assert_eq!(n.s[0].sim_take_spare_dropped(), 0);
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[1], L1), format!("{:?}", Color::from_aci(2)));
    assert!(!n.s[0].sim_pending());
}

/// A layout name of 255 Korean letters (765 bytes, within what LAYOUT takes) reaches the others:
/// the bundle reads back as it was sent.
#[test]
fn a_long_name_in_any_script_reads_back() {
    let mut n = Net::start(1);
    let name: String = std::iter::repeat_n('가', 255).collect();
    n.s[0].execute("layout.new", &json!({ "name": name })).unwrap();
    let o = n.s[0].sim_take_outgoing(usize::MAX, MAX_BUNDLE_OPS).unwrap();
    let back = decode_ops(&encode_ops(&o.ops)).unwrap();
    assert_eq!(back, o.ops);
}

/// A reset after my bundle was ordered (its answer lost) and another editor changed the same
/// things after it: what was in flight goes back only where the new snapshot still has what it
/// was written over, so the later edit stays. What I had not sent goes back as before.
#[test]
fn a_reset_does_not_put_back_my_ordered_bundle_over_later_edits() {
    let mut n = Net::start(2);
    set(&mut n.s[0], L1, json!({"color": 1}));
    n.s[0].execute("line", &json!({"points": [[0, 70], [9, 70]]})).unwrap();
    let mine = *order(&n.s[0]).last().unwrap();
    assert!(n.send(0));
    // Ordered and taken by B; A never hears of it.
    n.inbox[0].clear();
    n.deliver(1);
    set(&mut n.s[1], L1, json!({"color": 6}));
    set(&mut n.s[1], mine, json!({"color": 6}));
    assert!(n.send(1));
    n.inbox[0].clear();
    n.deliver(1);
    // Not sent yet: goes back whatever the snapshot has.
    set(&mut n.s[0], L2, json!({"color": 3}));
    let (snap, meta, rev) = n.s[1].sim_snapshot().unwrap();
    let carry = n.s[0].sim_take_carry().unwrap();
    let mut a = Session::empty();
    a.open_drawing(snap, "shared", None);
    assert_eq!(a.sim_enable(Some(&meta), rev, 0, Some(carry)).unwrap(), 0);
    n.s[0] = a;
    let cyan = format!("{:?}", Color::from_aci(6));
    assert_eq!(color(&n.s[0], L1), cyan);
    assert_eq!(color(&n.s[0], mine), cyan);
    n.settle();
    n.converged();
    assert_eq!(color(&n.s[1], L1), cyan);
    assert_eq!(color(&n.s[1], mine), cyan);
    assert_eq!(color(&n.s[1], L2), format!("{:?}", Color::from_aci(3)));
}

/// Realtime pan and zoom in a layout's viewport change the drawing in place (no revision): what
/// sync keeps about the drawing does not move it to a new address each frame (the lists drawn
/// from it are keyed by that address); what it worked out is kept again after (a view adds no
/// edit).
#[test]
fn panning_in_a_viewport_keeps_the_drawing_where_it_is() {
    let mut n = Net::start(1);
    n.s[0].execute("layout.set", &json!({ "name": "Layout1" })).unwrap();
    let r = n.s[0].execute("mview", &json!({ "p1": [20, 20], "p2": [220, 120] })).unwrap();
    let vp = r["viewports"][0].as_str().unwrap().to_string();
    n.s[0].execute("mspace", &json!({ "handle": vp })).unwrap();
    n.settle();
    assert!(!n.s[0].sim_unconfirmed());
    // The first frame copies the drawing the last undo step holds; the frames after it change
    // that copy.
    let st = n.s[0].state_mut().unwrap();
    st.set_view_quiet(st.view());
    let at = Arc::as_ptr(&st.doc);
    for i in 1..=3 {
        let st = n.s[0].state_mut().unwrap();
        let mut v = st.view();
        v.center.x += f64::from(i);
        st.set_view_quiet(v);
        assert_eq!(Arc::as_ptr(&st.doc), at, "frame {i}");
        assert_eq!(Arc::strong_count(&st.doc), 1, "frame {i}");
        // Asked every frame (the page's unsaved mark): the moved view is seen, from what was
        // kept (the drawings are not compared every frame).
        assert!(n.s[0].sim_kept(), "frame {i}");
        assert!(n.s[0].sim_unconfirmed(), "frame {i}");
        assert!(!n.s[0].sim_unconfirmed_edits(), "frame {i}");
    }
    n.settle();
    assert!(!n.s[0].sim_unconfirmed());
}

/// Moving the view inside a viewport (or turning the model view) is not an edit of mine waiting
/// to be ordered: one who only watches never sends it.
#[test]
fn a_moved_view_is_not_an_edit_waiting() {
    let mut n = Net::start(1);
    n.s[0].execute("layout.set", &json!({ "name": "Layout1" })).unwrap();
    let r = n.s[0].execute("mview", &json!({ "p1": [20, 20], "p2": [220, 120] })).unwrap();
    let vp = r["viewports"][0].as_str().unwrap().to_string();
    n.s[0].execute("mspace", &json!({ "handle": vp })).unwrap();
    n.settle();
    let st = n.s[0].state_mut().unwrap();
    let mut v = st.view();
    v.center.x += 5.0;
    v.height *= 2.0;
    st.set_view_quiet(v);
    assert!(n.s[0].sim_unconfirmed(), "the viewport's view did change");
    assert!(!n.s[0].sim_unconfirmed_edits());
    // In model space, a turned view goes into the active viewport record.
    n.s[0].execute("pspace", &json!({})).unwrap();
    n.s[0].execute("layout.set", &json!({ "name": "Model" })).unwrap();
    let st = n.s[0].state_mut().unwrap();
    let mut v = st.view();
    v.twist = 0.5;
    st.set_view_quiet(v);
    assert!(n.s[0].doc().unwrap().vports.iter().any(|c| c.is_active()));
    assert!(!n.s[0].sim_unconfirmed_edits());
    // An edit is.
    let h = Handle(L1).hex();
    n.s[0].execute("properties.set", &json!({ "handles": [h], "color": 3 })).unwrap();
    assert!(n.s[0].sim_unconfirmed_edits());
}

/// The dimensions of `d`: handle and shared properties.
fn dims(d: &Drawing) -> Vec<(u64, Option<Map<String, Value>>)> {
    d.model.iter().filter(|e| matches!(e.kind, EntityKind::Dimension(_))).map(|e| (e.handle.0, model::props_of(d, &Item::Ent(e.handle.0)))).collect()
}

#[test]
fn one_who_joins_from_the_saved_file_draws_a_moved_dimension_like_the_rest() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/apartment.dxf");
    let d = cadcraft_io::read_dxf(&std::fs::read(path).unwrap()).unwrap();
    assert!(dims(&d).len() > 3);
    // A file written and read back shares the same dimensions (what the writer works out,
    // the measurement and the text place, is not shared).
    let plain = cadcraft_io::read_dxf(cadcraft_io::write_dxf(&d).as_bytes()).unwrap();
    assert_eq!(dims(&d), dims(&plain));
    let mut n = Net { s: vec![editor(d, None, 0, 0x10000)], rev: 0, inbox: vec![VecDeque::new()] };
    let all: Vec<String> = n.s[0].doc().unwrap().model.iter().map(|e| e.handle.hex()).collect();
    n.s[0].execute("rotate", &json!({ "handles": all, "base": [1.234_567_89, 9.876_543_21], "angle": 21.123_456_789 })).unwrap();
    n.settle();
    // B joins from the room's saved file: its dimensions come with the blocks the writer made.
    let (snap, meta, rev) = n.s[0].sim_snapshot().unwrap();
    let back = cadcraft_io::read_dxf(cadcraft_io::write_dxf(&snap).as_bytes()).unwrap();
    let mut b = Session::empty();
    b.open_drawing(back, "shared", None);
    b.sim_enable(Some(&meta), rev, 0, None).unwrap();
    n.s.push(b);
    n.inbox.push(VecDeque::new());
    assert_eq!(dims(n.s[0].doc().unwrap()), dims(n.s[1].doc().unwrap()));
    let block = |s: &Session, h: u64| match &s.doc().unwrap().entity(Handle(h)).unwrap().kind {
        EntityKind::Dimension(d) => d.block.clone(),
        _ => panic!("not a dimension"),
    };
    assert!(block(&n.s[1], 0x132).is_some());
    // A moves a dimension: B draws it from its points, not from the block it came with.
    n.s[0].execute("move", &json!({ "handles": [Handle(0x132).hex()], "from": [0, 0], "to": [500, 300] })).unwrap();
    n.settle();
    assert_eq!(block(&n.s[0], 0x132), None);
    assert_eq!(block(&n.s[1], 0x132), None);
    assert_eq!(dims(n.s[0].doc().unwrap()), dims(n.s[1].doc().unwrap()));
    // And the other way.
    n.s[1].execute("move", &json!({ "handles": [Handle(0x133).hex()], "from": [0, 0], "to": [10, 10] })).unwrap();
    n.settle();
    assert_eq!(block(&n.s[1], 0x133), None);
    assert_eq!(dims(n.s[0].doc().unwrap()), dims(n.s[1].doc().unwrap()));
}

/// Dimensions of `s`'s drawing that use `style` (any case) and still draw the block they were
/// read with.
fn linked_dims(s: &Session, style: &str) -> Vec<u64> {
    let d = s.doc().unwrap();
    let mut out: Vec<u64> = std::iter::once(&d.model)
        .chain(d.layouts.iter().map(|l| &l.entities))
        .flat_map(|st| st.iter())
        .filter_map(|e| match &e.kind {
            EntityKind::Dimension(dm) if dm.block.is_some() && dm.style.eq_ignore_ascii_case(style) => Some(e.handle.0),
            _ => None,
        })
        .collect();
    out.sort_unstable();
    out
}

#[test]
fn a_changed_dimension_or_text_style_redraws_its_dimensions_for_everyone() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/apartment.dxf");
    let d = cadcraft_io::read_dxf(&std::fs::read(path).unwrap()).unwrap();
    let mut n = Net { s: vec![editor(d, None, 0, 0x10000)], rev: 0, inbox: vec![VecDeque::new()] };
    // B joins from the room's saved file: both hold the blocks the dimensions were read with.
    let (snap, meta, rev) = n.s[0].sim_snapshot().unwrap();
    let back = cadcraft_io::read_dxf(cadcraft_io::write_dxf(&snap).as_bytes()).unwrap();
    let mut b = Session::empty();
    b.open_drawing(back, "shared", None);
    b.sim_enable(Some(&meta), rev, 0, None).unwrap();
    n.s.push(b);
    n.inbox.push(VecDeque::new());
    let doc = n.s[0].doc().unwrap();
    let style = doc
        .model
        .iter()
        .find_map(|e| match &e.kind {
            EntityKind::Dimension(dm) if dm.block.is_some() => Some(dm.style.clone()),
            _ => None,
        })
        .unwrap();
    let text = doc.dim_style(&style).map(|st| st.text_style.clone()).unwrap();
    assert!(!linked_dims(&n.s[0], &style).is_empty());
    assert_eq!(linked_dims(&n.s[0], &style), linked_dims(&n.s[1], &style));
    // B changes the arrows of the style: every dimension with it is drawn again, on A too.
    n.s[1].execute("dimstyle", &json!({ "name": style, "DIMASZ": 7.5, "current": false })).unwrap();
    n.settle();
    assert_eq!(linked_dims(&n.s[1], &style), Vec::<u64>::new());
    assert_eq!(linked_dims(&n.s[0], &style), Vec::<u64>::new());
    assert_eq!(dims(n.s[0].doc().unwrap()), dims(n.s[1].doc().unwrap()));
    // A and B start again from the file, and A changes the text style the dimensions use.
    let d = cadcraft_io::read_dxf(&std::fs::read(path).unwrap()).unwrap();
    let mut n =
        Net { s: vec![editor(d.clone(), None, 0, 0x10000), editor(d, None, 0, 0x20000)], rev: 0, inbox: vec![VecDeque::new(), VecDeque::new()] };
    assert!(!linked_dims(&n.s[1], &style).is_empty());
    n.s[0].execute("style", &json!({ "name": text, "widthFactor": 1.7, "current": false })).unwrap();
    n.settle();
    assert_eq!(linked_dims(&n.s[0], &style), Vec::<u64>::new());
    assert_eq!(linked_dims(&n.s[1], &style), Vec::<u64>::new());
}
