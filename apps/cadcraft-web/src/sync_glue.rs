//! Simultaneous editing (the open option `sync`) between the page and the engine, as JSON in and
//! out so it is tested natively; `ppm_host.rs` only moves the messages through `postMessage`.
//!
//! From the page, in the order it sent them (an `open` marker, `{ type: "open", sync, readOnly, cursors }`,
//! stands for each `cadcraft:open` and waits for that open's outcome): `collab-sync-state`
//! `{ rev, reset, floor?, meta? }`, `collab-apply` `{ changes: [{ rev, baseRev, own?, seq?,
//! data: { v, ops } }], floor? }`, `collab-ids` `{ from, count, error?, code? }`, `collab-reject`
//! `{ seq, reason }`, `collab-role` `{ role }`. To the page: `collab-changed` `{ seq, region: "doc",
//! kind: "ops", data: { v: 1, ops }, baseRev }`, `collab-id-lease` `{ n, minFrom }`,
//! `collab-resync` `{ reason }`.
//!
//! With the open option `cursors` too (only with `sync`): `collab-cursors` `{ cursors: [{ conn,
//! user, name, color, role, region, pos? }] }` from the page, in the same order, and
//! `collab-cursor` `{ region: "doc", pos: { handles: [hex…], count } }` to it when my selection
//! changed (`{ region: null }` once no drawing is in the room). See
//! [`cadcraft_ui_egui::remote_cursors`]. A drawing opened without `cursors` sends nothing.
//!
//! The drawing starts syncing with its first id lease in hand (every object made takes a number
//! from it), so it is read-only from the open until the lease comes, and the changes the page
//! forwards meanwhile wait for it. A view-only page (`readOnly`), or one the server gives no ids,
//! syncs without a lease and stays read-only: it still takes the others' edits.
//!
//! A reset (`collab-sync-state` with `reset`) is for the drawing the page opens next (it reopens
//! the saved copy): what this editor had not had ordered is taken off the drawing being replaced
//! and put on the new one. `collab-role` `view` (the page stopped syncing) drops a reset still
//! waiting for its reopen and leaves the drawing read-only, with what it shows kept; `edit` makes
//! it editable again.
//!
//! Read-only here is the host lock's: commands that change the drawing are refused. The bridge's
//! every-frame safety net (go back to the saved drawing) only runs before syncing starts
//! ([`SyncGlue::may_discard`]): once others' edits and mine unconfirmed are on the drawing, going
//! back would drop them.
#![cfg_attr(not(feature = "ppm-host"), allow(dead_code))]

use std::collections::VecDeque;

use cadcraft_engine::hostlock;
use cadcraft_engine::sim::{Carry, MAX_BUNDLE_OPS, decode_ops, encode_ops};
use cadcraft_ui_egui::CadApp;
use cadcraft_ui_egui::{tf, tl};
use serde_json::{Value, json};

/// Numbers asked for per lease; another is asked for when a quarter of it is left.
const LEASE: u64 = 4096;
/// The most asked for at once (the server's default `maxLeaseCount`).
const LEASE_MAX: u64 = 65_536;
/// A bundle is cut near this size as JSON (the server refuses a change over 1 MiB).
const MAX_BUNDLE_BYTES: usize = 960 * 1024;
/// What the server takes in one change: JSON characters (UTF-16 units) of its data, and writes.
const MAX_CHANGE_BYTES: usize = 1024 * 1024;
const MAX_CHANGE_OPS: usize = 2_000;
/// Wait before asking again after a refusal that may pass (`rate`, `store`); doubled each time.
const LEASE_RETRY_MS: f64 = 3000.0;
/// A lease starting at or below the numbers the drawing holds is asked for again this often.
const LOW_GRANT_RETRIES: u8 = 2;
/// Wait before sending again after an `invalid`/`limit` refusal or one of another kind.
const REFUSED_RETRY_MS: f64 = 5000.0;

/// How a `cadcraft:open` ended: replaced by a later open before it was drawn, failed, or opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    Superseded,
    Failed,
    Doc(u64),
}

/// The server state a drawing starts syncing at.
struct Start {
    rev: u64,
    floor: Option<u64>,
    meta: Option<Value>,
}

