//! Simultaneous editing: what an editor makes takes numbers from its server lease (handles,
//! generated names, constraint ids), so two editors making things at once never pick the same.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use cadcraft_doc::{Drawing, Entity, EntityKind, Handle, IdLease, Line};
use cadcraft_geom::Vec3;
use serde_json::json;

use super::*;
use crate::Session;
use crate::cmd::file::{EntityCodec, set_entity_codec, set_object_records};

fn session() -> Session {
    set_entity_codec(EntityCodec { groups: cadcraft_io::entity_groups, entity: cadcraft_io::entity_from_groups });
    set_object_records(cadcraft_io::object_records);
    Session::new()
}

/// A session whose drawing is edited together, lent `count` numbers from `from`.
fn leased(from: u64, count: u64) -> Session {
    let mut s = session();
    let ids = IdLease::on();
    ids.add(from, count);
    s.doc_mut().unwrap().attach_ids(ids);
    s
}

fn handles(s: &Session) -> BTreeSet<u64> {
    s.doc().unwrap().model.iter().map(|e| e.handle.0).collect()
}

fn line(s: &mut Session, x: f64) -> u64 {
    let before = handles(s);
    s.execute("line", &json!({"points": [[x, 0], [x, 10]]})).unwrap();
    let after = handles(s);
    let new: Vec<u64> = after.difference(&before).copied().collect();
    assert_eq!(new.len(), 1);
    new[0]
}

/// An undo goes back to an older drawing, but not to an older lease: the next object gets a new
/// handle, not the one the undone object had (which went to the others already).
#[test]
fn an_undo_never_gives_a_handle_out_again() {
    // Without a lease the handle comes from the drawing's seed, which the undo takes back.
    let mut s = session();
    let a = line(&mut s, 0.0);
    s.undo().unwrap();
    assert_eq!(line(&mut s, 1.0), a, "the seed goes back with the drawing");

    let mut s = leased(0x5000, 100);
    let a = line(&mut s, 0.0);
    s.undo().unwrap();
    let b = line(&mut s, 1.0);
    assert_eq!((a, b), (0x5000, 0x5001));
    assert_eq!(s.doc().unwrap().ids.left(), 98);
}

/// Two editors running ARRAY at once on the same drawing: counting up, both name the array's
/// block `*U1`, and the two blocks would become one (records are named). Leased, they differ.
#[test]
fn two_arrays_made_at_once_get_their_own_blocks() {
    let made = |s: &mut Session| {
        let h = line(s, 0.0);
        s.execute("arrayrect", &json!({"handles": [Handle(h).hex()], "rows": 2, "cols": 2, "rowSpacing": 4, "colSpacing": 4})).unwrap();
        s.doc().unwrap().blocks.keys().filter(|k| k.starts_with("*U")).cloned().collect::<Vec<_>>()
    };
    assert_eq!(made(&mut session()), made(&mut session()), "counting up, both make *U1");
    let a = made(&mut leased(0x5000, 100));
    let b = made(&mut leased(0x6000, 100));
    assert!(!a.is_empty() && a.iter().all(|n| !b.contains(n)), "{a:?} {b:?}");
}

/// Unnamed groups (`*A…`) and constraint ids are counted up too.
#[test]
fn unnamed_groups_and_constraint_ids_are_leased() {
    let group = |s: &mut Session| {
        let h = line(s, 0.0);
        s.set_selection(vec![Handle(h)]);
        s.execute("group", &json!({})).unwrap()["name"].as_str().unwrap().to_string()
    };
    assert_eq!(group(&mut session()), "*A1");
    assert_eq!(group(&mut leased(0x5000, 100)), "*A20481");

    let constrain = |s: &mut Session| {
        let h = line(s, 0.0);
        s.execute("geomconstraint", &json!({"type": "horizontal", "h1": Handle(h).hex()})).unwrap();
        s.doc().unwrap().constraints.iter().map(|c| c.id).collect::<Vec<_>>()
    };
    assert_eq!(constrain(&mut session()), [1]);
    assert_eq!(constrain(&mut leased(0x5000, 100)), [0x5001]);
}

