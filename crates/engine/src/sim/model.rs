//! The drawing as items and properties: reading the properties of an item, the writes between two
//! drawings ([`diff`]), putting writes into a drawing ([`apply`]) and the order keys ([`Idx`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use cadcraft_doc::{
    AnnoScale, Block, DimStyle, Drawing, Entity, EntityKind, EntityStore, Group, HVal, Handle, Layer, LayerState, Layout, Linetype, MLeaderStyle,
    MLineStyle, NamedView, PlotStyleTable, TableStyle, TextStyle, Ucs, VportConfig,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use super::{Item, P_EXISTS, P_ORDER, Reg, Tab, frac};

type Props = Map<String, Value>;
type Changes = Vec<(String, Option<Value>)>;

/// Header variables that are each user's current settings (the layer, colour, text style, snap…
/// new objects get, the view), or that each copy works out for itself (the extents, the handle
/// seed): never shared, so one user's choice does not change another's.
pub fn personal_var(name: &str) -> bool {
    const EXACT: &[&str] = &[
        "CLAYER",
        "CECOLOR",
        "CELTYPE",
        "CELTSCALE",
        "CELWEIGHT",
        "CETRANSPARENCY",
        "CPLOTSTYLE",
        "CMLSTYLE",
        "CMLJUST",
        "CMLSCALE",
        "CMLEADERSTYLE",
        "CTABLESTYLE",
        "TEXTSTYLE",
        "TEXTSIZE",
        "CANNOSCALE",
        "CMATERIAL",
        "CSHADOW",
        "ELEVATION",
        "PELEVATION",
        "THICKNESS",
        "ORTHOMODE",
        "OSMODE",
        "SNAPMODE",
        "SNAPANG",
        "SNAPBASE",
        "SNAPUNIT",
        "SNAPSTYLE",
        "SNAPISOPAIR",
        "GRIDMODE",
        "GRIDUNIT",
        "VIEWCTR",
        "VIEWSIZE",
        "VIEWDIR",
        "VIEWTWIST",
        "TILEMODE",
        "CVPORT",
        "PLINEWID",
        "FILLETRAD",
        "CHAMFERA",
        "CHAMFERB",
        "CHAMFERC",
        "CHAMFERD",
        "CHAMMODE",
        "LASTSAVEDBY",
        "HANDSEED",
        // Worked out from the objects when a file is written: a copy read back has its own.
        "EXTMIN",
        "EXTMAX",
        "ACADVER",
        "DWGCODEPAGE",
    ];
    const PREFIX: &[&str] = &["DIM", "UCS", "PUCS", "TD"];
    let n = name.trim_start_matches('$');
    EXACT.iter().any(|v| v.eq_ignore_ascii_case(n)) || PREFIX.iter().any(|p| n.len() >= p.len() && n[..p.len()].eq_ignore_ascii_case(p))
}

// ---------------------------------------------------------------------------------------------
// Records

/// A record of a named table.
trait Rec: Serialize + DeserializeOwned + Clone + PartialEq {
    fn rname(&self) -> &str;
    /// Fields no write carries (not serialized, or this editor's state) taken from the record a
    /// write replaces.
    fn keep_from(&mut self, _old: &Self) {}
}

macro_rules! named {
    ($($t:ty),*) => {
        $(impl Rec for $t {
            fn rname(&self) -> &str {
                &self.name
            }
        })*
    };
}
named!(
    Layer,
    Linetype,
    TextStyle,
    DimStyle,
    MLeaderStyle,
    TableStyle,
    MLineStyle,
    NamedView,
    VportConfig,
    Ucs,
    LayerState,
    Group,
    PlotStyleTable,
    AnnoScale
);

impl Rec for Layout {
    fn rname(&self) -> &str {
        &self.name
    }
    fn keep_from(&mut self, old: &Self) {
        self.entities = old.entities.clone();
        self.ucs_previous.clone_from(&old.ucs_previous);
        self.page.file_paper = old.page.file_paper;
        self.page.file_plot_flags = old.page.file_plot_flags;
        self.page.file_standard_scale = old.page.file_standard_scale;
    }
}

impl Rec for Block {
    fn rname(&self) -> &str {
        &self.name
    }
    fn keep_from(&mut self, old: &Self) {
        self.entities = old.entities.clone();
        self.xref_status = old.xref_status;
    }
}

/// Runs `$body` with each `$v` bound to the list of table `$t` of its `$doc` (borrowed as the
/// tokens in brackets say); `$none` for blocks, which are not a list.
macro_rules! with_list {
    ($t:expr, $( $v:ident = [$($r:tt)*] $doc:ident ),+ => $body:expr, $none:expr) => {
        match $t {
            Tab::Layer => {
                $( let $v = $($r)* $doc.layers; )+
                $body
            }
            Tab::Linetype => {
                $( let $v = $($r)* $doc.linetypes; )+
                $body
            }
            Tab::TextStyle => {
                $( let $v = $($r)* $doc.text_styles; )+
                $body
            }
            Tab::DimStyle => {
                $( let $v = $($r)* $doc.dim_styles; )+
                $body
            }
            Tab::MLeaderStyle => {
                $( let $v = $($r)* $doc.mleader_styles; )+
                $body
            }
            Tab::TableStyle => {
                $( let $v = $($r)* $doc.table_styles; )+
                $body
            }
            Tab::MLineStyle => {
                $( let $v = $($r)* $doc.mline_styles; )+
                $body
            }
            Tab::View => {
                $( let $v = $($r)* $doc.views; )+
                $body
            }
            Tab::Vport => {
                $( let $v = $($r)* $doc.vports; )+
                $body
            }
            Tab::Ucs => {
                $( let $v = $($r)* $doc.ucss; )+
                $body
            }
            Tab::LayerState => {
                $( let $v = $($r)* $doc.layer_states; )+
                $body
            }
            Tab::Group => {
                $( let $v = $($r)* $doc.groups; )+
                $body
            }
            Tab::PlotStyle => {
                $( let $v = $($r)* $doc.plot_style_tables; )+
                $body
            }
            Tab::Scale => {
                $( let $v = $($r)* $doc.scales; )+
                $body
            }
            Tab::Layout => {
                $( let $v = $($r)* $doc.layouts; )+
                $body
            }
            Tab::Block => $none,
        }
    };
}

/// Whether a record is shared: the shown model space viewports (`*Active`) are each user's view.
fn shared(t: Tab, name: &str) -> bool {
    !(t == Tab::Vport && name.eq_ignore_ascii_case(VportConfig::ACTIVE)) && !name.is_empty()
}

