//! The font the editor's own text is drawn in: the bundled one, exactly as
//! libgui draws it, with everything it lacks — a Hindi caption in the list,
//! a file with a Chinese name — shaped and drawn by the engine's text
//! system, in the fonts titles get.

use libgui::{FontRasterizer, FontdueRasterizer, GlyphBitmap, LineMetrics, ShapedGlyph, Vec2};

/// Marks a string to be drawn in the font family it names (the font menu
/// shows each family in its own letters). No text holds this: it is not a
/// character.
const OWN_FACE: char = '\u{10FFFE}';

/// `family`, to be drawn in its own letters.
pub(crate) fn in_own_face(family: &str) -> String {
    format!("{OWN_FACE}{family}")
}

pub struct UiFont {
    bundled: FontdueRasterizer,
}

/// The editor's font, for the window's `Ui`. `bytes`: the bundled font.
pub fn ui_font(bytes: &[u8]) -> Box<dyn FontRasterizer> {
    Box::new(UiFont { bundled: FontdueRasterizer::from_bytes(bytes).expect("the bundled font") })
}

impl UiFont {
    /// Shape by turns with the bundled font and, for what it lacks, others.
    fn runs(&self, text: &str, px: f32, rtl: bool, out: &mut Vec<ShapedGlyph>) {
        let mut start = 0;
        let mut other: Option<bool> = None;
        for (byte, ch) in text.char_indices() {
            // Spaces and marks stay with what they follow.
            let want = match other {
                Some(o) if ch.is_whitespace() || ve_engine::text::invisible(ch) => o,
                _ => !ve_engine::text::bundled_has(ch),
            };
            if other.is_some_and(|o| o != want) {
                self.run(&text[start..byte], start, px, rtl, other == Some(true), out);
                start = byte;
            }
            other = Some(want);
        }
        self.run(&text[start..], start, px, rtl, other == Some(true), out);
    }

    fn run(&self, text: &str, at: usize, px: f32, rtl: bool, other: bool, out: &mut Vec<ShapedGlyph>) {
        let from = out.len();
        match (other, rtl) {
            (true, _) => shape_in(text, ve_engine::text::BUNDLED, px, out),
            (false, true) => self.bundled.shape_rtl(text, px, out),
            (false, false) => self.bundled.shape(text, px, out),
        }
        for g in &mut out[from..] {
            g.cluster += at as u32;
        }
    }
}

fn shape_in(text: &str, family: &str, px: f32, out: &mut Vec<ShapedGlyph>) {
    out.extend(ve_engine::text::shape(text, family, px).into_iter().map(|g| ShapedGlyph {
        glyph: g.id as u32,
        // (0 is the bundled font.)
        face: g.face.0.saturating_add(1),
        cluster: g.cluster,
        advance: g.advance,
        offset: Vec2::new(g.x, g.y),
    }));
}

impl FontRasterizer for UiFont {
    fn line_metrics(&self, px: f32) -> LineMetrics {
        self.bundled.line_metrics(px)
    }

    fn shape(&self, text: &str, px: f32, out: &mut Vec<ShapedGlyph>) {
        if let Some(family) = text.strip_prefix(OWN_FACE) {
            shape_in(family, family, px, out);
            for g in out {
                g.cluster += OWN_FACE.len_utf8() as u32;
            }
        } else if text.is_ascii() {
            self.bundled.shape(text, px, out);
        } else {
            self.runs(text, px, false, out);
        }
    }

    fn shape_rtl(&self, text: &str, px: f32, out: &mut Vec<ShapedGlyph>) {
        self.runs(text, px, true, out);
    }

    fn rasterize(&self, face: u16, glyph: u32, px: f32) -> GlyphBitmap {
        use ve_engine::text::{FaceId, Pixels};
        let Some(face) = face.checked_sub(1) else { return self.bundled.rasterize(0, glyph, px) };
        let Some(i) = ve_engine::text::rasterize(FaceId(face), glyph as u16, px, 0.0, 0.0) else { return GlyphBitmap::default() };
        let coverage = match i.pixels {
            Pixels::Mask(m) => m,
            // The interface draws letters in one colour: an emoji becomes its
            // light and dark.
            Pixels::Color(c) => c.as_chunks::<4>().0.iter().map(|p| ((p[0] as u32 * 54 + p[1] as u32 * 183 + p[2] as u32 * 19) / 256 * 3 / 4 + p[3] as u32 / 4).min(255) as u8).collect(),
        };
        GlyphBitmap { width: i.width, height: i.height, left: i.left as f32, bottom: (i.top - i.height as i32) as f32, coverage }
    }
}
