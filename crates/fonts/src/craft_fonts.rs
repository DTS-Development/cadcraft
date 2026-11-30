//! Fonts from the optional craft-fonts build input (<https://github.com/storytold/craft-fonts>).
//!
//! Built with `CRAFT_FONTS_DIR=<craft-fonts checkout>`, `build.rs` embeds the fonts listed in its
//! `fonts/manifest.txt` (web builds: only `BIZ UDPGothic` Regular, the `Arab` and `Geor` faces and
//! the Thai Regular faces). Without it [`CRAFT_FONTS`] is empty and nothing changes. The font table ([`crate::ttf`])
//! lists the embedded fonts with the installed ones, under [`CraftFont::stem`]. A text style
//! can name one (`BIZ UDPGothic`), and they are fallbacks for characters a text's font lacks.
//! They are copied out of the binary only when first used.
//!
//! A web build made with `CRAFT_FONTS_EMBED=base` embeds only the base faces (NanumGothic Regular
//! and Bold, `BIZ UDPGothic` Regular) and lists the others in [`LAZY_FONTS`] without their data:
//! the font table knows them by name and by the characters they map, and the web app fetches a
//! file the first time text needs it ([`crate::ttf::take_wanted`], [`crate::ttf::add_lazy`]).

/// A font from the optional craft-fonts build input (empty unless built with `CRAFT_FONTS_DIR`).
pub struct CraftFont {
    pub family: &'static str,
    pub style: &'static str,
    /// ISO 15924 scripts the font is for, e.g. `"Jpan"`.
    pub scripts: &'static [&'static str],
    pub bytes: &'static [u8],
}

/// A craft-fonts font a web build left out of the binary (`CRAFT_FONTS_EMBED=base`, see
/// `build.rs`): what is known of the file without having it. Empty in every other build.
#[derive(Debug)]
pub struct LazyFont {
    pub family: &'static str,
    pub style: &'static str,
    /// ISO 15924 scripts the font is for, e.g. `"Kore"`.
    pub scripts: &'static [&'static str],
    /// The file's path under the font set (`fonts/carlito/Carlito-Bold.ttf`), which is also the
    /// URL, relative to the page, the web app fetches it from.
    pub path: &'static str,
    /// The names of the file's faces (family, typographic family, full name), normalised the way
    /// the font table compares them: lower case, without spaces, hyphens and underscores.
    pub names: &'static [&'static str],
    /// The characters the file maps, as sorted, disjoint, inclusive ranges.
    pub coverage: &'static [(u32, u32)],
}

include!(concat!(env!("OUT_DIR"), "/craft_fonts.rs"));

/// The key the font table lists a craft-fonts font under.
fn stem(family: &str, style: &str) -> String {
    format!("{family}-{style}").chars().filter(|c| *c != ' ').flat_map(char::to_lowercase).collect()
}

impl CraftFont {
    /// The key the font table lists this font under, like a lower-case file stem:
    /// `BIZ UDPGothic` `Regular` → `bizudpgothic-regular`.
    pub fn stem(&self) -> String {
        stem(self.family, self.style)
    }
}

impl LazyFont {
    /// The key the font table lists this font under, as [`CraftFont::stem`].
    pub fn stem(&self) -> String {
        stem(self.family, self.style)
    }

    /// Does the file map `c` to a glyph?
    pub fn covers(&self, c: char) -> bool {
        let cp = u32::from(c);
        let i = self.coverage.partition_point(|r| r.1 < cp);
        self.coverage.get(i).is_some_and(|r| r.0 <= cp)
    }

    /// Is `want` (normalised) the family or full name of one of the file's faces, as a text style
    /// may give it (`liberationsans`, `liberationsansregular`)?
    pub fn named(&self, want: &str) -> bool {
        self.names.iter().any(|n| *n == want || want.strip_suffix("regular") == Some(n))
    }
}

