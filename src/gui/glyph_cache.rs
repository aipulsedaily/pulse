//! Per-glyph galley cache for the terminal grid.
//!
//! Laying out one galley per cell every frame dominates the render cost. Cells
//! are a tiny fixed alphabet (one char × bold × italic), so we lay each variant
//! out once, tint it per draw via `Shape::galley`'s fallback color, and reuse.
//! Owned by `App` (not egui memory) so it survives across frames deterministically.
//!
//! A cached galley is only valid against the font atlas it was laid out
//! into: its glyph UVs point at atlas pixels. egui throws the whole atlas
//! away and starts a fresh one when it gets ~80% full (`Fonts::begin_pass`)
//! or when the text options change. Galleys kept past that point sample
//! whatever the new atlas holds at the old UVs — garbled letters or blank
//! cells — so `validate` drops the cache whenever the atlas was rebuilt.

use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::text::{FontsView, TextOptions, VariationCoords};
use egui::text::{Galley, LayoutJob, TextFormat};
use egui::{Color32, FontId};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlyphKey {
    pub ch: char,
    pub bold: bool,
    pub italic: bool,
}

/// Past this many distinct glyphs the cache starts over. A session that has
/// printed thousands of distinct characters (CJK prose, `cat` of a binary)
/// otherwise keeps every galley it ever made alive for the app's lifetime.
const MAX_ENTRIES: usize = 16384;

pub struct GlyphCache {
    font: FontId,
    ppp: f32,
    map: HashMap<GlyphKey, Arc<Galley>>,
    /// Base char + combining marks (`e` + U+0301), keyed by a style prefix
    /// char and the cluster text (see `cluster_key`).
    clusters: HashMap<String, Arc<Galley>>,
    /// Reused lookup buffer for `clusters` (no allocation on a hit).
    key_buf: String,
    /// The atlas the cached galleys were laid out into: its fill ratio when
    /// last seen and the text options it was built with.
    atlas: Option<(f32, TextOptions)>,
}

impl Default for GlyphCache {
    fn default() -> Self {
        Self {
            font: FontId::monospace(0.0),
            ppp: 0.0,
            map: HashMap::new(),
            clusters: HashMap::new(),
            key_buf: String::new(),
            atlas: None,
        }
    }
}

/// The atlas the cache was filled from has been replaced. An atlas only
/// ever fills up (its fill ratio never drops while it lives), so a lower
/// ratio than last time means egui built a new one; so does any change of
/// text options, which always rebuilds it.
fn atlas_replaced(prev: Option<(f32, TextOptions)>, fill: f32, options: TextOptions) -> bool {
    prev.is_some_and(|(prev_fill, prev_opts)| fill < prev_fill || options != prev_opts)
}

