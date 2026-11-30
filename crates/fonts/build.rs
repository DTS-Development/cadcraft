//! Embeds the fonts of the optional craft-fonts build input (`CRAFT_FONTS_DIR`) as `CRAFT_FONTS`.
//! The recipe is craft-fonts' `docs/integration.md` (as in the other Crafting Apps); unset or
//! empty, `CRAFT_FONTS` is empty and the build is unchanged. It only reads the local checkout
//! (no network). A bad checkout is a warning, or an error with `CRAFT_FONTS_REQUIRED=1`.
//!
//! On wasm32 it embeds only `BIZ UDPGothic` Regular, the `Arab` and `Geor` faces and the `Thai`
//! Regular faces (about 6.1 MB), to keep the web build within hosting limits (Cloudflare Pages:
//! 25 MiB per file). The web build has no system fonts, so these are its only fallback for
//! Japanese, Arabic-script, Georgian and Thai text.
//!
//! `CRAFT_FONTS_EMBED=base` (web builds only): of the fonts a web build would embed, only the base
//! faces stay in the binary ([`BASE_FACES`]). The others are listed in `LAZY_FONTS` (their names,
//! the characters they map, where to fetch them) without their data: the web app serves them as
//! files beside itself and fetches one the first time a drawing needs it (`ttf::take_wanted`,
//! `ttf::add_lazy`). The set is most of the PPM wasm, so a host that wants a small first download
//! builds this way. Unset (or `all`), everything is embedded as before.

use std::fmt::Write as _;
use std::path::PathBuf;

use skrifa::MetadataProvider;
use skrifa::raw::FileRef;
use skrifa::string::StringId;

fn main() {
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_DIR");
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_REQUIRED");
    println!("cargo::rerun-if-env-changed=CRAFT_FONTS_EMBED");
    let mut src = String::from("pub static CRAFT_FONTS: &[CraftFont] = &[\n");
    // The fonts left out of the binary (`CRAFT_FONTS_EMBED=base`).
    let mut lazy = String::from("pub static LAZY_FONTS: &[LazyFont] = &[\n");
    if let Some(dir) = std::env::var_os("CRAFT_FONTS_DIR").filter(|d| !d.is_empty()).map(PathBuf::from) {
        match craft_fonts(&dir) {
            Ok((entries, left_out)) => {
                src.push_str(&entries);
                lazy.push_str(&left_out);
            }
            // A build that asks for a particular embedding must not quietly ship without fonts.
            Err(e) if std::env::var_os("CRAFT_FONTS_REQUIRED").is_some() || std::env::var_os("CRAFT_FONTS_EMBED").is_some_and(|v| !v.is_empty()) => {
                println!("cargo::error=CRAFT_FONTS_DIR={}: {}", one_line(&dir.display().to_string()), one_line(&e));
            }
            Err(e) => {
                println!("cargo::warning=building without craft-fonts: CRAFT_FONTS_DIR={}: {}", one_line(&dir.display().to_string()), one_line(&e));
            }
        }
    }
    src.push_str("];\n");
    lazy.push_str("];\n");
    src.push_str(&lazy);
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default()).join("craft_fonts.rs");
    if let Err(e) = std::fs::write(&out, src) {
        println!("cargo::error=writing {}: {e}", out.display());
    }
}

/// Family-name prefixes AGENTS.md bars (no Adobe fonts, ever): Adobe's Source families and Noto
/// CJK, which is Source Han under another name. `src/craft_fonts.rs` tests the same list.
const BARRED_FAMILIES: [&str; 5] = ["Source Han", "Source Serif", "Source Sans", "Noto Sans CJK", "Noto Serif CJK"];

/// The faces a `CRAFT_FONTS_EMBED=base` web build keeps in the binary (family, style): the Korean
/// and Japanese faces that draw the interface and are the fallback for drawing text, and
/// NanumGothic's Bold, so bold Korean text is right from the first frame.
const BASE_FACES: &[(&str, &str)] = &[("NanumGothic", "Regular"), ("NanumGothic", "Bold"), ("BIZ UDPGothic", "Regular")];