impl Start {
    fn of(m: &Value) -> Option<Start> {
        Some(Start {
            rev: m.get("rev")?.as_u64()?,
            floor: m.get("floor").and_then(Value::as_u64),
            meta: m.get("meta").filter(|v| v.is_object()).cloned(),
        })
    }
}

#[derive(Default)]
pub struct SyncGlue {
    /// Messages from the page not handled yet, in order (the bridge pushes, [`SyncGlue::pump`] pops).
    pub inbox: VecDeque<Value>,
    /// Messages for the page.
    pub outbox: Vec<Value>,
    /// What the person is told (the status line).
    pub notes: Vec<String>,
    /// How each open ended, in order; an `open` marker waits for its entry.
    opened: VecDeque<Opened>,
    now_ms: f64,
    /// The drawing in the room (its uid), while the last open asked for `sync`.
    doc: Option<u64>,
    /// That open asked for `readOnly`: the page only watches.
    host_read_only: bool,
    /// Syncing started on the drawing (from then on the safety net stays off).
    synced: bool,
    /// The server state came; the drawing waits for its first lease to start.
    start: Option<Start>,
    /// Changes forwarded before the first lease: taken in once syncing starts.
    waiting: Vec<Value>,
    /// A reset came: it is for the drawing the page opens next.
    reset_pending: Option<Start>,
    /// My edits not ordered (and my lease), taken off the drawing an open replaced.
    carry: Option<Carry>,
    /// The page stopped syncing (`collab-role` `view`): read-only until the next open or
    /// `collab-role` `edit`.
    stopped: bool,
    /// The server says this page may only view: nothing is sent, no ids asked for.
    viewer: bool,
    /// `collab-resync` went out: nothing is taken in or sent until the reset.
    resyncing: bool,
    /// The highest revision handed to the engine (it may still wait in it for a command to end).
    seen_rev: u64,
    /// The highest bundle number sent (the next drawing goes on counting from it).
    last_seq: u64,
    lease_out: bool,
    /// The server gives no more ids: nothing makes new objects.
    lease_denied: bool,
    lease_retry_at: Option<f64>,
    lease_tries: u32,
    low_grants: u8,
    /// Numbers commands were short of: the next lease holds that many more.
    short: u64,
    /// The revision a `stale` refusal was last answered at.
    stale_at: Option<u64>,
    /// Writes per bundle after `invalid`/`limit` refusals (`None`: the most).
    ops_cap: Option<usize>,
    /// Nothing is sent before this time (ms).
    hold_until: f64,
    /// A sync open failed after my edits not ordered were taken off the drawing left on screen:
    /// they reach no one, but it still shows them.
    stranded: bool,
}

impl SyncGlue {
    /// Whether the drawing takes part in simultaneous editing (from its open to the next one).
    pub fn on(&self) -> bool {
        self.doc.is_some()
    }

    /// Whether the bridge's safety net may take the drawing back to its saved state: not once
    /// syncing started (the others' edits and mine not yet ordered are on it).
    pub fn may_discard(&self) -> bool {
        !self.on() || !self.synced
    }

    /// The outcome of the next open, in order (each `open` marker takes one).
    pub fn opened(&mut self, o: Opened) {
        self.opened.push_back(o);
    }

    /// Before the bridge opens a drawing with `sync`: what the drawing in the room had not had
    /// ordered is taken off it, with its lease, for the drawing a reset reopens.
    pub fn before_open(&mut self, app: &mut CadApp, sync: bool) {
        if sync && self.room(app) && app.session.sim_on() {
            self.carry = app.session.sim_take_carry();
        }
    }

    /// Handles what came from the page, then sends what is due. `now_ms` is the frame time.
    pub fn pump(&mut self, app: &mut CadApp, now_ms: f64) {
        self.now_ms = now_ms;
        while let Some(m) = self.inbox.pop_front() {
            if !self.handle(app, &m) {
                self.inbox.push_front(m);
                break;
            }
        }
        if self.on() {
            // What arrived during a command goes in once it has ended.
            if self.room(app)
                && let Err(e) = app.session.sim_flush()
            {
                self.resync(&e);
            }
            self.lost(app);
            self.flush(app);
            self.relock(app);
        }
    }