/// Anonymous blocks brought in (paste, insert of a file) take leased names even when their own
/// name is free here: another editor may bring the same one in at once.
#[test]
fn anonymous_blocks_brought_in_are_renamed_from_the_lease() {
    let mut src = Drawing::new_metric();
    let mut b = cadcraft_doc::Block::new("*U7");
    b.anonymous = true;
    src.blocks.insert("*U7".into(), Arc::new(b));
    let d = Drawing::new_metric();
    assert!(crate::cmd::merge::block_renames(&d, &src, None).get("*U7").is_none_or(|n| n == "*U7"));
    let mut d = Drawing::new_metric();
    let ids = IdLease::on();
    ids.add(0x5000, 10);
    d.attach_ids(ids);
    assert_eq!(crate::cmd::merge::block_renames(&d, &src, None).get("*U7").map(String::as_str), Some("*U20480"));
}

/// A command needing more numbers than are left is refused whole and leaves the drawing as it
/// was; with more numbers it goes through.
#[test]
fn a_command_that_runs_out_of_numbers_is_refused() {
    let mut s = leased(0x5000, 1);
    let before = s.doc().unwrap().clone();
    let e = s.execute("line", &json!({"points": [[0, 0], [10, 0], [10, 10]]})).unwrap_err();
    assert!(e.to_string().contains("object numbers"), "{e}");
    assert_eq!(handles(&s), handles_of(&before));
    assert!(!s.doc().unwrap().ids.overrun(), "the overrun is taken");
    s.doc().unwrap().ids.add(0x6000, 10);
    s.execute("line", &json!({"points": [[0, 0], [10, 0], [10, 10]]})).unwrap();
    assert_eq!(handles(&s).len(), 2);
    assert!(handles(&s).iter().all(|h| s.doc().unwrap().ids.is_mine(*h) && *h < cadcraft_doc::LEASE_LIMIT));
}

/// The same for a LISP routine making objects without a command.
#[test]
fn a_routine_that_runs_out_of_numbers_is_undone_whole() {
    let mut s = leased(0x5000, 1);
    let code = "(entmake '((0 . \"LINE\") (10 0 0 0) (11 5 0 0))) (entmake '((0 . \"LINE\") (10 0 1 0) (11 5 1 0)))";
    let _ = s.lisp_eval(code, false, true, Vec::new()).unwrap();
    assert!(handles(&s).is_empty(), "{:?}", handles(&s));
    assert!(!s.doc().unwrap().ids.overrun());
}

fn handles_of(d: &Drawing) -> BTreeSet<u64> {
    d.model.iter().map(|e| e.handle.0).collect()
}

/// What counts as made since a mark, and what may still be given out, is this editor's own
/// numbers: other editors' objects can hold handles on either side of them.
#[test]
fn made_since_and_may_give_out_follow_the_lease() {
    let mut d = Drawing::new_metric();
    let ids = IdLease::on();
    ids.add(0x5000, 10);
    d.attach_ids(ids);
    let seed = d.handseed;
    assert_eq!(seed, 0x5000);
    let mine = d.new_handle();
    assert_eq!(mine, Handle(0x5000));
    assert!(d.new_since(mine, seed));
    assert!(!d.new_since(Handle(0x9000), seed), "another editor's, above the lease");
    assert!(!d.may_give_out(mine));
    assert!(d.may_give_out(Handle(0x5001)));
    assert!(!d.may_give_out(Handle(0x9000)));
}

/// minFrom is above every number the drawing holds below 2^32, so the lease never names
/// something already there.
#[test]
fn min_from_is_above_what_the_drawing_holds() {
    let mut d = Drawing::new_metric();
    d.handseed = 0x200;
    d.model.push(Entity::new(Handle(0x7777), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(1.0, 0.0, 0.0) })));
    d.model.push(Entity::new(Handle(cadcraft_doc::LEASE_LIMIT + 5), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(1.0, 0.0, 0.0) })));
    assert_eq!(min_from(&d), 0x7777);
    Arc::make_mut(&mut d.foreign).handles.insert(Handle(0x8888), ("LAYER".into(), "0".into()));
    assert_eq!(min_from(&d), 0x8888);
}

/// Every handle a saved file holds (group 5, and 105 of DIMSTYLE), counted.
fn file_handles(dxf: &str) -> HashMap<String, usize> {
    let lines: Vec<&str> = dxf.lines().map(str::trim).collect();
    let mut out = HashMap::new();
    for p in lines.chunks(2) {
        if let [c, v] = p
            && (*c == "5" || *c == "105")
        {
            *out.entry(v.to_string()).or_insert(0) += 1;
        }
    }
    out
}

