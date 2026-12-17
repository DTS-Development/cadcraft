//! A host page's open replaces the drawing: there is one drawing and one lock, so a read-only
//! drawing cannot be edited or handed out through a later open, an earlier drawing's unsaved
//! edits are not mixed into the next one, and the page's byte requests answer for the drawing it
//! opened and no other.

use cadcraft_engine::Session;
use cadcraft_engine::hostlock::{self, Lock};
use cadcraft_ui_egui::{CadApp, HostView, Services};
use serde_json::json;

/// The file readers and writers the app registers at start (the engine has none of its own).
fn file_io() {
    cadcraft_engine::cmd::file::set_io(cadcraft_engine::cmd::file::IoHooks {
        read: |b, name| cadcraft_io::read(b, name).map_err(|e| e.to_string()),
        write: |d, name| cadcraft_io::write(d, name).map_err(|e| e.to_string()),
        plot: None,
    });
}

/// A DXF with `lines` lines in it.
fn dxf(lines: usize) -> Vec<u8> {
    let mut s = Session::new();
    for i in 0..lines {
        s.execute("line", &json!({"points": [[0, i], [10, i]]})).expect("line");
    }
    cadcraft_engine::cmd::file::document_bytes(&mut s, &json!({"format": "dxf"})).expect("dxf bytes").0
}

fn app() -> CadApp {
    file_io();
    hostlock::install(None);
    CadApp::new(Session::empty(), Services::default())
}

fn plain() -> (Lock, HostView) {
    (Lock::default(), HostView::default())
}

fn read_only() -> (Lock, HostView) {
    (Lock { read_only: true, ..Lock::default() }, HostView::default())
}

fn open(app: &mut CadApp, name: &str, bytes: &[u8], (lock, view): (Lock, HostView)) -> u64 {
    app.host_open(name, bytes, lock, view).expect("open")
}

fn edit(app: &mut CadApp) {
    app.session.execute("line", &json!({"points": [[0, 0], [5, 5]]})).expect("edit");
}

/// Entities in the drawing the page's save would hand out.
fn entities(app: &CadApp) -> usize {
    app.session.doc().expect("a drawing").entity_count()
}

#[test]
fn read_only_a_then_default_b_leaves_only_b_and_unlocks_nothing_of_a() {
    let mut app = app();
    let (a_bytes, b_bytes) = (dxf(1), dxf(3));
    let a = open(&mut app, "a.dxf", &a_bytes, read_only());
    assert!(hostlock::is_read_only());
    let b = open(&mut app, "b.dxf", &b_bytes, plain());
    assert_ne!(a, b);
    assert!(!hostlock::is_read_only(), "b was opened without read-only");
    assert_eq!(app.session.docs.len(), 1, "one drawing");
    assert!(!app.host_has(a), "a is gone, so no tab can switch back to it");
    assert!(app.host_has(b));
    let (title, bytes) = app.host_bytes(b, true).expect("save b");
    assert_eq!(title, "b.dxf");
    assert!(!bytes.is_empty());
    assert_eq!(entities(&app), 3, "the drawing handed out is b");
    assert_eq!(app.host_bytes(a, true).unwrap_err(), "not-ready");
}

#[test]
fn unsaved_a_then_read_only_b_replaces_a_and_b_is_never_dirty() {
    let mut app = app();
    let (a_bytes, b_bytes) = (dxf(1), dxf(2));
    let a = open(&mut app, "a.dxf", &a_bytes, plain());
    edit(&mut app);
    assert!(app.host_dirty(a));
    let b = open(&mut app, "b.dxf", &b_bytes, read_only());
    assert_eq!(app.session.docs.len(), 1);
    assert!(!app.host_has(a));
    assert!(!app.host_dirty(b), "a read-only drawing is never dirty");
    assert!(!app.host_dirty(a), "a's edits are not reported on b's behalf");
    assert_eq!(app.host_bytes(b, true).unwrap_err(), "read-only", "a read-only drawing is not saved");
    let (title, _) = app.host_bytes(b, false).expect("check b");
    assert_eq!(title, "b.dxf");
    // The backstop only has b to take back, and b has nothing.
    assert!(!app.session.discard_unsaved_changes());
    assert_eq!(entities(&app), 2);
}

