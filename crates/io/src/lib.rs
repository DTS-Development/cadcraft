//! CADCraft file formats: DXF/DWG read, SVG and SVGZ import, SVG/PNG/PDF export (plotting).
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

/// A DWG hatch's elliptic boundary edge angles, in degrees in the DXF the DWG is read through (#3332).
mod dwg_hatch;
/// The zero LWPOLYLINE vertex widths and bulges dropped from the DXF a DWG is read through.
mod dwg_lwpoly;
/// What a DXF file holds that CADCraft doesn't model, kept and written back (#528).
mod dxf_raw;

/// XCLIP boundaries as SPATIAL_FILTER objects.
mod dxf_clip;
mod dxf_ext;
mod dxf_image;
mod dxf_layer_states;
mod dxf_mleader;
mod dxf_read;
mod dxf_table;
mod dxf_write;
mod dxf_xref;
pub mod pdf;
pub mod plotter;
/// Raster image files (PNG, JPEG, BMP, TIFF) decoded to pixels.
pub mod raster;
/// Open → save → reopen comparison and the real-file corpus harness (gaps FF1, FF5).
pub mod roundtrip;
pub mod svg;
mod svg_read;

/// Multilines and their styles (MLINE, MLINESTYLE).
mod dxf_mline;

use cadcraft_doc::{Drawing, Space};
use cadcraft_geom::Bounds2;
use std::path::{Path, PathBuf};

pub use cadcraft_doc::Format;
pub use craft_dxf::Version;
pub use dxf_raw::{ObjectRecord, object_records};
pub use dxf_read::entity_from_groups;
pub use dxf_write::{dwg_compat_lost, entity_groups, proxies_lost};
pub use pdf::{PdfOptions, pdf, plot};

/// How a drawing is saved as DXF or DWG.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveOptions {
    /// The file version; `None` saves in the drawing's own version ([`save_version`]).
    pub version: Option<Version>,
    /// Binary instead of ASCII DXF (DXF only; DWG is always binary).
    pub binary: bool,
}

