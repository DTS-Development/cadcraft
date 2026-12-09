//! The PPM page's simultaneous-editing messages, in the orders the page sends them: pages that
//! open one drawing, a server that orders what they send and hands out ids.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use cadcraft_engine::Session;
use cadcraft_engine::cmd::file::{IoHooks, set_io};
use cadcraft_engine::doc::Handle;
use cadcraft_engine::hostlock::{self, Lock};
use cadcraft_ui_egui::{CadApp, HostView, Services};
use serde_json::{Value, json};

use crate::sync_glue::{Opened, SyncGlue};

fn io() {
    set_io(IoHooks {
        read: |b, name| cadcraft_io::read(b, name).map_err(|e| e.to_string()),
        write: |d, name| cadcraft_io::write(d, name).map_err(|e| e.to_string()),
        plot: None,
    });
}

/// Three lines, as the saved copy a room starts from.
fn base() -> Vec<u8> {
    io();
    let mut s = Session::new();
    for y in [0, 10, 20] {
        s.execute("line", &json!({ "points": [[0, y], [10, y]] })).unwrap();
    }
    cadcraft_io::write(s.doc().unwrap(), "base.dxf").unwrap()
}

/// A page framing the editor: the bridge's part (opens, the lock) and the glue.
struct Page {
    app: CadApp,
    glue: SyncGlue,
    /// This page's host lock while another page runs (the lock is per thread).
    lock: Option<Lock>,
}

impl Page {
    fn new() -> Page {
        io();
        Page { app: CadApp::new(Session::empty(), Services::default()), glue: SyncGlue::default(), lock: Some(Lock::default()) }
    }

    fn with<R>(&mut self, f: impl FnOnce(&mut Page) -> R) -> R {
        hostlock::install(self.lock.take());
        let r = f(self);
        self.lock = hostlock::install(None);
        r
    }

    /// `cadcraft:open` as the bridge handles it: the marker in the queue, then the open.
    fn open(&mut self, bytes: &[u8], sync: bool, read_only: bool) {
        self.open_with(bytes, sync, read_only, false);
    }

    /// [`Page::open`] with the open option `cursors`.
    fn open_with(&mut self, bytes: &[u8], sync: bool, read_only: bool, cursors: bool) {
        self.msg(json!({ "type": "open", "sync": sync, "readOnly": read_only, "cursors": cursors }));
        self.with(|p| {
            p.glue.pump(&mut p.app, 0.0);
            p.glue.before_open(&mut p.app, sync);
            let lock = Lock { read_only, ..Lock::default() };
            let r = p.app.host_open("shared.dxf", bytes, lock, HostView { chrome: true, zoom_controls: false });
            p.glue.opened(r.map_or(Opened::Failed, Opened::Doc));
            p.glue.pump(&mut p.app, 0.0);
            p.glue.send_place(&mut p.app);
        });
    }

    fn msg(&mut self, m: Value) {
        self.glue.inbox.push_back(m);
    }

    fn pump_at(&mut self, now: f64) {
        self.with(|p| {
            p.glue.pump(&mut p.app, now);
            p.glue.send_place(&mut p.app);
        });
    }

    fn pump(&mut self) {
        self.pump_at(0.0);
    }

    fn state(&mut self, rev: u64) {
        self.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": rev, "reset": false }));
    }

    /// A command as the person runs it (the host's lock applies).
    fn run(&mut self, id: &str, p: Value) -> Result<Value, String> {
        self.with(|page| page.app.run(id, p))
    }

    fn color(&mut self, handle: &str, color: u32) -> Result<Value, String> {
        self.run("properties.set", json!({ "handles": [handle], "color": color }))
    }

    fn line(&mut self, y: i32) -> Result<Value, String> {
        self.run("line", json!({ "points": [[50, y], [60, y]] }))
    }

    fn sent(&self, kind: &str) -> Vec<Value> {
        self.glue.outbox.iter().filter(|m| m["type"] == format!("cadcraft:{kind}")).cloned().collect()
    }

    fn read_only(&mut self) -> bool {
        self.with(|_| hostlock::is_read_only())
    }

    /// The drawing's entities, to compare pages.
    fn shape(&self) -> Vec<String> {
        let d = self.app.session.doc().unwrap();
        let mut v: Vec<String> = d.model.iter().map(|e| format!("{:?} {:?} {:?}", e.handle, e.common.color, e.kind)).collect();
        v.sort();
        v
    }

    /// The person selects objects (by handle).
    fn select(&mut self, handles: &[&str]) {
        let sel = handles.iter().map(|h| Handle::parse_hex(h).unwrap()).collect();
        self.app.session.set_selection(sel);
    }

    /// The others' selected objects this drawing has, by connection.
    fn others(&self) -> Vec<(u64, Vec<String>)> {
        let d = self.app.session.doc().unwrap();
        self.app.remote.shown(d).map(|(c, h)| (c.conn, h.iter().map(|h| h.hex()).collect())).collect()
    }

    fn handles(&self) -> Vec<String> {
        self.app.session.doc().unwrap().model.iter().map(|e| e.handle.hex()).collect()
    }
}

