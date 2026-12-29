use super::*;

fn style(size: f32) -> Style {
    Style { size, ..Default::default() }
}

/// Pixels with ink, of a whole block drawn at its size.
fn ink(b: &Block, size: f32) -> usize {
    b.glyphs
        .iter()
        .filter_map(|g| rasterize(g.face, g.id, size, 0.0, 0.0))
        .map(|i| match i.pixels {
            Pixels::Mask(m) => m.iter().filter(|a| **a > 128).count(),
            Pixels::Color(c) => c.as_chunks::<4>().0.iter().filter(|p| p[3] > 128).count(),
        })
        .sum()
}

#[test]
fn the_bundled_font_needs_nothing_else() {
    let b = lay_out("Hello,\nworld — naïve Ωμέγα Привет", &style(40.0));
    assert_eq!((b.lines, b.missing.len()), (2, 0));
    assert!(b.width > 200.0 && b.height > 80.0 && b.height < 110.0, "{} × {}", b.width, b.height);
    assert!(ink(&b, 40.0) > 1000);
    // Its real weights, not a thickened regular: a bold is wider.
    let w = |weight| lay_out("Hamburg", &Style { weight, ..style(40.0) });
    assert!(w(700).width > w(400).width + 3.0 && ink(&w(900), 40.0) > ink(&w(400), 40.0) * 3 / 2);
    assert_eq!(looks(BUNDLED).iter().filter(|l| !l.italic).count(), 9);
}

#[test]
fn blocks_scale_and_align() {
    let (a, b) = (lay_out("AV To\nlonger line", &style(20.0)), lay_out("AV To\nlonger line", &style(200.0)));
    assert!((b.width / a.width - 10.0).abs() < 0.05 && (b.height / a.height - 10.0).abs() < 0.05);
    let start = |align| lay_out("I\nMMMM", &Style { align, ..style(50.0) }).glyphs[0].x;
    let width = lay_out("I\nMMMM", &style(50.0)).width;
    assert!(start(Align::Left).abs() < 0.01);
    assert!(start(Align::Center) > width * 0.3 && start(Align::Right) > width * 0.7);
    let spaced = lay_out("MMMM", &Style { tracking: 10.0, ..style(50.0) });
    let tight = lay_out("MMMM", &style(50.0));
    assert!((spaced.width - tight.width - 30.0).abs() < 0.1, "between letters only: {} {}", spaced.width, tight.width);
    let open = lay_out("a\nb\nc", &Style { leading: 2.0, ..style(50.0) });
    assert!(open.height > lay_out("a\nb\nc", &style(50.0)).height * 1.5);
}

#[test]
fn lines_break_evenly() {
    let text = "I never said that to anyone, and nobody ever asked";
    let full = lay_out(text, &style(20.0)).width;
    let b = lay_out(text, &Style { wrap: Some(full * 0.75), ..style(20.0) });
    assert_eq!(b.lines, 2);
    assert!(b.width < full * 0.62, "not a full line and a scrap: {} of {full}", b.width);
    // A word too long for a line is cut, and nothing is lost.
    let word = "abcdefghijklmnopqrstuvwxyz";
    let cut = lay_out(word, &Style { wrap: Some(60.0), ..style(20.0) });
    assert!(cut.lines > 3 && cut.width <= 60.5 && cut.glyphs.len() == 26, "{} lines, {}", cut.lines, cut.width);
    assert!(lay_out("ab", &Style { wrap: Some(0.1), ..style(20.0) }).glyphs.len() == 2, "narrower than a letter: still ends");
}

/// Right to left, whichever way it is wrapped, a line starts at the block's
/// right edge and its spaces take no room. (Hebrew needs a system font.)
#[test]
fn right_to_left_lines_fill_the_block() {
    let text = "שלום לכולם וברוכים הבאים אל הסרט החדש שלנו";
    if !missing(text).is_empty() {
        return eprintln!("skipped: no Hebrew font here");
    }
    let one = lay_out(text, &style(30.0));
    let b = lay_out(text, &Style { wrap: Some(one.width * 0.6), align: Align::Right, ..style(30.0) });
    assert_eq!(b.lines, 2);
    for g in &b.glyphs {
        assert!(g.x > -31.0 && g.x < b.width + 1.0, "{} in {}", g.x, b.width);
    }
    // The first letter of the text is the rightmost of the first line.
    let first_line = b.glyphs[0].y;
    let right = b.glyphs.iter().filter(|g| g.y == first_line).map(|g| g.x).fold(0.0, f32::max);
    assert!(right > b.width - 40.0, "{right} of {}", b.width);
}