/// The version a drawing is saved in when none is asked for: the version of the file it was
/// read from (`$ACADVER`, the nearest one CADCraft writes), and 2018 for a new drawing.
pub fn save_version(d: &Drawing) -> Version {
    d.header.get("ACADVER").and_then(cadcraft_doc::HVal::as_str).and_then(Version::for_acadver).unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
pub enum IoError {
    #[error("{0}")]
    Format(String),
    #[error("unsupported file type `{0}`")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, IoError>;

/// Restore CADCraft's public diagnostics after the shared byte bridge supplies generic wording.
fn cadcraft_dwg_message(message: &str) -> String {
    message
        .replace("accepted by this bridge", "CADCraft opens")
        .replace("types this bridge can't preserve", "types CADCraft doesn't keep")
        .replace("this bridge writes", "CADCraft writes")
        .replace("accepted for DWG conversion", "CADCraft converts to DWG")
}

fn dwg_error(message: String) -> IoError {
    IoError::Format(cadcraft_dwg_message(&message))
}

/// How a program runs the DWG reader and writer in a child process (`craft_dwg::worker`).
pub mod dwg_worker {
    pub use craft_dwg::{WORKER_ARG, allow_in_process, serve_if_asked, use_own_worker};
    #[cfg(all(not(target_arch = "wasm32"), not(all(target_os = "freebsd", target_arch = "aarch64"))))]
    pub use craft_dwg::{crash_worker_for_test, use_worker};
}

fn ext(name: impl AsRef<Path>) -> String {
    name.as_ref().extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default()
}

/// Read a drawing; the format comes from the content (DXF ASCII/binary, DWG) or the name
/// (SVG and gzip-compressed SVGZ). A gzip-compressed DXF of another name ([`gzip`], as
/// `cadcraft-cli convert --gzip` writes it) is unpacked first, up to [`MAX_UNPACKED`]; a DWG is
/// never read compressed ([`holds_dwg`]).
pub fn read(bytes: &[u8], name: impl AsRef<Path>) -> Result<Drawing> {
    read_within(bytes, name, MAX_UNPACKED)
}

/// [`read`], unpacking a gzip-compressed DXF to at most `max_unpacked` bytes (never more than
/// [`MAX_UNPACKED`]). A host that caps the files it opens passes that cap, so a small compressed
/// file can't bring in a larger drawing than a plain one could (the browser editor's is 256 MiB).
pub fn read_within(bytes: &[u8], name: impl AsRef<Path>, max_unpacked: usize) -> Result<Drawing> {
    read_source_within(bytes, name.as_ref(), max_unpacked.min(MAX_UNPACKED)).map(|(d, _)| d)
}

/// The most a gzip-compressed drawing unpacks to: what the engine opens from a plain file
/// (`cadcraft_engine::cmd::file::MAX_DRAWING_BYTES`, held equal by an engine test: the engine reaches io
/// through hooks only), so compression doesn't let a larger drawing in.
pub const MAX_UNPACKED: usize = 512 << 20;

/// Whether `bytes` are a DWG (they start with `AC1`), as they are or gzip-compressed. Only the
/// first bytes of a compressed file are unpacked, across its gzip members as [`read`] joins them,
/// so empty members in front can't hide a DWG. A host that opens DXF only refuses these by
/// their content; [`read`] refuses a compressed DWG itself.
pub fn holds_dwg(bytes: &[u8]) -> bool {
    if !craft_svg::sniff::is_svgz(bytes) {
        return bytes.starts_with(b"AC1");
    }
    let mut head = Vec::with_capacity(16);
    // A damaged stream that yields no head isn't a DWG here; reading it fails later.
    let _ = std::io::Read::read_to_end(&mut std::io::Read::take(flate2::read::MultiGzDecoder::new(bytes), 16), &mut head);
    head.starts_with(b"AC1")
}

/// `bytes` gzip-compressed (a DXF becomes about 3–10 times smaller). [`read`] unpacks it.
/// The fastest level: about 4 times faster than the default for about 14% more bytes, which
/// keeps a large drawing's conversion inside a server's time limit.
// MEASURE-L1 (측정 대기): "3–10" is a level-6 figure, and "4 times", "14%" and the 0.36 behind the
// starting capacity are C-zlib estimates; replace them with the miniz_oxide level-1 measurement.
pub fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    // Room for the largest level-1 ratio seen (0.36 of ASCII), so a large drawing isn't copied
    // into a doubled buffer partway through.
    let mut z = flate2::write::GzEncoder::new(Vec::with_capacity(bytes.len() / 5 * 2), flate2::Compression::fast());
    // Writing to a Vec can't fail.
    z.write_all(bytes).expect("gzip into memory");
    z.finish().expect("gzip into memory")
}

/// What gzip-compressed `bytes` unpack to, within `limit` bytes. A gzip stream inside is refused,
/// so what comes back is never unpacked again.
fn unpacked(bytes: &[u8], limit: usize) -> Result<std::borrow::Cow<'_, [u8]>> {
    let inner = craft_svg::svgz::inflate(bytes, limit).map_err(|e| match e {
        craft_svg::svgz::Error::TooLarge(_) => IoError::Format(format!("this compressed drawing unpacks to more than {} MiB", limit >> 20)),
        craft_svg::svgz::Error::Nested(_) => IoError::Format("this compressed drawing holds another compressed file".into()),
        _ => IoError::Format("this compressed drawing's gzip stream is damaged".into()),
    })?;
    // Unpacking grows the buffer by doubling; the spare room would stay through the whole parse.
    Ok(match inner {
        std::borrow::Cow::Owned(mut v) => {
            v.shrink_to_fit();
            std::borrow::Cow::Owned(v)
        }
        borrowed => borrowed,
    })
}

/// [`read`], also returning the DXF rendition a DWG was read through (`None` for other files),
/// which the round-trip harness counts.
pub(crate) fn read_source(bytes: &[u8], name: &Path) -> Result<(Drawing, Option<Vec<u8>>)> {
    read_source_within(bytes, name, MAX_UNPACKED)
}

/// [`read_source`], unpacking a compressed DXF to at most `max_unpacked` bytes.
fn read_source_within(bytes: &[u8], name: &Path, max_unpacked: usize) -> Result<(Drawing, Option<Vec<u8>>)> {
    // A gzip-compressed drawing is read as what it holds; SVGZ has its own reader.
    if craft_svg::sniff::is_svgz(bytes) && !matches!(Format::from_path(name), Some(Format::Svg | Format::Svgz)) {
        let inner = unpacked(bytes, max_unpacked)?;
        // Compression is for DXF: a DWG is decoded on the server from a plain file only, so the
        // content checks before this (the editor's, a server's input check) see what it is.
        if craft_dwg::is_dwg(&inner) {
            return Err(IoError::Format("this compressed drawing holds a DWG; only a DXF is read compressed".into()));
        }
        return read_source_within(&inner, name, max_unpacked);
    }
    if craft_dwg::is_dwg(bytes) {
        let (dxf, notes) = craft_dwg::decode(bytes, craft_dwg::Limits::DEFAULT).map_err(dwg_error)?;
        // The decoder writes an elliptic hatch edge's angles in radians; DXF keeps degrees.
        let dxf = dwg_hatch::elliptic_edge_degrees(dxf);
        // It also writes every vertex's zero widths and bulge, which the reader would only parse.
        let dxf = dwg_lwpoly::drop_zero_vertex_widths(dxf);
        let mut d = dxf_read::read(&dxf).map_err(|e| IoError::Format(format!("{e} (in the DXF converted from this DWG)")))?;
        d.read_notes = notes.into_iter().map(|note| cadcraft_dwg_message(&note)).collect();
        return Ok((d, Some(dxf)));
    }
    let d = match (Format::from_path(name), ext(name).as_str()) {
        (Some(Format::Svg | Format::Svgz), _) => svg_read::read(bytes),
        (Some(Format::Dxf), _) => dxf_read::read(bytes),
        (_, e) if bytes.len() > 4 => dxf_read::read(bytes).map_err(|_| IoError::Unsupported(e.to_string())),
        (_, e) => Err(IoError::Unsupported(e.to_string())),
    }?;
    Ok((d, None))
}