/// Orders what pages send and hands out ids, as the room server does.
struct Server {
    rev: u64,
    next_id: u64,
    /// Every ordered change, for pages that join late.
    log: Vec<Value>,
    /// Pages whose messages are not taken (offline).
    deaf: Vec<usize>,
    /// Each page's last place (`collab-cursor`), by page.
    places: Vec<(usize, Value)>,
}

impl Server {
    fn new() -> Server {
        Server { rev: 0, next_id: 0, log: Vec::new(), deaf: Vec::new(), places: Vec::new() }
    }

    /// Takes every page's messages and delivers the answers until nothing moves.
    fn settle(&mut self, pages: &mut [&mut Page]) {
        loop {
            let mut moved = false;
            for i in 0..pages.len() {
                pages[i].pump();
                let out = std::mem::take(&mut pages[i].glue.outbox);
                if self.deaf.contains(&i) {
                    continue;
                }
                for m in out {
                    moved = true;
                    self.take(i, &m, pages);
                }
            }
            if !moved {
                return;
            }
        }
    }

    fn take(&mut self, from: usize, m: &Value, pages: &mut [&mut Page]) {
        match m["type"].as_str().unwrap() {
            "cadcraft:collab-changed" => {
                self.rev += 1;
                let change = json!({ "rev": self.rev, "baseRev": m["baseRev"], "seq": m["seq"], "data": m["data"] });
                self.log.push(change.clone());
                for (j, p) in pages.iter_mut().enumerate() {
                    let mut c = change.clone();
                    c["own"] = json!(j == from);
                    p.msg(json!({ "type": "cadcraft:collab-apply", "changes": [c] }));
                }
            }
            "cadcraft:collab-id-lease" => {
                let (from_id, n) = self.grant(m);
                pages[from].msg(json!({ "type": "cadcraft:collab-ids", "from": from_id, "count": n }));
            }
            "cadcraft:collab-cursor" => {
                self.places.retain(|(i, _)| *i != from);
                if !m["region"].is_null() {
                    self.places.push((from, m.clone()));
                }
                // Each page gets the others' places, named and coloured as the page lists them.
                for (j, p) in pages.iter_mut().enumerate() {
                    let cursors: Vec<Value> = self
                        .places
                        .iter()
                        .filter(|(i, _)| *i != j)
                        .map(|(i, c)| json!({ "conn": i, "user": format!("u{i}"), "name": format!("P{i}"), "color": "#3366ff", "role": "edit", "region": c["region"], "pos": c["pos"] }))
                        .collect();
                    p.msg(json!({ "type": "cadcraft:collab-cursors", "cursors": cursors }));
                }
            }
            other => panic!("unexpected {other}"),
        }
    }

    fn grant(&mut self, ask: &Value) -> (u64, u64) {
        let from = self.next_id.max(ask["minFrom"].as_u64().unwrap() + 1);
        let n = ask["n"].as_u64().unwrap();
        self.next_id = from + n;
        (from, n)
    }

    /// The changes after `rev`, as the page forwards them to a page that joins late.
    fn since(&self, rev: u64) -> Value {
        let changes: Vec<Value> = self.log.iter().filter(|c| c["rev"].as_u64().unwrap() > rev).cloned().collect();
        json!({ "type": "cadcraft:collab-apply", "changes": changes })
    }
}

/// Two pages on the room's first copy, both with their leases.
fn two() -> (Server, Page, Page, Vec<u8>) {
    let bytes = base();
    let mut server = Server::new();
    let (mut a, mut b) = (Page::new(), Page::new());
    for p in [&mut a, &mut b] {
        p.open(&bytes, true, false);
        p.state(0);
    }
    server.settle(&mut [&mut a, &mut b]);
    (server, a, b, bytes)
}

/// A reset as the page sends it after a long absence: the state, the reopened saved copy, the
/// changes after it.
fn rejoin(p: &mut Page, bytes: &[u8], collab: &Value) {
    p.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": true, "meta": collab["meta"] }));
    p.open(bytes, true, false);
}

#[test]
fn two_pages_edit_together() {
    let (mut server, mut a, mut b, _) = two();
    assert!(!a.read_only() && !b.read_only());
    let first = a.handles()[0].clone();
    a.color(&first, 1).unwrap();
    b.line(5).unwrap();
    b.line(6).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(a.shape(), b.shape());
    // Each one's lines took numbers from its own lease: no two are the same.
    let mut h = a.handles();
    h.sort();
    h.dedup();
    assert_eq!(h.len(), 5);
}

#[test]
fn applies_before_the_first_lease_wait_for_it() {
    let (mut server, mut a, mut b, bytes) = two();
    let first = a.handles()[0].clone();
    a.color(&first, 3).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    // A page joins late from the first copy: the page sends the state at the drawing's
    // revision, the changes since, and the ids it asked for come after them.
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.state(0);
    c.msg(json!({ "type": "cadcraft:collab-apply", "changes": [] }));
    c.msg(server.since(0));
    c.pump();
    let ask = c.sent("collab-id-lease");
    assert_eq!(ask.len(), 1, "the first lease is asked for");
    assert!(c.read_only(), "read-only until the lease comes");
    assert!(c.line(9).is_err());
    assert_ne!(c.shape(), a.shape(), "the changes wait for the lease");
    c.glue.outbox.clear();
    let (from, n) = server.grant(&ask[0]);
    c.msg(json!({ "type": "cadcraft:collab-ids", "from": from, "count": n }));
    c.pump();
    assert_eq!(c.shape(), a.shape(), "taken in once syncing starts");
    assert!(!c.read_only());
    c.line(9).unwrap();
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert_eq!(a.shape(), c.shape());
    assert_eq!(b.shape(), c.shape());
}

