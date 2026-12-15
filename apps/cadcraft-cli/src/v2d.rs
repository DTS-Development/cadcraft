//! `convert IN OUT.v2d`: model space as line segments and filled triangles, grouped by layer and
//! colour, for a light view-only web viewer of drawings too large for the editor (a 79 MB DWG is
//! 703 MB as DXF text). The geometry is what the screen draws (hatches, linetypes, text,
//! dimensions, block contents), built once at a fixed detail.
//!
//! File: `V2D1`, u32 LE header length, the header (JSON, padded with spaces to a multiple of 4),
//! then f32 LE coordinates relative to the header's `origin`. `batches` are in data order; a
//! batch is `n` segments (4 numbers each) or, with `t: 1`, `n` triangles (6 numbers each), in
//! colour `c`, `a` percent transparent.
//! Inside a batch the elements of the largest objects come first: `q` is `[smallest object size,
//! count so far]` steps, so a viewer zoomed out draws only the first part of each batch. The size
//! is that of the whole polyline or fill an element belongs to, not the element's own: a circle
//! is many short segments, and it must stay whole for as long as the circle itself can be seen.
//! Batches are ordered by where their objects come in the drawing order, on average, so what the
//! drawing draws last is mostly drawn last here too.

use super::error::{CliError, Result};
use super::output::{Streams, report_new_folder, write_atomic};
use cadcraft_engine::Session;
use cadcraft_engine::doc::Space;
use cadcraft_engine::doc::color::{Color, aci_rgb};
use cadcraft_engine::doc::geom::Vec2;
use cadcraft_render::{DisplayList, Kind, NO_LAYER, Options, build_plot};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

/// Chord tolerance and shortest dash, as fractions of the drawing's diagonal.
const TOLERANCE: f64 = 2e-7;
const MIN_DASH: f64 = 2e-6;
const BINS: usize = 96;
const SAMPLE_EVERY: usize = 97;

pub(crate) fn is_v2d(out: &Path) -> bool {
    out.extension().is_some_and(|e| e.eq_ignore_ascii_case("v2d"))
}

/// Layer, colour and kind of a batch (segments sort before triangles of the same layer).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    layer: u32,
    rgb: [u8; 3],
    /// Transparency in percent (0 = opaque).
    fade: u8,
    tri: bool,
}

struct Batch {
    /// Sum and number of the display-list positions of the batch's elements, for its place in
    /// the drawing order.
    order: (f64, f64),
    counts: [usize; BINS],
    /// Where the next element of each length bin goes, in numbers from the start of the data.
    at: [usize; BINS],
}

#[derive(Default)]
struct Left {
    points: usize,
    lines: usize,
    images: usize,
    masks: usize,
}

/// The length bin of an element: two bins per doubling.
fn bin(len: f64) -> usize {
    if !(len > 0.0 && len.is_finite()) {
        return 0;
    }
    let b = (2.0 * len.log2()).floor() + 40.0;
    if b <= 0.0 {
        0
    } else if b >= 95.0 {
        95
    } else {
        b as usize
    }
}

/// The lower length bound of a bin.
fn bin_floor(b: usize) -> f64 {
    2f64.powf((b as f64 - 40.0) / 2.0)
}

fn size(pts: &[Vec2]) -> f64 {
    let d = |a: Option<&Vec2>, b: Option<&Vec2>| match (a, b) {
        (Some(a), Some(b)) => (b.x - a.x).hypot(b.y - a.y),
        _ => 0.0,
    };
    let ab = d(pts.first(), pts.get(1));
    if pts.len() < 3 { ab } else { ab.max(d(pts.get(1), pts.get(2))).max(d(pts.get(2), pts.first())) }
}

fn finite(pts: &[Vec2]) -> bool {
    pts.iter().all(|p| p.x.is_finite() && p.y.is_finite())
}

/// The diagonal of the box around `pts`.
fn extent(pts: &[Vec2]) -> f64 {
    let mut b = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    for p in pts.iter().filter(|p| p.x.is_finite() && p.y.is_finite()) {
        b = [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)];
    }
    let d = (b[2] - b[0]).hypot(b[3] - b[1]);
    if d.is_finite() { d } else { 0.0 }
}

/// An element with what it belongs to: the batch, the size of its whole object and that object's
/// place in the drawing order.
struct Elem<'a> {
    key: Key,
    pts: &'a [Vec2],
    object: f64,
    index: usize,
}