fn to_props<T: Serialize>(t: &T) -> Props {
    match serde_json::to_value(t) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn rec_props<T: Rec>(t: Tab, r: &T) -> Props {
    let mut m = to_props(r);
    if t == Tab::Block {
        m.remove("xrefStatus");
    }
    m
}

/// The shared records of a list in order, each name once (a file's later duplicates stay local).
fn list_items<T: Rec>(t: Tab, list: &[T]) -> Vec<(Item, usize)> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(list.len());
    for (i, r) in list.iter().enumerate() {
        if shared(t, r.rname()) {
            let it = Item::rec(t, r.rname());
            if seen.insert(it.clone()) {
                out.push((it, i));
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Entities

/// Where an entity sits: model space, a layout's paper space or a block (names in lower case).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Cont {
    Model,
    Paper(String),
    Block(String),
}

impl Cont {
    fn key(&self) -> String {
        match self {
            Cont::Model => "m".into(),
            Cont::Paper(n) => format!("p:{n}"),
            Cont::Block(n) => format!("b:{n}"),
        }
    }
    fn parse(s: &str) -> Option<Cont> {
        if s == "m" {
            return Some(Cont::Model);
        }
        if let Some(n) = s.strip_prefix("p:") {
            return Some(Cont::Paper(n.to_string()));
        }
        s.strip_prefix("b:").map(|n| Cont::Block(n.to_string()))
    }
}

/// Every entity list of the drawing, in a fixed order.
fn stores(doc: &Drawing) -> Vec<(Cont, &EntityStore)> {
    let mut out = vec![(Cont::Model, &doc.model)];
    let mut seen = HashSet::new();
    for l in &doc.layouts {
        let n = l.name.to_ascii_lowercase();
        if seen.insert(n.clone()) {
            out.push((Cont::Paper(n), &l.entities));
        }
    }
    let mut seen = HashSet::new();
    for b in doc.blocks.values() {
        let n = b.name.to_ascii_lowercase();
        if seen.insert(n.clone()) {
            out.push((Cont::Block(n), &b.entities));
        }
    }
    out
}

fn block_key(doc: &Drawing, name: &str) -> Option<String> {
    if doc.blocks.get(name).is_some_and(|b| b.name.eq_ignore_ascii_case(name)) {
        return Some(name.to_string());
    }
    doc.blocks.iter().find(|(_, b)| b.name.eq_ignore_ascii_case(name)).map(|(k, _)| k.clone())
}

fn store_mut<'a>(doc: &'a mut Drawing, c: &Cont) -> Option<&'a mut EntityStore> {
    match c {
        Cont::Model => Some(&mut doc.model),
        Cont::Paper(n) => doc.layouts.iter_mut().find(|l| l.name.eq_ignore_ascii_case(n)).map(|l| &mut l.entities),
        Cont::Block(n) => {
            let k = block_key(doc, n)?;
            doc.blocks.get_mut(&k).map(|b| &mut Arc::make_mut(b).entities)
        }
    }
}

fn store_of<'a>(doc: &'a Drawing, c: &Cont) -> Option<&'a EntityStore> {
    match c {
        Cont::Model => Some(&doc.model),
        Cont::Paper(n) => doc.layouts.iter().find(|l| l.name.eq_ignore_ascii_case(n)).map(|l| &l.entities),
        Cont::Block(n) => doc.block(n).filter(|b| b.name.eq_ignore_ascii_case(n)).map(|b| &b.entities),
    }
}

fn locate(doc: &Drawing, h: Handle) -> Option<Cont> {
    if doc.model.contains(h) {
        return Some(Cont::Model);
    }
    if let Some(l) = doc.layouts.iter().find(|l| l.entities.contains(h)) {
        return Some(Cont::Paper(l.name.to_ascii_lowercase()));
    }
    doc.blocks.values().find(|b| b.entities.contains(h)).map(|b| Cont::Block(b.name.to_ascii_lowercase()))
}

fn kind_type(k: &EntityKind) -> String {
    match serde_json::to_value(k) {
        Ok(Value::Object(m)) => m.get("type").and_then(Value::as_str).unwrap_or_default().to_string(),
        _ => String::new(),
    }
}

/// An entity's properties: `c.<field>` for the common ones, `k.<field>` for its kind's.
fn ent_props(e: &Entity) -> (String, Props) {
    let mut m = Map::new();
    for (k, v) in to_props(&e.common) {
        m.insert(format!("c.{k}"), v);
    }
    let mut t = String::new();
    for (k, v) in to_props(&e.kind) {
        if k == "type" {
            t = v.as_str().unwrap_or_default().to_string();
        } else {
            m.insert(format!("k.{k}"), v);
        }
    }
    if let EntityKind::Dimension(dm) = &e.kind {
        fix_dim_props(dm, &mut m);
    }
    (t, m)
}

/// What a dimension's drawing is worked out from is shared; what is worked out (the block a file
/// gave it, the measurement, the text place unless the user put it there, the points its kind
/// doesn't use) is shared as a fixed value: a file written and read back, or one editor's copy
/// redrawn, has its own, and each editor draws the dimension from the shared points once they
/// change (see [`build_entity`]).
fn fix_dim_props(dm: &cadcraft_doc::Dimension, m: &mut Props) {
    use cadcraft_doc::DimKind;
    let zero = || serde_json::to_value(cadcraft_geom::Vec3::ZERO).unwrap_or(Value::Null);
    m.insert("k.block".into(), Value::Null);
    m.insert("k.measurement".into(), Value::from(0.0));
    m.insert("k.insertionPoint".into(), zero());
    if !dm.user_text_pos {
        m.insert("k.textMid".into(), zero());
    }
    // The points the DXF writer writes for each kind (and the renderer reads).
    let unused: &[&str] = match dm.kind {
        DimKind::Angular => &[],
        DimKind::Angular3P | DimKind::ArcLength => &["p16"],
        DimKind::Linear { .. } | DimKind::Aligned | DimKind::Ordinate { .. } => &["p15", "p16"],
        DimKind::Radius | DimKind::Diameter => &["p13", "p14", "p16"],
    };
    for p in unused {
        m.insert(format!("k.{p}"), zero());
    }
}

/// Whether `r` only moves a view: pan, zoom or turn inside a viewport, or the model view's turn
/// kept in the `*Active` viewport record.
pub(crate) fn view_write(doc: &Drawing, r: &Reg) -> bool {
    match &r.item {
        Item::Ent(h) => {
            matches!(r.prop.as_str(), "k.viewCenter" | "k.viewHeight" | "k.twist")
                && doc.entity(Handle(*h)).is_some_and(|e| matches!(e.kind, EntityKind::Viewport(_)))
        }
        Item::Rec(Tab::Vport, n) => n.eq_ignore_ascii_case(VportConfig::ACTIVE),
        _ => false,
    }
}

fn exists_val(c: &Cont, t: &str) -> Value {
    serde_json::json!({ "c": c.key(), "t": t })
}

/// An entity built from `$` and every property (a new one) or `e` with `changes` written
/// (`t`: its new type). None when the result is not an entity.
fn build_entity(h: Handle, base: Option<&Entity>, t: Option<&str>, changes: &[(&str, Option<&Value>)]) -> Option<Entity> {
    let (mut common, mut kind) = match base {
        Some(e) => (to_props(&e.common), to_props(&e.kind)),
        None => (Map::new(), Map::new()),
    };
    if let Some(t) = t {
        kind.insert("type".into(), Value::String(t.to_string()));
    }
    let (mut c_changed, mut k_changed) = (base.is_none(), base.is_none() || t.is_some());
    for (p, v) in changes {
        let (m, f) = if let Some(f) = p.strip_prefix("c.") {
            c_changed = true;
            (&mut common, f)
        } else if let Some(f) = p.strip_prefix("k.") {
            if f == "type" {
                continue;
            }
            k_changed = true;
            (&mut kind, f)
        } else {
            continue;
        };
        match v {
            Some(v) => m.insert(f.to_string(), (*v).clone()),
            None => m.remove(f),
        };
    }
    let common = match (c_changed, base) {
        (false, Some(e)) => e.common.clone(),
        _ => serde_json::from_value(Value::Object(common)).ok()?,
    };
    let mut kind = match (k_changed, base) {
        (false, Some(e)) => e.kind.clone(),
        _ => serde_json::from_value(Value::Object(kind)).ok()?,
    };
    // A dimension whose drawing changed is drawn from its points, as an edit here does: the
    // block it came with (kept: its properties don't share one) shows it as it was.
    if let (true, Some(_), EntityKind::Dimension(dm)) = (k_changed, base, &mut kind) {
        dm.block = None;
    }
    Some(Entity { handle: h, common, kind })
}

