#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::VecDeque;
use std::sync::Arc;

use cadcraft_color::Color;
use cadcraft_doc::{Block, Circle, Drawing, Entity, EntityKind, HVal, Handle, Insert, Layer, Line};
use cadcraft_geom::Vec3;
use craft_collab_ot::sim::Rng;

use super::model::canon;
use super::*;

fn line(h: u64, x: f64) -> Entity {
    Entity::new(Handle(h), EntityKind::Line(Line { a: Vec3::new(x, 0.0, 0.0), b: Vec3::new(x, 10.0, 0.0) }))
}

/// The drawing every editor starts from: layers, lines, a block with an insert of it, a line on
/// a layout.
fn base() -> Drawing {
    let mut d = Drawing::new_metric();
    d.layers.push(Layer::new("A"));
    d.layers.push(Layer::new("B"));
    for i in 0..20 {
        d.model.push(line(0x100 + i, i as f64));
    }
    let mut b = Block::new("BLK");
    b.entities.push(line(0x200, 1.0));
    b.entities.push(line(0x201, 2.0));
    d.blocks.insert("BLK".into(), Arc::new(b));
    d.model.push(Entity::new(Handle(0x300), EntityKind::Insert(Insert { block: "BLK".into(), ..Default::default() })));
    if let Some(l) = d.layouts.first_mut() {
        l.entities.push(line(0x400, 5.0));
    }
    d.handseed = 0x1000;
    d
}

enum Msg {
    Own(u64),
    Other(u64, u64, Vec<Reg>),
}

struct Ed {
    st: SimState,
    doc: Drawing,
    inbox: VecDeque<Msg>,
    next_h: u64,
}

fn all_handles(d: &Drawing) -> Vec<(u8, Handle)> {
    let mut v: Vec<(u8, Handle)> = d.model.iter().map(|e| (0, e.handle)).collect();
    for l in &d.layouts {
        v.extend(l.entities.iter().map(|e| (1, e.handle)));
    }
    for b in d.blocks.values() {
        v.extend(b.entities.iter().map(|e| (2, e.handle)));
    }
    v
}

fn modify(d: &mut Drawing, h: Handle, f: impl FnOnce(&mut Entity)) {
    if d.model.contains(h) {
        d.model.modify(h, f);
        return;
    }
    if let Some(l) = d.layouts.iter_mut().find(|l| l.entities.contains(h)) {
        l.entities.modify(h, f);
        return;
    }
    if let Some(b) = d.blocks.values_mut().find(|b| b.entities.contains(h)) {
        Arc::make_mut(b).entities.modify(h, f);
    }
}

fn remove(d: &mut Drawing, h: Handle) -> Option<Entity> {
    if let Some(e) = d.model.remove(h) {
        return Some((*e).clone());
    }
    for l in &mut d.layouts {
        if let Some(e) = l.entities.remove(h) {
            return Some((*e).clone());
        }
    }
    for b in d.blocks.values_mut() {
        if b.entities.contains(h) {
            return Arc::make_mut(b).entities.remove(h).map(|e| (*e).clone());
        }
    }
    None
}

const NAMES: [&str; 4] = ["A", "B", "C", "D"];

