//! Fonts a web build left out of the binary (`CRAFT_FONTS_EMBED=base`, see `build.rs`) and
//! fetches when a drawing needs them.
//!
//! The font table lists such a font under the stem it would have if embedded, knowing its names
//! and the characters it maps ([`LazyFont`]) but not its data. It is asked for the first time its
//! file would have been loaded: a text style or an MTEXT font change names it (by file stem or
//! family name), FONTALT or FONTFALLBACK names it, or it is the font the missing-glyph search
//! would have taken for a character. The web shell takes what was asked for ([`take_wanted`]),
//! fetches the files and hands them over ([`add_lazy`]): they take their place in the table, the
//! lookups answered without them are forgotten and [`super::generation`] moves, so every view
//! draws its text again and ends up as the embedded build draws it. Until then, and when a fetch
//! fails, text is drawn with what is loaded. Each file is asked for once.
//!
//! Nothing here does anything in a build that embeds the set: the list is empty.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use super::{Db, Fallback, Source};
use crate::LazyFont;

/// The largest fetched file taken for a font.
const MAX_FETCHED_BYTES: usize = 64 << 20;

/// How far a left-out font has got. A font not recorded hasn't been asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    /// Asked for: waiting to be taken by the shell, or being fetched.
    Asked,
    /// Its file is in the font table.
    Loaded,
    /// The fetch failed or the file was unusable: not asked for again.
    Failed,
}

#[derive(Default)]
struct State {
    /// By [`LazyFont::path`].
    status: HashMap<&'static str, Status>,
    /// Fonts asked for that the shell hasn't taken yet.
    queue: Vec<&'static LazyFont>,
    /// The fetched files: kept apart from the font table, which a rescan empties.
    loaded: Vec<(&'static LazyFont, Arc<Vec<u8>>)>,
    /// Fonts tests add to the build's (empty) list.
    #[cfg(test)]
    extra: Vec<&'static LazyFont>,
}

impl State {
    /// Every font the build left out.
    fn fonts(&self) -> Vec<&'static LazyFont> {
        let fonts = crate::LAZY_FONTS.iter();
        #[cfg(test)]
        let fonts = fonts.chain(self.extra.iter().copied());
        fonts.collect()
    }
}

/// Is the queue non-empty? Read every frame by the shell.
static QUEUED: AtomicBool = AtomicBool::new(false);

/// The state. Taken after the font table's lock when both are held, never before it.
fn state() -> MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default())).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Did the build leave fonts out of the binary, to be fetched when needed?
pub fn has_lazy() -> bool {
    !crate::LAZY_FONTS.is_empty()
}

/// Whether `stem` is the font table's key of a font the build left out (fetched or not).
pub(crate) fn is_lazy_stem(stem: &str) -> bool {
    if crate::LAZY_FONTS.iter().any(|f| f.stem() == stem) {
        return true;
    }
    #[cfg(test)]
    if state().extra.iter().any(|f| f.stem() == stem) {
        return true;
    }
    false
}

/// List the left-out fonts in a freshly scanned font table, as the embedded ones are: under
/// their stem, unless the user's own folders hold a font of that stem.
pub(super) fn list(db: &mut Db) {
    let state = state();
    for font in state.fonts() {
        let stem = font.stem();
        if db.user.contains(&stem) {
            continue;
        }
        let source = match state.loaded.iter().find(|(f, _)| std::ptr::eq(*f, font)) {
            Some((_, bytes)) => Source::Fetched(bytes.clone()),
            None => Source::Lazy(font),
        };
        db.paths.insert(stem, source);
    }
}

/// Ask for `font` unless it has been asked for. True while it is on its way (asked for, not yet
/// handed to [`add_lazy`]); false once its fetch has failed.
pub(super) fn want(font: &'static LazyFont) -> bool {
    let mut state = state();
    match state.status.get(font.path) {
        None => {
            state.status.insert(font.path, Status::Asked);
            state.queue.push(font);
            QUEUED.store(true, Ordering::Release);
            true
        }
        Some(status) => *status == Status::Asked,
    }
}

/// The left-out fonts asked for since the last call: the web shell fetches each
/// [`LazyFont::path`] and hands the files to [`add_lazy`]. Empty in a build that embeds the set,
/// and cheap to call every frame.
pub fn take_wanted() -> Vec<&'static LazyFont> {
    if !QUEUED.swap(false, Ordering::AcqRel) {
        return Vec::new();
    }
    std::mem::take(&mut state().queue)
}