// ---------------------------------------------------------------------------------------------
// Order keys

/// The order keys of the entities and records of a drawing. Copied for every bundle taken,
/// sent and ordered, so a copy must not cost the drawing's size: the keys are a shared table and
/// the changes made since it was shared, which go into the table (copying it once) only when they
/// grow past [`FOLD_AT`].
#[derive(Clone, Debug, Default)]
pub struct Idx {
    base: Arc<HashMap<Item, String>>,
    /// Changed (`Some`) and removed (`None`) keys over `base`.
    over: HashMap<Item, Option<String>>,
    len: usize,
    /// A copy for one diff, thrown away after it: its changes never go into the table (that
    /// would copy the whole table, shared with the copy it came from, to throw it away).
    scratch: bool,
}

/// How many changes an [`Idx`] keeps over its shared table: a copy costs up to this many keys,
/// and the table is copied once per this many changes (an edit writes a few).
const FOLD_AT: usize = 4_096;

#[cfg(test)]
thread_local! {
    static WHOLE_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times this thread copied a whole table of order keys.
#[cfg(test)]
pub(crate) fn whole_copies() -> usize {
    WHOLE_COPIES.with(std::cell::Cell::get)
}

/// Calls `f` with every ordered list of the drawing (its meta name and what is in it, in order):
/// the entity lists, then the tables (blocks are sorted by name, not ordered).
fn each_list(doc: &Drawing, f: &mut dyn FnMut(String, Vec<Item>)) {
    for (c, s) in stores(doc) {
        f(c.key(), s.iter().map(|e| Item::Ent(e.handle.0)).collect());
    }
    for t in Tab::ALL {
        let items: Option<Vec<Item>> = with_list!(t, v = [&] doc => Some(list_items(t, v).into_iter().map(|(i, _)| i).collect()), None);
        if let Some(items) = items {
            f(format!("t:{}", t.name()), items);
        }
    }
}

impl Idx {
    fn from_map(m: HashMap<Item, String>) -> Idx {
        Idx { len: m.len(), base: Arc::new(m), over: HashMap::new(), scratch: false }
    }

    /// A copy to work a diff out on and throw away (see [`Idx::scratch`]).
    pub fn scratch(&self) -> Idx {
        Idx { scratch: true, ..self.clone() }
    }

    pub fn get(&self, i: &Item) -> Option<&str> {
        match self.over.get(i) {
            Some(k) => k.as_deref(),
            None => self.base.get(i).map(String::as_str),
        }
    }
    pub fn set(&mut self, i: Item, k: String) {
        if self.get(&i).is_none() {
            self.len += 1;
        }
        self.over.insert(i, Some(k));
        self.fold();
    }
    pub fn remove(&mut self, i: &Item) {
        if self.get(i).is_none() {
            return;
        }
        self.len -= 1;
        if self.base.contains_key(i) {
            self.over.insert(i.clone(), None);
            self.fold();
        } else {
            self.over.remove(i);
        }
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Puts the changes into the table once there are many (copying it when it is shared).
    fn fold(&mut self) {
        if self.scratch || self.over.len() <= FOLD_AT {
            return;
        }
        #[cfg(test)]
        if Arc::strong_count(&self.base) > 1 {
            WHOLE_COPIES.with(|c| c.set(c.get() + 1));
        }
        let base = Arc::make_mut(&mut self.base);
        for (i, k) in self.over.drain() {
            match k {
                Some(k) => base.insert(i, k),
                None => base.remove(&i),
            };
        }
    }

    /// Keys for a drawing loaded without them, from its order: the same on every editor that
    /// loads the same file.
    pub fn init(doc: &Drawing) -> Idx {
        let mut m = HashMap::new();
        each_list(doc, &mut |_, items| {
            for (i, it) in items.into_iter().enumerate() {
                m.insert(it, frac::initial(i));
            }
        });
        Idx::from_map(m)
    }

    /// The keys as a snapshot's meta carries them: for each list, in its order, runs of counted
    /// keys (`[first counter, count]`) and other keys as they are, so a drawing of many objects
    /// put one after another takes a few numbers.
    pub fn to_json(&self, doc: &Drawing) -> Value {
        let mut lists = Map::new();
        each_list(doc, &mut |name, items| {
            if items.is_empty() {
                return;
            }
            let mut out: Vec<Value> = vec![];
            let mut run: Option<(u64, u64)> = None;
            for it in &items {
                let k = self.get(it).unwrap_or_default();
                match (frac::counter(k), run.as_mut()) {
                    (Some(n), Some((s, c))) if *s + *c == n => *c += 1,
                    (Some(n), _) => {
                        if let Some((s, c)) = run.take() {
                            out.push(serde_json::json!([s, c]));
                        }
                        run = Some((n, 1));
                    }
                    (None, _) => {
                        if let Some((s, c)) = run.take() {
                            out.push(serde_json::json!([s, c]));
                        }
                        out.push(Value::String(k.to_string()));
                    }
                }
            }
            if let Some((s, c)) = run {
                out.push(serde_json::json!([s, c]));
            }
            lists.insert(name, Value::Array(out));
        });
        serde_json::json!({ "v": 1, "o": lists })
    }

    /// The keys of a snapshot's meta for `doc`, or none when they do not fit it (every list must
    /// get a valid key for each thing in it, in order): the caller then makes new ones with
    /// [`Idx::init`].
    pub fn from_json(v: &Value, doc: &Drawing) -> Option<Idx> {
        if v.get("v").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        let lists = v.get("o")?.as_object()?;
        let mut m = HashMap::new();
        let mut ok = true;
        each_list(doc, &mut |name, items| {
            if !ok || items.is_empty() {
                return;
            }
            let Some(keys) = lists.get(&name).and_then(|l| expand(l, items.len())) else {
                ok = false;
                return;
            };
            let mut last: Option<(&str, &Item)> = None;
            for (it, k) in items.iter().zip(&keys) {
                if !frac::is_key(k) || last.is_some_and(|l| l >= (k.as_str(), it)) {
                    ok = false;
                    return;
                }
                last = Some((k, it));
            }
            for (it, k) in items.into_iter().zip(keys) {
                m.insert(it, k);
            }
        });
        ok.then(|| Idx::from_map(m))
    }

    /// Makes the keys of `children` (a list, in its order) fit that order, changing as few as
    /// possible: the longest run of keys already in order stays, the rest get keys between their
    /// neighbours. Those in `free` (new or moved here) always get new ones. Equal keys are told
    /// apart by the item (entities by handle), as everywhere.
    pub fn assign(&mut self, children: &[Item], free: &HashSet<Item>) {
        let n = children.len();
        // The common case, nothing moved: every kept key is above the one before.
        let mut sorted = true;
        let mut last: Option<(&str, &Item)> = None;
        for it in children {
            if free.contains(it) {
                continue;
            }
            match self.get(it) {
                Some(k) if last.is_none_or(|l| l < (k, it)) => last = Some((k, it)),
                _ => {
                    sorted = false;
                    break;
                }
            }
        }
        let mut keep = vec![false; n];
        if sorted {
            for (i, it) in children.iter().enumerate() {
                keep[i] = !free.contains(it);
            }
        } else {
            let cand: Vec<usize> = (0..n).filter(|i| !free.contains(&children[*i]) && self.get(&children[*i]).is_some()).collect();
            let key = |ci: usize| (self.get(&children[cand[ci]]).unwrap_or(""), &children[cand[ci]]);
            // Longest strictly increasing run of (key, item).
            let mut tails: Vec<usize> = vec![];
            let mut prev = vec![usize::MAX; cand.len()];
            for (ci, p) in prev.iter_mut().enumerate() {
                let pos = tails.partition_point(|t| key(*t) < key(ci));
                if pos > 0 {
                    *p = tails[pos - 1];
                }
                if pos == tails.len() {
                    tails.push(ci);
                } else {
                    tails[pos] = ci;
                }
            }
            let mut c = tails.last().copied();
            while let Some(ci) = c {
                keep[cand[ci]] = true;
                c = (prev[ci] != usize::MAX).then_some(prev[ci]);
            }
        }
        let mut i = 0;
        let mut low: Option<String> = None;
        let mut fresh: Vec<(usize, String)> = vec![];
        while i < n {
            if keep[i] {
                low = self.get(&children[i]).map(str::to_string);
                i += 1;
                continue;
            }
            let mut j = i;
            loop {
                while j < n && !keep[j] {
                    j += 1;
                }
                // The next kept key must leave room above the last one (equal keys do not).
                match (j < n, low.as_deref(), self.get(children.get(j).unwrap_or(&Item::Head))) {
                    (true, Some(l), Some(h)) if h <= l => {
                        keep[j] = false;
                    }
                    _ => break,
                }
            }
            let high = if j < n { self.get(&children[j]).map(str::to_string) } else { None };
            for (off, k) in frac::spread(low.as_deref(), high.as_deref(), j - i).into_iter().enumerate() {
                fresh.push((i + off, k));
            }
            low = fresh.last().map(|(_, k)| k.clone());
            i = j;
        }
        for (i, k) in fresh {
            self.set(children[i].clone(), k);
        }
    }
}

/// The keys a meta list stands for, when it has `n` of them.
fn expand(list: &Value, n: usize) -> Option<Vec<String>> {
    let mut out = Vec::with_capacity(n);
    for e in list.as_array()? {
        match e {
            Value::String(k) => out.push(k.clone()),
            Value::Array(r) => {
                let (s, c) = (r.first()?.as_u64()?, r.get(1)?.as_u64()?);
                if out.len() as u64 + c > n as u64 {
                    return None;
                }
                out.extend((s..s + c).map(frac::from_counter));
            }
            _ => return None,
        }
        if out.len() > n {
            return None;
        }
    }
    (out.len() == n).then_some(out)
}

// ---------------------------------------------------------------------------------------------
// Diff

fn push_diff(out: &mut Vec<Reg>, it: &Item, old: &Props, new: &Props) {
    for (k, v) in new {
        if old.get(k) != Some(v) {
            out.push(Reg::new(it.clone(), k, Some(v.clone())));
        }
    }
    for k in old.keys() {
        if !new.contains_key(k) {
            out.push(Reg::new(it.clone(), k, None));
        }
    }
}

fn push_new(out: &mut Vec<Reg>, it: &Item, exists: Value, props: Props) {
    out.push(Reg::new(it.clone(), P_EXISTS, Some(exists)));
    for (k, v) in props {
        out.push(Reg { item: it.clone(), prop: k, val: Some(v) });
    }
}

fn push_order(out: &mut Vec<Reg>, it: &Item, idx: &Idx, old_idx: &Idx) {
    if let Some(k) = idx.get(it)
        && old_idx.get(it) != Some(k)
    {
        out.push(Reg::new(it.clone(), P_ORDER, Some(Value::String(k.to_string()))));
    }
}

/// Whether two layouts are alike but for their entities, without copying them. Every field is
/// named, so a new one has to be added here.
fn same_layout_fields(a: &Layout, b: &Layout) -> bool {
    let Layout { name, tab_order, page, entities: _, view, ucs, ucs_previous, limits } = a;
    *name == b.name
        && *tab_order == b.tab_order
        && *page == b.page
        && *view == b.view
        && *ucs == b.ucs
        && *ucs_previous == b.ucs_previous
        && *limits == b.limits
}

/// Whether two drawings are the same as far as sharing goes, cheaply: lists and blocks are
/// compared by pointer where they can be.
pub fn unchanged(old: &Drawing, new: &Drawing) -> bool {
    old.model.same_as(&new.model)
        && old.blocks.len() == new.blocks.len()
        && old.blocks.iter().zip(&new.blocks).all(|((ka, a), (kb, b))| ka == kb && Arc::ptr_eq(a, b))
        && old.layouts.len() == new.layouts.len()
        && old.layouts.iter().zip(&new.layouts).all(|(a, b)| a.entities.same_as(&b.entities) && same_layout_fields(a, b))
        && shared_header(old) == shared_header(new)
        && old.parametric == new.parametric
        && old.constraints == new.constraints
        && Tab::ALL
            .into_iter()
            .filter(|t| !matches!(t, Tab::Block | Tab::Layout))
            .all(|t| with_list!(t, a = [&] old, b = [&] new => same_list(t, a, b), true))
}

fn shared_header(d: &Drawing) -> BTreeMap<&String, &HVal> {
    d.header.vars.iter().filter(|(k, _)| !personal_var(k)).collect()
}

/// The writes that make `old` (keys `old_idx`) into `new`. `idx` holds the keys of `new`'s things
/// as far as known (they are kept where they still fit) and gets the rest.
pub fn diff(old: &Drawing, old_idx: &Idx, new: &Drawing, idx: &mut Idx) -> Vec<Reg> {
    let mut out = vec![];
    let mut late = vec![];
    // The header and the drawing's values.
    let (oh, nh) = (shared_header(old), shared_header(new));
    if oh != nh {
        for (k, v) in &nh {
            if oh.get(k) != Some(v) {
                out.push(Reg::new(Item::Head, k, serde_json::to_value(v).ok()));
            }
        }
        for k in oh.keys() {
            if !nh.contains_key(k) {
                out.push(Reg::new(Item::Head, k, None));
            }
        }
    }
    if old.parametric != new.parametric {
        out.push(Reg::new(Item::Draw, "parametric", serde_json::to_value(&new.parametric).ok()));
    }
    if old.constraints != new.constraints {
        out.push(Reg::new(Item::Draw, "constraints", serde_json::to_value(&new.constraints).ok()));
    }
    // Records (made and changed before the entities that use them; deleted after).
    for t in Tab::ALL {
        if t == Tab::Block {
            diff_blocks(old, new, &mut out, &mut late);
            continue;
        }
        with_list!(t, a = [&] old, b = [&] new => diff_list(t, a, b, old_idx, idx, &mut out, &mut late), ());
    }
    diff_entities(old, old_idx, new, idx, &mut out);
    out.append(&mut late);
    out
}

fn same_list<T: Rec>(t: Tab, old: &[T], new: &[T]) -> bool {
    let (oi, ni) = (list_items(t, old), list_items(t, new));
    oi.len() == ni.len() && oi.iter().zip(&ni).all(|((a, pa), (b, pb))| a == b && old[*pa] == new[*pb])
}

fn diff_list<T: Rec>(t: Tab, old: &[T], new: &[T], old_idx: &Idx, idx: &mut Idx, out: &mut Vec<Reg>, late: &mut Vec<Reg>) {
    let (oi, ni) = (list_items(t, old), list_items(t, new));
    if same_list(t, old, new) && ni.iter().all(|(i, _)| idx.get(i).is_some()) {
        return;
    }
    let old_by: HashMap<&Item, usize> = oi.iter().map(|(i, p)| (i, *p)).collect();
    let items: Vec<Item> = ni.iter().map(|(i, _)| i.clone()).collect();
    let free: HashSet<Item> = items.iter().filter(|i| !old_by.contains_key(i)).cloned().collect();
    idx.assign(&items, &free);
    for (it, p) in &ni {
        let r = &new[*p];
        match old_by.get(it) {
            None => {
                push_new(out, it, Value::Bool(true), rec_props(t, r));
            }
            Some(op) => {
                if old[*op] != *r {
                    push_diff(out, it, &rec_props(t, &old[*op]), &rec_props(t, r));
                }
            }
        }
        push_order(out, it, idx, old_idx);
    }
    let new_set: HashSet<&Item> = ni.iter().map(|(i, _)| i).collect();
    for (it, _) in &oi {
        if !new_set.contains(it) {
            late.push(Reg::new(it.clone(), P_EXISTS, None));
            idx.remove(it);
        }
    }
}

fn diff_blocks(old: &Drawing, new: &Drawing, out: &mut Vec<Reg>, late: &mut Vec<Reg>) {
    let by = |d: &Drawing| -> HashMap<Item, Arc<Block>> {
        let mut m = HashMap::new();
        for b in d.blocks.values() {
            m.entry(Item::rec(Tab::Block, &b.name)).or_insert_with(|| b.clone());
        }
        m
    };
    if old.blocks.len() == new.blocks.len() && old.blocks.iter().zip(&new.blocks).all(|((ka, a), (kb, b))| ka == kb && Arc::ptr_eq(a, b)) {
        return;
    }
    let (ob, nb) = (by(old), by(new));
    let mut names: Vec<&Item> = nb.keys().collect();
    names.sort();
    for it in names {
        let b = &nb[it];
        match ob.get(it) {
            None => push_new(out, it, Value::Bool(true), rec_props(Tab::Block, &**b)),
            Some(o) if !Arc::ptr_eq(o, b) => {
                let (po, pn) = (rec_props(Tab::Block, &**o), rec_props(Tab::Block, &**b));
                if po != pn {
                    push_diff(out, it, &po, &pn);
                }
            }
            Some(_) => {}
        }
    }
    let mut gone: Vec<&Item> = ob.keys().filter(|i| !nb.contains_key(*i)).collect();
    gone.sort();
    for it in gone {
        late.push(Reg::new(it.clone(), P_EXISTS, None));
    }
}

fn diff_entities(old: &Drawing, old_idx: &Idx, new: &Drawing, idx: &mut Idx, out: &mut Vec<Reg>) {
    let (os, ns) = (stores(old), stores(new));
    let old_by: HashMap<&Cont, &EntityStore> = os.iter().map(|(c, s)| (c, *s)).collect();
    let new_by: HashMap<&Cont, &EntityStore> = ns.iter().map(|(c, s)| (c, *s)).collect();
    let changed = |c: &Cont, s: &EntityStore, other: &HashMap<&Cont, &EntityStore>| other.get(c).is_none_or(|o| !o.same_as(s));
    // A chunk both drawings hold in the same list holds the same entities in the same order: only
    // the other chunks are compared.
    let chunks = |s: &EntityStore| -> HashSet<usize> { s.chunk_slices().map(|(k, _)| k).collect() };
    let mut old_map: HashMap<u64, (&Cont, &Arc<Entity>)> = HashMap::new();
    for (c, s) in &os {
        if !changed(c, s, &new_by) {
            continue;
        }
        let shared = new_by.get(c).map(|n| chunks(n)).unwrap_or_default();
        for (k, items) in s.chunk_slices() {
            if !shared.contains(&k) {
                for e in items {
                    old_map.insert(e.handle.0, (c, e));
                }
            }
        }
    }
    let mut seen: HashSet<u64> = HashSet::new();
    for (c, s) in &ns {
        if !changed(c, s, &old_by) {
            continue;
        }
        let shared = old_by.get(c).map(|o| chunks(o)).unwrap_or_default();
        let mut fresh: Vec<&Arc<Entity>> = vec![];
        let mut free: HashSet<Item> = HashSet::new();
        for (k, items) in s.chunk_slices() {
            if shared.contains(&k) {
                continue;
            }
            for e in items {
                seen.insert(e.handle.0);
                if old_map.get(&e.handle.0).is_none_or(|(oc, _)| *oc != c) {
                    free.insert(Item::Ent(e.handle.0));
                }
                fresh.push(e);
            }
        }
        let children: Vec<Item> = s.iter().map(|e| Item::Ent(e.handle.0)).collect();
        idx.assign(&children, &free);
        let fresh_set: HashSet<u64> = fresh.iter().map(|e| e.handle.0).collect();
        // Entities compared (new, changed or moved) in draw order, then keys of the rest.
        for e in s.iter() {
            let it = Item::Ent(e.handle.0);
            if !fresh_set.contains(&e.handle.0) {
                push_order(out, &it, idx, old_idx);
                continue;
            }
            let (t, props) = ent_props(e);
            match old_map.get(&e.handle.0) {
                None => push_new(out, &it, exists_val(c, &t), props),
                Some((oc, oe)) => {
                    if Arc::ptr_eq(oe, e) && *oc == c {
                        push_order(out, &it, idx, old_idx);
                        continue;
                    }
                    let (ot, oprops) = ent_props(oe);
                    if ot != t || *oc != c {
                        out.push(Reg::new(it.clone(), P_EXISTS, Some(exists_val(c, &t))));
                    }
                    push_diff(out, &it, &oprops, &props);
                }
            }
            push_order(out, &it, idx, old_idx);
        }
    }
    // Deleted: gone from every list (an entity of a list that is gone goes with it).
    let mut gone: Vec<(u64, &Cont)> = old_map.iter().filter(|(h, _)| !seen.contains(*h)).map(|(h, (c, _))| (*h, *c)).collect();
    gone.sort_by_key(|(h, _)| *h);
    for (h, c) in gone {
        let it = Item::Ent(h);
        if new_by.contains_key(c) {
            out.push(Reg::new(it.clone(), P_EXISTS, None));
        }
        idx.remove(&it);
    }
}

// ---------------------------------------------------------------------------------------------
// Apply

/// How writes are put into a drawing.
#[derive(Default)]
pub struct ApplyCx<'a> {
    /// Properties not written (this editor's own, not yet ordered).
    pub skip: Option<&'a HashSet<(Item, String)>>,
    /// Writes that had nothing to go to (an item deleted meanwhile).
    pub dropped: usize,
}

fn group(ops: &[Reg]) -> Vec<(Item, Changes)> {
    let mut at: HashMap<&Item, usize> = HashMap::new();
    let mut out: Vec<(Item, Changes)> = vec![];
    for r in ops {
        let i = *at.entry(&r.item).or_insert_with(|| {
            out.push((r.item.clone(), vec![]));
            out.len() - 1
        });
        out[i].1.push((r.prop.clone(), r.val.clone()));
    }
    out
}

/// The last write to each property, in first-written order.
fn last_writes(ch: &Changes) -> Vec<(&str, Option<&Value>)> {
    let mut at: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<(&str, Option<&Value>)> = vec![];
    for (p, v) in ch {
        match at.get(p.as_str()) {
            Some(i) => out[*i].1 = v.as_ref(),
            None => {
                at.insert(p, out.len());
                out.push((p, v.as_ref()));
            }
        }
    }
    out
}

/// Puts `ops` (in server order) into `doc`, whose keys are `idx`.
pub fn apply(doc: &mut Drawing, idx: &mut Idx, ops: &[Reg], cx: &mut ApplyCx) {
    let mut touched: HashSet<Cont> = HashSet::new();
    // Dimension and text styles written: the dimensions that use them are drawn again.
    let (mut dim_styles, mut text_styles) = (HashSet::new(), HashSet::new());
    for (item, ch) in group(ops) {
        let mut w = last_writes(&ch);
        if let Some(skip) = cx.skip {
            w.retain(|(p, _)| !skip.contains(&(item.clone(), p.to_string())));
        }
        if w.is_empty() {
            continue;
        }
        match &item {
            Item::Head => {
                let h = &mut doc.header;
                for (p, v) in w {
                    if personal_var(p) {
                        continue;
                    }
                    // A value that is not a header value is dropped (the variable stays).
                    match v.map(|v| serde_json::from_value::<HVal>(v.clone())) {
                        Some(Ok(v)) => {
                            h.vars.insert(p.to_string(), v);
                        }
                        Some(Err(_)) => cx.dropped += 1,
                        None => {
                            h.vars.remove(p);
                        }
                    }
                }
            }
            Item::Draw => {
                for (p, v) in w {
                    let Some(v) = v else { continue };
                    match p {
                        "parametric" => match serde_json::from_value(v.clone()) {
                            Ok(x) => doc.parametric = x,
                            Err(_) => cx.dropped += 1,
                        },
                        "constraints" => match serde_json::from_value(v.clone()) {
                            Ok(x) => doc.constraints = x,
                            Err(_) => cx.dropped += 1,
                        },
                        _ => {}
                    }
                }
            }
            Item::Ent(h) => apply_ent(doc, idx, Handle(*h), &w, cx, &mut touched),
            Item::Rec(Tab::Block, name) => apply_block(doc, idx, name, &w, cx),
            Item::Rec(t, name) => {
                let t = *t;
                match t {
                    Tab::DimStyle => _ = dim_styles.insert(name.clone()),
                    Tab::TextStyle => _ = text_styles.insert(name.clone()),
                    _ => {}
                }
                with_list!(t, v = [&mut] doc => apply_list(t, v, name, &w, idx, cx), ());
            }
        }
    }
    redraw_styled_dims(doc, &dim_styles, &text_styles);
    // Lists that took many moves are put in key order at once.
    for c in touched {
        if let Some(s) = store_mut(doc, &c) {
            sort_store(s, idx);
        }
    }
}

/// Dimensions using dimension style or text style (lower-case names) that another editor changed
/// drop the block they were read with, as the editor who changed the style did (`regen_dims`):
/// the block is not shared, so the change alone says they draw from their points again.
fn redraw_styled_dims(doc: &mut Drawing, dim_styles: &HashSet<String>, text_styles: &HashSet<String>) {
    if dim_styles.is_empty() && text_styles.is_empty() {
        return;
    }
    let text_style_of: HashMap<String, String> = doc.dim_styles.iter().map(|st| (st.name.to_ascii_lowercase(), st.text_style.clone())).collect();
    let uses = |dm: &cadcraft_doc::Dimension| {
        dim_styles.contains(&dm.style.to_ascii_lowercase())
            || (!text_styles.is_empty() && text_styles.contains(&crate::cmd::dim_text_style(dm, &text_style_of).to_ascii_lowercase()))
    };
    // Only entities that are there are looked at, so this does not fail.
    let _ = crate::cmd::regen_dims(doc, uses);
}

fn val_of<'a>(w: &[(&str, Option<&'a Value>)], p: &str) -> Option<Option<&'a Value>> {
    w.iter().find(|(k, _)| *k == p).map(|(_, v)| *v)
}