/// One random edit, as a command would make it.
fn edit(ed: &mut Ed, rng: &mut Rng) {
    let d = &mut ed.doc;
    let hs = all_handles(d);
    let pick = |rng: &mut Rng| hs.get(rng.below(hs.len().max(1))).map(|(_, h)| *h);
    match rng.below(17) {
        0 | 1 => {
            ed.next_h += 1;
            let mut e = line(ed.next_h, rng.below(100) as f64);
            e.common.layer = NAMES[rng.below(4)].into();
            d.model.push(e);
        }
        2 => {
            if let Some(h) = pick(rng) {
                remove(d, h);
            }
        }
        3 | 4 => {
            if let Some(h) = pick(rng) {
                let c = rng.below(255) as u8 + 1;
                modify(d, h, |e| e.common.color = Color::Index(c));
            }
        }
        5 => {
            if let Some(h) = pick(rng) {
                let x = rng.below(1000) as f64;
                modify(d, h, |e| {
                    if let EntityKind::Line(l) = &mut e.kind {
                        l.a.x = x;
                    }
                });
            }
        }
        6 => {
            // Another type with the same handle (a trim of a circle into an arc does this).
            if let Some(h) = pick(rng) {
                let r = rng.below(50) as f64 + 1.0;
                modify(d, h, |e| e.kind = EntityKind::Circle(Circle { center: Vec3::ZERO, radius: r }));
            }
        }
        7 => {
            if let Some(h) = pick(rng) {
                if rng.chance(1, 2) {
                    d.model.bring_to_front(h)
                } else {
                    d.model.send_to_back(h)
                };
            }
        }
        8 => {
            let n = NAMES[rng.below(4)];
            match d.layers.iter().position(|l| l.name.eq_ignore_ascii_case(n)) {
                None => d.layers.push(Layer::new(n)),
                Some(i) if rng.chance(1, 3) => {
                    d.layers.remove(i);
                }
                Some(i) => d.layers[i].color = Color::Index(rng.below(7) as u8 + 1),
            }
        }
        9 => {
            // A block made with what it holds, and an insert of it.
            let n = format!("N{}", rng.below(3));
            if d.block(&n).is_none() {
                ed.next_h += 1;
                let mut b = Block::new(&n);
                b.entities.push(line(ed.next_h, 3.0));
                d.blocks.insert(n.clone(), Arc::new(b));
            }
            ed.next_h += 1;
            d.model.push(Entity::new(Handle(ed.next_h), EntityKind::Insert(Insert { block: n, ..Default::default() })));
        }
        10 => {
            // Rename a block: its entities go with it.
            let names: Vec<String> = d.blocks.keys().cloned().collect();
            if let Some(old) = names.get(rng.below(names.len().max(1))) {
                let new = format!("R{}", rng.below(3));
                if d.block(&new).is_none()
                    && let Some(b) = d.blocks.remove(old)
                {
                    let mut b = (*b).clone();
                    b.name.clone_from(&new);
                    d.blocks.insert(new.clone(), Arc::new(b));
                    let ins: Vec<Handle> =
                        d.model.iter().filter(|e| matches!(&e.kind, EntityKind::Insert(i) if i.block == *old)).map(|e| e.handle).collect();
                    for h in ins {
                        let new = new.clone();
                        d.model.modify(h, |e| {
                            if let EntityKind::Insert(i) = &mut e.kind {
                                i.block = new;
                            }
                        });
                    }
                }
            }
        }
        11 => {
            let names: Vec<String> = d.blocks.keys().cloned().collect();
            if let Some(n) = names.get(rng.below(names.len().max(1))) {
                d.blocks.remove(n);
            }
        }
        12 => {
            // Move an entity between model space and a layout or a block.
            if let Some(h) = pick(rng)
                && let Some(e) = remove(d, h)
            {
                match rng.below(3) {
                    0 => d.model.push(e),
                    1 => match d.layouts.first_mut() {
                        Some(l) => l.entities.push(e),
                        None => d.model.push(e),
                    },
                    _ => match d.blocks.values_mut().next() {
                        Some(b) => Arc::make_mut(b).entities.push(e),
                        None => d.model.push(e),
                    },
                }
            }
        }
        13 => d.header.set("LTSCALE", HVal::Real(rng.below(10) as f64 + 1.0)),
        // Each user's own: never shared.
        14 => d.header.set("CLAYER", HVal::Str(NAMES[rng.below(4)].into())),
        15 => {
            // A group naming a handle of 2^53 or more (a file's own can be that high).
            let members = vec![pick(rng).unwrap_or(Handle(0x100)), Handle(BIG + rng.below(1000) as u64)];
            match d.groups.iter_mut().find(|g| g.name == "G") {
                Some(g) => g.members = members,
                None => d.groups.push(cadcraft_doc::Group { name: "G".into(), description: String::new(), selectable: true, members }),
            }
        }
        _ => {
            if let Some(h) = pick(rng) {
                let l = NAMES[rng.below(4)].to_string();
                modify(d, h, |e| e.common.layer = l);
            }
        }
    }
}

