//! Where the other people of a drawing edited together are: the objects each one has selected, as
//! the parent page sends them (`collab-cursors`). Drawn on the canvas in each person's colour (the
//! objects' outlines and a name tag). Draw-only: nothing here takes input or touches the drawing,
//! its history or its unsaved-changes state.
//!
//! The parent supplies the name and colour (the same ones as its participant list); this side only
//! checks and draws them. A malformed entry is skipped, never an error. Objects are looked up when
//! drawn, so one deleted since (or not arrived yet) is simply not drawn.
//!
//! The place of this editor goes the other way (`collab-cursor`): `region` `"doc"` and `pos`
//! `{ handles: [hex…], count }`, the selected objects' handles (sorted, cut to fit the server's
//! 1 KiB) and how many are selected; sent only when it changed, and only for a drawing opened with
//! `cursors`.

use cadcraft_doc::{Drawing, Handle};
use egui::{Color32, CornerRadius, Painter, Pos2, Rect, Stroke, pos2, vec2};
use serde_json::{Value, json};

/// The region every place is in: the drawing.
pub const REGION: &str = "doc";
/// Most people drawn: a longer list is cut (a hostile or broken parent can't make a frame slow).
pub const MAX_CURSORS: usize = 200;
/// Most handles taken from one person.
pub const MAX_HANDLES: usize = 256;
/// Longest name drawn, in characters.
pub const MAX_NAME_CHARS: usize = 40;
/// The longest `pos` sent, as JSON bytes (the server drops one over 1 KiB).
pub const MAX_POS_BYTES: usize = 900;
/// Grey for a colour that isn't `#rrggbb`.
const FALLBACK: [u8; 3] = [128, 128, 128];

/// One other connection's selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteCursor {
    pub conn: u64,
    pub name: String,
    pub color: [u8; 3],
    /// Only looking (role `view`): its name tag has a dashed border.
    pub view: bool,
    /// The objects it has selected (as sent: some may be gone).
    pub handles: Vec<Handle>,
    /// How many it has selected (more than `handles` when the list was cut).
    pub count: usize,
}