fn props_only<'a>(w: &[(&'a str, Option<&'a Value>)]) -> Vec<(&'a str, Option<&'a Value>)> {
    w.iter().filter(|(p, _)| *p != P_EXISTS && *p != P_ORDER).copied().collect()
}

fn ent_key(idx: &Idx, e: &Entity) -> Option<(String, u64)> {
    idx.get(&Item::Ent(e.handle.0)).map(|k| (k.to_string(), e.handle.0))
}

/// Puts entity `e` into `s` at its key's place (on top without a key).
fn insert_entity(s: &mut EntityStore, idx: &Idx, e: Entity) {
    let h = e.handle;
    let Some(mine) = ent_key(idx, &e) else {
        s.push(e);
        return;
    };
    // From the top down: the first keyed entity below this one's key.
    let below = s.iter_rev().find(|x| ent_key(idx, x).is_some_and(|k| k < mine)).map(|x| x.handle);
    let top = s.last().map(|x| x.handle);
    match below {
        Some(b) if Some(b) == top => s.push(e),
        Some(b) => {
            s.push(e);
            s.move_next_to(h, b, true);
        }
        None => s.push_front(e),
    }
}

/// Puts a list in key order (stable for things without a key: they stay after the keyed one below them).
fn sort_store(s: &mut EntityStore, idx: &Idx) {
    let mut last: Option<(String, u64)> = None;
    let sorted = s.iter().all(|e| match ent_key(idx, e) {
        Some(k) => {
            let ok = last.as_ref().is_none_or(|l| *l < k);
            last = Some(k);
            ok
        }
        None => true,
    });
    if sorted {
        return;
    }
    let mut carry: Option<(String, u64)> = None;
    let keys: HashMap<u64, ((String, u64), usize)> = s
        .iter()
        .enumerate()
        .map(|(i, e)| {
            if let Some(k) = ent_key(idx, e) {
                carry = Some(k);
            }
            (e.handle.0, (carry.clone().unwrap_or_default(), i))
        })
        .collect();
    s.sort_by_key(|e| keys.get(&e.handle.0).cloned().unwrap_or_default());
}