struct Server {
    rev: u64,
}

fn send(eds: &mut [Ed], srv: &mut Server, i: usize, rng: &mut Rng) {
    let max = if rng.chance(1, 3) { 200 } else { usize::MAX };
    let Some(out) = eds[i].st.take_outgoing(&eds[i].doc, max, 1 + rng.below(40)) else { return };
    // Measured while cut: the size of the writes as sent, without writing them again.
    let size = encode_ops(&out.ops).to_string().len();
    assert_eq!(out.bytes, (max != usize::MAX).then_some(size));
    srv.rev += 1;
    let ops = through_page(&out.ops);
    for (j, e) in eds.iter_mut().enumerate() {
        if j == i {
            e.inbox.push_back(Msg::Own(srv.rev));
        } else {
            e.inbox.push_back(Msg::Other(out.base, srv.rev, ops.clone()));
        }
    }
}

fn deliver(ed: &mut Ed) -> bool {
    let Some(m) = ed.inbox.pop_front() else { return false };
    match m {
        Msg::Own(rev) => ed.st.ack(rev, &mut ed.doc).map(|_| ()),
        Msg::Other(base, rev, ops) => ed.st.receive(base, rev, &ops, &mut ed.doc).map(|_| ()),
    }
    .unwrap();
    true
}

fn run(seed: u64, n: usize, steps: usize) {
    let mut rng = Rng::new(seed);
    let start = base();
    let mut eds: Vec<Ed> = (0..n)
        .map(|i| Ed { st: SimState::new(&start, None, 0, 0), doc: start.clone(), inbox: VecDeque::new(), next_h: 0x10000 * (i as u64 + 1) })
        .collect();
    let mut srv = Server { rev: 0 };
    for _ in 0..steps {
        let i = rng.below(n);
        match rng.below(4) {
            0 | 1 => edit(&mut eds[i], &mut rng),
            2 => send(&mut eds, &mut srv, i, &mut rng),
            _ => {
                deliver(&mut eds[i]);
            }
        }
    }
    // Everything goes out and arrives.
    loop {
        let mut busy = false;
        for ed in eds.iter_mut() {
            while deliver(ed) {
                busy = true;
            }
        }
        for i in 0..n {
            if !eds[i].st.inflight() && !eds[i].st.unsent(&eds[i].doc).is_empty() {
                send(&mut eds, &mut srv, i, &mut rng);
                busy = true;
            }
        }
        if !busy {
            break;
        }
    }
    let want = canon(eds[0].st.confirmed());
    for (i, e) in eds.iter().enumerate() {
        assert_eq!(canon(e.st.confirmed()), want, "seed {seed}: confirmed of editor {i}");
        assert_eq!(canon(&e.doc), want, "seed {seed}: drawing of editor {i}");
    }
    // A newcomer from the snapshot sorts like the others.
    let (snap, meta, _) = eds[0].st.snapshot();
    let idx = Idx::from_json(&meta, &snap).expect("meta fits the snapshot");
    assert!(idx.len() >= snap.model.len());
}

#[test]
fn random_edits_of_three_editors_converge() {
    for seed in 1..=120 {
        run(seed, 3, 300);
    }
}

#[test]
fn ops_survive_the_wire() {
    let ops = vec![
        Reg::new(Item::Ent(0x1f), "c.color", Some(serde_json::json!({"index": 3}))),
        Reg::new(Item::rec(Tab::Layer, "Walls:2"), P_EXISTS, None),
        Reg::new(Item::Head, "LTSCALE", Some(serde_json::json!({"real": 2.0}))),
    ];
    let back = decode_ops(&encode_ops(&ops)).unwrap();
    assert_eq!(back, ops);
    assert!(decode_ops(&serde_json::json!([{"e": "r:layer:Upper", "p": "$"}])).is_err());
}