#[test]
fn a_refresh_rejoins_with_my_edits_not_yet_ordered() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    b.color(&h[1], 5).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    // A goes offline and edits: what it sends is lost.
    server.deaf.push(0);
    a.color(&h[2], 6).unwrap();
    a.line(7).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    server.deaf.clear();
    b.color(&h[0], 2).unwrap();
    server.settle(&mut [&mut b]);
    // Back: the server's saved copy is B's; the page resets, reopens it, then forwards the rest.
    let (bytes, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    assert_eq!(collab["rev"].as_u64(), Some(server.rev));
    rejoin(&mut a, &bytes, &collab);
    assert!(!a.read_only(), "the lease it had goes on");
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(a.shape(), b.shape());
    let shape = a.shape();
    assert!(shape.iter().any(|e| e.contains("Index(6)")), "my colour is kept: {shape:?}");
    assert!(shape.iter().any(|e| e.contains("Index(2)")), "and theirs taken: {shape:?}");
    assert_eq!(shape.len(), 4, "with my line");
}

#[test]
fn a_stop_drops_the_reset_waiting_for_its_reopen() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    server.deaf.push(0);
    a.color(&h[0], 4).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let (bytes, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    a.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": true, "meta": collab["meta"] }));
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "view" }));
    a.pump();
    // The page stopped: what it opens next is a drawing of its own.
    a.open(&bytes, true, false);
    assert!(!a.app.session.sim_on(), "no syncing without the server's state");
    assert!(!a.shape().iter().any(|e| e.contains("Index(4)")));
    assert!(a.glue.notes.iter().any(|n| n.contains("could not be moved")));
}

#[test]
fn a_view_role_after_the_reopen_keeps_the_reset() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    server.deaf.push(0);
    a.color(&h[0], 4).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let (bytes, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    rejoin(&mut a, &bytes, &collab);
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "view" }));
    a.pump();
    assert!(a.shape().iter().any(|e| e.contains("Index(4)")), "my edit is on the reopened drawing");
    assert!(a.read_only());
    assert!(a.sent("collab-changed").is_empty(), "nothing goes out once stopped");
    assert!(!a.glue.may_discard(), "and the bridge keeps what it shows");
}

#[test]
fn a_view_only_page_syncs_without_ids() {
    let bytes = base();
    let mut server = Server::new();
    let (mut a, mut v) = (Page::new(), Page::new());
    a.open(&bytes, true, false);
    a.state(0);
    v.open(&bytes, true, true);
    v.state(0);
    v.pump();
    assert!(v.sent("collab-id-lease").is_empty(), "a page that only watches asks for no ids");
    server.settle(&mut [&mut a, &mut v]);
    let first = a.handles()[0].clone();
    a.color(&first, 3).unwrap();
    a.line(4).unwrap();
    server.settle(&mut [&mut a, &mut v]);
    assert_eq!(a.shape(), v.shape());
    assert!(v.read_only() && v.line(1).is_err());
    // The bridge's safety net (back to the saved drawing under read-only) leaves it alone.
    assert!(!v.glue.may_discard());
    let uid = v.app.session.state().unwrap().uid;
    assert!(!v.with(|p| p.app.host_dirty(uid)));
    assert!(!v.with(|p| p.glue.dirty(&p.app, uid)), "others' edits are not mine to lose");
    // A user save is refused; the saved copy is answered.
    assert_eq!(v.with(|p| p.app.host_bytes(uid, true)).unwrap_err(), "read-only");
    assert!(v.with(|p| p.glue.snapshot(&p.app)).is_ok());
}

#[test]
fn the_saved_copy_holds_what_the_server_ordered() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    b.color(&h[0], 2).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    server.deaf.push(0);
    a.color(&h[1], 6).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let dirty = a.app.session.state().unwrap().is_dirty();
    let (bytes, collab) = a.with(|p| p.glue.snapshot(&p.app)).unwrap();
    assert_eq!(collab["rev"].as_u64(), Some(server.rev));
    assert!(collab["meta"].is_object());
    assert_eq!(a.app.session.state().unwrap().is_dirty(), dirty, "the unsaved state stays");
    let d = cadcraft_io::read(&bytes, "copy.dxf").unwrap();
    let colors: Vec<String> = d.model.iter().map(|e| format!("{:?}", e.common.color)).collect();
    assert!(colors.iter().any(|c| c.contains("Index(2)")), "{colors:?}");
    assert!(!colors.iter().any(|c| c.contains("Index(6)")), "my edit not ordered is not in it");
    // A drawing not syncing has no saved copy to give.
    let mut solo = Page::new();
    solo.open(&base(), false, false);
    assert_eq!(solo.with(|p| p.glue.snapshot(&p.app)).unwrap_err(), "not-sync");
}

