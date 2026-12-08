//! The others' selections (with `cursors`): what each person's objects are in the display list,
//! worked out once per list and list of people, not each frame. The outlines go through the GPU
//! as one mesh (each person's colour in its vertices) like the own selection; without a GPU and
//! for infinite lines they are drawn on the CPU from the kept primitives.

use cadcraft_doc::Handle;
use cadcraft_geom::Vec2;
use cadcraft_render::{DisplayList, Kind};
use egui::{Pos2, Rect, pos2};

use super::draw::draw_highlight;
use super::{Look, Xf};
use crate::remote_cursors::{Remote, color, tag};

const LOOK: Look = Look { width: 2.0, dashed: false };

/// One person's selection as the display list draws it.
struct Person {
    /// Where the person is in [`Remote::list`].
    at: usize,
    prims: Vec<usize>,
    /// The infinite lines among `prims` (clipped on the CPU each frame).
    infinite: Vec<usize>,
    /// The points furthest left and furthest up on screen: they stay so while only the zoom and
    /// the pan change, and the name tag goes at their corner.
    left: Vec2,
    top: Vec2,
}

#[derive(Default)]
pub(super) struct RemoteHighlight {
    /// The list, the people and the twist `people` was made for.
    key: Option<(u64, u64, u64)>,
    people: Vec<Person>,
    /// How many times `people` was made (for tests).
    builds: usize,
    gpu_key: Option<u64>,
    slot: crate::gpu::MeshSlot,
    origin: Vec2,
}

impl RemoteHighlight {
    /// Makes `people` again when the display list, the people or the twist changed.
    fn update(&mut self, xf: &Xf, list: &DisplayList, list_gen: u64, mut prims: impl FnMut(&[Handle]) -> Vec<usize>, remote: &Remote) {
        let key = (list_gen, remote.version(), xf.twist.to_bits());
        if self.key == Some(key) {
            return;
        }
        self.key = Some(key);
        self.builds += 1;
        // A handle not in the list (deleted, or on another layout) has no primitives.
        self.people = remote
            .list
            .iter()
            .enumerate()
            .filter_map(|(at, c)| {
                let ix = prims(&c.handles);
                let points = || {
                    ix.iter()
                        .filter_map(|&i| list.prims.get(i))
                        .flat_map(|prim| list.points(prim).iter().copied())
                        .map(|q| (q, xf.to_screen(q)))
                        .filter(|(_, s)| s.x.is_finite() && s.y.is_finite())
                };
                let left = points().min_by(|a, b| a.1.x.total_cmp(&b.1.x))?.0;
                let top = points().min_by(|a, b| a.1.y.total_cmp(&b.1.y))?.0;
                let infinite = ix.iter().copied().filter(|&i| list.prims.get(i).is_some_and(|p| matches!(p.kind, Kind::Infinite { .. }))).collect();
                Some(Person { at, prims: ix, infinite, left, top })
            })
            .collect();
    }
}

/// Each other person's selected objects that this layout shows: outlines in the person's colour
/// and a name tag above the top-left of their extent (tags on one spot stack).
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_remote(
    p: &egui::Painter,
    xf: &Xf,
    list: &DisplayList,
    list_gen: u64,
    prims: impl FnMut(&[Handle]) -> Vec<usize>,
    remote: &Remote,
    hl: &mut RemoteHighlight,
    gpu: bool,
    clip: Rect,
) {
    hl.update(xf, list, list_gen, prims, remote);
    if hl.people.is_empty() {
        return;
    }
    if gpu {
        paint_gpu(p, xf, list, remote, hl);
    }
    let mut spots: Vec<(Pos2, usize)> = vec![];
    for person in &hl.people {
        let Some(c) = remote.list.get(person.at) else { continue };
        let col = color(c, 255);
        draw_highlight(p, xf, list, if gpu { &person.infinite } else { &person.prims }, col, LOOK);
        let at = pos2(xf.to_screen(person.left).x.round(), xf.to_screen(person.top).y.round() - 2.0);
        let row = match spots.iter_mut().find(|(s, _)| *s == at) {
            Some((_, n)) => {
                *n += 1;
                *n - 1
            }
            None => {
                spots.push((at, 1));
                0
            }
        };
        tag(p, clip, at, c, row);
    }
}