/// The comparison sees what the fuzz edits change (otherwise convergence would prove nothing).
#[test]
fn canon_sees_every_kind_of_edit() {
    let b = base();
    let c0 = canon(&b);
    let mut eds = Ed { st: SimState::new(&b, None, 0, 0), doc: b.clone(), inbox: VecDeque::new(), next_h: 0x10000 };
    let mut rng = Rng::new(9);
    let mut seen = 0;
    for _ in 0..200 {
        let before = canon(&eds.doc);
        edit(&mut eds, &mut rng);
        if canon(&eds.doc) != before {
            seen += 1;
        }
    }
    assert!(seen > 100, "{seen}");
    assert_ne!(canon(&eds.doc), c0);
    // CLAYER is each user's own.
    let mut d = b.clone();
    d.header.set("CLAYER", HVal::Str("B".into()));
    assert_eq!(canon(&d), c0);
}

/// One editor alone: what it drew is what the server has, and nothing of it changes on the way.
#[test]
fn one_editor_ends_with_its_own_drawing() {
    let b = base();
    let mut ed = Ed { st: SimState::new(&b, None, 0, 0), doc: b.clone(), inbox: VecDeque::new(), next_h: 0x10000 };
    let mut rng = Rng::new(3);
    let mut rev = 0;
    for step in 0..400 {
        edit(&mut ed, &mut rng);
        if step % 3 == 0
            && let Some(out) = ed.st.take_outgoing(&ed.doc, usize::MAX, 1 + rng.below(40))
        {
            assert!(!out.ops.is_empty());
            rev += 1;
            let before = canon(&ed.doc);
            let fix = ed.st.ack(rev, &mut ed.doc).unwrap();
            assert!(fix.is_empty(), "step {step}: {fix:?}");
            assert_eq!(canon(&ed.doc), before, "step {step}");
        }
    }
    while let Some(_out) = ed.st.take_outgoing(&ed.doc, usize::MAX, usize::MAX) {
        rev += 1;
        ed.st.ack(rev, &mut ed.doc).unwrap();
    }
    assert_eq!(canon(ed.st.confirmed()), canon(&ed.doc));
}

/// Two editors change the same line at once: different properties both stay, the same property
/// takes the later write, and a delete wins over a change.
#[test]
fn concurrent_writes_to_one_line() {
    let b = base();
    let mut a = Ed { st: SimState::new(&b, None, 0, 0), doc: b.clone(), inbox: VecDeque::new(), next_h: 0x10000 };
    let mut c = Ed { st: SimState::new(&b, None, 0, 0), doc: b.clone(), inbox: VecDeque::new(), next_h: 0x20000 };
    let h = Handle(0x101);
    modify(&mut a.doc, h, |e| e.common.color = Color::Index(1));
    modify(&mut c.doc, h, |e| e.common.layer = "B".into());
    modify(&mut c.doc, Handle(0x102), |e| e.common.color = Color::Index(5));
    modify(&mut a.doc, Handle(0x102), |e| e.common.color = Color::Index(6));
    remove(&mut c.doc, Handle(0x103));
    modify(&mut a.doc, Handle(0x103), |e| e.common.color = Color::Index(2));
    let oa = a.st.take_outgoing(&a.doc, usize::MAX, usize::MAX).unwrap();
    let oc = c.st.take_outgoing(&c.doc, usize::MAX, usize::MAX).unwrap();
    // The server orders a, then c.
    a.st.ack(1, &mut a.doc).unwrap();
    a.st.receive(oc.base, 2, &oc.ops, &mut a.doc).unwrap();
    c.st.receive(oa.base, 1, &oa.ops, &mut c.doc).unwrap();
    c.st.ack(2, &mut c.doc).unwrap();
    for d in [&a.doc, &c.doc] {
        let e = d.model.get(h).unwrap();
        assert_eq!((e.common.color, e.common.layer.as_str()), (Color::Index(1), "B"));
        assert_eq!(d.model.get(Handle(0x102)).unwrap().common.color, Color::Index(5));
        assert!(!d.model.contains(Handle(0x103)));
    }
    assert_eq!(canon(&a.doc), canon(&c.doc));
}