fn apply_ent(doc: &mut Drawing, idx: &mut Idx, h: Handle, w: &[(&str, Option<&Value>)], cx: &mut ApplyCx, touched: &mut HashSet<Cont>) {
    let it = Item::Ent(h.0);
    let cur = locate(doc, h);
    let props = props_only(w);
    let order = val_of(w, P_ORDER).flatten().and_then(Value::as_str).filter(|k| frac::is_key(k));
    let target = match val_of(w, P_EXISTS) {
        Some(None) => {
            if let Some(c) = cur
                && let Some(s) = store_mut(doc, &c)
            {
                s.remove(h);
            }
            idx.remove(&it);
            return;
        }
        Some(Some(v)) => {
            let c = v.get("c").and_then(Value::as_str).and_then(Cont::parse);
            let t = v.get("t").and_then(Value::as_str).map(str::to_string);
            match (c, t) {
                (Some(c), Some(t)) => Some((c, t)),
                _ => {
                    cx.dropped += 1;
                    return;
                }
            }
        }
        None => None,
    };
    let Some(cur) = cur else {
        // Made here (or again).
        let Some((c, t)) = target else {
            cx.dropped += 1;
            return;
        };
        let Some(e) = build_entity(h, None, Some(&t), &props) else {
            cx.dropped += 1;
            return;
        };
        if store_of(doc, &c).is_none() {
            cx.dropped += 1;
            return;
        }
        if let Some(k) = order {
            idx.set(it, k.to_string());
        }
        if let Some(s) = store_mut(doc, &c) {
            insert_entity(s, idx, e);
        }
        return;
    };
    let Some(old) = store_of(doc, &cur).and_then(|s| s.get(h)).cloned() else { return };
    let (to, t) = match &target {
        Some((c, t)) => (c.clone(), (kind_type(&old.kind) != *t).then_some(t.as_str())),
        None => (cur.clone(), None),
    };
    let e = if props.is_empty() && t.is_none() {
        None
    } else {
        match build_entity(h, Some(&old), t, &props) {
            Some(e) => Some(e),
            None => {
                cx.dropped += 1;
                None
            }
        }
    };
    if let Some(k) = order {
        idx.set(it, k.to_string());
    }
    if to != cur {
        if store_of(doc, &to).is_none() {
            cx.dropped += 1;
            return;
        }
        if let Some(s) = store_mut(doc, &cur) {
            s.remove(h);
        }
        let e = e.unwrap_or_else(|| (*old).clone());
        if let Some(s) = store_mut(doc, &to) {
            insert_entity(s, idx, e);
        }
        return;
    }
    let Some(s) = store_mut(doc, &cur) else { return };
    if let Some(e) = e {
        s.replace(e);
    }
    if order.is_some() {
        touched.insert(cur);
    }
}