/// Write a drawing in the format chosen by the name's extension. Images (PNG, SVG, PDF) show
/// model space fitted to its extents. DXF and DWG are written in the drawing's version
/// ([`save_version`]), DXF as ASCII.
pub fn write(d: &Drawing, name: impl AsRef<Path>) -> Result<Vec<u8>> {
    write_framed(d, name, None)
}

/// Like [`write`], with the DXF/DWG version and binary DXF chosen by `opts`. Binary applies to
/// DXF only; asking for it with another format is an error.
pub fn write_with(d: &Drawing, name: impl AsRef<Path>, opts: &SaveOptions) -> Result<Vec<u8>> {
    let name = name.as_ref();
    let version = opts.version.unwrap_or_else(|| save_version(d));
    match Format::from_path(name) {
        Some(Format::Dxf) => {
            let tags = dxf_write::tags(d, version);
            // Before 2007 the text is in the code page the header declares.
            let code_page = dxf_write::code_page(d, version);
            Ok(match (opts.binary, version.utf8()) {
                (true, true) => craft_dxf::write_binary(&tags, true),
                (true, false) => craft_dxf::write_binary_in(&tags, &code_page),
                (false, true) => craft_dxf::write_ascii_as(&tags, true).into_bytes(),
                (false, false) => craft_dxf::write_ascii_in(&tags, &code_page),
            })
        }
        // The DWG bridge reads our R2000 DXF and writes the DWG at the version asked for. Without
        // one, at least 2004: R2000 DWG has no true colours, transparency, table styles or
        // gradients, so a drawing from an R2000 DXF doesn't lose them by default.
        Some(Format::Dwg) if !opts.binary => write_dwg(d, opts.version.unwrap_or_else(|| version.max(Version::R2004))).map(|(dwg, _)| dwg),
        _ if opts.binary => Err(IoError::Format(format!("binary output is for DXF files, not `{}`", ext(name)))),
        _ => write_framed(d, name, None),
    }
}

/// [`write_with`], also returning what the file leaves out of the drawing: for a DWG, how many
/// records of each DXF type the DWG writer can't write (other programs' custom entities and
/// objects); for other formats, nothing.
pub fn write_noted(d: &Drawing, name: impl AsRef<Path>, opts: &SaveOptions) -> Result<(Vec<u8>, craft_dwg::Unwritten)> {
    let name = name.as_ref();
    if matches!(Format::from_path(name), Some(Format::Dwg)) && !opts.binary {
        return write_dwg(d, opts.version.unwrap_or_else(|| save_version(d).max(Version::R2004)));
    }
    write_with(d, name, opts).map(|b| (b, craft_dwg::Unwritten::new()))
}

/// The DWG bridge reads our R2000 DXF and writes the DWG at `version`, in the DWG worker when
/// there is one. The objects CADCraft keeps without modelling them are still in the groups of the
/// file they came from (`Foreign::version`, not `$ACADVER`, which SAVEAS changes), and the bridge
/// reads them as that version.
fn write_dwg(d: &Drawing, version: Version) -> Result<(Vec<u8>, craft_dwg::Unwritten)> {
    let (bridge, omitted) = dxf_write::dwg_bridge(d, version);
    let (bytes, mut unwritten) = craft_dwg::encode_kept_noted(bridge.as_bytes(), version.code(), d.foreign.version.as_deref()).map_err(dwg_error)?;
    for (kind, omitted) in omitted {
        let count = unwritten.entry(kind).or_default();
        *count = count.saturating_add(omitted);
    }
    Ok((bytes, unwritten))
}