/// Is this a web build that leaves the set out (`CRAFT_FONTS_EMBED=base`)? Any other build embeds
/// it; a value that is neither `base` nor `all` is an error, not a silently full build.
fn base_only(wasm: bool) -> Result<bool, String> {
    match std::env::var("CRAFT_FONTS_EMBED").unwrap_or_default().as_str() {
        "" | "all" => Ok(false),
        "base" => Ok(wasm),
        _ => Err("CRAFT_FONTS_EMBED: expected `base` or `all`".into()),
    }
}

/// Lower-case, without spaces, hyphens and underscores: `ttf::norm`.
fn norm(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, ' ' | '-' | '_')).flat_map(char::to_lowercase).collect()
}

/// The `LazyFont { .. }` initialiser of a font left out of the binary: what the font table must
/// know about the file without having it. `file` is its path under the font set, which is also
/// where the web app fetches it from (relative to the page).
fn lazy_font(family: &str, style: &str, file: &str, scripts: &[String], data: &[u8]) -> Result<String, String> {
    // The path becomes a URL: plain segments of unreserved characters only.
    let plain = |p: &str| !p.is_empty() && p != "." && p != ".." && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !file.split('/').all(plain) {
        return Err(format!("{file}: not a plain relative path"));
    }
    let count = match FileRef::new(data).map_err(|e| format!("{file}: {e}"))? {
        FileRef::Collection(c) => c.len().min(32),
        FileRef::Font(_) => 1,
    };
    // The names a text style may call a face of the file by, as `ttf::Face::names` reads them,
    // and the characters the file maps, as sorted, disjoint, inclusive ranges.
    let mut names: Vec<String> = Vec::new();
    let mut points: Vec<u32> = Vec::new();
    for i in 0..count {
        let font = skrifa::FontRef::from_index(data, i).map_err(|e| format!("{file}: {e}"))?;
        for id in [StringId::FAMILY_NAME, StringId::TYPOGRAPHIC_FAMILY_NAME, StringId::FULL_NAME] {
            for s in font.localized_strings(id).take(64) {
                let name = norm(&s.chars().take(256).collect::<String>());
                if !name.is_empty() && !names.contains(&name) {
                    names.push(name);
                }
            }
        }
        points.extend(font.charmap().mappings().map(|(cp, _)| cp));
    }
    points.sort_unstable();
    points.dedup();
    let mut ranges: Vec<(u32, u32)> = Vec::new();
    for cp in points {
        match ranges.last_mut() {
            Some(last) if last.1.checked_add(1) == Some(cp) => last.1 = cp,
            _ => ranges.push((cp, cp)),
        }
    }
    Ok(format!(
        "    LazyFont {{ family: {family:?}, style: {style:?}, scripts: &[{}], path: {file:?}, names: &[{}], coverage: &[{}] }},\n",
        scripts.join(", "),
        names.iter().map(|n| format!("{n:?}")).collect::<Vec<_>>().join(", "),
        ranges.iter().map(|(a, b)| format!("({a}, {b})")).collect::<Vec<_>>().join(", "),
    ))
}