fn apply_list<T: Rec>(t: Tab, list: &mut Vec<T>, name: &str, w: &[(&str, Option<&Value>)], idx: &mut Idx, cx: &mut ApplyCx) {
    let it = Item::Rec(t, name.to_string());
    let pos = list.iter().position(|r| shared(t, r.rname()) && r.rname().eq_ignore_ascii_case(name));
    let props = props_only(w);
    let order = val_of(w, P_ORDER).flatten().and_then(Value::as_str).filter(|k| frac::is_key(k));
    match (val_of(w, P_EXISTS), pos) {
        (Some(None), Some(i)) => {
            list.remove(i);
            idx.remove(&it);
            return;
        }
        (Some(None), None) => {
            idx.remove(&it);
            return;
        }
        (Some(Some(_)), None) => {
            let mut m = Map::new();
            for (p, v) in &props {
                if let Some(v) = v {
                    m.insert(p.to_string(), (*v).clone());
                }
            }
            match serde_json::from_value::<T>(Value::Object(m)) {
                Ok(r) if r.rname().eq_ignore_ascii_case(name) && shared(t, r.rname()) => {
                    if let Some(k) = order {
                        idx.set(it, k.to_string());
                    }
                    insert_record(t, list, idx, r);
                }
                _ => cx.dropped += 1,
            }
            return;
        }
        (None, None) => {
            cx.dropped += 1;
            return;
        }
        _ => {}
    }
    let Some(i) = pos else { return };
    if !props.is_empty() {
        match patch_record(t, &list[i], name, &props) {
            Some(r) => list[i] = r,
            None => cx.dropped += 1,
        }
    }
    if let Some(k) = order {
        idx.set(it, k.to_string());
        let r = list.remove(i);
        insert_record(t, list, idx, r);
    }
}