/// What this machine's fonts can do: each script it has a font for is shaped
/// by it and draws. (Which it has is the machine's business: a bare CI runner
/// has few.)
#[test]
fn scripts_draw_where_there_are_fonts() {
    let samples = [
        ("Hindi", "नमस्ते"), ("Bengali", "আপনি"), ("Tamil", "வணக்கம்"), ("Telugu", "నమస్కారం"), ("Arabic", "مرحبا"), ("Hebrew", "שלום"), ("Thai", "สวัสดี"),
        ("Chinese", "你好世界"), ("Japanese", "こんにちは世界"), ("Korean", "안녕하세요"), ("Georgian", "გამარჯობა"), ("Armenian", "Բարեւ"), ("Emoji", "🎬👍"),
    ];
    let mut have = Vec::new();
    for (name, text) in samples {
        let b = lay_out(text, &style(40.0));
        if b.missing.is_empty() {
            assert!(ink(&b, 40.0) > 100, "{name}: laid out but nothing drawn");
            have.push(name);
        }
    }
    eprintln!("scripts here: {have:?}");
    if cfg!(target_vendor = "apple") {
        assert_eq!(have.len(), samples.len(), "a Mac has them all: {have:?}");
        // Conjuncts and vowel signs join: fewer glyphs than characters.
        assert!(lay_out("क्षत्रिय", &style(40.0)).glyphs.len() < "क्षत्रिय".chars().count());
        // Thai has no spaces, but its lines break (between words).
        let thai = "ภาษาไทยเป็นภาษาที่ไม่มีการเว้นวรรคระหว่างคำ";
        let full = lay_out(thai, &style(30.0)).width;
        assert_eq!(lay_out(thai, &Style { wrap: Some(full * 0.7), ..style(30.0) }).lines, 2);
    }
}

#[test]
fn families_and_looks() {
    drop(lock(system()));
    let all = families().unwrap();
    assert!(all.iter().any(|f| f == BUNDLED) && all.iter().all(|f| !f.starts_with('.') && f != BUNDLED_AS));
    assert!(has_family("Inter") && has_family("") && !has_family("No Such Font 123"));
    // A family that is not here: the bundled font, so a title still reads.
    let gone = lay_out("Hello", &Style { family: "No Such Font 123".into(), ..style(40.0) });
    assert_eq!(gone.width, lay_out("Hello", &style(40.0)).width);
    assert_eq!(Look { weight: 600, italic: true }.name(), "Semibold Italic");
    assert_eq!(Look { weight: 400, italic: true }.name(), "Italic");
    for f in all.iter().take(20) {
        let l = looks(f);
        assert!(l.contains(&Look::REGULAR) || l.iter().any(|l| l.name() == "Regular"), "{f}: {l:?}");
    }
}

#[test]
fn an_added_font_is_there_at_once() {
    assert!(add_font(b"not a font".to_vec()).is_none());
    let before = generation();
    // The bundled font under its own name stands in for a user's file.
    let names = add_font(BUNDLED_DATA.to_vec()).unwrap();
    assert!(names[0].starts_with("Inter"), "{names:?}");
    assert!(generation() > before && families().is_none_or(|f| f.contains(&names[0])));
}

#[test]
fn runs_are_shaped_in_the_order_of_the_text() {
    let g = shape("abc", BUNDLED, 20.0);
    assert_eq!(g.iter().map(|g| g.cluster).collect::<Vec<_>>(), [0, 1, 2]);
    let g = shape("שלום", BUNDLED, 20.0);
    assert_eq!(g.iter().map(|g| g.cluster).collect::<Vec<_>>(), [0, 2, 4, 6]);
    assert!(g.iter().all(|g| g.advance > 0.0));
}
