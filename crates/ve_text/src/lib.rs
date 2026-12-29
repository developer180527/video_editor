//! Text in any script.
//!
//! Titles and captions are written in every language there is, and drawing
//! them is more than one picture per letter: Hindi reorders and joins its
//! letters, Arabic runs right to left and changes their shapes, Thai has no
//! spaces to break lines at, and no one font has them all. This crate takes a
//! string and a [`Style`] and says which glyphs of which fonts go where
//! ([`lay_out`]), and draws a glyph ([`rasterize`]).
//!
//! The fonts are the one built into the app ([`BUNDLED`], the same on every
//! machine), the system's, and those the user has added ([`add_font`]).
//! Letters the chosen font lacks come from another one: the bundled font,
//! then the one the system suggests for the script, then any that has them.
//!
//! Finding the system's fonts takes a fraction of a second, so it happens
//! once, when something first needs them or ahead of time with [`warm`]; text
//! the bundled font can show by itself never waits for it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};

use fontique::{Blob, Collection, CollectionOptions, FontInfoOverride, SourceCache};
use parley::{
    FontContext, FontFamily, FontFamilyName, FontStyle, FontWeight, Language, Layout, LayoutContext, OverflowWrap, PositionedLayoutItem, StyleProperty,
};
use swash::scale::{image::Content, Render, ScaleContext, Source, StrikeWith};
use swash::zeno::{Angle, Transform, Vector};

/// The family built into the app: Inter (SIL Open Font License 1.1, from
/// libgui). An app that ships this must ship
/// `third_party/libgui/assets/Inter-OFL.txt` with it.
pub const BUNDLED: &str = "Inter";
static BUNDLED_DATA: &[u8] = include_bytes!("../../../third_party/libgui/assets/Inter.ttf");
/// What the bundled font is registered as, so that a copy of Inter installed
/// on this machine is never mistaken for it (a project looks the same
/// everywhere).
const BUNDLED_AS: &str = "VE Bundled Inter";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    Left,
    #[default]
    Center,
    Right,
}

/// How to set a piece of text. Lengths are in whatever unit the caller lays
/// out in (sequence pixels); glyphs are drawn at any scale of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    /// A font family; [`BUNDLED`] when empty, or not on this machine.
    pub family: String,
    /// 100 (thin) to 900 (black); 400 is regular, 700 bold.
    pub weight: u16,
    pub italic: bool,
    pub size: f32,
    /// Extra space between letters.
    pub tracking: f32,
    /// Line spacing, as a multiple of the font's own.
    pub leading: f32,
    /// Break lines longer than this.
    pub wrap: Option<f32>,
    pub align: Align,
    /// A language tag, which decides how some letters are drawn (Chinese and
    /// Japanese share characters but not their shapes). Guessed when empty.
    pub language: String,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            family: BUNDLED.into(),
            weight: 400,
            italic: false,
            size: 16.0,
            tracking: 0.0,
            leading: 1.0,
            wrap: None,
            align: Align::Left,
            language: String::new(),
        }
    }
}

/// A font as a glyph needs it: a file's face, at its variations, thickened
/// or slanted if the family has no such face. Lasts as long as the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FaceId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Glyph {
    pub face: FaceId,
    pub id: u16,
    /// The pen: on the baseline, y down, from the block's top left.
    pub x: f32,
    pub y: f32,
}

/// Text laid out: its glyphs in a block of this size.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Block {
    pub width: f32,
    pub height: f32,
    pub glyphs: Vec<Glyph>,
    /// How many lines it takes.
    pub lines: usize,
    /// Letters no font on this machine has (drawn as boxes).
    pub missing: Vec<char>,
}

/// A drawn glyph. `left` and `top` place it from the pen: `top` up from the
/// baseline.
#[derive(Clone, Debug)]
pub struct Image {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
}

#[derive(Clone, Debug)]
pub enum Pixels {
    /// Coverage, one byte a pixel.
    Mask(Vec<u8>),
    /// Premultiplied RGBA: a colour emoji.
    Color(Vec<u8>),
}

// ---- fonts ------------------------------------------------------------------