#[test]
fn a_stale_refusal_twice_at_one_revision_resyncs() {
    let (_, mut a, _, _) = two();
    let first = a.handles()[0].clone();
    a.color(&first, 1).unwrap();
    a.pump();
    let sent = a.sent("collab-changed");
    assert_eq!(sent.len(), 1);
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-reject", "seq": sent[0]["seq"], "reason": "stale" }));
    a.pump();
    let again = a.sent("collab-changed");
    assert_eq!(again.len(), 1, "sent again at once");
    assert!(a.sent("collab-resync").is_empty());
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-reject", "seq": again[0]["seq"], "reason": "stale" }));
    a.pump();
    assert_eq!(a.sent("collab-resync").len(), 1, "the server dropped what this editor is based on");
    assert!(a.sent("collab-changed").is_empty());
}

#[test]
fn a_late_refusal_of_another_bundle_is_ignored() {
    let (_, mut a, _, _) = two();
    let first = a.handles()[0].clone();
    a.color(&first, 1).unwrap();
    a.pump();
    let seq = a.sent("collab-changed")[0]["seq"].as_u64().unwrap();
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-reject", "seq": seq + 7, "reason": "stale" }));
    a.pump();
    assert!(a.glue.outbox.is_empty());
    assert!(a.app.session.sim_inflight());
}

#[test]
fn a_lease_below_the_drawing_is_asked_again_then_editing_stops() {
    let bytes = base();
    let mut a = Page::new();
    a.open(&bytes, true, false);
    a.state(0);
    a.pump();
    for round in 0..3 {
        let ask = a.sent("collab-id-lease");
        assert_eq!(ask.len(), 1, "round {round}");
        a.glue.outbox.clear();
        a.msg(json!({ "type": "cadcraft:collab-ids", "from": 1, "count": 4096 }));
        a.pump();
    }
    assert!(a.sent("collab-id-lease").is_empty(), "asked twice again, then no more");
    assert!(a.app.session.sim_on(), "syncing without ids: the others' edits come in");
    assert!(a.read_only() && a.line(3).is_err());
    assert!(a.glue.notes.iter().any(|n| n.contains("no new objects can be made")));
}

#[test]
fn a_lease_refused_for_now_is_asked_again_later() {
    let bytes = base();
    let mut a = Page::new();
    a.open(&bytes, true, false);
    a.state(0);
    a.pump();
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-ids", "count": 0, "code": "rate" }));
    a.pump_at(1000.0);
    assert!(a.sent("collab-id-lease").is_empty());
    assert_eq!(a.glue.wake_after(1000.0), Some(3000));
    a.pump_at(4100.0);
    assert_eq!(a.sent("collab-id-lease").len(), 1);
    assert!(a.read_only());
}

#[test]
fn opens_replaced_in_one_frame_keep_the_queue_moving() {
    let bytes = base();
    let mut a = Page::new();
    // Two opens queued; the first is replaced before it is drawn.
    a.msg(json!({ "type": "open", "sync": true, "readOnly": false }));
    a.glue.opened(Opened::Superseded);
    a.open(&bytes, true, false);
    a.state(0);
    a.pump();
    assert_eq!(a.sent("collab-id-lease").len(), 1, "the state reached the drawing opened");
}

#[test]
fn a_command_short_of_ids_asks_for_a_bigger_lease() {
    let bytes = base();
    let mut a = Page::new();
    a.open(&bytes, true, false);
    a.state(0);
    a.pump();
    let ask = a.sent("collab-id-lease");
    a.glue.outbox.clear();
    let from = ask[0]["minFrom"].as_u64().unwrap() + 1;
    a.msg(json!({ "type": "cadcraft:collab-ids", "from": from, "count": 2 }));
    a.pump();
    let before = a.shape();
    // Three segments need three numbers: refused and taken back.
    let r = a.run("line", json!({ "points": [[0, 50], [10, 50], [10, 60], [0, 60]] }));
    assert!(r.is_err(), "{r:?}");
    assert_eq!(a.shape(), before);
    // The lease asked for when few were left is refused for now; asked again, it holds the
    // numbers the command was short of too.
    assert_eq!(a.sent("collab-id-lease").len(), 1);
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-ids", "count": 0, "code": "rate" }));
    a.pump();
    assert!(a.sent("collab-id-lease").is_empty());
    a.pump_at(5000.0);
    let again = a.sent("collab-id-lease");
    assert_eq!(again.len(), 1);
    assert!(again[0]["n"].as_u64().unwrap() > 4096, "{again:?}");
}

#[test]
fn edits_while_a_reset_waits_for_its_reopen_go_on_the_reopened_drawing() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    b.color(&h[0], 2).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let (bytes, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    // The reset comes; the saved copy is still downloading when A edits.
    a.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": true, "meta": collab["meta"] }));
    a.pump();
    a.color(&h[1], 6).unwrap();
    a.pump();
    assert!(a.sent("collab-changed").is_empty(), "nothing is sent from the drawing about to go");
    a.open(&bytes, true, false);
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(a.shape(), b.shape());
    assert_eq!(server.log.len(), 2, "my edit went once, from the reopened drawing");
    assert!(b.shape().iter().any(|e| e.contains("Index(6)")));
}