    /// My selection, when it changed and the drawing was opened with `cursors` (a viewer's too).
    /// Once a frame, after its input: comparing a big selection with the one sent is not free.
    pub fn send_place(&mut self, app: &mut CadApp) {
        let sel = if self.room(app) { app.session.state().ok().map(|st| st.selection.as_slice()) } else { None };
        if let Some(body) = app.remote.outgoing(sel)
            && let Value::Object(mut m) = body
        {
            m.insert("type".into(), "cadcraft:collab-cursor".into());
            self.outbox.push(Value::Object(m));
        }
    }

    /// When the next frame is due (ms from `now_ms`) for a wait that ends: edits are sent after
    /// the frame that made them, and messages from the page wake the app themselves.
    pub fn wake_after(&self, now_ms: f64) -> Option<u64> {
        if !self.on() {
            return None;
        }
        let timers = [self.lease_retry_at, (self.hold_until > now_ms).then_some(self.hold_until)];
        let ms = timers.into_iter().flatten().map(|at| (at - now_ms).max(0.0)).reduce(f64::min)?;
        Some(ms.ceil() as u64)
    }

    /// The saved copy the page stores while syncing: the drawing as the server ordered it, with
    /// its revision and order keys (`collab`). The unsaved-changes state is left alone.
    pub fn snapshot(&self, app: &CadApp) -> Result<(Vec<u8>, Value), String> {
        if !self.room(app) {
            return Err("not-sync".into());
        }
        let (d, meta, rev) = app.session.sim_snapshot().ok_or("not-sync")?;
        let bytes = cadcraft_io::write(&d, "drawing.dxf").map_err(|e| e.to_string())?;
        Ok((bytes, json!({ "rev": rev, "meta": meta })))
    }

    /// Whether the parent is told the drawing `uid` has unsaved changes: as the bridge says
    /// (never under read-only), or, read-only too, while it holds edits of mine the server has not
    /// ordered (so the page warns before they are closed away): on the drawing, or carried over a
    /// reset while the reopened drawing waits for its first lease. A moved view (pan or zoom in a
    /// viewport) is not one: read-only, it is never sent.
    pub fn dirty(&self, app: &CadApp, uid: u64) -> bool {
        if app.host_dirty(uid) {
            return true;
        }
        let carried = self.room(app) && self.carry.as_ref().is_some_and(|c| !c.is_empty());
        hostlock::is_read_only() && app.host_has(uid) && (self.stranded || carried || (self.room(app) && app.session.sim_unconfirmed_edits()))
    }

    /// Whether the active drawing is the one in the room.
    fn room(&self, app: &CadApp) -> bool {
        self.doc.is_some_and(|uid| app.session.state().is_ok_and(|d| d.uid == uid))
    }

    fn syncing(&self, app: &CadApp) -> bool {
        self.room(app) && app.session.sim_on()
    }

    /// Handles one message; `false` leaves it at the head of the inbox (its open has not
    /// happened yet).
    fn handle(&mut self, app: &mut CadApp, m: &Value) -> bool {
        let on = self.on();
        match m.get("type").and_then(Value::as_str) {
            Some("open") => {
                let Some(o) = self.opened.pop_front() else { return false };
                let flag = |k: &str| m.get(k).and_then(Value::as_bool) == Some(true);
                if o != Opened::Superseded {
                    // The places of the drawing before are dropped; a drawing that leaves the room
                    // (a failed open) sends none either.
                    app.remote.opened(flag("sync") && flag("cursors") && matches!(o, Opened::Doc(_)));
                }
                self.on_open(app, o, flag("sync"), flag("readOnly"));
            }
            // In order with the changes and opens: a list sent after an open is for its drawing.
            Some("cadcraft:collab-cursors") => app.remote.receive(m),
            Some("cadcraft:collab-sync-state") if on => self.on_state(app, m),
            Some("cadcraft:collab-apply") if on => {
                if self.start.is_some() {
                    self.waiting.push(m.clone());
                } else if self.syncing(app) && !self.resyncing && self.reset_pending.is_none() {
                    self.apply(app, m);
                }
            }
            Some("cadcraft:collab-reject") if on => self.on_reject(app, m),
            Some("cadcraft:collab-ids") if on => self.on_ids(app, m),
            Some("cadcraft:collab-role") if on && m.get("role").and_then(Value::as_str) == Some("view") => {
                // The page stopped: no reopen comes for a reset that came, and nothing goes out.
                self.reset_pending = None;
                self.stopped = true;
                // A drawing waiting for its lease still takes the others' edits, read-only.
                if let Some(s) = self.start.take() {
                    self.enable(app, s, None);
                }
            }
            // An editor again (it comes with every welcome): edits go out again, and a lease is
            // asked for when few numbers are left (one refused for the view role may come now).
            Some("cadcraft:collab-role") if on && m.get("role").and_then(Value::as_str) == Some("edit") && (self.stopped || self.viewer) => {
                self.stopped = false;
                self.viewer = false;
                self.lease_denied = false;
            }
            _ => {}
        }
        true
    }