/// A face in use. Kept for good: there are only as many as text has used.
#[derive(Clone)]
struct Face {
    data: Blob<u8>,
    index: u32,
    coords: Arc<[i16]>,
    embolden: bool,
    skew: Option<f32>,
}

static FACES: Mutex<Vec<Face>> = Mutex::new(Vec::new());

/// `f`'s id. (`None` past 65 535 faces, which no text reaches.)
fn face_id(f: Face) -> Option<FaceId> {
    let mut all = lock(&FACES);
    let same = |g: &Face| g.data.id() == f.data.id() && g.index == f.index && g.coords == f.coords && g.embolden == f.embolden && g.skew == f.skew;
    let i = all.iter().position(same).unwrap_or_else(|| {
        all.push(f);
        all.len() - 1
    });
    u16::try_from(i).ok().map(FaceId)
}

/// A poisoned lock is still a good font table: a panic in one title must not
/// take every later one with it.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

struct Engine {
    fonts: FontContext,
    layouts: LayoutContext<()>,
    /// Families found to have letters nothing suggested, by letter.
    found: HashMap<char, Option<String>>,
}

impl Engine {
    fn new(system: bool) -> Engine {
        let mut collection = Collection::new(CollectionOptions { shared: false, system_fonts: system });
        let named = FontInfoOverride { family_name: Some(BUNDLED_AS), ..Default::default() };
        collection.register_fonts(Blob::new(Arc::new(BUNDLED_DATA)), Some(named));
        Engine { fonts: FontContext { collection, source_cache: SourceCache::default() }, layouts: LayoutContext::new(), found: HashMap::new() }
    }

    /// A family with `ch`, whoever suggests it or not.
    fn family_with(&mut self, ch: char) -> Option<String> {
        if let Some(known) = self.found.get(&ch) {
            return known.clone();
        }
        let ids: Vec<_> = self.fonts.collection.family_ids().collect();
        let mut hit = None;
        for id in ids {
            let Some(family) = self.fonts.collection.family(id) else { continue };
            let Some(font) = family.default_font() else { continue };
            let Some(data) = font.load(Some(&mut self.fonts.source_cache)) else { continue };
            let has = font.charmap_index().charmap(data.as_ref()).and_then(|m| m.map(ch)).is_some_and(|g| g != 0);
            // (The last-resort font has a box for everything.)
            if has && !family.name().contains("LastResort") && draws(&data, font.index(), ch) {
                hit = Some(family.name().to_string());
                break;
            }
        }
        self.found.insert(ch, hit.clone());
        hit
    }
}

/// Whether the font has a picture for `ch` that can be drawn here (Apple's
/// newest Chinese fonts keep theirs in a form nobody else reads).
fn draws(data: &Blob<u8>, index: u32, ch: char) -> bool {
    let Some(font) = swash::FontRef::from_index(data.as_ref(), index as usize) else { return false };
    let g = font.charmap().map(ch);
    SCALER.with_borrow_mut(|s| {
        let mut scaler = s.builder(font).size(32.0).build();
        Render::new(&SOURCES).render(&mut scaler, g).is_some_and(|i| i.placement.width > 0)
    })
}

static PLAIN: LazyLock<Mutex<Engine>> = LazyLock::new(|| Mutex::new(Engine::new(false)));
static SYSTEM: OnceLock<Mutex<Engine>> = OnceLock::new();
/// Fonts added before the system's were read.
static ADDED: Mutex<Vec<Blob<u8>>> = Mutex::new(Vec::new());
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn system() -> &'static Mutex<Engine> {
    SYSTEM.get_or_init(|| {
        let mut e = Engine::new(true);
        for font in lock(&ADDED).iter() {
            e.fonts.collection.register_fonts(font.clone(), None);
        }
        Mutex::new(e)
    })
}

/// Read the system's fonts now, on a thread of its own; `ready` is called
/// when they are there. Once: later calls do nothing.
pub fn warm(ready: impl FnOnce() + Send + 'static) {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Ordering::Relaxed) {
        let _ = std::thread::Builder::new().name("ve-fonts".into()).spawn(move || {
            system();
            ready();
        });
    }
}