#[test]
fn a_first_welcome_that_resets_syncs_the_reopened_copy() {
    let (mut server, mut a, mut b, bytes) = two();
    let first = a.handles()[0].clone();
    a.color(&first, 3).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let (copy, collab) = a.with(|p| p.glue.snapshot(&p.app)).unwrap();
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": true, "meta": collab["meta"] }));
    c.pump();
    assert!(c.sent("collab-id-lease").is_empty(), "no lease for the drawing about to go");
    c.open(&copy, true, false);
    c.msg(json!({ "type": "cadcraft:collab-apply", "changes": [], "floor": 0 }));
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert!(c.app.session.sim_on() && !c.read_only());
    assert_eq!(c.app.session.sim_rev(), server.rev);
    c.line(3).unwrap();
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert_eq!(a.shape(), c.shape());
}

#[test]
fn a_late_page_reset_to_the_first_revision_takes_the_changes() {
    let (mut server, mut a, mut b, bytes) = two();
    let first = a.handles()[0].clone();
    a.color(&first, 3).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": 0, "reset": true, "floor": 1 }));
    c.pump();
    c.open(&bytes, true, false);
    c.msg(server.since(0));
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert!(c.app.session.sim_on() && !c.read_only());
    assert_eq!(c.shape(), a.shape());
    c.line(8).unwrap();
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert_eq!(a.shape(), c.shape());
    assert_eq!(b.shape(), c.shape());
}

#[test]
fn a_failed_reopen_leaves_the_drawing_read_only() {
    let (mut server, mut a, mut b, _) = two();
    let (_, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    a.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": true, "meta": collab["meta"] }));
    a.open(b"not a drawing", true, false);
    assert!(a.read_only(), "it no longer reaches the others");
    assert!(a.glue.notes.iter().any(|n| n.contains("could not be opened")));
    server.settle(&mut [&mut a, &mut b]);
}

/// Two pages on the room's first copy, opened with `cursors`.
fn two_with_cursors() -> (Server, Page, Page) {
    let bytes = base();
    let mut server = Server::new();
    let (mut a, mut b) = (Page::new(), Page::new());
    for p in [&mut a, &mut b] {
        p.open_with(&bytes, true, false, true);
        p.state(0);
    }
    server.settle(&mut [&mut a, &mut b]);
    (server, a, b)
}

#[test]
fn a_drawing_opened_without_cursors_sends_no_place() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    a.select(&[&h[0]]);
    a.pump();
    assert!(a.sent("collab-cursor").is_empty());
    // A list the page sends anyway is not drawn.
    b.msg(json!({ "type": "cadcraft:collab-cursors", "cursors": [{ "conn": 1, "name": "A", "color": "#ff0000", "role": "edit", "region": "doc", "pos": { "handles": [h[0]] } }] }));
    server.settle(&mut [&mut a, &mut b]);
    assert!(b.app.remote.list().is_empty());
}

#[test]
fn each_page_sees_the_others_selection() {
    let (mut server, mut a, mut b) = two_with_cursors();
    let h = a.handles();
    a.select(&[&h[2], &h[0]]);
    a.pump();
    let sent = a.sent("collab-cursor");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["region"], "doc");
    let mut want = vec![h[0].clone(), h[2].clone()];
    want.sort();
    assert_eq!(sent[0]["pos"], json!({ "handles": want, "count": 2 }));
    // Unchanged: nothing more.
    a.pump();
    assert_eq!(a.sent("collab-cursor").len(), 1);
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(b.others(), vec![(0, want.clone())]);
    assert!(a.others().iter().all(|(_, h)| h.is_empty()), "B selected nothing");
    // An object deleted since is not drawn.
    b.run("erase", json!({ "handles": [h[0]] })).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(b.others(), vec![(0, vec![h[2].clone()])]);
}

#[test]
fn a_view_only_page_sends_its_place_too() {
    let bytes = base();
    let mut v = Page::new();
    v.open_with(&bytes, true, true, true);
    v.state(0);
    v.pump();
    assert_eq!(v.sent("collab-cursor")[0]["pos"], json!({ "handles": [], "count": 0 }), "its place on joining: nothing selected");
    v.glue.outbox.clear();
    let h = v.handles();
    v.select(&[&h[1]]);
    v.pump();
    assert_eq!(v.sent("collab-cursor").len(), 1);
}