/// A big drawing's order keys pack into a small meta, and a newcomer reads them back the same.
#[test]
fn meta_of_a_big_drawing_stays_small() {
    let mut d = base();
    for i in 0..100_000u64 {
        d.model.push(line(0x100_000 + i, (i % 100) as f64));
    }
    let mut st = SimState::new(&d, None, 0, 0);
    let meta = st.meta();
    let size = meta.to_string().len();
    assert!(size < 4_096, "{size}");
    // A few put on top and one moved down keep it small.
    let mut doc = d.clone();
    for i in 0..50u64 {
        doc.model.push(line(0x900_000 + i, 1.0));
    }
    doc.model.send_to_back(Handle(0x100_123));
    let _ = st.take_outgoing(&doc, usize::MAX, usize::MAX).unwrap();
    st.ack(1, &mut doc).unwrap();
    let meta = st.meta();
    assert!(meta.to_string().len() < 4_096, "{}", meta.to_string().len());
    let idx = Idx::from_json(&meta, st.confirmed()).unwrap();
    assert_eq!(idx.len(), st.local_idx().len());
}

/// Taking another editor's edit, sending one's own and having it ordered (with an edit not sent
/// yet on the way) never copy the whole table of order keys: on a drawing of many objects each
/// copy is a long pause.
#[test]
fn order_keys_are_not_copied_whole_for_each_edit() {
    let mut d = base();
    for i in 0..3_000u64 {
        d.model.push(line(0x100_000 + i, (i % 100) as f64));
    }
    let before = super::model::whole_copies();
    let mut a = Ed { st: SimState::new(&d, None, 0, 0), doc: d.clone(), inbox: VecDeque::new(), next_h: 0x10000 };
    let mut c = Ed { st: SimState::new(&d, None, 0, 0), doc: d.clone(), inbox: VecDeque::new(), next_h: 0x20000 };
    let mut rev = 0;
    for i in 0..20u64 {
        modify(&mut a.doc, Handle(0x100_000 + i), |e| e.common.color = Color::Index(1));
        // c has an edit of its own not sent yet while a's arrives.
        modify(&mut c.doc, Handle(0x100_100 + i), |e| e.common.color = Color::Index(2));
        let oa = a.st.take_outgoing(&a.doc, usize::MAX, usize::MAX).unwrap();
        rev += 1;
        a.st.ack(rev, &mut a.doc).unwrap();
        c.st.receive(oa.base, rev, &oa.ops, &mut c.doc).unwrap();
        assert!(c.st.pending(&c.doc));
        let oc = c.st.take_outgoing(&c.doc, usize::MAX, usize::MAX).unwrap();
        rev += 1;
        c.st.ack(rev, &mut c.doc).unwrap();
        a.st.receive(oc.base, rev, &oc.ops, &mut a.doc).unwrap();
        assert!(!a.st.pending(&a.doc) && !c.st.pending(&c.doc));
    }
    assert_eq!(super::model::whole_copies() - before, 0);
    assert_eq!(canon(&a.doc), canon(&c.doc));
    assert_eq!(canon(a.st.confirmed()), canon(&a.doc));
}

/// Asking what is unsent works the keys out on a copy thrown away after: with more new objects
/// than a copy keeps over the shared table, the whole table is still not copied for it.
#[test]
fn asking_what_is_unsent_does_not_copy_the_keys_whole() {
    let d = base();
    let st = SimState::new(&d, None, 0, 0);
    let mut doc = d.clone();
    for i in 0..5_000u64 {
        doc.model.push(line(0x100_000 + i, (i % 100) as f64));
    }
    let before = super::model::whole_copies();
    assert!(st.pending(&doc));
    assert_eq!(st.unsent(&doc).len(), st.unsent(&doc).len());
    assert_eq!(super::model::whole_copies() - before, 0);
}

