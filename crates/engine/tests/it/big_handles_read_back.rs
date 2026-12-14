//! A handle an object's geometry shows (a hatch's sources, a viewport's clip, …) is one a command
//! takes back as the same object, however high: up to 2^53 - 1 it is a number, from 2^53 on text.

use cadcraft_engine::Session;
use cadcraft_engine::doc::{Drawing, Entity, EntityKind, Handle, Hatch, HatchLoop, Line};
use cadcraft_engine::geom::Vec3;
use serde_json::{Value, json};

fn session(target: u64) -> Session {
    let mut d = Drawing::new_metric();
    d.model.push(Entity::new(Handle(target), EntityKind::Line(Line { a: Vec3::ZERO, b: Vec3::new(1.0, 0.0, 0.0) })));
    let mut hatch: Hatch =
        serde_json::from_value(json!({ "pattern": "SOLID", "solid": true, "loops": [], "id": 0, "origin": { "x": 0.0, "y": 0.0 } })).unwrap();
    hatch.loops.push(HatchLoop { vertices: Vec::new(), outer: true, boundary_flags: None, sources: vec![Handle(target)] });
    d.model.push(Entity::new(Handle(0x30), EntityKind::Hatch(hatch)));
    let mut s = Session::new();
    s.open_drawing(d, "big", None);
    s
}

fn handle_of(v: &Value) -> Option<&str> {
    v.pointer("/objects/0/handle").and_then(Value::as_str)
}

#[test]
fn a_handle_in_geometry_names_the_same_object_to_a_command() {
    for target in [0x2A, (1u64 << 53) - 1, 1 << 53, (1 << 53) + 1, 0xABCD_EF01_2345_6789] {
        let mut s = session(target);
        let shown = s.execute("properties", &json!({ "handles": ["30"] })).unwrap();
        let src = shown.pointer("/objects/0/geometry/loops/0/sources/0").cloned().unwrap_or_else(|| panic!("{shown}"));
        // Below 2^53 the number it always was, from 2^53 on the hex text a command takes.
        if target < 1 << 53 {
            assert_eq!(src, json!(target));
        } else {
            assert_eq!(src, json!(Handle(target).hex()));
        }
        let back = s.execute("properties", &json!({ "handles": [src] })).unwrap();
        assert_eq!(handle_of(&back), Some(Handle(target).hex().as_str()), "{target:#x}: {src} → {back}");
        let listed = s.execute("entities", &json!({ "type": "Hatch" })).unwrap();
        let src = listed.pointer("/entities/0/geometry/loops/0/sources/0").cloned().unwrap();
        assert_eq!(src, shown.pointer("/objects/0/geometry/loops/0/sources/0").cloned().unwrap());
        let back = s.execute("properties", &json!({ "handle": src })).unwrap();
        assert_eq!(handle_of(&back), Some(Handle(target).hex().as_str()), "{target:#x}: {src} → {back}");
    }
}