#[test]
fn a_list_after_an_open_waits_for_it_and_the_next_open_drops_it() {
    let bytes = base();
    let mut b = Page::new();
    let list = json!({ "type": "cadcraft:collab-cursors", "cursors": [{ "conn": 4, "name": "C", "color": "#00aa00", "role": "edit", "region": "doc", "pos": { "handles": ["1"] } }] });
    // The open's marker, then the list: the list is for the drawing the open opens.
    b.msg(json!({ "type": "open", "sync": true, "readOnly": false, "cursors": true }));
    b.msg(list.clone());
    b.pump();
    assert!(b.app.remote.list().is_empty(), "the open has not happened yet");
    b.with(|p| {
        let r = p.app.host_open("shared.dxf", &bytes, Lock::default(), HostView { chrome: true, zoom_controls: false });
        p.glue.opened(r.map_or(Opened::Failed, Opened::Doc));
        p.glue.pump(&mut p.app, 0.0);
    });
    assert_eq!(b.app.remote.list().len(), 1);
    b.open_with(&bytes, true, false, true);
    assert!(b.app.remote.list().is_empty(), "a new open drops the list");
    // A sync open that fails takes the drawing out of the room: no list, nothing sent.
    b.msg(list);
    b.pump();
    b.msg(json!({ "type": "open", "sync": true, "readOnly": false, "cursors": true }));
    b.glue.opened(Opened::Failed);
    b.pump();
    assert!(b.app.remote.list().is_empty() && !b.app.remote.enabled());
    b.glue.outbox.clear();
    b.select(&["1"]);
    b.pump();
    assert!(b.sent("collab-cursor").is_empty());
}

#[test]
fn the_saved_copy_reopens_as_the_same_drawing() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    a.color(&h[0], 4).unwrap();
    a.run("layer.new", json!({ "name": "walls", "color": 3 })).unwrap();
    b.line(3).unwrap();
    b.run("erase", json!({ "handles": [h[1]] })).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    let (bytes, collab) = b.with(|p| p.glue.snapshot(&p.app)).unwrap();
    let (saved, _, _) = b.app.session.sim_snapshot().unwrap();
    // Read back, nothing differs from the saved drawing as simultaneous editing sees it.
    let back = cadcraft_io::read(&bytes, "drawing.dxf").unwrap();
    let st = cadcraft_engine::sim::SimState::new(&back, Some(&collab["meta"]), collab["rev"].as_u64().unwrap(), 0);
    assert!(st.unsent(&saved).is_empty(), "{:?}", st.unsent(&saved));
    // A page that joins from it has nothing to send and draws the same.
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": collab["rev"], "reset": false, "meta": collab["meta"] }));
    server.settle(&mut [&mut a, &mut b, &mut c]);
    assert!(c.sent("collab-changed").is_empty());
    assert_eq!(server.log.len() as u64, server.rev);
    assert_eq!(c.shape(), b.shape());
}

/// One who only watches moves the view inside a viewport: nothing to save, edited together or
/// not (the page shows "unsaved" from this).
#[test]
fn a_read_only_page_moving_a_viewport_view_is_not_unsaved() {
    let mut server = Server::new();
    let (mut a, mut v) = (Page::new(), Page::new());
    a.open(&base(), true, false);
    a.state(0);
    v.open(&base(), true, true);
    v.state(0);
    server.settle(&mut [&mut a, &mut v]);
    a.run("layout.set", json!({ "name": "Layout1" })).unwrap();
    let r = a.run("mview", json!({ "p1": [20, 20], "p2": [220, 120] })).unwrap();
    let vp = r["viewports"][0].as_str().unwrap().to_string();
    server.settle(&mut [&mut a, &mut v]);
    assert!(v.app.session.sim_on());
    let (bytes, _) = a.with(|p| p.glue.snapshot(&p.app)).unwrap();
    let mut w = Page::new();
    w.open(&bytes, false, true);
    for p in [&mut v, &mut w] {
        assert!(p.read_only());
        let uid = p.app.session.state().unwrap().uid;
        p.run("layout.set", json!({ "name": "Layout1" })).unwrap();
        p.run("mspace", json!({ "handle": &vp })).unwrap();
        for i in 1..=3 {
            p.with(|p| {
                let st = p.app.session.state_mut().unwrap();
                let mut view = st.view();
                view.center.x += f64::from(i);
                view.height *= 1.5;
                st.set_view_quiet(view);
            });
            p.pump();
            assert!(!p.with(|p| p.glue.dirty(&p.app, uid)), "frame {i}");
        }
    }
}

#[test]
fn a_read_only_drawing_with_my_edits_not_ordered_is_reported_unsaved() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    let uid = a.app.session.state().unwrap().uid;
    // Offline: my edit reaches no one.
    server.deaf.push(0);
    a.color(&h[0], 4).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    // The page stops syncing: read-only, my edit still not ordered.
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "view" }));
    a.pump();
    assert!(a.read_only());
    assert!(!a.with(|p| p.app.host_dirty(uid)), "the bridge's own rule says clean under read-only");
    assert!(a.with(|p| p.glue.dirty(&p.app, uid)), "but my edit would be lost on closing");
}

#[test]
fn a_failed_reopen_with_my_edits_not_ordered_is_reported_unsaved() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    let uid = a.app.session.state().unwrap().uid;
    server.deaf.push(0);
    a.color(&h[0], 4).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    // A sync open that fails after the drawing's edits were taken off for it.
    a.msg(json!({ "type": "open", "sync": true, "readOnly": false }));
    a.with(|p| {
        p.glue.pump(&mut p.app, 0.0);
        p.glue.before_open(&mut p.app, true);
        p.glue.opened(Opened::Failed);
        p.glue.pump(&mut p.app, 0.0);
    });
    assert!(a.read_only());
    assert!(a.with(|p| p.glue.dirty(&p.app, uid)));
}