/// One editor of the drawing as the sync tests drive it: the drawing, its sync state, a lease.
struct Ed {
    doc: Drawing,
    st: SimState,
}

impl Ed {
    fn open(doc: Drawing, rev: u64, from: u64) -> Ed {
        let mut doc = doc;
        let ids = IdLease::on();
        ids.add(from, 0x1000);
        doc.attach_ids(ids);
        let st = SimState::new(&doc, None, rev, 0);
        Ed { doc, st }
    }

    fn lines(&mut self, n: usize) {
        for i in 0..n {
            let h = self.doc.new_handle();
            self.doc.model.push(Entity::new(h, EntityKind::Line(Line { a: Vec3::new(i as f64, 0.0, 0.0), b: Vec3::new(i as f64, 5.0, 0.0) })));
        }
    }

    fn send(&mut self) -> Outgoing {
        self.st.take_outgoing(&self.doc, usize::MAX, MAX_BUNDLE_OPS).unwrap()
    }
}

/// A snapshot saved while others still hold older leases: its writer numbers its own records
/// above the objects, where an older lease may still give out handles. An editor that opened the
/// snapshot then gets objects with those handles; its own save still holds every handle once.
#[test]
fn a_snapshot_reopened_and_saved_again_holds_every_handle_once() {
    let mut base = Drawing::new_metric();
    for i in 0..5u64 {
        base.model.push(Entity::new(Handle(0x100 + i), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(i as f64 + 1.0, 0.0, 0.0) })));
    }
    base.handseed = 0x105;
    // B was lent numbers first, A after: A's lease is above B's objects, where the writer puts
    // the snapshot's own records.
    let mut b = Ed::open(base.clone(), 0, 0x1000);
    let mut a = Ed::open(base, 0, 0x2000);
    b.lines(5);
    let o = b.send();
    b.st.ack(1, &mut b.doc).unwrap();
    a.st.receive(o.base, 1, &o.ops, &mut a.doc).unwrap();

    // A saves the snapshot at revision 1.
    let (snap, _, rev) = a.st.snapshot();
    assert_eq!(rev, 1);
    let saved = cadcraft_io::write_dxf(&snap);
    assert!(file_handles(&saved).values().all(|n| *n == 1));

    // C opens it; A goes on from its old lease and C receives that.
    let reopened = cadcraft_io::read_dxf(saved.as_bytes()).unwrap();
    let mut c = Ed::open(reopened, rev, 0x9000);
    a.lines(40);
    let o = a.send();
    a.st.ack(2, &mut a.doc).unwrap();
    c.st.receive(o.base, 2, &o.ops, &mut c.doc).unwrap();
    assert_eq!(c.doc.model.len(), 50);

    let (snap, _, _) = c.st.snapshot();
    let saved = cadcraft_io::write_dxf(&snap);
    let twice: Vec<_> = file_handles(&saved).into_iter().filter(|(_, n)| *n > 1).collect();
    assert!(twice.is_empty(), "handles held twice: {twice:?}");
    let back = cadcraft_io::read_dxf(saved.as_bytes()).unwrap();
    assert_eq!(handles_of(&back), handles_of(&a.doc));
}

/// A transparent command ending inside one that ran out of numbers leaves the overrun for it:
/// the outer command is refused whole when it ends, and no number outside the lease stays.
#[test]
fn a_transparent_command_leaves_the_overrun_to_the_command_it_ran_in() {
    let mut s = leased(0x5000, 1);
    s.cmdline("line 0,0 10,0 10,10").unwrap();
    assert!(s.running.is_some());
    assert!(s.doc().unwrap().ids.overrun());
    s.cmdline("'thickness 2").unwrap();
    assert!(s.running.is_some(), "LINE goes on");
    s.cmdline("").unwrap();
    assert!(s.running.is_none());
    assert!(handles(&s).iter().all(|h| *h < cadcraft_doc::LEASE_LIMIT), "{:x?}", handles(&s));
    assert!(handles(&s).is_empty(), "LINE is refused whole: {:x?}", handles(&s));
    assert!(!s.doc().unwrap().ids.overrun());
}