    /// An open has happened. With `sync` the drawing joins once the server state and the first
    /// lease have come; without it nothing is synced.
    fn on_open(&mut self, app: &mut CadApp, o: Opened, sync: bool, read_only: bool) {
        if o == Opened::Superseded {
            return;
        }
        let reset = self.reset_pending.take();
        let carry = self.carry.take();
        let taken = carry.is_some();
        let unordered = carry.as_ref().is_some_and(|c| !c.is_empty());
        if reset.is_none() && carry.as_ref().is_some_and(|c| !c.is_empty()) {
            self.note(tl!("Another drawing was opened, so your edits the server had not taken yet could not be moved to it.").into());
        }
        // Everything but the queues starts afresh; the bundle numbers go on.
        *self = SyncGlue {
            inbox: std::mem::take(&mut self.inbox),
            outbox: std::mem::take(&mut self.outbox),
            notes: std::mem::take(&mut self.notes),
            opened: std::mem::take(&mut self.opened),
            now_ms: self.now_ms,
            last_seq: self.last_seq,
            carry: if reset.is_some() { carry } else { None },
            ..SyncGlue::default()
        };
        if !sync {
            return;
        }
        let Opened::Doc(uid) = o else {
            // The drawing left on screen had its syncing taken off for the open: it no longer
            // reaches the others, so it is not edited either.
            if taken && let Some(mut lock) = hostlock::current() {
                lock.read_only = true;
                hostlock::install(Some(lock));
            }
            self.stranded = unordered;
            return self.note(tl!("The drawing to edit together could not be opened. Open the drawing again.").into());
        };
        self.doc = Some(uid);
        self.host_read_only = read_only;
        self.relock(app);
        if let Some(r) = reset {
            self.begin(app, r);
        }
    }

    fn on_state(&mut self, app: &mut CadApp, m: &Value) {
        let Some(s) = Start::of(m) else { return };
        if m.get("reset").and_then(Value::as_bool) == Some(true) {
            // The page reopens the saved copy after a reset (the sync state, then the reload,
            // in one queue): the reset is for that drawing. Also on a first welcome that resets,
            // so no lease is asked for the drawing shown while the copy downloads.
            self.resyncing = false;
            self.start = None;
            self.waiting.clear();
            self.reset_pending = Some(s);
            return;
        }
        if self.resyncing {
            return;
        }
        if self.syncing(app) {
            // Connected again: the floor is new; what follows is what the engine has not got.
            if let Some(f) = s.floor {
                app.session.sim_welcome_floor(f);
            }
        } else if !self.synced {
            // (Again before the lease: the changes since are forwarded again.)
            self.waiting.clear();
            self.begin(app, s);
        }
    }

    /// The drawing is the saved copy at `s.rev`: syncing starts at once when the page only
    /// watches or a reset keeps the lease of the drawing it replaced, else when the first lease
    /// comes.
    fn begin(&mut self, app: &mut CadApp, s: Start) {
        let leased = self.carry.as_ref().is_some_and(|c| c.ids_left() > 0);
        if self.host_read_only || self.lease_denied || self.viewer || self.stopped || leased {
            return self.enable(app, s, None);
        }
        self.start = Some(s);
        if !self.lease_out {
            self.ask_lease(app);
        }
    }