/// Every segment and triangle of the list.
fn elements(list: &DisplayList, mut f: impl FnMut(Elem)) -> Left {
    let mut left = Left::default();
    for (i, p) in list.prims.iter().enumerate() {
        let layer = list.prim_layers.get(i).copied().unwrap_or(NO_LAYER);
        let rgb = if p.aci7 { [255, 255, 255] } else { [p.color.0, p.color.1, p.color.2] };
        let object = extent(list.points(p));
        let fade = p.transparency;
        match p.kind {
            Kind::Polyline => {
                for w in list.points(p).windows(2) {
                    if finite(w) && size(w) > 0.0 {
                        f(Elem { key: Key { layer, rgb, fade, tri: false }, pts: w, object, index: i });
                    }
                }
            }
            Kind::Tris => {
                for t in list.points(p).chunks_exact(3) {
                    if finite(t) && size(t) > 0.0 {
                        f(Elem { key: Key { layer, rgb, fade, tri: true }, pts: t, object, index: i });
                    }
                }
            }
            Kind::Mask => left.masks = left.masks.saturating_add(1),
            Kind::Point => left.points = left.points.saturating_add(1),
            Kind::Infinite { .. } => left.lines = left.lines.saturating_add(1),
            Kind::Image { .. } => left.images = left.images.saturating_add(1),
        }
    }
    left
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len() as f64) * p) as usize;
    sorted.get(i.min(sorted.len().saturating_sub(1))).copied().unwrap_or(0.0)
}

/// The range to show first: the middle 99.6 % of the points on each axis, so a few far-away
/// objects don't shrink the drawing to a dot.
fn fit_of(mut xs: Vec<f64>, mut ys: Vec<f64>) -> [f64; 4] {
    xs.sort_by(f64::total_cmp);
    ys.sort_by(f64::total_cmp);
    [percentile(&xs, 0.002), percentile(&ys, 0.002), percentile(&xs, 0.998), percentile(&ys, 0.998)]
}

struct Counted {
    batches: BTreeMap<Key, Batch>,
    fit: [f64; 4],
    left: Left,
}

/// Count the elements of each batch and length bin, and sample the points of the layers that are
/// shown (not `was_off`) for the range to show first.
fn count(list: &DisplayList, was_off: &[bool]) -> Counted {
    let mut batches: BTreeMap<Key, Batch> = BTreeMap::new();
    let (mut xs, mut ys, mut seen) = (Vec::new(), Vec::new(), 0usize);
    let left = elements(list, |e| {
        let b = batches.entry(e.key).or_insert(Batch { order: (0.0, 0.0), counts: [0; BINS], at: [0; BINS] });
        b.order = (b.order.0 + e.index as f64, b.order.1 + 1.0);
        if let Some(c) = b.counts.get_mut(bin(e.object)) {
            *c = c.saturating_add(1);
        }
        let shown = !was_off.get(e.key.layer as usize).copied().unwrap_or(false);
        if shown
            && seen.is_multiple_of(SAMPLE_EVERY)
            && let Some(p) = e.pts.first()
        {
            xs.push(p.x);
            ys.push(p.y);
        }
        seen = seen.saturating_add(usize::from(shown));
    });
    Counted { batches, fit: fit_of(xs, ys), left }
}

/// Lay the batches out in drawing order (largest objects first inside each) and describe them;
/// returns the header entries and the number of coordinates.
fn layout(batches: &mut BTreeMap<Key, Batch>, layer_at: &BTreeMap<u32, usize>) -> (Vec<serde_json::Value>, usize) {
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut order: Vec<(f64, Key)> = batches.iter().map(|(k, b)| (b.order.0 / b.order.1.max(1.0), *k)).collect();
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    for (_, k) in order {
        let Some(b) = batches.get_mut(&k) else { continue };
        let stride = if k.tri { 6 } else { 4 };
        let (mut n, mut q) = (0usize, Vec::new());
        for i in (0..BINS).rev() {
            let c = b.counts.get(i).copied().unwrap_or(0);
            if let Some(a) = b.at.get_mut(i) {
                *a = cursor;
            }
            cursor = cursor.saturating_add(c.saturating_mul(stride));
            n = n.saturating_add(c);
            if c > 0 {
                q.push(json!([bin_floor(i), n]));
            }
        }
        out.push(json!({ "l": layer_at.get(&k.layer).copied().unwrap_or(0), "c": k.rgb, "a": k.fade, "n": n, "q": q, "t": u8::from(k.tri) }));
    }
    (out, cursor)
}

/// Write the coordinates at their places; returns the bounding box (relative to `origin`).
fn fill(list: &DisplayList, batches: &mut BTreeMap<Key, Batch>, origin: Vec2, data: &mut [f32]) -> [f64; 4] {
    let mut bx = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];
    elements(list, |e| {
        let pts = e.pts;
        let Some(at) = batches.get_mut(&e.key).and_then(|b| b.at.get_mut(bin(e.object))) else { return };
        let Some(dst) = data.get_mut(*at..at.saturating_add(pts.len().saturating_mul(2))) else { return };
        *at = at.saturating_add(dst.len());
        for (p, d) in pts.iter().zip(dst.chunks_exact_mut(2)) {
            let (x, y) = (p.x - origin.x, p.y - origin.y);
            bx = [bx[0].min(x), bx[1].min(y), bx[2].max(x), bx[3].max(y)];
            if let [dx, dy] = d {
                *dx = x as f32;
                *dy = y as f32;
            }
        }
    });
    bx
}