/// Hand over the fetched files of left-out fonts: each [`LazyFont::path`] with its data, or
/// `None` when the fetch failed. Data that is not a font (a server's error page) is a failed
/// fetch too; such a font is not asked for again and text keeps the substitute it is drawn with.
/// A fetched font takes the place an embedded one would have in the font table. When anything
/// was handed over, the lookups answered so far are forgotten and [`super::generation`] moves
/// (once for the whole call, so the caller should hand over everything it fetched together):
/// views draw their text again. Returns how many fonts were added.
pub fn add_lazy(files: Vec<(&str, Option<Vec<u8>>)>) -> usize {
    // Parsed before any lock is taken.
    let files: Vec<(&str, Option<Arc<Vec<u8>>>)> = files
        .into_iter()
        .map(|(path, data)| (path, data.filter(|d| d.len() <= MAX_FETCHED_BYTES).map(Arc::new).filter(|d| !super::faces(d).is_empty())))
        .collect();
    let mut db = super::lock();
    let (mut added, mut changed) = (0, false);
    {
        let mut state = state();
        for (path, data) in files {
            let Some(font) = state.fonts().into_iter().find(|f| f.path == path) else { continue };
            if state.status.get(font.path) == Some(&Status::Loaded) {
                continue;
            }
            changed = true;
            match data {
                Some(bytes) => {
                    state.status.insert(font.path, Status::Loaded);
                    state.loaded.push((font, bytes.clone()));
                    let stem = font.stem();
                    if !db.user.contains(&stem) {
                        db.paths.insert(stem, Source::Fetched(bytes));
                    }
                    added += 1;
                }
                None => {
                    state.status.insert(font.path, Status::Failed);
                }
            }
        }
    }
    if changed {
        // A failed fetch moves the generation too: the names that waited for the font are now
        // looked up past it, which may find another face.
        db.resolved.clear();
        db.fallback = Fallback::default();
        drop(db);
        super::GENERATION.fetch_add(1, Ordering::Relaxed);
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ttf;

    /// The tests share the process-wide font table and queue: one at a time.
    fn serial() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// One test at a time, and when it ends the font table is as it found it: the fonts it left
    /// out or registered (all named `lazytest…`) are gone, so the other tests of the crate, which
    /// share the table, search the installed fonts only.
    struct Alone(#[allow(dead_code)] MutexGuard<'static, ()>);

    fn alone() -> Alone {
        Alone(serial())
    }

    impl Drop for Alone {
        fn drop(&mut self) {
            let mut db = ttf::lock();
            let mut state = state();
            state.extra.clear();
            state.status.clear();
            state.loaded.retain(|(f, _)| !f.stem().starts_with("lazytest"));
            state.queue.retain(|f| !f.stem().starts_with("lazytest"));
            db.paths.retain(|stem, _| !stem.starts_with("lazytest"));
            db.files.retain(|stem, _| !stem.starts_with("lazytest"));
            db.registered.retain(|stem| !stem.starts_with("lazytest"));
            db.resolved.clear();
            db.fallback = Fallback::default();
        }
    }

    /// A font file of the fork's font set (the only font files in the repository), read as the
    /// web shell would fetch it.
    fn set_file(path: &str) -> Vec<u8> {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ppm/fonts-ko").join(path);
        std::fs::read(&file).unwrap_or_else(|e| panic!("{}: {e}", file.display()))
    }

    /// The character ranges `data` maps, as `build.rs` writes them.
    fn coverage(data: &[u8]) -> &'static [(u32, u32)] {
        use skrifa::MetadataProvider;
        let font = skrifa::FontRef::new(data).expect("a font");
        let mut points: Vec<u32> = font.charmap().mappings().map(|(cp, _)| cp).collect();
        points.sort_unstable();
        points.dedup();
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        for cp in points {
            match ranges.last_mut() {
                Some(last) if last.1 + 1 == cp => last.1 = cp,
                _ => ranges.push((cp, cp)),
            }
        }
        ranges.leak()
    }

    /// List a left-out font the way the build's own are listed. The family is made up, so no
    /// installed font answers for it; the file behind it is `path` of the font set.
    fn leave_out(family: &'static str, style: &'static str, path: &'static str, names: &'static [&'static str]) -> &'static LazyFont {
        let font: &'static LazyFont =
            Box::leak(Box::new(LazyFont { family, style, scripts: &["Latn"], path, names, coverage: coverage(&set_file(path)) }));
        let mut db = ttf::lock();
        state().extra.push(font);
        db.paths.insert(font.stem(), Source::Lazy(font));
        db.resolved.clear();
        db.fallback = Fallback::default();
        font
    }

    fn status(font: &LazyFont) -> Option<Status> {
        state().status.get(font.path).copied()
    }

    /// Was `font` asked for and not yet taken? (Other tests' fonts may sit in the queue too.)
    fn queued(font: &LazyFont) -> bool {
        state().queue.iter().any(|f| std::ptr::eq(*f, font))
    }

    #[test]
    fn a_named_left_out_font_is_asked_for_once_and_drawn_when_it_arrives() {
        let _alone = alone();
        const PATH: &str = "fonts/caladea/Caladea-Regular.ttf";
        let font = leave_out("Lazytest Alpha", "Regular", PATH, &["lazytestalpha", "lazytestalpharegular"]);
        assert!(ttf::installed().iter().any(|f| f.name == "lazytestalpha-regular"), "listed like an embedded font");
        assert!(ttf::installed_font_path("lazytestalpha-regular").is_none());
        assert!(status(font).is_none(), "nothing is asked for until text needs it");

        // By family name (the `…-regular` stem), until it arrives the style draws with its substitute.
        assert!(ttf::find("Lazytest Alpha").is_none());
        assert!(!crate::TextFont::resolve("Lazytest Alpha").is_outline());
        assert_eq!(status(font), Some(Status::Asked));
        assert!(queued(font));
        let wanted = take_wanted();
        assert!(wanted.iter().any(|f| std::ptr::eq(*f, font)));
        // Asked again (every frame draws the text): not queued a second time.
        ttf::lock().resolved.clear();
        assert!(ttf::find("lazytestalpha-regular.ttf").is_none());
        assert!(!queued(font));

        let before = ttf::generation();
        assert_eq!(add_lazy(vec![(PATH, Some(set_file(PATH)))]), 1);
        assert!(ttf::generation() > before, "views draw their text again");
        assert_eq!(status(font), Some(Status::Loaded));
        let face = ttf::find("Lazytest Alpha").expect("found once fetched");
        assert!(face.has_glyph('A'));
        assert!(crate::TextFont::resolve("lazytestalpha-regular.ttf").is_outline());
        // Handed over again: nothing is added.
        assert_eq!(add_lazy(vec![(PATH, Some(set_file(PATH)))]), 0);
        assert_eq!(status(font), Some(Status::Loaded));
        // A rescan (a new font folder) keeps the fetched font.
        ttf::rescan();
        assert!(ttf::find("Lazytest Alpha").is_some());
        assert!(!queued(font));
    }

    #[test]
    fn a_family_search_asks_only_for_the_file_that_has_the_family() {
        let _alone = alone();
        // Stems that share a long prefix with the wanted name; only one file holds the family.
        let regular =
            leave_out("Lazytest Beta Sans", "Regular", "fonts/caladea/Caladea-Italic.ttf", &["lazytestbetagrotesk", "lazytestbetagroteskregular"]);
        let serif = leave_out("Lazytest Beta Serif", "Regular", "fonts/caladea/Caladea-Bold.ttf", &["lazytestbetaserif"]);
        assert!(ttf::find("Lazytest Beta Grotesk").is_none());
        assert_eq!(status(regular), Some(Status::Asked), "found by the name inside the file");
        assert_eq!(status(serif), None, "a neighbour is not fetched to read its names");
        // A name no left-out font has asks for nothing.
        assert!(ttf::find("Lazytest Beta Mono").is_none());
        assert_eq!(status(serif), None);
    }

    #[test]
    fn a_failed_fetch_keeps_the_substitute_and_is_not_repeated() {
        let _alone = alone();
        const PATH: &str = "fonts/caladea/Caladea-BoldItalic.ttf";
        let font = leave_out("Lazytest Gamma", "Regular", PATH, &["lazytestgamma"]);
        assert!(ttf::find("Lazytest Gamma").is_none());
        assert_eq!(status(font), Some(Status::Asked));
        // A server's error page instead of the font.
        let before = ttf::generation();
        assert_eq!(add_lazy(vec![(PATH, Some(b"<!DOCTYPE html><html><body>Not Found</body></html>".to_vec()))]), 0);
        assert_eq!(status(font), Some(Status::Failed));
        assert!(ttf::generation() > before);
        take_wanted();
        assert!(ttf::find("Lazytest Gamma").is_none());
        assert!(!crate::TextFont::resolve("Lazytest Gamma").is_outline());
        assert!(!queued(font), "not asked for again");
        // Neither is one whose fetch itself failed, nor a path the build doesn't know.
        const OTHER: &str = "fonts/liberation-mono/LiberationMono-Italic.ttf";
        let other = leave_out("Lazytest Delta", "Regular", OTHER, &["lazytestdelta"]);
        assert!(ttf::find("Lazytest Delta").is_none());
        assert_eq!(add_lazy(vec![(OTHER, None), ("fonts/unknown/Unknown.ttf", Some(set_file(OTHER)))]), 0);
        assert_eq!(status(other), Some(Status::Failed));
        assert!(ttf::find("Lazytest Delta").is_none());
    }

    #[test]
    fn a_registered_font_of_the_same_name_takes_the_place_of_a_left_out_one() {
        let _alone = alone();
        let font = leave_out("Lazytest Epsilon", "Regular", "fonts/liberation-mono/LiberationMono-Bold.ttf", &["lazytestepsilon"]);
        // The host page sent the font itself (`cadcraft:add-fonts`).
        ttf::register("lazytestepsilon-regular", set_file("fonts/caladea/Caladea-Regular.ttf"));
        assert!(ttf::find("Lazytest Epsilon").is_some());
        assert_eq!(status(font), None, "nothing is fetched");
    }

    #[test]
    fn the_missing_glyph_search_asks_for_the_left_out_font_that_would_have_drawn_the_character() {
        let _alone = alone();
        const PATH: &str = "fonts/liberation-sans/LiberationSans-Regular.ttf";
        let data = set_file(PATH);
        let ahead = leave_out("Lazytest Zeta", "Regular", PATH, &["lazytestzeta"]);
        let behind = leave_out("Lazytest Eta", "Regular", "fonts/liberation-serif/LiberationSerif-Regular.ttf", &["lazytesteta"]);
        assert!(ahead.covers('A') && behind.covers('A') && !ahead.covers('가'));
        // The search order is set by hand (the real one depends on the installed fonts): a
        // left-out font, a loaded one that has Latin letters only, another left-out font.
        let order = || Fallback {
            order: Some(vec!["lazytestzeta-regular".into(), "lazytest-loaded".into(), "lazytesteta-regular".into()]),
            ..Fallback::default()
        };
        {
            let mut db = ttf::lock();
            db.files.insert("lazytest-loaded".into(), Arc::new(set_file("fonts/caladea/Caladea-Regular.ttf")));
            db.fallback = order();
            // A character no font of the order has: nothing is asked for.
            assert_eq!(db.search_fallback('가'), None);
            assert_eq!((status(ahead), status(behind)), (None, None));
            // A character the loaded font draws: with the set embedded, the font ahead of it would
            // have drawn it, so that one is asked for; the one behind it is not.
            let found = db.search_fallback('A').expect("the loaded font has it");
            assert_eq!(db.fallback.places.get(found), Some(&1));
            assert_eq!((status(ahead), status(behind)), (Some(Status::Asked), None));
            // The other tests of the crate search the real order.
            db.fallback = Fallback::default();
        }
        assert!(take_wanted().iter().any(|f| std::ptr::eq(*f, ahead)));
        // Fetched, it is the face the search takes.
        let before = ttf::generation();
        assert_eq!(add_lazy(vec![(PATH, Some(data.clone()))]), 1);
        assert!(ttf::generation() > before, "views draw their text again");
        let mut db = ttf::lock();
        db.fallback = order();
        let found = db.search_fallback('A').expect("the fetched font has it");
        assert_eq!(db.fallback.places.get(found), Some(&0));
        assert_eq!(db.fallback.faces.get(found).map(|f| f.bytes.len()), Some(data.len()));
        assert_eq!(status(behind), None);
        db.fallback = Fallback::default();
    }
}