    fn enable(&mut self, app: &mut CadApp, s: Start, lease: Option<(u64, u64)>) {
        if !self.room(app) {
            return;
        }
        let carry = self.carry.take();
        let carried = carry.as_ref().map_or(0, Carry::len);
        match app.session.sim_enable(s.meta.as_ref(), s.rev, self.last_seq, carry) {
            Ok(lost) => {
                if let Some(f) = s.floor {
                    app.session.sim_welcome_floor(f);
                }
                if let Some((from, count)) = lease {
                    app.session.sim_add_ids(from, count);
                }
                self.synced = true;
                self.seen_rev = s.rev;
                if carried > 0 {
                    self.note(if lost == 0 {
                        tl!("The drawing was brought up to date with the server. Your edits were kept.").into()
                    } else {
                        tf!("The drawing was brought up to date with the server. Edits of yours that could not be kept: {n}.", n = lost)
                    });
                }
                for m in std::mem::take(&mut self.waiting) {
                    if self.resyncing {
                        break;
                    }
                    self.apply(app, &m);
                }
                self.relock(app);
            }
            Err(e) => {
                log::error!("simultaneous editing could not start: {e}");
                self.note(tl!("Editing together could not start. Open the drawing again.").into());
                self.doc = None;
            }
        }
    }

    /// Takes in a `collab-apply`: my own bundle back is its acknowledgement.
    fn apply(&mut self, app: &mut CadApp, m: &Value) {
        let list = m.get("changes").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        for c in list {
            let (Some(rev), Some(base)) = (c.get("rev").and_then(Value::as_u64), c.get("baseRev").and_then(Value::as_u64)) else {
                return self.resync("a change from the page could not be read");
            };
            // Already taken in (a reconnect hands over again what came before).
            if rev <= self.seen_rev.max(app.session.sim_rev()) {
                continue;
            }
            let res = if c.get("own").and_then(Value::as_bool) == Some(true) {
                // My bundle back: the one in flight, or this editor is out of step.
                let inflight = app.session.sim_inflight_seq().map(|(seq, _)| seq);
                if let Some(seq) = c.get("seq").and_then(Value::as_u64)
                    && inflight != Some(seq)
                {
                    return self.resync("my change came back but it is not the one in flight");
                }
                self.ops_cap = None;
                self.stale_at = None;
                app.session.sim_ack(rev)
            } else {
                // The rewrite marker (`ops: []`) only moves the revision on.
                let ops = c.pointer("/data/ops").map_or(Ok(Vec::new()), |v| decode_ops(v).map_err(|e| e.to_string()));
                ops.and_then(|ops| app.session.sim_receive(base, rev, ops))
            };
            if let Err(e) = res {
                return self.resync(&e);
            }
            self.seen_rev = rev;
        }
        if let Some(f) = m.get("floor").and_then(Value::as_u64) {
            app.session.sim_set_floor(f);
        }
    }

    fn on_reject(&mut self, app: &mut CadApp, m: &Value) {
        let Some((seq, len)) = self.room(app).then(|| app.session.sim_inflight_seq()).flatten() else { return };
        // A late refusal of a bundle no longer in flight.
        if m.get("seq").and_then(Value::as_u64).is_some_and(|s| s != seq) {
            return;
        }
        let reason = m.get("reason").and_then(Value::as_str).unwrap_or("");
        let at = app.session.sim_rev();
        let items = app.session.sim_inflight_items();
        app.session.sim_fail();
        match reason {
            "stale" => {
                // Sent again at once from what the server has; refused so again at the same
                // revision, the server has dropped what this editor is based on.
                if self.stale_at == Some(at) {
                    self.stale_at = None;
                    return self.resync("stale");
                }
                self.stale_at = Some(at);
            }
            "role" => {
                self.viewer = true;
                self.note(tl!("This drawing is view-only.").into());
            }
            "invalid" => {
                // The same writes cut the same way would be refused for ever: smaller bundles,
                // and when one thing alone is refused the server's state is taken again (it is
                // also what a base ahead of the server gets).
                if items <= 1 {
                    return self.resync("a change is refused whatever its size");
                }
                self.ops_cap = Some(len / 2);
                self.hold_until = self.now_ms + REFUSED_RETRY_MS;
            }
            _ => {
                // `limit` here is the room or the server being full for now (a bundle too big
                // for the server is never sent, see `flush`): the same bundle goes again later.
                self.hold_until = self.now_ms + REFUSED_RETRY_MS;
            }
        }
    }