/// Whether `stem` is the key of a craft-fonts font of this build: embedded, or left out to be
/// fetched ([`LAZY_FONTS`]), which stands where it would if it were embedded.
pub(crate) fn is_embedded(stem: &str) -> bool {
    CRAFT_FONTS.iter().any(|f| f.stem() == stem) || crate::ttf::is_lazy_stem(stem)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal sfnt (TrueType header, no tables), made here: no font file is committed.
    static TINY_SFNT: [u8; 12] = [0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

    #[test]
    fn empty_without_craft_fonts_dir() {
        // `build.rs` and `option_env!` see the same build environment.
        if option_env!("CRAFT_FONTS_DIR").is_none_or(str::is_empty) {
            assert!(CRAFT_FONTS.is_empty());
            assert!(!is_embedded("bizudpgothic-regular"));
        }
    }

    #[test]
    fn nothing_is_left_out_of_a_native_build() {
        // `CRAFT_FONTS_EMBED=base` only applies to wasm32: every other build embeds the set.
        assert!(LAZY_FONTS.is_empty());
    }

    #[test]
    fn a_left_out_font_answers_for_its_names_and_characters() {
        let f = LazyFont {
            family: "Liberation Sans",
            style: "Bold",
            scripts: &["Latn"],
            path: "fonts/liberation-sans/LiberationSans-Bold.ttf",
            names: &["liberationsans", "liberationsansbold"],
            coverage: &[(0x20, 0x7e), (0xa0, 0xff), (0x5d0, 0x5ea)],
        };
        assert_eq!(f.stem(), "liberationsans-bold");
        for c in [' ', 'A', '~', '\u{a0}', 'ÿ', 'א', 'ת'] {
            assert!(f.covers(c), "{c:?}");
        }
        for c in ['\u{1f}', '\u{7f}', '\u{9f}', '\u{100}', '\u{5cf}', '\u{5eb}', '가', '\u{10ffff}'] {
            assert!(!f.covers(c), "{c:?}");
        }
        assert!(f.named("liberationsans") && f.named("liberationsansbold") && f.named("liberationsansregular"));
        assert!(!f.named("liberation") && !f.named("liberationsansnarrow") && !f.named("regular") && !f.named(""));
    }

    #[test]
    fn stems_are_lower_case_without_spaces() {
        let f = CraftFont { family: "BIZ UDPGothic", style: "Bold", scripts: &["Jpan"], bytes: &[] };
        assert_eq!(f.stem(), "bizudpgothic-bold");
    }

    #[test]
    fn a_static_font_is_found_by_name_and_loaded_on_use() {
        crate::ttf::register_static("cadcraftstatictest-regular", &TINY_SFNT);
        let face = crate::ttf::find("CADCraft Static Test").map(|f| f.bytes.as_slice().to_vec());
        assert_eq!(face.as_deref(), Some(&TINY_SFNT[..]));
        assert!(crate::ttf::find("cadcraftstatictest-regular.ttf").is_some());
        // It has no glyphs, so it is never a fallback face, and nothing panics.
        assert!(!crate::ttf::find("CADCraft Static Test").is_some_and(|f| f.has_glyph('A')));
        let _ = crate::ttf::fallback_for('\u{65E5}');
    }

    #[test]
    fn no_barred_family_is_embedded() {
        // AGENTS.md: no Adobe fonts. Noto Sans CJK is Source Han Sans; `build.rs` skips them.
        const BARRED: [&str; 5] = ["Source Han", "Source Serif", "Source Sans", "Noto Sans CJK", "Noto Serif CJK"];
        for f in CRAFT_FONTS {
            assert!(!BARRED.iter().any(|b| f.family.starts_with(b)), "{} is barred", f.family);
        }
    }

    #[test]
    fn embedded_fonts_load_and_cover_their_scripts() {
        // Only with CRAFT_FONTS_DIR (skips otherwise): every embedded font parses, is found by
        // its family name and has a character of its script; Japanese text gets fallback glyphs.
        for f in CRAFT_FONTS {
            let face = crate::ttf::find(&format!("{} {}", f.family, f.style));
            assert!(face.is_some(), "{} {} not found", f.family, f.style);
            let sample = match f.scripts.first().copied() {
                Some("Jpan") => '\u{3042}',
                Some("Arab") => '\u{0628}',
                Some("Thai") => '\u{0E01}',
                Some("Hang" | "Kore") => '가',
                Some("Geor") => 'ა',
                _ => 'A',
            };
            assert!(face.is_some_and(|x| x.has_glyph(sample)), "{} lacks {sample}", f.family);
        }
        if CRAFT_FONTS.iter().any(|f| f.scripts.contains(&"Jpan")) {
            let sh = crate::shape_stroke("\u{65E5}\u{672C}", 1.0, 1.0, 0.0);
            assert_eq!(sh.glyphs.len(), 2, "Japanese drawn from a fallback font");
        }
    }
}