/// Everyone's outlines as one GPU mesh, made again only when the people, the list or the vertex
/// origin changes.
fn paint_gpu(p: &egui::Painter, xf: &Xf, list: &DisplayList, remote: &Remote, hl: &mut RemoteHighlight) {
    let origin = crate::gpu::choose_origin(&list.bounds, xf.center, f64::from(xf.rect.height()) / xf.scale.max(1e-300));
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (hl.key, origin.x.to_bits(), origin.y.to_bits()).hash(&mut h);
        h.finish()
    };
    if hl.gpu_key != Some(key) {
        let mut mesh = crate::gpu::MeshData::default();
        for person in &hl.people {
            let Some(c) = remote.list.get(person.at) else { continue };
            // Highlight meshes have no draw-order breaks, so they join end to end.
            let m = crate::gpu::build_highlight_mesh(list, &person.prims, origin, color(c, 255).to_array(), LOOK.width, LOOK.dashed);
            mesh.lines.extend(m.lines);
            mesh.tris.extend(m.tris);
            mesh.quads.extend(m.quads);
        }
        if let Ok(mut slot) = hl.slot.lock() {
            *slot = Some(mesh);
        }
        hl.gpu_key = Some(key);
        hl.origin = origin;
    }
    let center = xf.rect.center();
    p.add(egui_wgpu::Callback::new_paint_callback(
        xf.rect,
        crate::gpu::CanvasCallback {
            key,
            slot: hl.slot.clone(),
            offset: [(hl.origin.x - xf.center.x) as f32, (hl.origin.y - xf.center.y) as f32],
            scale: xf.scale as f32,
            center: [center.x, center.y],
            layer: crate::gpu::LAYER_REMOTE,
            xform: xf.gpu_xform(hl.origin, cadcraft_geom::Mat3::IDENTITY),
            dash: 0.0,
            stencil: crate::gpu::Stencil::Off,
        },
    ));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use cadcraft_doc::{Drawing, Entity, EntityKind, Line};
    use cadcraft_geom::Vec3;
    use egui::vec2;
    use serde_json::json;

    fn list() -> (Drawing, DisplayList) {
        let mut d = Drawing::new_metric();
        for i in 0..3u64 {
            let x = i as f64 * 10.0;
            d.model.push(Entity::new(Handle(0x100 + i), EntityKind::Line(Line { a: Vec3::new(x, 0.0, 0.0), b: Vec3::new(x + 5.0, 8.0, 0.0) })));
        }
        let l = cadcraft_render::build(&d, &cadcraft_doc::Space::Model, &cadcraft_render::Options { tolerance: 0.01, ..Default::default() });
        (d, l)
    }

    fn places(handles: &[&str]) -> serde_json::Value {
        json!({ "cursors": [{ "conn": 1, "name": "A", "color": "#ff0000", "region": "doc", "pos": { "handles": handles, "count": handles.len() } }] })
    }

    /// The people's primitives and tag points are worked out once per display list and list of
    /// people: panning and zooming reuse them, and the tag sits where the points put it.
    #[test]
    fn the_others_selections_are_worked_out_once_per_list_and_people() {
        let (_, l) = list();
        let mut prim_index = super::super::list::PrimIndex::default();
        let mut r = Remote::default();
        r.opened(true);
        r.receive(&places(&["101", "102", "1FF"]));
        let mut hl = RemoteHighlight::default();
        let rect = Rect::from_min_size(Pos2::ZERO, vec2(600.0, 400.0));
        for scale in [1.0, 2.0, 5.0] {
            let xf = Xf { rect, center: Vec2::new(scale, 0.0), scale, twist: 0.0 };
            hl.update(&xf, &l, 1, |h| prim_index.prims(1, &l, h), &r);
        }
        assert_eq!(hl.builds, 1);
        assert_eq!(hl.people.len(), 1);
        let p = &hl.people[0];
        assert_eq!(p.prims, prim_index.prims(1, &l, &[Handle(0x101), Handle(0x102)]));
        // The left end of line 0x101 and the top of either line.
        assert_eq!((p.left.x, p.top.y), (10.0, 8.0));
        // A new list, new people or a new twist work them out again.
        let xf = Xf { rect, center: Vec2::ZERO, scale: 1.0, twist: 0.0 };
        hl.update(&xf, &l, 2, |h| prim_index.prims(2, &l, h), &r);
        r.receive(&places(&["100"]));
        hl.update(&xf, &l, 2, |h| prim_index.prims(2, &l, h), &r);
        hl.update(&Xf { twist: 0.5, ..xf }, &l, 2, |h| prim_index.prims(2, &l, h), &r);
        assert_eq!(hl.builds, 4);
        assert_eq!(hl.people[0].prims, prim_index.prims(2, &l, &[Handle(0x100)]));
    }
}