    fn on_ids(&mut self, app: &mut CadApp, m: &Value) {
        self.lease_out = false;
        let count = m.get("count").and_then(Value::as_u64).unwrap_or(0);
        if count == 0 {
            let code = m.get("code").and_then(Value::as_str).unwrap_or("unknown");
            if matches!(code, "rate" | "store") {
                // It may pass: asked again after a pause that grows (the first lease too: the
                // drawing stays read-only until it comes).
                let pause = (LEASE_RETRY_MS * f64::from(1u32 << self.lease_tries.min(5))).min(60_000.0);
                self.lease_tries += 1;
                self.lease_retry_at = Some(self.now_ms + pause);
                return;
            }
            if code == "view-role" {
                self.viewer = true;
            }
            return self.ids_denied(app, code);
        }
        let Some(from) = m.get("from").and_then(Value::as_u64) else { return };
        self.lease_tries = 0;
        self.lease_retry_at = None;
        if let Some(s) = self.start.take() {
            // The first: above every number the drawing holds.
            let low = from <= app.session.sim_min_from();
            if low {
                self.start = Some(s);
                return self.low_grant(app);
            }
            self.low_grants = 0;
            return self.enable(app, s, Some((from, count)));
        }
        if !self.syncing(app) {
            return;
        }
        if app.session.sim_add_ids(from, count) {
            self.low_grants = 0;
            self.lease_denied = false;
        } else {
            self.low_grant(app);
        }
    }

    /// A lease started at or below a number the drawing holds: asked for again (twice at most).
    fn low_grant(&mut self, app: &mut CadApp) {
        self.low_grants += 1;
        if self.low_grants <= LOW_GRANT_RETRIES {
            return self.ask_lease(app);
        }
        self.ids_denied(app, "min-from");
    }

    /// No more ids: nothing new can be made (the drawing still takes the others' edits).
    fn ids_denied(&mut self, app: &mut CadApp, code: &str) {
        self.lease_denied = true;
        self.lease_retry_at = None;
        self.note(match code {
            "view-role" => tl!("This drawing is view-only.").to_string(),
            "exhausted" => {
                tl!("This drawing has used up its shared object numbers, so no new objects can be made. Open the drawing again.").to_string()
            }
            "user-cap" => {
                tl!("You have used up your share of new object numbers in this drawing, so no new objects can be made. Open the drawing again.")
                    .to_string()
            }
            _ => tl!("The server gave no new object numbers, so no new objects can be made. Open the drawing again.").to_string(),
        });
        if let Some(s) = self.start.take() {
            self.enable(app, s, None);
        }
    }

    fn ask_lease(&mut self, app: &CadApp) {
        let min = app.session.sim_min_from();
        let n = LEASE.saturating_add(std::mem::take(&mut self.short)).min(LEASE_MAX);
        self.lease_out = true;
        self.outbox.push(json!({ "type": "cadcraft:collab-id-lease", "n": n, "minFrom": min }));
    }

    /// Out of step with the server: the page is asked for its state again and nothing more is
    /// taken in or sent until the reset (editing goes on; it is put on the reloaded drawing).
    fn resync(&mut self, why: &str) {
        if self.resyncing {
            return;
        }
        log::warn!("simultaneous editing out of step: {why}");
        self.resyncing = true;
        let reason: String = why.chars().take(200).collect();
        self.outbox.push(json!({ "type": "cadcraft:collab-resync", "reason": reason }));
        self.note(tl!("The drawing is out of step with the server and is being brought back in step.").into());
    }

    /// Others deleted what I had changed and not had ordered: said once.
    fn lost(&mut self, app: &mut CadApp) {
        if !self.room(app) {
            return;
        }
        let lost = app.session.sim_take_lost();
        if lost > 0 {
            self.note(tf!("Edits of yours on objects someone else deleted were not kept: {n}.", n = lost));
        }
    }