/// Counts the changes to what fonts there are: pictures of text made under
/// another number may look different now.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// Add a font file's fonts to those there are. Returns the families in it;
/// `None` if it is no font this app can read.
pub fn add_font(bytes: Vec<u8>) -> Option<Vec<String>> {
    let blob = Blob::new(Arc::new(bytes));
    let mut look = Collection::new(CollectionOptions { shared: false, system_fonts: false });
    let mut names: Vec<String> = Vec::new();
    for (id, _) in look.register_fonts(blob.clone(), None) {
        names.extend(look.family_name(id).map(String::from));
    }
    names.dedup();
    if names.is_empty() {
        return None;
    }
    // In one place or the other, whichever way a load going on falls.
    let mut added = lock(&ADDED);
    added.push(blob.clone());
    if let Some(s) = SYSTEM.get() {
        let mut e = lock(s);
        e.fonts.collection.register_fonts(blob, None);
        e.found.clear();
    }
    drop(added);
    GENERATION.fetch_add(1, Ordering::Relaxed);
    Some(names)
}

/// Every family there is, by name. `None` while the system's are being read
/// (see [`warm`]): this never waits.
pub fn families() -> Option<Arc<Vec<String>>> {
    static NAMES: Mutex<Option<(u64, Arc<Vec<String>>)>> = Mutex::new(None);
    let now = generation();
    let mut names = lock(&NAMES);
    if let Some((_, n)) = names.as_ref().filter(|(g, _)| *g == now) {
        return Some(n.clone());
    }
    let mut e = lock(SYSTEM.get()?);
    // A dot marks the system's own (".SF NS"): not for choosing.
    // By id: a family is listed under its name in every language it has one.
    let ids: std::collections::HashSet<_> = e.fonts.collection.family_ids().collect();
    let names_of = ids.into_iter().filter_map(|id| e.fonts.collection.family_name(id).map(String::from));
    let mut v: Vec<String> = names_of.filter(|n| !n.starts_with('.') && n != BUNDLED_AS && n != BUNDLED).collect();
    v.push(BUNDLED.into());
    v.sort_by_key(|n| n.to_lowercase());
    v.dedup();
    let v = Arc::new(v);
    *names = Some((now, v.clone()));
    Some(v)
}

/// Whether text in `family` will be in it, rather than in a stand-in.
/// (Yes while the system's fonts are still being read.)
pub fn has_family(family: &str) -> bool {
    family.is_empty() || family == BUNDLED || SYSTEM.get().is_none_or(|s| lock(s).fonts.collection.family_id(family).is_some())
}

/// A family's look: a weight, upright or italic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Look {
    pub weight: u16,
    pub italic: bool,
}

impl Look {
    pub const REGULAR: Look = Look { weight: 400, italic: false };

    /// "Semibold Italic".
    pub fn name(self) -> String {
        let w = match self.weight {
            0..=149 => "Thin",
            150..=249 => "Extra Light",
            250..=349 => "Light",
            350..=449 => "Regular",
            450..=549 => "Medium",
            550..=649 => "Semibold",
            650..=749 => "Bold",
            750..=849 => "Extra Bold",
            _ => "Black",
        };
        match (w, self.italic) {
            ("Regular", true) => "Italic".into(),
            (w, true) => format!("{w} Italic"),
            (w, false) => w.into(),
        }
    }
}

/// The looks `family` comes in, light to black, with the usual four always
/// among them: one the family has no face for is made from another.
pub fn looks(family: &str) -> Vec<Look> {
    let mut v: Vec<Look> = Vec::new();
    let bundled = family.is_empty() || family == BUNDLED;
    let engine = if bundled { Some(&*PLAIN) } else { SYSTEM.get() };
    let info = engine.and_then(|e| lock(e).fonts.collection.family_by_name(if bundled { BUNDLED_AS } else { family }));
    for f in info.iter().flat_map(|i| i.fonts()) {
        // (Condensed and wide faces are not offered: only the normal width.)
        if (f.width().percentage() - 100.0).abs() > 1.0 && !f.has_width_axis() {
            continue;
        }
        let italic = f.style() != FontStyle::Normal;
        let axis = f.axes().iter().find(|a| a.tag.to_be_bytes() == *b"wght");
        let weights: Vec<u16> = match axis {
            Some(a) => (1..=9).map(|w| w * 100).filter(|w| (a.min..=a.max).contains(&(*w as f32))).collect(),
            None => vec![((f.weight().value() / 50.0).round() * 50.0) as u16],
        };
        for weight in weights {
            v.push(Look { weight, italic });
            if f.has_italic_axis() || f.has_slant_axis() {
                v.push(Look { weight, italic: true });
            }
        }
    }
    v.extend([Look::REGULAR, Look { weight: 700, italic: false }, Look { weight: 400, italic: true }, Look { weight: 700, italic: true }]);
    v.sort_by_key(|l| (l.italic, l.weight));
    v.dedup_by_key(|l| l.name());
    v
}

