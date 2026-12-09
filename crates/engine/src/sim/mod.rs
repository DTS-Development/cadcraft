//! Simultaneous editing (`sync`), the model side: a drawing as a set of items, each a bag of
//! named properties, and the changes between two drawings as register writes `(item, property) ->
//! value`. The server puts every write in one order; the last write of a property wins, so two
//! people changing different properties of an object both keep their change, and the same
//! property settles on the later write. Deleting an item (`$` removed) wins over writes to it.
//!
//! Items: the entities (`e:<handle>`), the records of the named tables (`r:<table>:<name>`: layers,
//! styles, blocks, layouts…, named case-insensitively), the header (`h`, one property per variable
//! except the current settings of each user) and a few drawing values (`d`). An entity's
//! properties are its common fields (`c.layer`…) and the fields of its kind (`k.center`…, a list
//! such as a polyline's vertices is one value); `$` holds where it is (model space, a layout or a
//! block) and its type. Where an entity or a record sits among its siblings is `o`, a fractional
//! key ([`frac`]), so a move or an insertion is one write.
//!
//! What a write to a missing item, or two different properties written at once, could leave
//! different on two editors is put right by [`state::SimState`]: when its own bundle is ordered it
//! takes the server's state for what it sent (see there).

pub mod frac;
#[cfg(test)]
mod ids_tests;
mod model;
mod session;
#[cfg(test)]
mod session_tests;
mod state;
#[cfg(test)]
mod tests;

pub use model::{Idx, apply, diff, personal_var, restore, unchanged};
pub use session::{Carry, SimDoc};
pub use state::{Dropped, MAX_BUNDLE_OPS, Outgoing, SimState};

use cadcraft_doc::Drawing;
use craft_collab_ot::core::Transform;
use serde_json::{Map, Value};

/// Most writes one received bundle may hold.
pub const MAX_OPS: usize = 2_000;
/// The existence property.
pub const P_EXISTS: &str = "$";
/// The order key property.
pub const P_ORDER: &str = "o";

/// A named table of the drawing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Tab {
    Layer,
    Linetype,
    TextStyle,
    DimStyle,
    MLeaderStyle,
    TableStyle,
    MLineStyle,
    View,
    Vport,
    Ucs,
    LayerState,
    Group,
    PlotStyle,
    Scale,
    Block,
    Layout,
}

impl Tab {
    pub const ALL: [Tab; 16] = [
        Tab::Layer,
        Tab::Linetype,
        Tab::TextStyle,
        Tab::DimStyle,
        Tab::MLeaderStyle,
        Tab::TableStyle,
        Tab::MLineStyle,
        Tab::View,
        Tab::Vport,
        Tab::Ucs,
        Tab::LayerState,
        Tab::Group,
        Tab::PlotStyle,
        Tab::Scale,
        Tab::Block,
        Tab::Layout,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tab::Layer => "layer",
            Tab::Linetype => "ltype",
            Tab::TextStyle => "style",
            Tab::DimStyle => "dimstyle",
            Tab::MLeaderStyle => "mleaderstyle",
            Tab::TableStyle => "tablestyle",
            Tab::MLineStyle => "mlinestyle",
            Tab::View => "view",
            Tab::Vport => "vport",
            Tab::Ucs => "ucs",
            Tab::LayerState => "layerstate",
            Tab::Group => "group",
            Tab::PlotStyle => "plotstyle",
            Tab::Scale => "scale",
            Tab::Block => "block",
            Tab::Layout => "layout",
        }
    }

    fn parse(s: &str) -> Option<Tab> {
        Tab::ALL.into_iter().find(|t| t.name() == s)
    }
}

/// The longest record name read from a bundle: 255 characters (the most any command takes) of
/// up to 4 bytes each in UTF-8.
const MAX_NAME_BYTES: usize = 255 * 4;

/// What a write is to.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Item {
    /// The header variables.
    Head,
    /// Drawing values outside the header (parametric settings and constraints).
    Draw,
    /// An entity, by handle.
    Ent(u64),
    /// A record of a table, by its name in lower case.
    Rec(Tab, String),
}

impl Item {
    pub fn key(&self) -> String {
        match self {
            Item::Head => "h".into(),
            Item::Draw => "d".into(),
            Item::Ent(h) => format!("e:{h:x}"),
            Item::Rec(t, n) => format!("r:{}:{n}", t.name()),
        }
    }