/// `r` with `props` written; None when the result is not a record (or would be another one).
fn patch_record<T: Rec>(t: Tab, r: &T, name: &str, props: &[(&str, Option<&Value>)]) -> Option<T> {
    let mut m = to_props(r);
    for (p, v) in props {
        // A name that is not this record's (in any case) would make it another record.
        if *p == "name" && v.and_then(Value::as_str).is_none_or(|n| !n.eq_ignore_ascii_case(name)) {
            continue;
        }
        match v {
            Some(v) => m.insert(p.to_string(), (*v).clone()),
            None => m.remove(*p),
        };
    }
    let mut n: T = serde_json::from_value(Value::Object(m)).ok()?;
    n.keep_from(r);
    shared(t, n.rname()).then_some(n)
}

fn insert_record<T: Rec>(t: Tab, list: &mut Vec<T>, idx: &Idx, r: T) {
    let key = |r: &T| {
        let it = Item::rec(t, r.rname());
        idx.get(&it).map(|k| (k.to_string(), it))
    };
    let Some(mine) = key(&r) else {
        list.push(r);
        return;
    };
    let at = list.iter().position(|x| shared(t, x.rname()) && key(x).is_some_and(|k| k > mine)).unwrap_or(list.len());
    list.insert(at, r);
}

fn apply_block(doc: &mut Drawing, idx: &mut Idx, name: &str, w: &[(&str, Option<&Value>)], cx: &mut ApplyCx) {
    let key = block_key(doc, name);
    let props = props_only(w);
    match (val_of(w, P_EXISTS), key.as_ref()) {
        (Some(None), Some(k)) => {
            if let Some(b) = doc.blocks.remove(k) {
                for e in b.entities.iter() {
                    idx.remove(&Item::Ent(e.handle.0));
                }
            }
            return;
        }
        (Some(None), None) => return,
        (Some(Some(_)), None) => {
            let mut m = Map::new();
            for (p, v) in &props {
                if let Some(v) = v {
                    m.insert(p.to_string(), (*v).clone());
                }
            }
            match serde_json::from_value::<Block>(Value::Object(m)) {
                Ok(b) if b.name.eq_ignore_ascii_case(name) => {
                    doc.blocks.insert(b.name.clone(), Arc::new(b));
                }
                _ => cx.dropped += 1,
            }
            return;
        }
        (None, None) => {
            cx.dropped += 1;
            return;
        }
        _ => {}
    }
    let Some(k) = key else { return };
    if props.is_empty() {
        return;
    }
    let Some(old) = doc.blocks.get(&k).cloned() else { return };
    match patch_record(Tab::Block, &*old, name, &props) {
        Some(b) => {
            if b.name != k {
                doc.blocks.remove(&k);
            }
            doc.blocks.insert(b.name.clone(), Arc::new(b));
        }
        None => cx.dropped += 1,
    }
}

// ---------------------------------------------------------------------------------------------
// Undo while edited together