/// Whether the bundled font can show `ch` by itself.
pub fn bundled_has(ch: char) -> bool {
    static FONT: LazyLock<swash::FontRef<'static>> = LazyLock::new(|| swash::FontRef::from_index(BUNDLED_DATA, 0).expect("Inter.ttf"));
    invisible(ch) || ch.is_whitespace() || FONT.charmap().map(ch) != 0
}

/// Characters that steer text without showing: joiners, directions, the BOM.
pub fn invisible(ch: char) -> bool {
    ch.is_control() || matches!(ch, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

/// The language text is in, where its letters say so and it matters.
fn guess(text: &str) -> Option<&'static str> {
    text.chars().find_map(|c| match c {
        '\u{3040}'..='\u{30ff}' | '\u{31f0}'..='\u{31ff}' => Some("ja"),
        '\u{1100}'..='\u{11ff}' | '\u{3130}'..='\u{318f}' | '\u{ac00}'..='\u{d7af}' => Some("ko"),
        _ => None,
    })
}

// ---- layout -----------------------------------------------------------------

/// Set `text` in `style`.
pub fn lay_out(text: &str, style: &Style) -> Block {
    let bundled = style.family.is_empty() || style.family == BUNDLED;
    if bundled && text.chars().all(bundled_has) {
        return lock(&PLAIN).lay_out(text, style, &[]);
    }
    let mut e = lock(system());
    let first = e.lay_out(text, style, &[]);
    if first.missing.is_empty() {
        return first;
    }
    // Nothing suggested had these letters: look for a font that does.
    let mut more: Vec<String> = Vec::new();
    for ch in &first.missing {
        if let Some(f) = e.family_with(*ch).filter(|f| !more.contains(f)) {
            more.push(f);
        }
    }
    if more.is_empty() { first } else { e.lay_out(text, style, &more) }
}

/// The letters of `text` (the first few) that no font on this machine has.
pub fn missing(text: &str) -> Vec<char> {
    let mut letters: Vec<char> = text.chars().filter(|c| !bundled_has(*c)).collect();
    letters.sort_unstable();
    letters.dedup();
    if letters.is_empty() {
        return letters;
    }
    // Apart, so that none leans on its neighbour.
    let apart: Vec<String> = letters.iter().map(|c| c.to_string()).collect();
    let mut m = lay_out(&apart.join(" "), &Style::default()).missing;
    m.truncate(8);
    m
}

impl Engine {
    fn build(&mut self, text: &str, style: &Style, more: &[String]) -> Layout<()> {
        let bundled = style.family.is_empty() || style.family == BUNDLED;
        let mut families: Vec<FontFamilyName<'_>> = Vec::new();
        if !bundled {
            families.push(FontFamilyName::Named(style.family.as_str().into()));
        }
        families.push(FontFamilyName::Named(BUNDLED_AS.into()));
        families.extend(more.iter().map(|f| FontFamilyName::Named(f.as_str().into())));
        let language = if style.language.trim().is_empty() { guess(text) } else { Some(style.language.trim()) };
        let mut b = self.layouts.ranged_builder(&mut self.fonts, text, 1.0, false);
        b.push_default(StyleProperty::FontFamily(FontFamily::List(families.into())));
        b.push_default(StyleProperty::FontSize(style.size.max(0.01)));
        b.push_default(StyleProperty::FontWeight(FontWeight::new(style.weight.clamp(1, 1000) as f32)));
        b.push_default(StyleProperty::FontStyle(if style.italic { FontStyle::Italic } else { FontStyle::Normal }));
        b.push_default(StyleProperty::LetterSpacing(style.tracking));
        b.push_default(StyleProperty::OverflowWrap(OverflowWrap::Anywhere));
        b.push_default(StyleProperty::Locale(language.and_then(|l| Language::parse(l).ok())));
        b.build(text)
    }

    fn lay_out(&mut self, text: &str, style: &Style, more: &[String]) -> Block {
        // Lines, each with its glyphs from x 0 on the baseline.
        struct Line {
            glyphs: Vec<Glyph>,
            width: f32,
            ascent: f32,
            descent: f32,
            gap: f32,
        }
        let mut lines: Vec<Line> = Vec::new();
        let mut missing: Vec<char> = Vec::new();
        for paragraph in text.split('\n') {
            let mut l = self.build(paragraph, style, more);
            break_evenly(&mut l, style.wrap);
            let root = l.root_span_metrics();
            for line in l.lines() {
                let m = line.metrics();
                let (mut ascent, mut descent, mut gap) = root.as_ref().map_or((0.0f32, 0.0f32, 0.0f32), |r| (r.ascent, r.descent, 0.0));
                let mut glyphs = Vec::new();
                // Spaces hang past a line's end: on the left, right to left.
                let hang = if l.is_rtl() { m.hanging_advance } else { 0.0 };
                let shift = -(m.offset + hang);
                for item in line.items() {
                    let PositionedLayoutItem::GlyphRun(run) = item else { continue };
                    let r = run.run();
                    let fm = r.font_metrics();
                    ascent = ascent.max(fm.ascent);
                    descent = descent.max(fm.descent);
                    gap = gap.max(fm.leading);
                    let font = r.font();
                    let synth = r.synthesis();
                    let coords: Vec<i16> = r.normalized_coords().iter().map(|c| c.to_bits()).collect();
                    let face = Face { data: font.data.clone(), index: font.index, coords: coords.into(), embolden: synth.embolden(), skew: synth.skew() };
                    let Some(face) = face_id(face) else { continue };
                    for g in run.positioned_glyphs() {
                        glyphs.push(Glyph { face, id: g.id as u16, x: g.x + shift, y: g.y - run.baseline() });
                    }
                    for c in r.clusters().filter(|c| c.glyphs().any(|g| g.id == 0)) {
                        let lost = paragraph.get(c.text_range()).unwrap_or_default().chars().filter(|c| !invisible(*c) && !c.is_whitespace());
                        for ch in lost {
                            if !missing.contains(&ch) {
                                missing.push(ch);
                            }
                        }
                    }
                }
                let width = (m.advance - m.hanging_advance - if m.advance > 0.0 { style.tracking } else { 0.0 }).max(0.0);
                lines.push(Line { glyphs, width, ascent, descent, gap });
            }
        }
        let width = lines.iter().map(|l| l.width).fold(0.0, f32::max);
        let mut out = Block { width, lines: lines.len(), missing, ..Default::default() };
        let mut baseline = 0.0;
        let mut below = 0.0;
        for (i, l) in lines.iter().enumerate() {
            baseline += if i == 0 { l.ascent } else { (below + l.ascent) * style.leading };
            below = l.descent + l.gap;
            let x = match style.align {
                Align::Left => 0.0,
                Align::Center => (width - l.width) / 2.0,
                Align::Right => width - l.width,
            };
            out.glyphs.extend(l.glyphs.iter().map(|g| Glyph { x: g.x + x, y: g.y + baseline, ..*g }));
            out.height = baseline + l.descent;
        }
        out
    }
}

/// Break `l` into as few lines as fit in `limit`, of much the same length:
/// two even lines read better than a full one and a word.
fn break_evenly(l: &mut Layout<()>, limit: Option<f32>) {
    l.break_all_lines(limit);
    let (Some(limit), n) = (limit, l.len()) else { return };
    if n < 2 {
        return;
    }
    // The narrowest limit that takes no more lines.
    let (mut lo, mut hi) = (limit / n as f32, limit);
    for _ in 0..8 {
        let mid = (lo + hi) / 2.0;
        l.break_all_lines(Some(mid));
        // (Not by cutting words, which makes room without breaking a line.)
        if l.len() <= n && l.calculate_content_widths().min <= limit.max(mid) && fits(l, mid) {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    l.break_all_lines(Some(hi));
}

fn fits(l: &Layout<()>, limit: f32) -> bool {
    use parley::layout::BreakReason;
    l.lines().all(|line| line.metrics().advance - line.metrics().hanging_advance <= limit + 0.01 && line.break_reason() != BreakReason::Emergency)
}

/// A glyph of a run shaped on its own, for a text system that places lines
/// itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shaped {
    pub face: FaceId,
    pub id: u16,
    /// The byte of the text its cluster starts at.
    pub cluster: u32,
    pub advance: f32,
    /// From the pen, y down.
    pub x: f32,
    pub y: f32,
}

/// Shape `text`, all in one direction, in `family` (or whatever has its
/// letters): its glyphs in the order of the text, right to left too.
pub fn shape(text: &str, family: &str, size: f32) -> Vec<Shaped> {
    let style = Style { family: family.into(), size, ..Default::default() };
    let mut e = lock(system());
    let mut l = e.build(text, &style, &[]);
    l.break_all_lines(None);
    let lost = l.lines().flat_map(|l| l.runs()).flat_map(|r| r.clusters()).filter(|c| c.glyphs().any(|g| g.id == 0));
    let lost: Vec<char> = lost.filter_map(|c| text.get(c.text_range())?.chars().next()).filter(|c| !invisible(*c)).collect();
    if !lost.is_empty() {
        let mut more: Vec<String> = lost.iter().filter_map(|c| e.family_with(*c)).collect();
        more.sort();
        more.dedup();
        if !more.is_empty() {
            l = e.build(text, &style, &more);
            l.break_all_lines(None);
        }
    }
    let mut out: Vec<Shaped> = Vec::new();
    for line in l.lines() {
        for r in line.runs() {
            let font = r.font();
            let synth = r.synthesis();
            let coords: Vec<i16> = r.normalized_coords().iter().map(|c| c.to_bits()).collect();
            let Some(face) = face_id(Face { data: font.data.clone(), index: font.index, coords: coords.into(), embolden: synth.embolden(), skew: synth.skew() }) else { continue };
            for c in r.clusters() {
                let from = out.len();
                let cluster = c.text_range().start as u32;
                out.extend(c.glyphs().map(|g| Shaped { face, id: g.id as u16, cluster, advance: g.advance, x: g.x, y: g.y }));
                if r.is_rtl() {
                    out[from..].reverse();
                }
            }
        }
    }
    // Runs come as they are seen, left to right; the text's order is by byte.
    out.sort_by_key(|g| g.cluster);
    out
}

// ---- pixels -----------------------------------------------------------------

thread_local! {
    static SCALER: RefCell<ScaleContext> = RefCell::new(ScaleContext::new());
}

const SOURCES: [Source; 3] = [Source::ColorOutline(0), Source::ColorBitmap(StrikeWith::BestFit), Source::Outline];

/// Draw `glyph` of `face`, `size` pixels to the em, its pen `(x, y)` of a
/// pixel (0–1, y down) into the pixel it stands in. `None`: nothing to see.
pub fn rasterize(face: FaceId, glyph: u16, size: f32, x: f32, y: f32) -> Option<Image> {
    let f = lock(&FACES).get(face.0 as usize)?.clone();
    let font = swash::FontRef::from_index(f.data.as_ref(), f.index as usize)?;
    SCALER.with_borrow_mut(|s| {
        let mut scaler = s.builder(font).size(size).hint(false).normalized_coords(f.coords.iter()).build();
        let mut r = Render::new(&SOURCES);
        r.offset(Vector::new(x, -y));
        if f.embolden {
            r.embolden(size * 0.03);
        }
        if let Some(deg) = f.skew {
            r.transform(Some(Transform::skew(Angle::from_degrees(deg), Angle::ZERO)));
        }
        let i = r.render(&mut scaler, glyph)?;
        let p = i.placement;
        if p.width == 0 || p.height == 0 {
            return None;
        }
        let pixels = if i.content == Content::Color { Pixels::Color(i.data) } else { Pixels::Mask(i.data) };
        Some(Image { left: p.left, top: p.top, width: p.width, height: p.height, pixels })
    })
}

#[cfg(test)]
mod tests;