    pub fn parse(s: &str) -> Option<Item> {
        match s {
            "h" => return Some(Item::Head),
            "d" => return Some(Item::Draw),
            _ => {}
        }
        if let Some(h) = s.strip_prefix("e:") {
            return u64::from_str_radix(h, 16).ok().filter(|h| *h != 0).map(Item::Ent);
        }
        let rest = s.strip_prefix("r:")?;
        let (t, n) = rest.split_once(':')?;
        // Names are kept in lower case; a name another program wrote in another case is the same.
        (!n.is_empty() && n.len() <= MAX_NAME_BYTES && n.to_ascii_lowercase() == n).then(|| Some(Item::Rec(Tab::parse(t)?, n.to_string()))).flatten()
    }

    /// A record whose name is longer than a bundle reads back (one read from a file can be): its
    /// writes are never sent, or every editor would have to start again.
    pub fn name_too_long(&self) -> bool {
        matches!(self, Item::Rec(_, n) if n.len() > MAX_NAME_BYTES)
    }

    pub fn rec(t: Tab, name: &str) -> Item {
        Item::Rec(t, name.to_ascii_lowercase())
    }
}

/// One write: set property `prop` of `item` to `val`, or remove it when `val` is none (for `$`:
/// delete the item).
#[derive(Clone, Debug, PartialEq)]
pub struct Reg {
    pub item: Item,
    pub prop: String,
    pub val: Option<Value>,
}

impl Reg {
    pub fn new(item: Item, prop: &str, val: Option<Value>) -> Reg {
        Reg { item, prop: prop.to_string(), val }
    }
}

/// The last write wins; writes to different properties pass each other unchanged.
impl Transform for Reg {
    fn independent(&self, other: &Self) -> bool {
        self.item != other.item || self.prop != other.prop
    }
    fn transform(&self, other: &Self, a_first: bool) -> Vec<Self> {
        if self.independent(other) || !a_first { vec![self.clone()] } else { vec![] }
    }
}

/// The `minFrom` of a lease request: the highest number below 2^32 the drawing already uses as a
/// handle (objects, the file's records and kept objects, the seed) or a constraint id, so the
/// server lends numbers above it and a leased one never names something already there.
pub fn min_from(doc: &Drawing) -> u64 {
    let f = &doc.foreign;
    let ents = doc.model.iter().chain(doc.layouts.iter().flat_map(|l| l.entities.iter())).chain(doc.blocks.values().flat_map(|b| b.entities.iter()));
    let handles = ents
        .map(|e| e.handle.0)
        .chain(f.handles.keys().chain(f.targets.keys()).chain(f.entities.keys()).map(|h| h.0))
        .chain(f.objects.iter().map(|o| o.handle.0))
        .chain(f.dictionary.iter().map(|(_, h)| h.0))
        .chain(std::iter::once(doc.handseed.saturating_sub(1)))
        .chain(doc.constraints.iter().map(|c| u64::from(c.id)));
    handles.filter(|n| *n < cadcraft_doc::LEASE_LIMIT).max().unwrap_or(0)
}

/// A bundle that cannot be read.
#[derive(Debug, thiserror::Error)]
#[error("collab ops: {0}")]
pub struct CodecError(pub String);

/// The wire form of a bundle: `[{"e": "e:1f", "p": "c.color", "v": ...}, ...]`.
pub fn encode_ops(ops: &[Reg]) -> Value {
    Value::Array(ops.iter().map(encode_op).collect())
}

fn encode_op(r: &Reg) -> Value {
    let mut m = Map::new();
    m.insert("e".into(), Value::String(r.item.key()));
    m.insert("p".into(), Value::String(r.prop.clone()));
    if let Some(v) = &r.val {
        m.insert("v".into(), v.clone());
    }
    Value::Object(m)
}

/// Reads a bundle, refusing more than [`MAX_OPS`] writes.
pub fn decode_ops(v: &Value) -> Result<Vec<Reg>, CodecError> {
    let bad = |m: &str| CodecError(m.to_string());
    let list = v.as_array().ok_or_else(|| bad("ops is not a list"))?;
    if list.len() > MAX_OPS {
        return Err(bad("too many ops"));
    }
    list.iter()
        .map(|o| {
            let item = o.get("e").and_then(Value::as_str).and_then(Item::parse).ok_or_else(|| bad("op item"))?;
            let prop = o.get("p").and_then(Value::as_str).filter(|p| !p.is_empty() && p.len() <= 128).ok_or_else(|| bad("op property"))?;
            Ok(Reg { item, prop: prop.to_string(), val: o.get("v").cloned() })
        })
        .collect()
}