/// `#rrggbb` as bytes.
fn parse_color(s: &str) -> Option<[u8; 3]> {
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(h, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

/// The people in a `collab-cursors` message with a readable place, in order.
pub fn parse(m: &Value) -> Vec<RemoteCursor> {
    let Some(list) = m.get("cursors").and_then(Value::as_array) else { return vec![] };
    list.iter().take(MAX_CURSORS).filter_map(parse_one).collect()
}

fn parse_one(c: &Value) -> Option<RemoteCursor> {
    if c.get("region")?.as_str()? != REGION {
        return None;
    }
    let pos = c.get("pos")?;
    let handles: Vec<Handle> =
        pos.get("handles")?.as_array()?.iter().take(MAX_HANDLES).filter_map(|h| Handle::parse_hex(h.as_str()?).filter(|h| h.0 != 0)).collect();
    let count = pos.get("count").and_then(Value::as_u64).map_or(handles.len(), |n| (n as usize).max(handles.len()));
    let conn = c.get("conn")?.as_u64()?;
    let name: String = c.get("name").and_then(Value::as_str).unwrap_or_default().chars().filter(|ch| !ch.is_control()).take(MAX_NAME_CHARS).collect();
    let color = c.get("color").and_then(Value::as_str).and_then(parse_color).unwrap_or(FALLBACK);
    let view = c.get("role").and_then(Value::as_str) == Some("view");
    Some(RemoteCursor { conn, name, color, view, handles, count })
}

/// The `pos` of a selection: its handles sorted and cut to [`MAX_POS_BYTES`], and its size.
fn pos_of(sel: &[Handle]) -> Value {
    let mut all: Vec<Handle> = sel.iter().copied().filter(|h| h.0 != 0).collect();
    all.sort_unstable();
    all.dedup();
    // `{"handles":[],"count":N}` plus `"HEX",` per handle.
    let mut size = 30;
    let handles: Vec<String> = all
        .iter()
        .map(|h| h.hex())
        .take_while(|s| {
            size += s.len() + 3;
            size <= MAX_POS_BYTES
        })
        .collect();
    json!({ "handles": handles, "count": all.len() })
}

/// The shared-editing places: whether the drawing was opened with `cursors`, the others' places
/// and the place last sent.
#[derive(Clone, Debug, Default)]
pub struct Remote {
    enabled: bool,
    /// The others (the parent sends the whole list each time).
    pub(crate) list: Vec<RemoteCursor>,
    /// What the parent last heard: `Some(None)` = cleared, `None` = nothing sent yet or to send again.
    last: Option<Option<Value>>,
    /// The selection `last` was made from, as given (unsorted): an unchanged one is not encoded again.
    seen: Option<Option<Vec<Handle>>>,
    /// Goes up whenever `list` may have changed (the canvas keeps what it worked out from it).
    version: u64,
}

impl Remote {
    /// A drawing was opened, with or without `cursors`: the earlier drawing's list is dropped (the
    /// parent sends the new one). Without `cursors` nothing is sent from now on, not even a
    /// clearing; with it the place is sent again.
    pub fn opened(&mut self, on: bool) {
        self.enabled = on;
        self.list.clear();
        self.version += 1;
        self.last = None;
        self.seen = None;
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// The others (the parent sends the whole list each time).
    pub fn list(&self) -> &[RemoteCursor] {
        &self.list
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    /// The list the parent sent; ignored unless the drawing was opened with `cursors`.
    pub fn receive(&mut self, m: &Value) {
        // The same list again (another person's place changed, or theirs did not) keeps the
        // version: what the canvas worked out from the list is not made again.
        if self.enabled {
            let list = parse(m);
            if list != self.list {
                self.list = list;
                self.version += 1;
            }
        }
    }

    /// The `collab-cursor` body (`region`, and `pos` unless it is cleared) when the place differs
    /// from the one last sent. `sel` is `None` when no drawing is in the room. Nothing without
    /// `cursors`.
    pub fn outgoing(&mut self, sel: Option<&[Handle]>) -> Option<Value> {
        if !self.enabled || self.seen.as_ref().map(Option::as_deref) == Some(sel) {
            return None;
        }
        self.seen = Some(sel.map(<[Handle]>::to_vec));
        let want = sel.map(pos_of);
        if self.last.as_ref() == Some(&want) {
            return None;
        }
        // Nothing to clear before anything was sent.
        if want.is_none() && self.last.is_none() {
            self.last = Some(None);
            return None;
        }
        let body = match &want {
            Some(pos) => json!({ "region": REGION, "pos": pos }),
            None => json!({ "region": null }),
        };
        self.last = Some(want);
        Some(body)
    }

    /// The last place could not be sent: the next frame sends it again.
    pub fn forget_sent(&mut self) {
        if self.enabled {
            self.last = None;
            self.seen = None;
        }
    }

    /// Each person's objects that are in drawing `d` (the ones deleted since are left out). The
    /// canvas does not call this each frame: a deleted object has no primitives to draw.
    pub fn shown<'a>(&'a self, d: &'a Drawing) -> impl Iterator<Item = (&'a RemoteCursor, Vec<Handle>)> + 'a {
        self.list.iter().map(move |c| (c, c.handles.iter().copied().filter(|h| d.entity(*h).is_some()).collect()))
    }
}

/// The person's colour at `alpha`.
pub fn color(c: &RemoteCursor, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.color[0], c.color[1], c.color[2], alpha)
}

/// Black or white, whichever reads on `c`.
fn on(c: [u8; 3]) -> Color32 {
    let l = 0.299 * c[0] as f32 + 0.587 * c[1] as f32 + 0.114 * c[2] as f32;
    if l > 150.0 { Color32::BLACK } else { Color32::WHITE }
}

/// The name tag's text: the name, with `+N` when the selection sent was cut (deleted objects are
/// not counted in).
fn label(c: &RemoteCursor) -> String {
    let name = if c.name.is_empty() { "?" } else { c.name.as_str() };
    match c.count.saturating_sub(c.handles.len()) {
        0 => name.to_string(),
        more => format!("{name} +{more}"),
    }
}

/// A name tag whose bottom-left corner is at `at`, kept inside `clip`. `row` stacks tags that
/// share a spot upward.
pub fn tag(p: &Painter, clip: Rect, at: Pos2, c: &RemoteCursor, row: usize) {
    let galley = p.layout_no_wrap(label(c), crate::theme::small(), on(c.color));
    let size = galley.size() + vec2(8.0, 4.0);
    let x = at.x.clamp(clip.left(), (clip.right() - size.x).max(clip.left()));
    let y = (at.y - size.y * row as f32).clamp(clip.top() + size.y, clip.bottom().max(clip.top() + size.y));
    let r = Rect::from_min_size(pos2(x, y - size.y), size);
    p.rect_filled(r, CornerRadius::same(3), color(c, 255));
    if c.view {
        // A viewer's tag has a dashed border: it is told apart from an editor's by shape.
        let b = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
        p.extend(egui::Shape::dashed_line(&b, Stroke::new(1.0, on(c.color)), 3.0, 2.0));
    }
    p.galley(r.min + vec2(4.0, 2.0), galley, on(c.color));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_big_selection_is_cut_to_fit_and_counted() {
        let sel: Vec<Handle> = (0x1000_0000_u64..0x1000_0000 + 500).map(Handle).collect();
        let mut r = Remote::default();
        r.opened(true);
        let m = r.outgoing(Some(&sel)).unwrap();
        assert!(serde_json::to_string(&m["pos"]).unwrap().len() <= MAX_POS_BYTES);
        assert_eq!(m["pos"]["count"], 500);
        let sent = m["pos"]["handles"].as_array().unwrap().len();
        assert!(sent > 50 && sent < 500, "{sent}");
        // The same selection in another order is not sent again.
        let mut back = sel.clone();
        back.reverse();
        assert!(r.outgoing(Some(&back)).is_none());
    }

    #[test]
    fn the_same_list_again_keeps_the_version() {
        let m = json!({ "cursors": [{ "conn": 1, "name": "A", "color": "#ff0000", "role": "edit", "region": "doc", "pos": { "handles": ["2A"] } }] });
        let mut r = Remote::default();
        r.opened(true);
        r.receive(&m);
        let v = r.version();
        r.receive(&m);
        assert_eq!(r.version(), v);
        r.receive(&json!({ "cursors": [] }));
        assert_ne!(r.version(), v);
    }

    #[test]
    fn bad_entries_are_skipped() {
        let m = json!({ "cursors": [
            { "conn": 1, "name": "A", "color": "#ff0000", "role": "edit", "region": "doc", "pos": { "handles": ["2A", "zz", "0"], "count": 3 } },
            { "conn": 2, "name": "B", "color": "red", "role": "view", "region": "sheet:0", "pos": { "handles": ["2A"] } },
            { "conn": 3, "name": "C\u{7}", "color": "nope", "role": "view", "region": "doc", "pos": { "handles": [] } },
            { "name": "D", "region": "doc", "pos": { "handles": ["2A"] } },
        ] });
        let l = parse(&m);
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].handles.clone(), l[0].count, l[0].color), (vec![Handle(0x2A)], 3, [255, 0, 0]));
        assert_eq!((l[1].name.as_str(), l[1].color, l[1].view), ("C", FALLBACK, true));
        assert_eq!(label(&l[0]), "A +2");
    }
}