#[test]
fn byte_requests_answer_only_for_the_drawing_the_host_opened() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), plain());
    // A drawing the user adds some other way (a new tab) is not the host's.
    app.session.new_drawing(false);
    assert!(!app.host_has(a));
    assert_eq!(app.host_bytes(a, false).unwrap_err(), "not-ready");
    assert_eq!(app.host_bytes(a, true).unwrap_err(), "not-ready");
    assert!(app.host_only(a), "the extra drawing is closed");
    assert!(app.host_has(a));
    assert_eq!(app.session.docs.len(), 1);
    assert!(!app.host_only(a), "nothing more to close");
    app.host_bytes(a, true).expect("a again");
}

#[test]
fn closing_the_hosts_drawing_leaves_nothing_to_hand_out() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), plain());
    // The user can no longer close it, so the drawing is closed behind the lock here.
    let lock = hostlock::install(None);
    app.session.execute("closeall", &json!({})).expect("closeall");
    hostlock::install(lock);
    assert_eq!(app.host_bytes(a, false).unwrap_err(), "not-ready");
    assert!(!app.host_only(a), "an unknown drawing closes nothing");
}

#[test]
fn a_failed_open_keeps_the_earlier_drawing_lock_and_view() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), read_only());
    let err = app.host_open("broken.dxf", b"this is not a drawing", Lock::default(), HostView { chrome: false, zoom_controls: true }).unwrap_err();
    assert!(!err.is_empty());
    assert!(app.host_has(a));
    assert_eq!(app.session.docs.len(), 1);
    assert!(hostlock::is_read_only(), "the earlier lock is back");
    assert_eq!(app.host_view, HostView::default());
}

#[test]
fn the_pages_save_works_with_the_save_menu_switched_off() {
    let mut app = app();
    let overrides = [("document.bytes".to_string(), false), ("qsave".to_string(), false), ("regenall".to_string(), false)].into();
    let a = open(&mut app, "a.dxf", &dxf(1), (Lock { read_only: false, overrides }, HostView::default()));
    assert!(app.run("document.bytes", json!({"format": "dxf"})).is_err(), "the menu switch holds for the user");
    edit(&mut app);
    assert!(app.host_dirty(a));
    let (_, bytes) = app.host_bytes(a, true).expect("the page's call ignores the menu switch");
    assert!(!bytes.is_empty());
    assert!(!app.host_dirty(a), "a save counts as saved");
    assert!(app.run("document.bytes", json!({"format": "dxf"})).is_err(), "and the switch is still on afterwards");
}

#[test]
fn the_bytes_are_what_document_bytes_writes() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(2), plain());
    let (_, bytes) = app.host_bytes(a, false).expect("bytes");
    let via_command = app.run("document.bytes", json!({"format": "dxf"})).expect("command");
    let data = via_command["data"].as_str().expect("data");
    assert_eq!(cadcraft_engine::cmd::file::base64_decode(data).expect("base64"), bytes);
}

#[test]
fn only_a_dxf_opens_whatever_the_name_or_content_says_otherwise() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), plain());
    let lisp = b"(princ \"loaded\")";
    for name in ["run.lsp", "run.LSP", "plan.dxf.lsp", "noext", "plan.dwg", ".lsp"] {
        let err = app.host_open(name, lisp, Lock::default(), HostView::default()).unwrap_err();
        assert!(err.starts_with("unsupported-format"), "{name}: {err}");
    }
    // A DWG under a .dxf name is not decoded in the browser either.
    let dwg = b"AC1015\0\0\0\0\0\0\0\0";
    let err = app.host_open("plan.dxf", dwg, Lock::default(), HostView::default()).unwrap_err();
    assert!(err.starts_with("unsupported-format"), "{err}");
    // Nor a gzip-compressed one, which a compressed DXF's check would otherwise let through.
    let err = app.host_open("plan.dxf", &cadcraft_io::gzip(dwg), Lock::default(), HostView::default()).unwrap_err();
    assert!(err.starts_with("unsupported-format"), "{err}");
    // Empty gzip members in front don't hide it: the reason is still unsupported-format.
    let padded = [vec![cadcraft_io::gzip(&[]); 60].concat(), cadcraft_io::gzip(dwg)].concat();
    let err = app.host_open("plan.dxf", &padded, Lock::default(), HostView::default()).unwrap_err();
    assert!(err.starts_with("unsupported-format"), "{err}");
    // Nothing was opened, replaced or re-locked.
    assert!(app.host_has(a));
    assert_eq!(app.session.docs.len(), 1);
    assert!(!hostlock::is_read_only());
    open(&mut app, "B.DXF", &dxf(2), plain());
    // A gzip-compressed DXF (`cadcraft-cli convert --gzip`) opens as the DXF it holds.
    let c = open(&mut app, "c.dxf", &cadcraft_io::gzip(&dxf(3)), plain());
    assert!(app.host_has(c));
}