#[test]
fn a_read_only_drawing_whose_edits_were_ordered_is_not_unsaved() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    let uid = a.app.session.state().unwrap().uid;
    a.color(&h[0], 4).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "view" }));
    a.pump();
    assert!(a.read_only());
    assert!(!a.with(|p| p.glue.dirty(&p.app, uid)), "the server has them");
}

/// A `limit` refusal of one thing that fits is the room or the server being full for now: the
/// edit stays and goes again later, the same.
#[test]
fn a_thing_refused_for_a_full_room_is_sent_again_later() {
    let (mut server, mut a, mut b, _) = two();
    let had = a.handles();
    a.line(5).unwrap();
    let made = a.handles().into_iter().find(|h| !had.contains(h)).unwrap();
    a.pump();
    let sent = a.sent("collab-changed");
    assert_eq!(sent.len(), 1);
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-reject", "seq": sent[0]["seq"], "reason": "limit" }));
    a.pump();
    assert!(a.sent("collab-resync").is_empty());
    assert!(a.sent("collab-changed").is_empty(), "not again at once");
    assert!(a.handles().contains(&made), "the line stays");
    assert!(a.glue.notes.is_empty(), "{:?}", a.glue.notes);
    a.pump_at(10_000.0);
    let again = a.sent("collab-changed");
    assert_eq!(again.len(), 1);
    assert_eq!(again[0]["data"], sent[0]["data"]);
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(a.shape(), b.shape());
    assert!(b.handles().contains(&made));
}

/// One thing over what the server takes in one change is never sent: it goes back to what the
/// server has, the person is told, and the rest goes on. The pages still agree, and undo still
/// works.
#[test]
fn a_thing_too_large_for_the_server_is_not_sent_and_goes_back() {
    let (mut server, mut a, mut b, _) = two();
    let first = a.handles()[0].clone();
    let before = a.shape();
    let had = a.handles();
    let vertices: Vec<Value> = (0..40_000).map(|i| json!([f64::from(i) * 0.123_456_789, f64::from(i % 7) * 1.987_654_321])).collect();
    a.run("pline", json!({ "vertices": vertices })).unwrap();
    let made = a.handles().into_iter().find(|h| !had.contains(h)).unwrap();
    a.color(&first, 1).unwrap();
    // The colour goes in a bundle of its own first (the polyline is over a bundle's size); the
    // polyline is the next bundle, alone.
    server.settle(&mut [&mut a, &mut b]);
    assert!(a.glue.notes.iter().any(|n| n.contains("too large")), "{:?}", a.glue.notes);
    assert!(!a.handles().contains(&made), "the polyline goes back (the server never had it)");
    let log = server.log.iter().map(|c| c["data"].to_string()).collect::<String>().to_lowercase();
    assert!(!log.contains(&format!("\"{}\"", made.to_lowercase())), "never sent");
    assert_eq!(server.log.len(), 1, "the colour went");
    assert_eq!(a.shape(), b.shape());
    for _ in 0..2 {
        a.run("undo", json!({})).unwrap();
        server.settle(&mut [&mut a, &mut b]);
    }
    assert_eq!(a.shape(), b.shape());
    assert_eq!(a.shape(), before);
}

/// The server counts a change's size in JavaScript string units (UTF-16), not bytes: Korean text
/// three bytes a letter in UTF-8 but one unit there is sent while it fits.
#[test]
fn korean_text_over_the_size_in_bytes_but_not_in_letters_is_sent() {
    let (mut server, mut a, mut b, _) = two();
    let text = "가".repeat(400_000);
    assert!(text.len() > 1024 * 1024 && text.encode_utf16().count() < 512 * 1024);
    let had = a.handles();
    a.run("mtext", json!({ "at": [0, 0], "text": text })).unwrap();
    let made = a.handles().into_iter().find(|h| !had.contains(h)).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    assert!(!a.glue.notes.iter().any(|n| n.contains("too large")), "{:?}", a.glue.notes);
    assert!(b.handles().contains(&made));
    assert_eq!(a.shape(), b.shape());
}

/// An `invalid` refusal of one thing (a base ahead of the server, say) takes the server's state
/// again.
#[test]
fn a_thing_refused_as_invalid_alone_resyncs() {
    let (_, mut a, _, _) = two();
    a.line(5).unwrap();
    a.pump();
    let sent = a.sent("collab-changed");
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-reject", "seq": sent[0]["seq"], "reason": "invalid" }));
    a.pump();
    assert_eq!(a.sent("collab-resync").len(), 1);
}