    /// Asks for ids when few are left (or a command was short of them), and sends what changed.
    fn flush(&mut self, app: &mut CadApp) {
        if let (Some(_), false, Some(at)) = (&self.start, self.lease_out, self.lease_retry_at)
            && self.now_ms >= at
        {
            self.lease_retry_at = None;
            self.ask_lease(app);
        }
        // Nor while a reset waits for its reopen: what is edited meanwhile goes on the reopened
        // drawing (a bundle sent now would be sent again from there).
        if !self.syncing(app) || self.resyncing || self.reset_pending.is_some() || self.viewer || self.stopped || self.host_read_only {
            return;
        }
        self.short = self.short.saturating_add(app.session.sim_take_short());
        let retry_due = self.lease_retry_at.is_none_or(|at| self.now_ms >= at);
        if !self.lease_out && !self.lease_denied && retry_due && (self.short > 0 || app.session.sim_ids_left() < LEASE / 4) {
            self.lease_retry_at = None;
            self.ask_lease(app);
        }
        if self.now_ms < self.hold_until {
            return;
        }
        let cap = self.ops_cap.unwrap_or(MAX_BUNDLE_OPS);
        let out = app.session.sim_take_outgoing(MAX_BUNDLE_BYTES, cap);
        let spare = app.session.sim_take_spare_dropped();
        if spare > 0 {
            self.note(tf!("Objects made while more object numbers were on their way were removed: {n}. Try again in a moment.", n = spare));
        }
        let long = app.session.sim_take_long_dropped();
        if long > 0 {
            self.note(tf!("Changes to things whose names are too long to share were undone: {n}.", n = long));
        }
        if let Some(o) = out {
            self.last_seq = self.last_seq.max(o.seq);
            let data = json!({ "v": 1, "ops": encode_ops(&o.ops) });
            // Over what the server takes in one change (one thing alone can be): refused for
            // ever, or the connection closed when far over. It is not sent but goes back to the
            // server's state here (the drawing is quiet), and the rest goes on.
            // The server measures JavaScript string units (UTF-16): never more than UTF-8 bytes,
            // so counted only when the bytes are over. The writes' bytes come measured when the
            // bundle was cut: well under, the bundle is not written out once more to know.
            let surely_under = o.bytes.is_some_and(|b| b.saturating_add(64) <= MAX_CHANGE_BYTES);
            let over = |s: String| s.len() > MAX_CHANGE_BYTES && s.encode_utf16().count() > MAX_CHANGE_BYTES;
            if o.ops.len() > MAX_CHANGE_OPS || (!surely_under && over(data.to_string())) {
                if let Err(e) = app.session.sim_refuse() {
                    return self.resync(&e);
                }
                return self.note(tl!("An object was too large to share with the others, so your change to it was undone.").into());
            }
            self.outbox.push(json!({
                "type": "cadcraft:collab-changed",
                "seq": o.seq,
                "region": "doc",
                "kind": "ops",
                "data": data,
                "baseRev": o.base,
            }));
        }
    }

    /// Read-only while the drawing may not make edits: before syncing starts (waiting for the
    /// lease), once stopped or a viewer, with no ids coming and none left. The page's own
    /// `readOnly` always holds.
    fn relock(&self, app: &CadApp) {
        if !self.room(app) {
            return;
        }
        let syncing = app.session.sim_on();
        let starved = syncing && self.lease_denied && app.session.sim_ids_left() == 0;
        let read_only = self.host_read_only || self.stopped || self.viewer || !syncing || starved;
        if let Some(mut lock) = hostlock::current()
            && lock.read_only != read_only
        {
            lock.read_only = read_only;
            hostlock::install(Some(lock));
        }
    }

    /// What the status line shows for the notes since the last call: all of them (one frame may
    /// bring several), each once.
    pub fn take_status(&mut self) -> Option<String> {
        let mut said: Vec<String> = Vec::new();
        for n in std::mem::take(&mut self.notes) {
            if !said.contains(&n) {
                said.push(n);
            }
        }
        (!said.is_empty()).then(|| said.join("  "))
    }

    fn note(&mut self, text: String) {
        self.notes.push(text);
    }
}