/// Starting again from the server: an object written in many properties while they were in
/// flight is read whole once per pass, not once per property.
#[test]
fn writes_in_flight_read_each_object_once() {
    let d = base();
    let mut st = SimState::new(&d, None, 0, 0);
    let mut doc = d.clone();
    modify(&mut doc, Handle(0x100), |e| {
        e.common.color = Color::Index(1);
        e.common.layer = "A".into();
        e.common.thickness = 2.0;
    });
    let o = st.take_outgoing(&doc, usize::MAX, usize::MAX).unwrap();
    assert!(o.ops.len() >= 3, "{:?}", o.ops);
    let calls = super::model::props_of_calls();
    let dropped = st.take_dropped(&doc);
    assert_eq!(super::model::props_of_calls() - calls, 1);
    let mut again = SimState::new(&d, None, 0, 0);
    let mut fresh = d.clone();
    let calls = super::model::props_of_calls();
    assert_eq!(again.reapply(dropped, &mut fresh), 0);
    assert_eq!(super::model::props_of_calls() - calls, 1);
    assert_eq!(canon(&fresh), canon(&doc));
}

/// The keys read the same before and after the changes go into the shared table, and a copy
/// taken before keeps its own.
#[test]
fn order_keys_read_the_same_across_folds_and_copies() {
    let d = base();
    let mut idx = Idx::init(&d);
    let ents = || (0x100..0x100 + 6_000u64).map(Item::Ent);
    let mut want: std::collections::HashMap<Item, String> = ents().filter_map(|it| Some((it.clone(), idx.get(&it)?.to_string()))).collect();
    let others = idx.len() - want.len();
    let start = idx.clone();
    let mut rng = Rng::new(7);
    for n in 0..20_000u64 {
        let it = Item::Ent(0x100 + rng.below(6_000) as u64);
        if rng.chance(1, 3) {
            idx.remove(&it);
            want.remove(&it);
        } else {
            idx.set(it.clone(), format!("k{n}"));
            want.insert(it, format!("k{n}"));
        }
    }
    for it in ents() {
        assert_eq!(idx.get(&it), want.get(&it).map(String::as_str), "{it:?}");
    }
    assert_eq!(idx.len(), want.len() + others);
    // The copy taken before is as it was.
    let fresh = Idx::init(&d);
    assert_eq!(start.len(), fresh.len());
    assert!(ents().all(|it| start.get(&it) == fresh.get(&it)));
}

/// A header write whose value is not a header value is dropped: the variable stays as it was.
/// Deleting it (no value) still deletes it.
#[test]
fn a_header_write_that_does_not_read_is_dropped() {
    use super::model::{ApplyCx, apply};
    let mut d = base();
    d.header.vars.insert("LTSCALE".into(), HVal::Real(2.0));
    d.header.vars.insert("PDMODE".into(), HVal::Real(3.0));
    let mut idx = Idx::init(&d);
    let mut cx = ApplyCx::default();
    let ops = [Reg::new(Item::Head, "LTSCALE", Some(serde_json::json!({"no": "such"}))), Reg::new(Item::Head, "PDMODE", None)];
    apply(&mut d, &mut idx, &ops, &mut cx);
    assert!(matches!(d.header.vars.get("LTSCALE"), Some(HVal::Real(v)) if *v == 2.0));
    assert!(!d.header.vars.contains_key("PDMODE"));
    assert_eq!(cx.dropped, 1);
}