/// The layers of the header (those with geometry, in table order) and where each drawing layer
/// index is in it. Layers that were off or frozen are drawn too, marked `off`, so the viewer can
/// turn them on.
fn layers_of(s: &Session, batches: &BTreeMap<Key, Batch>, was_off: &[bool]) -> Result<(Vec<serde_json::Value>, BTreeMap<u32, usize>)> {
    let d = s.doc()?;
    let mut at = BTreeMap::new();
    let mut out = Vec::new();
    for k in batches.keys() {
        if at.contains_key(&k.layer) {
            continue;
        }
        at.insert(k.layer, out.len());
        let l = d.layers.get(k.layer as usize);
        let c = match l.map(|l| l.color) {
            Some(Color::Index(i)) if i != 7 => aci_rgb(i),
            Some(Color::True(c)) => c,
            _ => aci_rgb(7),
        };
        let rgb = if matches!(l.map(|l| l.color), Some(Color::Index(7)) | None) { [255, 255, 255] } else { [c.0, c.1, c.2] };
        let off = was_off.get(k.layer as usize).copied().unwrap_or(false);
        out.push(json!({ "n": l.map_or("?", |l| l.name.as_str()), "c": rgb, "off": u8::from(off) }));
    }
    Ok((out, at))
}

fn bytes_of(head: &serde_json::Value, data: &[f32]) -> Result<Vec<u8>> {
    let mut h = serde_json::to_vec(head)?;
    while !(h.len().saturating_add(8)).is_multiple_of(4) {
        h.push(b' ');
    }
    let len = u32::try_from(h.len()).map_err(|_| CliError::V2d("the drawing has too many layers and colours for a light view".into()))?;
    let mut out = Vec::with_capacity(h.len().saturating_add(8).saturating_add(data.len().saturating_mul(4)));
    out.extend_from_slice(b"V2D1");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&h);
    for v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    Ok(out)
}

/// Draw model space with every layer shown and write it as a light view.
pub(crate) fn export(s: &mut Session, out: &Path, io: &mut Streams) -> Result {
    let was_off: Vec<bool> = {
        let d = s.doc_mut()?;
        let was = d.layers.iter().map(|l| !l.on || l.frozen).collect();
        for l in &mut d.layers {
            l.on = true;
            l.frozen = false;
        }
        was
    };
    let d = s.doc()?;
    let ext = d.extents(&Space::Model);
    let diag = ext.width().hypot(ext.height());
    let diag = if diag.is_finite() && diag > 0.0 { diag } else { 1.0 };
    let list = build_plot(d, &Space::Model, &Options { tolerance: diag * TOLERANCE, min_dash: diag * MIN_DASH, transparency: true, ..Options::default() });
    let mut c = count(&list, &was_off);
    if c.batches.is_empty() {
        return Err(CliError::V2d("the drawing has nothing to draw in model space".into()));
    }
    let origin = Vec2::new((c.fit[0] + c.fit[2]) / 2.0, (c.fit[1] + c.fit[3]) / 2.0);
    let (layers, layer_at) = layers_of(s, &c.batches, &was_off)?;
    let (batches, total) = layout(&mut c.batches, &layer_at);
    let mut data = vec![0f32; total];
    let bx = fill(&list, &mut c.batches, origin, &mut data);
    let (segs, tris) = c.batches.iter().fold((0usize, 0usize), |(s, t), (k, b)| {
        let n: usize = b.counts.iter().sum();
        if k.tri { (s, t.saturating_add(n)) } else { (s.saturating_add(n), t) }
    });
    let fit = [c.fit[0] - origin.x, c.fit[1] - origin.y, c.fit[2] - origin.x, c.fit[3] - origin.y];
    let head = json!({
        "v": 2, "origin": [origin.x, origin.y], "box": bx, "fit": fit, "segs": segs, "tris": tris, "cut": list.truncated,
        "layers": layers, "batches": batches, "texts": [],
        "skipped": { "point": c.left.points, "xline": c.left.lines, "image": c.left.images, "wipeout": c.left.masks },
    });
    let bytes = bytes_of(&head, &data)?;
    let folder = write_atomic(out, &bytes)?;
    report_new_folder(folder, io);
    io.errln(format_args!("wrote {} ({} bytes): {segs} segments, {tris} triangles, {} layers", out.display(), bytes.len(), layers.len()));
    if list.truncated {
        io.errln(format_args!("the drawing is larger than a display list holds: part of it is not in the light view"));
    }
    let l = &c.left;
    if l.points + l.lines + l.images + l.masks > 0 {
        io.errln(format_args!("not in the light view: {} points, {} construction lines, {} images, {} wipeouts", l.points, l.lines, l.images, l.masks));
    }
    Ok(())
}