#[test]
fn keep_uids_restores_the_active_drawing_it_names() {
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), plain());
    app.session.new_drawing(false);
    app.session.new_drawing(false);
    let uids: Vec<u64> = app.session.docs.iter().map(|d| d.uid).collect();
    assert!(app.session.keep_uids(&uids[..2], Some(a)));
    assert_eq!(app.session.docs.len(), 2);
    assert_eq!(app.session.state().expect("active").uid, a);
}

/// The page's drawing is the only one: the user's ways to close it (tab ✕, the close commands,
/// the tab's menu) do nothing, and the menus leave out Close and the empty Open Recent.
#[test]
fn the_user_cannot_close_the_hosts_drawing() {
    use cadcraft_ui_egui::menus::{self, Entry};
    let mut app = app();
    let a = open(&mut app, "a.dxf", &dxf(1), plain());
    app.request_close(None);
    app.request_close_all();
    app.request_close_others(0);
    assert!(app.session.execute("close", &json!({})).is_err());
    assert!(app.session.execute("closeall", &json!({})).is_err());
    assert!(menus::run_ui_command(&mut app, "ui.start", &json!(null)).is_some_and(|r| r.is_err()));
    assert!(app.host_has(a) && app.session.docs.len() == 1);
    let file = menus::tree(&app).into_iter().find(|(m, _)| m == "File").map(|(_, e)| e).unwrap_or_default();
    let label = |e: &Entry| match e {
        Entry::Item { label, .. } | Entry::Sub { label, .. } => label.clone(),
    };
    assert!(!file.iter().any(|e| label(e) == "Open Recent" || label(e) == "Close"), "{:?}", file.iter().map(label).collect::<Vec<_>>());
    // The page's own open still replaces the drawing.
    let b = open(&mut app, "b.dxf", &dxf(2), plain());
    assert!(app.host_has(b) && !app.host_has(a));
    // Without a lock everything is as before.
    hostlock::install(None);
    let file = menus::tree(&app).into_iter().find(|(m, _)| m == "File").map(|(_, e)| e).unwrap_or_default();
    assert!(file.iter().any(|e| label(e) == "Open Recent"));
    app.request_close(None);
    assert!(app.session.docs.is_empty());
}

/// A command the page's menu policy switched off is offered nowhere: not the toolbar, the tool
/// sets, the right-click menus or AutoComplete. Without a policy they all stay.
#[test]
fn a_command_the_policy_switched_off_is_hidden_everywhere() {
    use cadcraft_ui_egui::context_menu;
    let mut app = app();
    let ids = |groups: &[Vec<cadcraft_ui_egui::menus::Entry>]| -> Vec<String> {
        fn walk(e: &cadcraft_ui_egui::menus::Entry, out: &mut Vec<String>) {
            match e {
                cadcraft_ui_egui::menus::Entry::Item { id, .. } => out.push(id.clone()),
                cadcraft_ui_egui::menus::Entry::Sub { children, .. } => children.iter().for_each(|c| walk(c, out)),
            }
        }
        let mut out = Vec::new();
        groups.iter().flatten().for_each(|e| walk(e, &mut out));
        out
    };
    open(&mut app, "a.dxf", &dxf(1), plain());
    app.session.execute("line", &json!({"points": [[0, 0], [1, 1]]})).expect("line");
    assert!(ids(&context_menu::entries(&app)).iter().any(|i| i == "zoom.extents" || i == "copyclip"));
    let (lock, view) = (Lock { read_only: false, overrides: [("copyclip".to_string(), false)].into() }, HostView::default());
    open(&mut app, "b.dxf", &dxf(1), (lock, view));
    assert!(!ids(&context_menu::entries(&app)).iter().any(|i| i == "copyclip"));
}