/// A write in flight goes back over a value read back from a saved file, which differs from the
/// one it was written over in the last digits (radians written as degrees and read back).
#[test]
fn a_write_in_flight_goes_back_over_an_angle_read_from_a_file() {
    let mut d = base();
    d.model.push(Entity::new(Handle(0x200), EntityKind::Arc(cadcraft_doc::Arc { center: Vec3::ZERO, radius: 5.0, start: 0.1, end: 2.0 })));
    d.handseed = 0x201;
    let mut st = SimState::new(&d, None, 0, 0);
    let mut doc = d.clone();
    modify(&mut doc, Handle(0x200), |e| {
        if let EntityKind::Arc(a) = &mut e.kind {
            a.start = 0.5;
        }
    });
    st.take_outgoing(&doc, usize::MAX, usize::MAX).unwrap();
    let dropped = st.take_dropped(&doc);
    // The server's drawing the way one joining gets it: through a DXF file.
    let mut fresh = cadcraft_io::read_dxf(cadcraft_io::write_dxf(&d).as_bytes()).unwrap();
    let start = |d: &Drawing| match &d.entity(Handle(0x200)).unwrap().kind {
        EntityKind::Arc(a) => a.start,
        _ => panic!("not an arc"),
    };
    assert_ne!(start(&fresh), 0.1);
    assert!((start(&fresh) - 0.1).abs() < 1e-15);
    let mut again = SimState::new(&fresh, None, 0, 0);
    assert_eq!(again.reapply(dropped, &mut fresh), 0);
    assert_eq!(start(&fresh), 0.5);
}

/// Only real numbers may be a few units in the last place apart: whole numbers (counts, flags,
/// numbers of things) are the same only when equal, however big.
#[test]
fn whole_numbers_are_near_only_when_equal() {
    use serde_json::json;
    let near = |a: Value, b: Value| super::state::near(Some(&a), Some(&b));
    assert!(near(json!(0.1), json!(0.100_000_000_000_000_02)));
    assert!(near(json!(4_294_967_296.0), json!(4_294_967_297.0)));
    assert!(!near(json!(4_294_967_296_u64), json!(4_294_967_297_u64)));
    assert!(!near(json!(-4_294_967_296_i64), json!(-4_294_967_297_i64)));
    assert!(near(json!(7_u64), json!(7_u64)));
    assert!(near(json!([1.0, 2]), json!([1.000_000_000_000_000_2, 2])));
    assert!(!near(json!([1.0, 5_000_000_000_u64]), json!([1.0, 5_000_000_001_u64])));
}

// ---------------------------------------------------------------------------------------------
// Handles of 2^53 and more inside values (a page reads JSON numbers as doubles)

/// The largest whole number below which a double holds every one, and an odd one above it (a
/// double holds only even ones from 2^53 on): BIG plus an even number reads rounded too.
const SAFE: u64 = (1 << 53) - 1;
const BIG: u64 = (1 << 53) + 1;

/// What reaches another editor through the page: the bundle's text read by `JSON.parse` and
/// written again by `JSON.stringify` (a JS number is a double, so a whole number above 2^53
/// comes rounded, and one of 2^64 or more as a fraction).
fn through_page(ops: &[Reg]) -> Vec<Reg> {
    fn js(v: &mut Value) {
        match v {
            Value::Number(n) if !n.is_f64() => {
                let f = n.as_f64().unwrap_or(f64::NAN);
                *v = if (0.0..18_446_744_073_709_551_616.0).contains(&f) {
                    Value::from(f as u64)
                } else if (-9_223_372_036_854_775_808.0..0.0).contains(&f) {
                    Value::from(f as i64)
                } else {
                    Value::from(f)
                };
            }
            Value::Array(a) => a.iter_mut().for_each(js),
            Value::Object(m) => m.values_mut().for_each(js),
            _ => {}
        }
    }
    let mut v: Value = serde_json::from_str(&encode_ops(ops).to_string()).unwrap();
    js(&mut v);
    decode_ops(&v).unwrap()
}