/// One `CraftFont { .. }` initialiser per embedded manifest line, in manifest order, and one
/// `LazyFont { .. }` initialiser per font left out (`CRAFT_FONTS_EMBED=base`).
fn craft_fonts(dir: &std::path::Path) -> Result<(String, String), String> {
    let manifest = dir.join("fonts/manifest.txt");
    rerun_if_changed(&manifest)?;
    // Resolve the checkout root once so every manifest file can be confined inside it.
    let root = dir.canonicalize().map_err(|e| format!("{}: {e}", dir.display()))?;
    // The manifest itself is confined too (a symlink in the checkout can't point it elsewhere), must
    // be a regular file, and is read through a limit so `/dev/zero` can't fill memory.
    let text = read_manifest(&resolve_font(&root, "fonts/manifest.txt")?)?;
    let wasm = std::env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|a| a == "wasm32");
    let ppm_host = std::env::var_os("CARGO_FEATURE_PPM_HOST").is_some();
    let base_only = base_only(wasm)?;
    let mut out = String::new();
    let mut lazy = String::new();
    for (n, line) in text.lines().enumerate().map(|(n, l)| (n + 1, l.trim())).filter(|(_, l)| !l.is_empty() && !l.starts_with('#')) {
        let f: Vec<&str> = line.split(" | ").map(str::trim).collect();
        // The line's text is not repeated: it comes from the checkout and goes to the build output.
        let [family, style, file, scripts, ..] = f.as_slice() else {
            return Err(format!("malformed manifest line {n}"));
        };
        if BARRED_FAMILIES.iter().any(|barred| family.starts_with(barred)) {
            println!("cargo::warning=craft-fonts: not embedding {family} {style} (AGENTS.md: no Adobe fonts)");
            continue;
        }
        let has = |script: &str| scripts.split(',').any(|s| s.trim() == script);
        let web_face = (*family == "BIZ UDPGothic" && *style == "Regular") || has("Arab") || has("Geor") || (has("Thai") && *style == "Regular");
        // `ppm-host` (the PPM build) embeds the whole input: its manifest holds the Korean and Office fonts.
        if wasm && !web_face && !ppm_host {
            continue;
        }
        let path = resolve_font(&root, file)?;
        rerun_if_changed(&path)?;
        let scripts: Vec<String> = scripts.split(',').map(|s| format!("{:?}", s.trim())).collect();
        if base_only && !BASE_FACES.contains(&(*family, *style)) {
            let data = std::fs::read(&path).map_err(|e| format!("{file}: {e}"))?;
            lazy.push_str(&lazy_font(family, style, file, &scripts, &data)?);
            continue;
        }
        let _ = writeln!(
            out,
            "    CraftFont {{ family: {family:?}, style: {style:?}, scripts: &[{}], bytes: include_bytes!({:?}) }},",
            scripts.join(", "),
            path.display().to_string(),
        );
    }
    Ok((out, lazy))
}

/// The most a manifest may hold; the real one is a few KiB.
const MAX_MANIFEST_BYTES: u64 = 1 << 20;

/// Read the regular file `path` as text, at most [`MAX_MANIFEST_BYTES`].
fn read_manifest(path: &std::path::Path) -> Result<String, String> {
    use std::io::Read as _;
    // stat never blocks, but opening a FIFO with no writer does, so refuse non-regular files first.
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let mut text = String::new();
    file.take(MAX_MANIFEST_BYTES + 1).read_to_string(&mut text).map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(format!("{}: larger than {MAX_MANIFEST_BYTES} bytes", path.display()));
    }
    Ok(text)
}

/// Resolve a manifest `file` field to a real path *confined to the checkout* `root` (CWE-22).
///
/// The field is rejected if it is absolute or contains a parent (`..`) component, and the
/// canonicalised result must still live inside `root`, so a crafted manifest or a symlink in the
/// checkout cannot make the generated `include_bytes!` read an arbitrary file on the build host.
fn resolve_font(root: &std::path::Path, file: &str) -> Result<PathBuf, String> {
    let rel = std::path::Path::new(file);
    if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return Err(format!("{file}: manifest paths must be relative and stay inside the checkout"));
    }
    let path = root.join(rel).canonicalize().map_err(|e| format!("{file}: {e}"))?;
    if !path.starts_with(root) {
        return Err(format!("{file}: resolves outside the craft-fonts checkout"));
    }
    Ok(path)
}

/// Collapse CR/LF in a diagnostic derived from checkout contents to a single space, so it cannot
/// introduce an additional Cargo directive on the newline-delimited build-script stream (CWE-74).
fn one_line(s: &str) -> String {
    s.replace(['\n', '\r'], " ")
}

/// Emit a `cargo::rerun-if-changed` directive for `path`, refusing paths that contain a line
/// separator (CWE-74): Cargo's build-script protocol is newline-delimited, so a path with an
/// embedded CR/LF could smuggle an extra directive such as `cargo::rustc-env=OUT_DIR=…`.
fn rerun_if_changed(path: &std::path::Path) -> Result<(), String> {
    let shown = path.display().to_string();
    if shown.contains(['\n', '\r']) {
        return Err(format!("{shown:?}: path contains a line separator"));
    }
    println!("cargo::rerun-if-changed={shown}");
    Ok(())
}