impl GlyphCache {
    /// Drop the cache when the font or pixel density changes. Galleys are
    /// tessellated for a specific ppp; reusing stale ones triggers warnings and
    /// blurry glyphs.
    pub fn sync(&mut self, font: FontId, ppp: f32) {
        if self.font != font || self.ppp != ppp {
            self.font = font;
            self.ppp = ppp;
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.clusters.clear();
    }

    /// Call once per frame before the first lookup: drops every galley if
    /// egui rebuilt its font atlas since the last frame (see module docs).
    pub fn validate(&mut self, fonts: &FontsView<'_>) {
        let fill = fonts.font_atlas_fill_ratio();
        let options = *fonts.options();
        if atlas_replaced(self.atlas, fill, options) {
            self.clear();
        }
        self.atlas = Some((fill, options));
    }

    /// Our own lookups are what grows the atlas mid-frame (a burst of new
    /// CJK glyphs can take it from nearly empty to full in one frame), so
    /// the high-water mark is raised after every layout. Without it the
    /// mark stays at the frame-start value and a rebuilt atlas that has
    /// already climbed back past it would go unnoticed.
    fn note_fill(&mut self, fonts: &FontsView<'_>) {
        let now = fonts.font_atlas_fill_ratio();
        if let Some((fill, _)) = &mut self.atlas {
            *fill = fill.max(now);
        }
    }

    /// A hit needs no font access — the grid looks up thousands of cells a
    /// frame, and each `fonts_mut` round-trip takes the context lock.
    pub fn cached(&self, key: GlyphKey) -> Option<Arc<Galley>> {
        self.map.get(&key).cloned()
    }

    fn format(&self, bold: bool, italic: bool) -> TextFormat {
        let mut fmt = TextFormat {
            font_id: self.font.clone(),
            // PLACEHOLDER is substituted per-draw by Shape::galley's fallback.
            color: Color32::PLACEHOLDER,
            italics: italic,
            ..Default::default()
        };
        if bold {
            // Cascadia Mono is a variable font: wght 700 is real bold with the
            // identical advance width, so the grid stays aligned.
            fmt.coords = VariationCoords::new([(b"wght", 700.0f32)]);
        }
        fmt
    }

    pub fn get(&mut self, fonts: &mut FontsView<'_>, key: GlyphKey) -> Arc<Galley> {
        if let Some(g) = self.map.get(&key) {
            return g.clone();
        }
        if self.map.len() >= MAX_ENTRIES {
            self.map.clear();
        }
        let fmt = self.format(key.bold, key.italic);
        let g = fonts.layout_job(LayoutJob::single_section(key.ch.to_string(), fmt));
        self.note_fill(fonts);
        self.map.insert(key, g.clone());
        g
    }

    /// Build the cluster lookup key into `key_buf`: one style char, then the
    /// base char and its marks. Returns false when nothing in `marks` is
    /// drawable (the cell then renders as its plain base glyph).
    fn cluster_key(&mut self, key: GlyphKey, marks: &[char]) -> bool {
        self.key_buf.clear();
        self.key_buf
            .push(char::from(b'0' + u8::from(key.bold) + 2 * u8::from(key.italic)));
        self.key_buf.push(key.ch);
        let mut any = false;
        for &m in marks.iter().filter(|m| drawable_mark(**m)) {
            self.key_buf.push(m);
            any = true;
        }
        any
    }

    /// Cached lookup for a cell that carries zero-width characters; None on
    /// a miss (or when no mark is drawable — use the plain glyph then).
    pub fn cached_cluster(&mut self, key: GlyphKey, marks: &[char]) -> Option<Arc<Galley>> {
        if !self.cluster_key(key, marks) {
            return self.cached(key);
        }
        self.clusters.get(self.key_buf.as_str()).cloned()
    }

    /// A cell's base char with the combining marks the terminal stored
    /// on it (alacritty keeps them in `Cell::zerowidth`), laid out as ONE
    /// shaped run so each mark sits on its base (`e` + U+0301 = `é`).
    /// Format characters among the zero-width ones (joiners, variation
    /// selectors, bidi marks) are left out: they have no ink, and a font
    /// without them would draw a replacement box.
    pub fn get_cluster(
        &mut self,
        fonts: &mut FontsView<'_>,
        key: GlyphKey,
        marks: &[char],
    ) -> Arc<Galley> {
        if !self.cluster_key(key, marks) {
            return self.get(fonts, key);
        }
        if let Some(g) = self.clusters.get(self.key_buf.as_str()) {
            return g.clone();
        }
        if self.clusters.len() >= MAX_ENTRIES {
            self.clusters.clear();
        }
        let text: String = self.key_buf.chars().skip(1).collect();
        let fmt = self.format(key.bold, key.italic);
        let g = fonts.layout_job(LayoutJob::single_section(text, fmt));
        self.note_fill(fonts);
        self.clusters.insert(self.key_buf.clone(), g.clone());
        g
    }
}

/// A zero-width char that carries ink of its own (a combining mark), as
/// opposed to an invisible format control. Conservative: the format/
/// selector blocks are listed; everything else alacritty files as
/// zero-width is a combining mark.
pub(crate) fn drawable_mark(c: char) -> bool {
    !matches!(
        c,
        '\u{00AD}'                    // soft hyphen
        | '\u{034F}'                  // combining grapheme joiner
        | '\u{061C}'                  // arabic letter mark
        | '\u{115F}'..='\u{1160}'     // hangul fillers
        | '\u{17B4}'..='\u{17B5}'     // khmer inherent vowels
        | '\u{180B}'..='\u{180F}'     // mongolian variation selectors
        | '\u{200B}'..='\u{200F}'     // zero-width space/joiners, lrm/rlm
        | '\u{202A}'..='\u{202E}'     // bidi embeddings/overrides
        | '\u{2060}'..='\u{206F}'     // word joiner, invisible operators
        | '\u{3164}'                  // hangul filler
        | '\u{FE00}'..='\u{FE0F}'     // variation selectors (VS16 emoji)
        | '\u{FEFF}'                  // BOM / zero-width no-break space
        | '\u{FFA0}'                  // halfwidth hangul filler
        | '\u{FFF0}'..='\u{FFF8}'     // unassigned specials
        | '\u{1BCA0}'..='\u{1BCA3}'   // shorthand format controls
        | '\u{1D173}'..='\u{1D17A}'   // musical format controls
        | '\u{E0000}'..='\u{E0FFF}' // tags, variation selectors supplement
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::text::{FontDefinitions, Fonts};

    fn opts(max_texture_side: usize) -> TextOptions {
        TextOptions {
            max_texture_side,
            ..Default::default()
        }
    }

    /// A rebuilt atlas is noticed from both signals, and a growing one is not
    /// mistaken for a rebuild.
    #[test]
    fn atlas_replacement_signals() {
        let o = opts(2048);
        assert!(!atlas_replaced(None, 0.1, o), "first sighting");
        assert!(!atlas_replaced(Some((0.1, o)), 0.1, o), "unchanged");
        assert!(!atlas_replaced(Some((0.1, o)), 0.4, o), "filling up");
        assert!(atlas_replaced(Some((0.85, o)), 0.02, o), "rebuilt when full");
        assert!(atlas_replaced(Some((0.1, o)), 0.1, opts(4096)), "options changed");
    }

    /// Field shape of the bug, end to end against real epaint: within ONE
    /// frame the grid's own glyph burst fills the atlas (a screen of new
    /// CJK, here big Latin glyphs), `Fonts::begin_pass` throws it away at
    /// the next frame, and the cache must hand out a fresh galley (laid out
    /// into the NEW atlas) instead of one whose UVs point into the
    /// discarded atlas.
    #[test]
    fn galleys_are_relaid_after_the_atlas_is_rebuilt() {
        let o = opts(1024); // epaint's minimum atlas width
        let mut fonts = Fonts::new(o, FontDefinitions::default());
        fonts.begin_pass(o);
        let mut cache = GlyphCache::default();
        cache.sync(FontId::monospace(200.0), 1.0);
        let key = GlyphKey {
            ch: 'a',
            bold: false,
            italic: false,
        };
        let before = {
            let mut view = fonts.with_pixels_per_point(1.0);
            cache.validate(&view); // frame start: a nearly empty atlas
            let first = cache.get(&mut view, key);
            for ch in ('A'..='Z').chain('b'..='z').chain('0'..='9') {
                if view.font_atlas_fill_ratio() > 0.8 {
                    break;
                }
                cache.get(&mut view, GlyphKey { ch, ..key });
            }
            assert!(view.font_atlas_fill_ratio() > 0.8, "test setup: atlas full");
            first
        };
        fonts.begin_pass(o); // egui's next frame: the atlas is rebuilt here
        let mut view = fonts.with_pixels_per_point(1.0);
        // Other UI text lays out before the grid in a real frame; let the
        // fresh atlas climb past where it stood at the last frame START.
        view.layout_no_wrap("sidebar".into(), FontId::proportional(200.0), Color32::WHITE);
        cache.validate(&view);
        let after = cache.get(&mut view, key);
        assert!(
            !Arc::ptr_eq(&before, &after),
            "a galley from the discarded atlas must not be reused"
        );
        // And a steady frame keeps the cache (no needless re-layout).
        cache.validate(&view);
        assert!(Arc::ptr_eq(&after, &cache.get(&mut view, key)));
    }

    /// Combining marks are laid out WITH their base char; format controls
    /// (VS16, ZWJ) are dropped rather than drawn as replacement boxes.
    #[test]
    fn clusters_keep_marks_and_drop_format_controls() {
        let o = opts(2048);
        let mut fonts = Fonts::new(o, FontDefinitions::default());
        fonts.begin_pass(o);
        let mut cache = GlyphCache::default();
        cache.sync(FontId::monospace(14.0), 1.0);
        let mut view = fonts.with_pixels_per_point(1.0);
        cache.validate(&view);
        let e = GlyphKey {
            ch: 'e',
            bold: false,
            italic: false,
        };
        let acute = cache.get_cluster(&mut view, e, &['\u{301}']);
        assert_eq!(acute.job.text, "e\u{301}");
        let plain = cache.get(&mut view, e);
        assert!(
            (acute.size().x - plain.size().x).abs() < 0.5,
            "the mark stacks on its base, it takes no extra column: {} vs {}",
            acute.size().x,
            plain.size().x
        );
        // Only invisible format chars: the plain glyph is reused.
        let heart = GlyphKey { ch: '\u{2764}', ..e };
        let g = cache.get_cluster(&mut view, heart, &['\u{FE0F}', '\u{200D}']);
        assert_eq!(g.job.text, "\u{2764}");
        // Style is part of the key.
        let bold = cache.get_cluster(&mut view, GlyphKey { bold: true, ..e }, &['\u{301}']);
        assert!(!Arc::ptr_eq(&acute, &bold));
        assert!(Arc::ptr_eq(
            &acute,
            &cache.cached_cluster(e, &['\u{301}']).expect("cached")
        ));
    }
}