/// Objects naming other objects by handle, each handle at or just below 2^53.
fn big_refs(d: &mut Drawing, h: u64) {
    use cadcraft_doc::{Constraint, ConstraintKind, GeomRef, Group, HatchLoop, Viewport};
    let mut hatch: cadcraft_doc::Hatch =
        serde_json::from_value(serde_json::json!({"pattern": "SOLID", "solid": true, "loops": [], "id": 0, "origin": {"x": 0.0, "y": 0.0}})).unwrap();
    hatch.loops.push(HatchLoop {
        vertices: Vec::new(),
        outer: true,
        boundary_flags: None,
        sources: vec![Handle(BIG), Handle(SAFE), Handle(BIG + 2)],
    });
    hatch.associative = true;
    d.model.push(Entity::new(Handle(h), EntityKind::Hatch(hatch)));
    let dim = serde_json::json!({
        "type": "dimension", "kind": "aligned", "defpt": Vec3::ZERO, "textMid": Vec3::ZERO,
        "assoc": [
            {"point": "p13", "handle": BIG, "snap": "start"},
            {"point": "p14", "handle": SAFE, "snap": {"intersection": {"other": BIG + 4}}},
        ],
    });
    d.model.push(Entity::new(Handle(h + 1), serde_json::from_value(dim).unwrap()));
    let vp = Viewport { clip: Some(Handle(BIG + 6)), ..Default::default() };
    if let Some(l) = d.layouts.first_mut() {
        l.entities.push(Entity::new(Handle(h + 2), EntityKind::Viewport(vp)));
    }
    d.groups.push(Group { name: "Big".into(), description: String::new(), selectable: true, members: vec![Handle(0x100), Handle(BIG + 8)] });
    d.constraints.push(Constraint {
        id: 7,
        kind: ConstraintKind::Fix,
        refs: vec![GeomRef::whole(Handle(BIG + 10))],
        name: String::new(),
        expr: String::new(),
    });
    d.parametric.settings.bar_exceptions = vec![Handle(BIG + 12)];
    d.parametric.settings.dim_exceptions = vec![Handle(SAFE)];
}

/// Handles of 2^53 and more inside an object's values reach the other editor as they were.
#[test]
fn big_handles_inside_values_survive_the_page() {
    let start = base();
    let mut a = Ed { st: SimState::new(&start, None, 0, 0), doc: start.clone(), inbox: VecDeque::new(), next_h: 0x10000 };
    let mut b = Ed { st: SimState::new(&start, None, 0, 0), doc: start.clone(), inbox: VecDeque::new(), next_h: 0x20000 };
    big_refs(&mut a.doc, 0x10001);
    let out = a.st.take_outgoing(&a.doc, usize::MAX, usize::MAX).unwrap();
    let ops = through_page(&out.ops);
    a.st.ack(1, &mut a.doc).unwrap();
    b.st.receive(out.base, 1, &ops, &mut b.doc).unwrap();
    assert_eq!(canon(&b.doc), canon(&a.doc));
    assert_eq!(canon(b.st.confirmed()), canon(a.st.confirmed()));
    let g = b.doc.groups.iter().find(|g| g.name == "Big").expect("the group arrives");
    assert_eq!(g.members, vec![Handle(0x100), Handle(BIG + 8)]);
    assert_eq!(b.doc.constraints.last().map(|c| c.refs[0].handle), Some(Handle(BIG + 10)));
    // Then a change of each: only the handles move.
    for (h, by) in [(0x10001, 100), (0x10002, 200)] {
        modify(&mut a.doc, Handle(h), |e| match &mut e.kind {
            EntityKind::Hatch(x) => x.loops[0].sources[0].0 += by,
            EntityKind::Dimension(x) => x.assoc[0].handle.0 += by,
            _ => {}
        });
    }
    let out = a.st.take_outgoing(&a.doc, usize::MAX, usize::MAX).unwrap();
    let ops = through_page(&out.ops);
    a.st.ack(2, &mut a.doc).unwrap();
    b.st.receive(out.base, 2, &ops, &mut b.doc).unwrap();
    assert_eq!(canon(&b.doc), canon(&a.doc));
}