/// Like [`write`], but image formats (PNG, SVG, PDF) show `window` (a model-space rectangle in
/// drawing units, centred and scaled to fit the image without distortion) instead of the
/// extents. Formats that are not images (DXF, DWG) ignore the window. The window is checked with
/// [`check_window`].
pub fn write_framed(d: &Drawing, name: impl AsRef<Path>, window: Option<Bounds2>) -> Result<Vec<u8>> {
    let name = name.as_ref();
    // A drawing template (.dwt) is DWG content.
    let format = Format::from_path(name);
    if format == Some(Format::Dwt) {
        let mut dwg = name.as_os_str().to_owned();
        dwg.push(".dwg");
        return write_framed(d, PathBuf::from(dwg), None);
    }
    if let Some(w) = &window
        && is_image(name)
    {
        check_window(w)?;
    }
    match format {
        Some(Format::Dxf | Format::Dwg) => write_with(d, name, &SaveOptions::default()),
        Some(Format::Svg) => Ok(svg::export_window(d, &Space::Model, window).into_bytes()),
        Some(Format::Png) => png_framed(d, &Space::Model, 2400, 1600, window),
        Some(Format::Pdf) => pdf::pdf(d, &Space::Model, &PdfOptions { compress: true, window, ..PdfOptions::default() }),
        _ => Err(IoError::Unsupported(ext(name))),
    }
}

/// Whether `name` is written as an image (PNG, SVG, PDF), i.e. whether framing applies to it.
pub fn is_image(name: impl AsRef<Path>) -> bool {
    Format::from_path(name).is_some_and(Format::is_image)
}

/// Largest coordinate magnitude accepted in an export window.
pub const MAX_WINDOW_COORD: f64 = 1.0e12;

/// Validate an export window: finite corners within ±[`MAX_WINDOW_COORD`], and a width and height
/// that are positive and not vanishingly small next to the coordinates (at least 1e-9 of the
/// largest coordinate magnitude, and at least 1e-9 drawing units).
pub fn check_window(w: &Bounds2) -> Result<()> {
    let coords = [w.min.x, w.min.y, w.max.x, w.max.y];
    if coords.iter().any(|c| !c.is_finite()) {
        return Err(IoError::Format("export window: coordinates must be finite numbers".into()));
    }
    let mag = coords.iter().fold(0.0_f64, |m, c| m.max(c.abs()));
    if mag > MAX_WINDOW_COORD {
        return Err(IoError::Format(format!("export window: coordinates must lie within ±{MAX_WINDOW_COORD:e}")));
    }
    let min_side = mag.max(1.0) * 1e-9;
    let (width, height) = (w.max.x - w.min.x, w.max.y - w.min.y);
    if !(width >= min_side && height >= min_side) {
        return Err(IoError::Format(format!("export window: width and height must be positive (got {width} x {height})")));
    }
    Ok(())
}

/// Render a space to PNG, fitted to its extents.
pub fn png(d: &Drawing, space: &Space, width: u32, height: u32) -> Result<Vec<u8>> {
    png_framed(d, space, width, height, None)
}

/// Render a space to PNG showing `window` (centred, fitted without margin), or fitted to its
/// extents (5% margin) when `window` is `None`. Objects are drawn with their transparency, as on
/// screen.
pub fn png_framed(d: &Drawing, space: &Space, width: u32, height: u32, window: Option<Bounds2>) -> Result<Vec<u8>> {
    let list = cadcraft_render::build(d, space, &cadcraft_render::Options { transparency: true, ..cadcraft_render::Options::default() });
    let view = png_view(&list.bounds, width, height, window);
    cadcraft_render::raster::render_png(&list, &view, &cadcraft_render::raster::RasterOptions::default())
        .ok_or_else(|| IoError::Format("render failed".into()))
}

/// The raster view a PNG export uses.
pub fn png_view(extents: &Bounds2, width: u32, height: u32, window: Option<Bounds2>) -> cadcraft_render::raster::View {
    match window {
        Some(w) => cadcraft_render::raster::View::fit(&w, width, height, 0.0),
        None => cadcraft_render::raster::View::fit(extents, width, height, 0.05),
    }
}

pub fn read_dxf(bytes: &[u8]) -> Result<Drawing> {
    dxf_read::read(bytes)
}
/// The drawing as R2000 ASCII DXF, whatever its own version ([`write_with`] chooses one).
pub fn write_dxf(d: &Drawing) -> String {
    dxf_write::write(d)
}

/// Regions, written as closed polylines.
mod dxf_region;

#[cfg(test)]
mod tests;