/// What the glue tells the person is in the interface language: no Korean written into the code,
/// and every message (with the engine's refusal for running out of numbers) translated in every
/// catalog.
#[test]
fn every_note_is_translated_in_every_language() {
    use cadcraft_ui_egui::i18n::{LANGUAGES, tr};
    let src = include_str!("sync_glue.rs");
    let code: String = src.lines().filter(|l| !l.trim_start().starts_with("//")).collect::<Vec<_>>().join("\n");
    assert!(!code.chars().any(|c| ('\u{AC00}'..='\u{D7A3}').contains(&c)), "Korean written into the glue");
    let mut sources = vec![cadcraft_engine::OVERRUN.to_string()];
    for marker in ["tl!(", "tf!("] {
        for rest in code.split(marker).skip(1) {
            let rest = rest.trim_start();
            let end = rest[1..].find('"').unwrap() + 2;
            sources.push(serde_json::from_str(&rest[..end]).unwrap());
        }
    }
    assert!(sources.len() > 10, "{sources:?}");
    let mut missing = vec![];
    for l in LANGUAGES.iter().filter(|l| !l.source.is_empty()) {
        for s in &sources {
            if tr(l.code, s) == s {
                missing.push(format!("{}: {s}", l.code));
            }
        }
    }
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// A reset reopens the drawing with my unordered edits and no numbers left from the lease: they
/// wait for the first lease, read-only, and closing then would lose them.
#[test]
fn a_reopened_drawing_waiting_for_its_lease_with_my_edits_is_unsaved() {
    let bytes = base();
    let mut a = Page::new();
    a.open(&bytes, true, false);
    a.state(0);
    a.pump();
    let from = a.sent("collab-id-lease")[0]["minFrom"].as_u64().unwrap() + 1;
    a.glue.outbox.clear();
    a.msg(json!({ "type": "cadcraft:collab-ids", "from": from, "count": 1 }));
    a.pump();
    // The one number goes on a line the server never answers.
    a.line(3).unwrap();
    a.pump();
    a.msg(json!({ "type": "cadcraft:collab-sync-state", "rev": 0, "reset": true }));
    a.pump();
    a.open(&bytes, true, false);
    a.pump();
    let uid = a.app.session.state().unwrap().uid;
    assert!(a.read_only());
    assert!(!a.app.session.sim_on(), "waiting for the first lease");
    assert!(a.with(|p| p.glue.dirty(&p.app, uid)), "my line would be lost on closing");
}

/// Made a viewer, then an editor again (`collab-role` `edit`): the drawing can be edited again,
/// with a new lease when none is left.
#[test]
fn an_editor_again_after_viewing_edits_again() {
    let (mut server, mut a, mut b, _) = two();
    let h = a.handles();
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "view" }));
    a.pump();
    assert!(a.read_only());
    a.msg(json!({ "type": "cadcraft:collab-role", "role": "edit" }));
    server.settle(&mut [&mut a, &mut b]);
    assert!(!a.read_only());
    a.color(&h[0], 5).unwrap();
    server.settle(&mut [&mut a, &mut b]);
    assert_eq!(a.shape(), b.shape());
    assert!(b.shape().iter().any(|e| e.contains("Index(5)")));
    // Refused ids for the view role, then made an editor: a lease is asked for again.
    let bytes = base();
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.state(0);
    c.pump();
    c.glue.outbox.clear();
    c.msg(json!({ "type": "cadcraft:collab-ids", "count": 0, "code": "view-role" }));
    c.pump();
    assert!(c.read_only());
    c.msg(json!({ "type": "cadcraft:collab-role", "role": "edit" }));
    c.pump();
    let ask = c.sent("collab-id-lease");
    assert_eq!(ask.len(), 1, "{ask:?}");
    c.msg(json!({ "type": "cadcraft:collab-ids", "from": ask[0]["minFrom"].as_u64().unwrap() + 1, "count": 64 }));
    c.pump();
    assert!(!c.read_only());
    c.line(3).unwrap();
}

/// A lease asked for in the Block Editor is above every number of the drawing being synced (the
/// one the lease goes to), not of the block being edited.
#[test]
fn a_lease_asked_for_in_the_block_editor_is_above_the_synced_drawing() {
    let bytes = base();
    let mut c = Page::new();
    c.open(&bytes, true, false);
    c.state(0);
    c.pump();
    let from = c.sent("collab-id-lease")[0]["minFrom"].as_u64().unwrap() + 1;
    c.glue.outbox.clear();
    // Few numbers: another lease is asked for at once, refused for now.
    c.msg(json!({ "type": "cadcraft:collab-ids", "from": from, "count": 100 }));
    c.pump();
    assert_eq!(c.sent("collab-id-lease").len(), 1);
    c.glue.outbox.clear();
    c.msg(json!({ "type": "cadcraft:collab-ids", "count": 0, "code": "rate" }));
    c.pump();
    // A line on a leased number: the block being edited has none of it.
    c.line(3).unwrap();
    c.app.session.state_mut().unwrap().open_block_editor("PART", true).unwrap();
    c.pump_at(60_000.0);
    let ask = c.sent("collab-id-lease");
    assert_eq!(ask.len(), 1);
    assert_eq!(ask[0]["minFrom"].as_u64().unwrap(), c.app.session.sim_min_from());
}

/// Notes that come in one frame are all shown, each once.
#[test]
fn notes_of_one_frame_are_all_shown() {
    let mut g = SyncGlue::default();
    g.notes = vec!["one.".into(), "two.".into(), "one.".into()];
    assert_eq!(g.take_status().as_deref(), Some("one.  two."));
    assert_eq!(g.take_status(), None);
}