#[cfg(test)]
thread_local! {
    static PROPS_OF_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times this thread worked out all the properties of an item.
#[cfg(test)]
pub(crate) fn props_of_calls() -> usize {
    PROPS_OF_CALLS.with(std::cell::Cell::get)
}

/// Every shared property of `item` in `doc`, `$` included; None when it is not there.
pub(crate) fn props_of(doc: &Drawing, item: &Item) -> Option<Props> {
    #[cfg(test)]
    PROPS_OF_CALLS.with(|c| c.set(c.get() + 1));
    match item {
        Item::Head => Some(shared_header(doc).into_iter().filter_map(|(k, v)| Some((k.clone(), serde_json::to_value(v).ok()?))).collect()),
        Item::Draw => {
            let mut m = Map::new();
            m.insert("parametric".into(), serde_json::to_value(&doc.parametric).ok()?);
            m.insert("constraints".into(), serde_json::to_value(&doc.constraints).ok()?);
            Some(m)
        }
        Item::Ent(h) => {
            let c = locate(doc, Handle(*h))?;
            let e = store_of(doc, &c)?.get(Handle(*h))?;
            let (t, mut m) = ent_props(e);
            m.insert(P_EXISTS.into(), exists_val(&c, &t));
            Some(m)
        }
        Item::Rec(Tab::Block, name) => {
            let b = doc.block(name).filter(|b| b.name.eq_ignore_ascii_case(name))?;
            let mut m = rec_props(Tab::Block, &**b);
            m.insert(P_EXISTS.into(), Value::Bool(true));
            Some(m)
        }
        Item::Rec(t, name) => {
            let t = *t;
            let mut m: Props = with_list!(t, v = [&] doc => v.iter().find(|r| shared(t, r.rname()) && r.rname().eq_ignore_ascii_case(name)).map(|r| rec_props(t, r)), None)?;
            m.insert(P_EXISTS.into(), Value::Bool(true));
            Some(m)
        }
    }
}

/// The entity below each one in a list (None for the bottom one).
fn below_of(s: &EntityStore) -> HashMap<u64, Option<u64>> {
    let mut out = HashMap::with_capacity(s.len());
    let mut prev = None;
    for e in s.iter() {
        out.insert(e.handle.0, prev);
        prev = Some(e.handle.0);
    }
    out
}

/// Takes a step back (or forward again) on a drawing edited together: `after` is the drawing right
/// after the step, `before` the one before it, `cur` the drawing now (with others' edits since).
/// A property goes back to its `before` value only while it still has the step's value; one that
/// someone else changed since keeps theirs. What the step deleted comes back where it was (above
/// the object it was above, when that is still there); what it made goes. Only `cur` changes:
/// what goes out is its difference from what was sent, as for any edit, and new order keys are
/// made then.
pub fn restore(cur: &mut Drawing, idx: &mut Idx, before: &Drawing, after: &Drawing) {
    // What the step did, as writes from `after` to `before`, on keys of its own (never kept).
    let mut scratch = Idx::init(after);
    let from = scratch.clone();
    let ops = diff(after, &from, before, &mut scratch);
    let mut keep = vec![];
    for (item, ch) in group(&ops) {
        let (a, c) = (props_of(after, &item), props_of(cur, &item));
        for (p, v) in ch {
            if p == P_ORDER {
                continue;
            }
            let ok = if p == P_EXISTS {
                match (&v, &c) {
                    // The step made it: it goes (whatever was changed on it since).
                    (None, c) => c.is_some(),
                    // The step deleted it: it comes back unless it is there again.
                    (Some(_), None) => a.is_none(),
                    // Moved to another list or another kind: back while still where the step put it.
                    (Some(_), Some(cm)) => a.as_ref().is_some_and(|am| am.get(P_EXISTS) == cm.get(P_EXISTS)),
                }
            } else {
                a.as_ref().and_then(|m| m.get(&p)) == c.as_ref().and_then(|m| m.get(&p))
            };
            if ok {
                keep.push(Reg { item: item.clone(), prop: p, val: v });
            }
        }
    }
    // Where each object of a list the step changed sat before and after it, and sits now.
    let (bs, as_) = (stores(before), stores(after));
    let after_by: HashMap<&Cont, &EntityStore> = as_.iter().map(|(c, s)| (c, *s)).collect();
    let mut moves: Vec<(Cont, Vec<u64>, HashSet<u64>)> = vec![];
    for (c, s) in &bs {
        let a = after_by.get(c);
        if a.is_some_and(|a| a.same_as(s)) {
            continue;
        }
        let (pb, pa) = (below_of(s), a.map(|a| below_of(a)).unwrap_or_default());
        let pc = store_of(cur, c).map(below_of).unwrap_or_default();
        let place: HashSet<u64> = s
            .iter()
            .map(|e| e.handle.0)
            .filter(|h| {
                let was = pa.get(h);
                // Not moved by the step; or moved again since (by someone else): it stays.
                was != pb.get(h) && pc.get(h).is_none_or(|now| Some(now) == was)
            })
            .collect();
        if !place.is_empty() {
            moves.push((c.clone(), s.iter().map(|e| e.handle.0).collect(), place));
        }
    }
    apply(cur, idx, &keep, &mut ApplyCx::default());
    for (c, order, place) in moves {
        if let Some(s) = store_mut(cur, &c) {
            put_back(s, &order, &place);
        }
    }
    restore_local(cur, before, after);
}

/// Puts each of `place` above the object below it in `order` (the list as it was), or at the
/// bottom; the rest keep their order.
fn put_back(s: &mut EntityStore, order: &[u64], place: &HashSet<u64>) {
    let here: HashSet<u64> = s.iter().map(|e| e.handle.0).collect();
    let mut on: HashMap<Option<u64>, Vec<u64>> = HashMap::new();
    let mut anchor = None;
    for h in order.iter().filter(|h| here.contains(h)) {
        if place.contains(h) {
            on.entry(anchor).or_default().push(*h);
        } else {
            anchor = Some(*h);
        }
    }
    let mut pos: HashMap<u64, usize> = HashMap::with_capacity(here.len());
    let mut n = 0usize;
    let mut put = |h: u64, pos: &mut HashMap<u64, usize>| {
        pos.insert(h, n);
        n += 1;
    };
    for h in on.remove(&None).unwrap_or_default() {
        put(h, &mut pos);
    }
    for e in s.iter() {
        let h = e.handle.0;
        if place.contains(&h) {
            continue;
        }
        put(h, &mut pos);
        for x in on.remove(&Some(h)).unwrap_or_default() {
            put(x, &mut pos);
        }
    }
    s.sort_by_key(|e| pos.get(&e.handle.0).copied().unwrap_or(usize::MAX));
}

/// What is not shared goes back too, the same way (each user's settings, hidden objects…).
fn restore_local(cur: &mut Drawing, before: &Drawing, after: &Drawing) {
    let names: HashSet<&String> = before.header.vars.keys().chain(after.header.vars.keys()).filter(|k| personal_var(k)).collect();
    for k in names {
        if cur.header.vars.get(k) == after.header.vars.get(k) {
            match before.header.vars.get(k) {
                Some(v) => cur.header.vars.insert(k.clone(), v.clone()),
                None => cur.header.vars.remove(k),
            };
        }
    }
    if cur.hidden_objects == after.hidden_objects {
        cur.hidden_objects.clone_from(&before.hidden_objects);
    }
    if cur.ucs_previous == after.ucs_previous {
        cur.ucs_previous.clone_from(&before.ucs_previous);
    }
    if cur.active_layout == after.active_layout {
        cur.active_layout.clone_from(&before.active_layout);
    }
    let active = |d: &Drawing| d.vports.iter().filter(|v| v.is_active()).cloned().collect::<Vec<_>>();
    if active(cur) == active(after) {
        cur.vports.retain(|v| !v.is_active());
        cur.vports.extend(active(before));
    }
}

/// Everything shared of a drawing in a form two drawings compare by (tests).
#[cfg(test)]
pub(crate) fn canon(doc: &Drawing) -> Value {
    let mut m = Map::new();
    for (c, s) in stores(doc) {
        let list: Vec<Value> = s.iter().map(|e| serde_json::json!([e.handle.0, ent_props(e)])).collect();
        m.insert(c.key(), Value::Array(list));
    }
    for t in Tab::ALL {
        let v: Option<Value> = with_list!(t, v = [&] doc => Some(Value::Array(list_items(t, v).into_iter().map(|(_, p)| Value::Object(rec_props(t, &v[p]))).collect())), None);
        if let Some(v) = v {
            m.insert(t.name().into(), v);
        }
    }
    let blocks: Map<String, Value> = doc.blocks.values().map(|b| (b.name.to_ascii_lowercase(), Value::Object(rec_props(Tab::Block, &**b)))).collect();
    m.insert("blocks".into(), Value::Object(blocks));
    m.insert("header".into(), serde_json::to_value(shared_header(doc)).unwrap_or_default());
    m.insert("parametric".into(), serde_json::to_value(&doc.parametric).unwrap_or_default());
    m.insert("constraints".into(), serde_json::to_value(&doc.constraints).unwrap_or_default());
    Value::Object(m)
}
